use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::Value;
use tokio::time::{Duration, Instant, timeout_at};

use super::{
    Message, ProviderSpec, Reasoning, ThinkingDelta, ToolCall, ToolType, Usage, Utf8StreamDecoder,
    WireProtocol,
    error::LlmError,
    receipt::{self, UsageParam},
};
use crate::{agent::protocol::ArgumentError, types::ArgumentIssue, usage::Attempt};

/// 非 2xx 响应：保留有界、脱敏的响应体摘录，并按状态与措辞分类。
/// 不同协议的错误体各自在此分发；当前只有 Chat Completions 一种。
pub(super) async fn read_error(
    protocol: WireProtocol,
    resp: reqwest::Response,
    spec: &ProviderSpec,
    model: &str,
    secret: &str,
    attempt: &mut Attempt,
) -> LlmError {
    match protocol {
        WireProtocol::OpenAiChatCompletions => {
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = receipt::error_body(resp, attempt).await;
            super::error::classify(
                status,
                &headers,
                &String::from_utf8_lossy(&body),
                Some(secret),
                spec.id,
                model,
            )
        }
    }
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    choices: Vec<Choice>,
    // 显式的 usage:null 也可能独占一帧，不应因此让原本有效的回复重试。
    #[serde(default, deserialize_with = "receipt::usage_field")]
    usage: Option<UsageParam>,
    error: Option<serde_json::Value>,
    base_resp: Option<BaseResponse>,
}

#[derive(Deserialize)]
struct BaseResponse {
    status_code: Option<i32>,
}

#[derive(Deserialize)]
struct Choice {
    index: Option<usize>,
    delta: Option<Content>,
    message: Option<Content>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    role: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_summary: Option<Value>,
    reasoning_details: Option<Vec<Value>>,
    tool_calls: Option<Vec<ToolDelta>>,
    function_call: Option<Value>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<ToolType>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct PendingCall {
    id: String,
    kind: Option<ToolType>,
    name: String,
    arguments: String,
}

impl PendingCall {
    fn append(&mut self, delta: ToolDelta) -> Result<()> {
        if let Some(id) = delta.id {
            if id.trim().is_empty() || (!self.id.is_empty() && self.id != id) {
                return Err(LlmError::Incomplete("工具调用标识为空或冲突").into());
            }
            self.id = id;
        }
        if delta.kind.is_some() {
            self.kind = delta.kind;
        }
        if let Some(function) = delta.function {
            if let Some(name) = function.name {
                self.name.push_str(&name);
            }
            if let Some(args) = function.arguments {
                self.arguments.push_str(&args);
            }
        }
        Ok(())
    }

    fn finish(self, call: usize) -> Result<ToolCall> {
        if self.id.is_empty() || self.kind.is_none() || self.name.trim().is_empty() {
            return Err(LlmError::Incomplete("工具调用缺少标识、类型或名称").into());
        }
        // 在整批交给执行器前校验外层 JSON，保留原文供业务层严格反序列化。
        let kind = match serde_json::from_str::<Value>(&self.arguments) {
            Ok(Value::Object(_)) => return Ok(ToolCall::new(self.id, self.name, self.arguments)),
            Ok(_) => ArgumentIssue::NotObject,
            Err(_) => ArgumentIssue::InvalidJson,
        };
        Err(
            anyhow!(LlmError::Incomplete("工具参数不是完整的 JSON 对象")).context(
                ArgumentError::new(call, &self.name, &self.arguments, kind, None),
            ),
        )
    }
}

impl Response {
    fn failed(&self) -> bool {
        let status = self.base_resp.as_ref().and_then(|b| b.status_code);
        self.error.is_some() || status.is_some_and(|code| code != 0)
    }

    fn validate(&self) -> Result<()> {
        if self.failed() {
            return Err(LlmError::Incomplete("接口返回错误事件").into());
        }
        if self.choices.len() > 1
            || self
                .choices
                .first()
                .is_some_and(|c| c.index.unwrap_or(0) != 0)
        {
            return Err(LlmError::Incomplete("回复包含意外的候选项").into());
        }
        let reason = self
            .choices
            .first()
            .and_then(|c| c.finish_reason.as_deref());
        match reason {
            None | Some("stop" | "end_turn" | "tool_calls") => Ok(()),
            Some("length" | "max_tokens") => Err(LlmError::Incomplete("输出达到长度上限").into()),
            _ => Err(LlmError::Incomplete("生成异常结束").into()),
        }
    }

    fn into_message(
        self,
        on_thinking: &mut impl FnMut(ThinkingDelta<'_>),
    ) -> Result<(Message, Usage)> {
        self.validate()?;
        let choice = self
            .choices
            .into_iter()
            .next()
            .context(LlmError::EmptyResponse {
                reason: "缺少回复"
            })?;
        let mut stream = Stream {
            usage: self.usage.map(Usage::from).unwrap_or_default(),
            finished: true,
            expects_calls: choice.finish_reason.as_deref() == Some("tool_calls"),
            ..Default::default()
        };
        let mut message = choice.message.context(LlmError::Incomplete("缺少消息"))?;
        let summary = message.reasoning_summary.take();
        stream.append(message, false, &mut |_| {}, &mut |_| {})?;
        // 非流式回复须先完成整批校验，且不向终端新增私有思考事件。
        let (message, usage) = stream.finish()?;
        emit_summaries(summary, &message.reasoning.details, &[], on_thinking);
        Ok((message, usage))
    }
}

/// 只识别明确标注的摘要，绝不从原始思考或详情的 text 字段推断。
fn emit_summaries(
    summary: Option<Value>,
    details: &[Value],
    previous: &[Value],
    on_thinking: &mut impl FnMut(ThinkingDelta<'_>),
) {
    if let Some(Value::String(text)) = summary
        && !text.is_empty()
    {
        on_thinking(ThinkingDelta::Summary(&text));
        return;
    }
    for (index, detail) in details.iter().enumerate() {
        if detail["type"] != "reasoning.summary" {
            continue;
        }
        let Some(mut text) = detail["summary"].as_str() else {
            continue;
        };
        // 同一标识的详情可能重复携带累计摘要。没有标识的普通增量原样转发。
        if let Some(old) = previous.get(index)
            && detail["id"].is_string()
            && old["id"] == detail["id"]
            && old["type"] == detail["type"]
            && let Some(prefix) = old["summary"].as_str()
        {
            text = text.strip_prefix(prefix).unwrap_or(text);
        }
        if !text.is_empty() {
            on_thinking(ThinkingDelta::Summary(text));
        }
    }
}

#[derive(Default)]
struct Stream {
    merged: String,
    usage: Usage,
    pending_tokens: Option<u64>,
    final_tokens: Option<u64>,
    finish_error: Option<anyhow::Error>,
    finished: bool,
    expects_calls: bool,
    calls: BTreeMap<usize, PendingCall>,
    reasoning: Reasoning,
}

impl Stream {
    /// 正文中的累计值到明确结束才可信。后续正文若没有用量，旧快照不能冒充终值。
    fn observe(&mut self, event: &Response) {
        // 兼容网关有时在正文间隙发送空 choices 累计帧。后续内容证明它不是尾帧。
        if !self.finished
            && !event.failed()
            && event
                .choices
                .iter()
                .any(|c| c.delta.is_some() && c.finish_reason.is_none())
        {
            self.final_tokens = None;
        }
        self.pending_tokens = event.usage.and_then(UsageParam::tokens);
        // 终端摘要与日历遵循同一终值，后续空回执也不能冲掉已确认的数字。
        if self.final_tokens.is_none() || self.pending_tokens.is_some() {
            self.usage = event.usage.map(Usage::from).unwrap_or_default();
        }
        if event.choices.is_empty()
            || event.choices.iter().any(|c| c.finish_reason.is_some())
            || event.failed()
        {
            self.confirm_tokens();
        }
    }

    fn confirm_tokens(&mut self) {
        if let Some(total) = self.pending_tokens.take() {
            self.final_tokens = Some(total);
        }
    }

    fn append(
        &mut self,
        delta: Content,
        streaming: bool,
        on_delta: &mut impl FnMut(&str),
        on_thinking: &mut impl FnMut(ThinkingDelta<'_>),
    ) -> Result<()> {
        if delta
            .role
            .as_deref()
            .is_some_and(|role| role != "assistant")
        {
            return Err(LlmError::Incomplete("回复角色不是助手").into());
        }
        if delta.function_call.is_some() {
            return Err(LlmError::Incomplete("不支持旧版 function_call").into());
        }
        let calls = delta.tool_calls.unwrap_or_default();
        for (position, call) in calls.into_iter().enumerate() {
            // 流中按 index 合并并行调用。完整消息通常省略 index，顺序即编号。
            let index = if streaming {
                call.index
                    .context(LlmError::Incomplete("工具分片缺少序号"))?
            } else {
                if call.index.is_some_and(|index| index != position) {
                    return Err(LlmError::Incomplete("工具调用序号与顺序不符").into());
                }
                position
            };
            self.calls.entry(index).or_default().append(call)?;
        }
        if streaming {
            emit_summaries(
                delta.reasoning_summary,
                delta.reasoning_details.as_deref().unwrap_or_default(),
                &self.reasoning.details,
                on_thinking,
            );
        }
        if let Some(text) = delta.content.filter(|s| !s.is_empty()) {
            self.merged.push_str(&text);
            on_delta(&text);
        }
        if let Some(thinking) = delta
            .reasoning_content
            .or(delta.reasoning)
            .filter(|s| !s.is_empty())
        {
            self.reasoning.content.push_str(&thinking);
            on_thinking(ThinkingDelta::Private(&thinking));
        }
        // MiniMax 按累计值发送思考，界面只显示新增文字，回传则保留原始详情。
        if let Some(details) = delta.reasoning_details.filter(|d| !d.is_empty()) {
            for (i, detail) in details.iter().enumerate() {
                let seen = self
                    .reasoning
                    .details
                    .get(i)
                    .and_then(|d| d["text"].as_str())
                    .map_or(0, str::len);
                if let Some(part) = detail["text"].as_str().and_then(|s| s.get(seen..))
                    && !part.is_empty()
                {
                    on_thinking(ThinkingDelta::Private(part));
                }
            }
            self.reasoning.details = details;
        }
        Ok(())
    }

    fn consume(
        &mut self,
        lines: &str,
        on_delta: &mut impl FnMut(&str),
        on_thinking: &mut impl FnMut(ThinkingDelta<'_>),
    ) -> Result<()> {
        for line in lines.lines().map(str::trim) {
            if line.is_empty()
                || line.starts_with(':')
                || line.starts_with("id:")
                || line.starts_with("retry:")
            {
                continue;
            }
            if let Some(event) = line.strip_prefix("event:") {
                if event.trim() == "error" {
                    // SSE 的错误数据在下一行，可能同时携带请求用量。
                    self.pending_tokens = None;
                    self.finish_error
                        .get_or_insert_with(|| LlmError::Incomplete("流中出现错误事件").into());
                    self.finished = true;
                }
                continue;
            }
            let data = line
                .strip_prefix("data:")
                .context(LlmError::Incomplete("无法识别流数据行"))?
                .trim();
            if data == "[DONE]" {
                if let Some(error) = self.finish_error.take() {
                    return Err(error);
                }
                self.confirm_tokens();
                self.finished = true;
                continue;
            }
            if data.is_empty() {
                continue;
            }
            let event: Response = serde_json::from_str(data).map_err(|_| {
                if let Some(total) = receipt::failed_frame_tokens(data) {
                    self.final_tokens = Some(total);
                }
                LlmError::Incomplete("流数据帧损坏")
            })?;
            self.observe(&event);
            if let Err(error) = event.validate() {
                // 长度超限等失败的结束帧之后仍可能有独立的用量帧，禁止再转发正文。
                if event
                    .choices
                    .first()
                    .is_some_and(|c| c.finish_reason.is_some())
                {
                    self.finish_error.get_or_insert(error);
                    self.finished = true;
                    continue;
                }
                return Err(error);
            }
            if event.choices.is_empty() && event.usage.is_none() {
                return Err(LlmError::Incomplete("流数据帧缺少回复和用量").into());
            }
            // 一些接口在最后一个正文片段之后单独返回用量，无需再传 delta。
            let Some(choice) = event.choices.into_iter().next() else {
                continue;
            };
            if choice.message.is_some() {
                return Err(LlmError::Incomplete("流数据帧不应混入非流式回复").into());
            }
            if self.finished {
                return Err(LlmError::Incomplete("结束标记后仍有回复").into());
            }
            let stopped = choice.finish_reason.is_some();
            self.expects_calls = choice.finish_reason.as_deref() == Some("tool_calls");
            if let Some(delta) = choice.delta {
                self.append(delta, true, on_delta, on_thinking)?;
            } else if !stopped {
                return Err(LlmError::Incomplete("缺少流数据片段").into());
            }
            self.finished |= stopped;
        }
        Ok(())
    }

    fn finish(self) -> Result<(Message, Usage)> {
        if let Some(error) = self.finish_error {
            return Err(error);
        }
        if !self.finished {
            return Err(LlmError::Incomplete("流在收到结束标记前中断").into());
        }
        if self.calls.is_empty() && (self.expects_calls || self.merged.trim().is_empty()) {
            return Err(LlmError::EmptyResponse {
                reason: "缺少正文或工具调用",
            }
            .into());
        }
        let mut message = Message::assistant(self.merged);
        message.reasoning = self.reasoning;
        let mut ids = HashSet::new();
        for (index, call) in self.calls {
            if index != message.tool_calls.len() || !ids.insert(call.id.clone()) {
                return Err(LlmError::Incomplete("工具调用序号不连续或标识重复").into());
            }
            message.tool_calls.push(call.finish(index + 1)?);
        }
        Ok((message, self.usage))
    }
}

/// 协议分发点：新增协议时在此增加分支，调用方只传入 spec 声明的协议。
pub(super) async fn read_response(
    protocol: WireProtocol,
    resp: reqwest::Response,
    attempt: &mut Attempt,
    manual_recovery: bool,
    on_delta: impl FnMut(&str),
    on_thinking: impl FnMut(ThinkingDelta<'_>),
) -> Result<(Message, Usage)> {
    match protocol {
        WireProtocol::OpenAiChatCompletions => {
            read_chat_completions(resp, attempt, manual_recovery, on_delta, on_thinking).await
        }
    }
}

async fn read_chat_completions(
    mut resp: reqwest::Response,
    attempt: &mut Attempt,
    manual_recovery: bool,
    mut on_delta: impl FnMut(&str),
    mut on_thinking: impl FnMut(ThinkingDelta<'_>),
) -> Result<(Message, Usage)> {
    if !resp.status().is_success() {
        return Err(anyhow!("API error {}", resp.status()));
    }
    let streaming = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if !streaming {
        // 分开处理读取与 JSON 解析，避免把断线当作无效响应触发协议纠错。
        let bytes = resp.bytes().await.map_err(|error| {
            if manual_recovery {
                super::error::stream_read(error)
            } else {
                LlmError::Incomplete("无法解析接口回复")
            }
        })?;
        let response = serde_json::from_slice::<Response>(&bytes).map_err(|_| {
            receipt::observe_json(&bytes, attempt);
            LlmError::Incomplete("无法解析接口回复")
        })?;
        attempt.report(response.usage.and_then(UsageParam::tokens));
        return response.into_message(&mut on_thinking);
    }

    let mut stream = Stream::default();
    // 在读取下一个网络块前交给请求守卫。即使后续断线或 future 被取消，终值也能保留。
    let mut consume = |stream: &mut Stream, lines: &str| {
        let result = stream.consume(lines, &mut on_delta, &mut on_thinking);
        attempt.report(stream.final_tokens);
        result
    };
    let mut decoder = Utf8StreamDecoder::new();
    let mut pending = String::new();
    let mut deadline = None;
    loop {
        // 失败后仅给独立用量尾帧留一个短窗口。保持原错误，分片、心跳均不延长时限。
        let next = if let Some(until) = deadline {
            if Instant::now() >= until {
                return stream.finish();
            }
            match timeout_at(until, resp.chunk()).await {
                Ok(Ok(chunk)) => chunk,
                _ => return stream.finish(),
            }
        } else {
            resp.chunk().await.map_err(super::error::stream_read)?
        };
        let Some(chunk) = next else { break };
        decoder.decode_chunk(&chunk, &mut pending);
        if decoder.invalid {
            if stream.finish_error.is_some() {
                return stream.finish();
            }
            return Err(LlmError::Incomplete("流数据包含无效的 UTF-8 字符").into());
        }
        // 每次只消费完整数据行，保留跨网络分包的半行。
        if let Some(end) = pending.rfind('\n') {
            let result = consume(&mut stream, &pending[..=end]);
            if stream.finish_error.is_some() {
                if result.is_err() || stream.final_tokens.is_some() {
                    return stream.finish();
                }
                deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
            }
            result?;
            pending.drain(..=end);
        }
    }
    decoder.finish(&mut pending);
    if decoder.invalid {
        if stream.finish_error.is_some() {
            return stream.finish();
        }
        return Err(LlmError::Incomplete("流在 UTF-8 字符中途截断").into());
    }
    let result = consume(&mut stream, &pending);
    if stream.finish_error.is_some() {
        return stream.finish();
    }
    result?;
    // 未声明长度的 SSE 在 EOF 时未必返回读取错误，按协议结束标志区分截断和正常结束。
    if manual_recovery && !stream.finished {
        return Err(LlmError::StreamRead {
            message: "连接提前关闭".into(),
        }
        .into());
    }
    stream.finish()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn is_incomplete_response(error: &anyhow::Error) -> bool {
        crate::agent::provider::incomplete_reason(error).is_some()
    }

    const PARTIAL: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";

    fn stream_reply(input: &str) -> Result<(Message, Usage)> {
        let mut stream = Stream::default();
        stream.consume(input, &mut |_| {}, &mut |_| {})?;
        stream.finish()
    }

    fn message_reply(input: &str) -> Result<(Message, Usage)> {
        serde_json::from_str::<Response>(input)
            .map_err(|_| LlmError::Incomplete("无法解析接口回复"))?
            .into_message(&mut |_| {})
    }

    fn private_text(delta: ThinkingDelta<'_>) -> &str {
        let ThinkingDelta::Private(text) = delta else {
            panic!("私有思考不应被当成公开摘要");
        };
        text
    }

    #[test]
    fn done_completes_content_and_preserves_usage() {
        let reply = concat!(
            ": keep-alive\r\n\r\n",
            "data:{\"choices\":[{\"delta\":{\"content\":\"答\"},\"finish_reason\":null}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"案\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"total_tokens\":42}}\n\n",
            "data: [DONE]"
        );
        let (text, usage) = stream_reply(reply).unwrap();
        assert_eq!(text.content, "答案");
        assert_eq!(usage.total_tokens, 42);
    }

    #[test]
    fn only_last_trustworthy_usage_survives_stream_termination() {
        let mut stream = Stream::default();
        let cumulative = |tokens| {
            json!({
                "choices":[{"delta":{"content":"a"}}],"usage":{"total_tokens":tokens}
            })
        };
        for total in [2, 8, 8] {
            stream
                .consume(
                    &format!("data: {}", cumulative(total)),
                    &mut |_| {},
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(stream.final_tokens, None);
        }
        stream
            .consume("data: [DONE]", &mut |_| {}, &mut |_| {})
            .unwrap();
        assert_eq!(stream.final_tokens, Some(8));

        let mut stream = Stream::default();
        let early = r#"data: {"choices":[],"usage":{"total_tokens":5}}"#;
        stream.consume(early, &mut |_| {}, &mut |_| {}).unwrap();
        assert_eq!(stream.final_tokens, Some(5));
        stream.consume(PARTIAL, &mut |_| {}, &mut |_| {}).unwrap();
        assert_eq!(stream.final_tokens, None);
        let stale = format!("data: {}\n{PARTIAL}data: [DONE]", cumulative(7));
        stream.consume(&stale, &mut |_| {}, &mut |_| {}).unwrap();
        assert_eq!(stream.final_tokens, None);
        assert_eq!(stream.finish().unwrap().1.total_tokens, 0);

        let mut stream = Stream::default();
        for frame in [
            json!({"choices":[{"finish_reason":"stop"}],"usage":{"total_tokens":8}}),
            json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":5}}),
            json!({"choices":[],"usage":{"total_tokens":12}}),
            json!({"choices":[],"usage":null}),
            json!({"choices":[],"usage":{"completion_tokens":7}}),
        ] {
            stream
                .consume(&format!("data: {frame}"), &mut |_| {}, &mut |_| {})
                .unwrap();
        }
        assert_eq!(stream.final_tokens, Some(12));
        assert_eq!(stream.usage.total_tokens, 12);
        assert!(stream.consume("data: {", &mut |_| {}, &mut |_| {}).is_err());
        assert_eq!(stream.final_tokens, Some(12));
    }

    #[test]
    fn error_tail_keeps_the_count_without_turning_failure_into_success() {
        for failure in [
            "event: error",
            r#"data: {"choices":[{"finish_reason":"length"}]}"#,
        ] {
            let mut stream = Stream::default();
            stream.consume(failure, &mut |_| {}, &mut |_| {}).unwrap();
            stream
                .consume(
                    r#"data: {"choices":[],"usage":{"total_tokens":19}}"#,
                    &mut |_| {},
                    &mut |_| {},
                )
                .unwrap();
            assert_eq!(stream.final_tokens, Some(19));
            assert!(stream.finish().is_err());
        }
    }

    #[test]
    fn malformed_sse_content_keeps_only_an_explicit_terminal_receipt() {
        for reason in [None, Some("length")] {
            let mut stream = Stream::default();
            let frame = json!({
                "choices":[{"finish_reason":reason,"delta":{"content":[]}}],
                "usage":{"total_tokens":31}
            });
            assert!(
                stream
                    .consume(&format!("data: {frame}"), &mut |_| {}, &mut |_| {})
                    .is_err()
            );
            assert_eq!(stream.final_tokens, reason.map(|_| 31));
        }
    }

    #[tokio::test]
    async fn failed_stream_never_waits_for_a_stalled_tail() {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (close, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).unwrap() > 0);
            let stop = json!({"choices":[{"finish_reason":"length"}]});
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {stop}\n\n").unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(url).send().await.unwrap();
        let mut attempt = crate::usage::Meter::default().start("test", "stub");
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            read_chat_completions(resp, &mut attempt, false, |_| {}, |_| {}),
        )
        .await;
        drop(close);
        server.join().unwrap();
        let error = outcome.expect("未返回上游的长度错误").unwrap_err();
        assert!(matches!(
            error.downcast_ref::<LlmError>(),
            Some(LlmError::Incomplete("输出达到长度上限"))
        ));
    }

    #[test]
    fn invalid_usage_does_not_break_an_otherwise_valid_answer() {
        for usage in [json!(null), json!("unknown"), json!({"prompt_tokens":-1})] {
            let reply = json!({"choices":[{"message":{"content":"ok"}}],"usage":usage});
            assert_eq!(message_reply(&reply.to_string()).unwrap().0.content, "ok");
            let tail = json!({"choices":[],"usage":usage});
            let stream = format!("{PARTIAL}data: {tail}\ndata: [DONE]");
            assert_eq!(stream_reply(&stream).unwrap().0.content, "partial");
        }
    }

    #[test]
    fn explicit_stop_is_enough_with_or_without_last_delta() {
        for last in [
            r#"data: {"choices":[{"finish_reason":"stop"}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ] {
            let (text, _) = stream_reply(&format!("{PARTIAL}{last}")).unwrap();
            assert_eq!(text.content, "partial");
        }
        let reply = r#"data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#;
        assert_eq!(stream_reply(reply).unwrap().0.content, "ok");
    }

    #[test]
    fn missing_terminator_rejects_even_complete_looking_content() {
        let input = r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#;
        assert!(is_incomplete_response(&stream_reply(input).unwrap_err()));
    }

    #[test]
    fn done_cannot_hide_bad_frames_or_api_errors() {
        for bad in [
            "event: error",
            "data: {",
            r#"data: {"unexpected":"lost delta"}"#,
            r#"data: {"error":{"message":"sensitive response"}}"#,
            r#"data: {"base_resp":{"status_code":1002}}"#,
            r#"data: {"choices":[{"delta":{"content":[]}}]}"#,
            r#"data: {"choices":[{"message":{"content":"misplaced"}}]}"#,
            r#"data: {"choices":[{"finish_reason":"length"}]}"#,
            r#"data: {"choices":[{"finish_reason":"content_filter"}]}"#,
            r#"data: {"choices":[{"finish_reason":"error"}]}"#,
        ] {
            let err = stream_reply(&format!("{PARTIAL}{bad}\n\ndata: [DONE]\n\n")).unwrap_err();
            assert!(is_incomplete_response(&err), "{bad}");
            assert!(!err.to_string().contains("sensitive response"));
        }
    }

    #[test]
    fn rejects_body_after_end_marker() {
        let err = stream_reply(&format!("{PARTIAL}data: [DONE]\n\n{PARTIAL}")).unwrap_err();
        assert!(is_incomplete_response(&err));
    }

    #[test]
    fn kimi_deepseek_glm_and_mimo_route_thinking_separately() {
        for field in ["reasoning", "reasoning_content"] {
            let mut content = String::new();
            let mut thinking = String::new();
            let mut stream = Stream::default();
            let frame = r#"data: {"choices":[{"delta":{"content":null,"FIELD":"思考"}}]}"#
                .replace("FIELD", field);
            let answer =
                r#"data: {"choices":[{"delta":{"content":"答案"},"finish_reason":"stop"}]}"#;
            stream
                .consume(
                    &format!("{frame}\n\n{answer}"),
                    &mut |s| content.push_str(s),
                    &mut |s| thinking.push_str(private_text(s)),
                )
                .unwrap();
            assert_eq!(content, "答案");
            assert_eq!(thinking, "思考");
            assert_eq!(stream.finish().unwrap().0.content, "答案");
        }
    }

    #[test]
    fn minimax_only_emits_new_reasoning_bytes() {
        let mut thinking = Vec::new();
        let mut stream = Stream::default();
        let first = r#"data: {"choices":[{"delta":{"reasoning_details":[{"text":"甲"}]}}]}"#;
        let second = r#"data: {"choices":[{"delta":{"reasoning_details":[{"text":"甲乙"}],"content":"答"}}]}"#;
        stream
            .consume(
                &format!("{first}\n\n{second}\n\ndata: [DONE]"),
                &mut |_| {},
                &mut |s| thinking.push(private_text(s).to_owned()),
            )
            .unwrap();
        assert_eq!(thinking, ["甲", "乙"]);
        assert_eq!(stream.finish().unwrap().0.content, "答");
    }

    #[test]
    fn streaming_summaries_require_explicit_fields_and_stay_out_of_content() {
        let mut stream = Stream::default();
        let mut public = Vec::new();
        let mut content = String::new();
        for delta in [
            json!({"reasoning_summary":"甲","reasoning_content":"私有",
                "reasoning_details":[{"type":"reasoning.summary","summary":"重复"}]}),
            json!({"reasoning":"私有","reasoning_details":[
                {"type":"reasoning.summary","summary":"乙","text":"私有"},
                {"type":"reasoning.text","summary":"私有","text":"私有"},
                {"summary":"私有"},{"type":"reasoning.summary","text":"私有"},
                {"type":"reasoning.summary","summary":"丙"}
            ]}),
            json!({"reasoning_summary":{"text":"私有"},"content":"答",
                "reasoning_details":[{"type":"reasoning.summary","summary":["私有"]}]}),
        ] {
            let frame = json!({"choices":[{"delta":delta}]});
            stream
                .consume(
                    &format!("data: {frame}\n"),
                    &mut |part| content.push_str(part),
                    &mut |part| {
                        if let ThinkingDelta::Summary(text) = part {
                            public.push(text.to_owned());
                        }
                    },
                )
                .unwrap();
        }
        stream
            .consume("data: [DONE]", &mut |_| {}, &mut |_| {})
            .unwrap();
        assert_eq!(public, ["甲", "乙", "丙"]);
        assert_eq!(content, "答");
        assert_eq!(stream.finish().unwrap().0.content, "答");
    }

    #[test]
    fn identified_summary_snapshots_only_emit_the_new_suffix() {
        let mut stream = Stream::default();
        let mut public = Vec::new();
        for (id, summary) in [("a", "甲"), ("a", "甲乙"), ("a", "甲乙"), ("b", "甲乙")] {
            let detail = json!({"type":"reasoning.summary","id":id,"summary":summary});
            let frame = json!({"choices":[{"delta":{"reasoning_details":[detail]}}]});
            stream
                .consume(&format!("data: {frame}\n"), &mut |_| {}, &mut |delta| {
                    if let ThinkingDelta::Summary(text) = delta {
                        public.push(text.to_owned());
                    }
                })
                .unwrap();
        }
        assert_eq!(public, ["甲", "乙", "甲乙"]);
    }

    #[test]
    fn non_stream_only_emits_summaries_after_reply_validation() {
        for mut message in [
            json!({"reasoning_summary":"公开","reasoning":"私有"}),
            json!({"reasoning_content":"私有","reasoning_details":[
                {"type":"reasoning.summary","summary":"公开","text":"私有"}
            ]}),
        ] {
            let response = |message: &Value| {
                serde_json::from_value::<Response>(json!({"choices":[{"message":message}]}))
                    .unwrap()
            };
            assert!(
                response(&message)
                    .into_message(&mut |_| panic!("无效回复不应输出摘要"))
                    .is_err()
            );
            message["content"] = json!("答");
            let mut public = String::new();
            let (reply, _) = response(&message)
                .into_message(&mut |delta| {
                    let ThinkingDelta::Summary(text) = delta else {
                        panic!("非流式回复不应新增私有思考事件");
                    };
                    public.push_str(text);
                })
                .unwrap();
            assert_eq!(public, "公开");
            assert_eq!(reply.content, "答");
            assert!(!serde_json::to_string(&reply).unwrap().contains("公开"));
        }
    }

    #[test]
    fn reasoning_only_is_not_a_reply() {
        let stream =
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"thought\"}}]}\n\ndata: [DONE]";
        assert!(is_incomplete_response(&stream_reply(stream).unwrap_err()));
        let body = r#"{"choices":[{"message":{"reasoning_details":[{"text":"ok"}]}}]}"#;
        assert!(is_incomplete_response(&message_reply(body).unwrap_err()));
    }

    #[test]
    fn non_stream_accepts_legacy_message_and_explicit_stop() {
        let body =
            r#"{"choices":[{"message":{"content":"answer","reasoning_content":"thought"}}]}"#;
        assert_eq!(message_reply(body).unwrap().0.content, "answer");
        let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"completion_tokens":3}}"#;
        let (text, usage) = message_reply(body).unwrap();
        assert_eq!(text.content, "ok");
        assert_eq!(usage.completion_tokens, 3);
    }

    #[test]
    fn non_stream_failure_rejects_partial_body() {
        for body in [
            r#"{"choices":[{"message":{"role":"tool","content":"fake"}}]}"#,
            r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"sensitive"}]}"#,
            r#"{"choices":[{"message":{"content":"partial"}}],"error":{"code":500}}"#,
        ] {
            assert!(is_incomplete_response(&message_reply(body).unwrap_err()));
        }
    }

    #[test]
    fn interleaved_call_fragments_are_ordered_and_kept_out_of_text_deltas() {
        let first = json!({"choices":[{"delta":{
            "reasoning_content":"想", "content":"检查文件", "tool_calls":[
                {"index":1, "type":"function","id":"b","function":{"name":"gl","arguments":"{\"pattern\":\"中"}},
                {"index":0, "type":"function", "id":"a","function":{"name":"plan","arguments":"{\"content\":"}}
            ]
        }}]});
        let second = json!({"choices":[{"delta":{
            "reasoning_content":"法", "content":null, "tool_calls":[
                {"index":0,"function":{"arguments":"\"准备\"}"}},
                {"index":1,"function":{"name":"ob","arguments":"文*.rs\"}"}}
            ]
        }, "finish_reason":"tool_calls"}]});
        let mut stream = Stream::default();
        let mut text = String::new();
        let mut thinking = String::new();
        for event in [
            first,
            second,
            json!({"choices":[], "usage":{"total_tokens":42}}),
        ] {
            stream
                .consume(
                    &format!("data: {event}\n\n"),
                    &mut |s| text.push_str(s),
                    &mut |s| thinking.push_str(private_text(s)),
                )
                .unwrap();
        }
        let (message, usage) = stream.finish().unwrap();
        assert_eq!(usage.total_tokens, 42);
        assert_eq!(text, "检查文件");
        assert_eq!(message.content, text);
        assert_eq!(thinking, "想法");
        assert_eq!(message.reasoning_len(), thinking.len());
        assert_eq!(message.tool_calls.len(), 2);
        assert_eq!(message.tool_calls[0].id, "a");
        assert_eq!(
            message.tool_calls[0].function.arguments,
            r#"{"content":"准备"}"#
        );
        assert_eq!(message.tool_calls[1].id, "b");
        assert_eq!(message.tool_calls[1].function.name, "glob");
        assert_eq!(
            message.tool_calls[1].function.arguments,
            r#"{"pattern":"中文*.rs"}"#
        );
    }

    #[test]
    fn valid_arguments_survive_every_stream_split_and_strict_validation() {
        let command = r#"rg "中文" E:\GoldBot\src | Select-Object -First 15"#;
        let args = json!({"command": command}).to_string();
        let call = json!({"index":0,"id":"s","type":"function","function":{"name":"shell","arguments":args}});
        let body =
            json!({"choices":[{"message":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
        let (plain, _) = message_reply(&body.to_string()).unwrap();
        assert_eq!(plain.tool_calls[0].function.arguments, args);
        // 逐个覆盖合法切点，包括空片段、转义符中间以及中文字符两侧。只解析，不运行命令。
        for at in (0..=args.len()).filter(|i| args.is_char_boundary(*i)) {
            let mut first = call.clone();
            first["function"]["arguments"] = json!(&args[..at]);
            let head = json!({"choices":[{"delta":{"tool_calls":[first]}}]});
            let tail = json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":&args[at..]}}
            ]},"finish_reason":"tool_calls"}]});
            let (mut streamed, _) =
                stream_reply(&format!("data: {head}\n\ndata: {tail}\n\n")).unwrap();
            assert_eq!(
                streamed.tool_calls[0].function.arguments,
                plain.tool_calls[0].function.arguments
            );
            let actions = crate::agent::react::parse_llm_response(&mut streamed, None).unwrap();
            assert!(
                matches!(&actions[..], [crate::types::LlmAction::Shell { command: text }] if text == command)
            );
        }
    }

    #[test]
    fn non_stream_accepts_tool_calls_without_content_and_preserves_arguments() {
        let args = json!({"path":"a.rs","content":"\n<tool>read</tool>\r\n"}).to_string();
        let response = json!({"choices":[{"message":{
            "content":null, "reasoning_content":"hidden",
            "tool_calls":[{"id":"foo","type":"function","function":{"name":"write","arguments":args}}]
        }, "finish_reason":"tool_calls"}]});
        let (message, _) = message_reply(&response.to_string()).unwrap();
        assert!(message.content.is_empty());
        assert_eq!(message.tool_calls.len(), 1);
        assert_eq!(message.tool_calls[0].function.arguments, args);
        assert_eq!(message.reasoning_len(), 6);
    }

    #[test]
    fn invalid_call_invalidates_the_entire_reply_and_never_exposes_arguments() {
        let good = json!({"id":"a","type":"function","function":{"name":"glob","arguments":"{}"}});
        for calls in [
            json!([]),
            json!([good, good]),
            json!([good, {"id":"b","type":"function","function":{"name":"glob","arguments":"{\"secret\":"}}]),
            json!([{"id":"b","type":"function","function":{"name":"glob","arguments":"[]"}}]),
            json!([{"type":"function","function":{"name":"glob","arguments":"{}"}}]),
            json!([{"id":"b","type":"custom","function":{"name":"glob","arguments":"{}"}}]),
            json!([{"id":"b","function":{"name":"glob","arguments":"{}"}}]),
            json!([{"id":"b","type":"function","function":{"arguments":"{}"}}]),
        ] {
            let reply = json!({"choices":[{"message":{"content":"secret","tool_calls":calls},
                "finish_reason":"tool_calls"}]});
            let err = message_reply(&reply.to_string()).unwrap_err();
            assert!(is_incomplete_response(&err));
            assert!(!err.to_string().contains("secret"));
        }
    }

    #[test]
    fn stream_rejects_truncated_calls_gaps_conflicting_ids_and_late_fragments() {
        let call = json!({"index":0,"id":"a","type":"function","function":{"name":"glob","arguments":"{}"}});
        let first = format!(
            "data: {}\n",
            json!({"choices":[{"delta":{"tool_calls":[call]}}]})
        );
        let done = "data: [DONE]\n";
        assert!(stream_reply(&first).is_err());
        assert!(stream_reply(&format!("{done}{first}")).is_err());
        let (message, _) = stream_reply(&format!("{first}{done}")).unwrap();
        assert!(message.content.is_empty());
        assert_eq!(message.tool_calls[0].id, "a");
        for bad in [
            json!({"index":0, "id":"conflict"}),
            json!({"index":0, "function":{"arguments":"partial"}}),
            json!({"index":2,"id":"b","type":"function","function":{"name":"glob","arguments":"{}"}}),
            json!({"function":{"arguments":"{}"}}),
        ] {
            let second = json!({"choices":[{"delta":{"tool_calls":[bad]}}]});
            let err = stream_reply(&format!("{first}data: {second}\n{done}")).unwrap_err();
            assert!(is_incomplete_response(&err));
        }
    }
}
