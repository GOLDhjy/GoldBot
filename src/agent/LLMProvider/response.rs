use std::fmt;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

use super::{Usage, Utf8StreamDecoder};

/// 回复不完整时不能把已显示的片段交给工具执行器。
#[derive(Debug)]
struct IncompleteResponse(&'static str);

impl fmt::Display for IncompleteResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "模型回复不完整：{}", self.0)
    }
}

impl std::error::Error for IncompleteResponse {}

pub(crate) fn is_incomplete_response(error: &anyhow::Error) -> bool {
    error.is::<IncompleteResponse>()
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<UsageParam>,
    error: Option<serde_json::Value>,
    base_resp: Option<BaseResponse>,
}

#[derive(Deserialize)]
struct BaseResponse {
    status_code: Option<i32>,
}

#[derive(Deserialize)]
struct UsageParam {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    total_tokens: Option<u32>,
}

impl From<UsageParam> for Usage {
    fn from(value: UsageParam) -> Self {
        Self {
            prompt_tokens: value.prompt_tokens.unwrap_or_default(),
            completion_tokens: value.completion_tokens.unwrap_or_default(),
            total_tokens: value.total_tokens.unwrap_or_default(),
        }
    }
}

#[derive(Deserialize)]
struct Choice {
    delta: Option<Content>,
    message: Option<Content>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_details: Option<Vec<ReasoningDetail>>,
}

#[derive(Deserialize)]
struct ReasoningDetail {
    text: String,
}

impl Response {
    fn validate(&self) -> Result<()> {
        let status = self.base_resp.as_ref().and_then(|b| b.status_code);
        if self.error.is_some() || status.is_some_and(|code| code != 0) {
            return Err(IncompleteResponse("接口返回错误事件").into());
        }
        let reason = self
            .choices
            .first()
            .and_then(|c| c.finish_reason.as_deref());
        match reason {
            None | Some("stop" | "end_turn") => Ok(()),
            Some("length" | "max_tokens") => Err(IncompleteResponse("输出达到长度上限").into()),
            _ => Err(IncompleteResponse("生成异常结束").into()),
        }
    }

    fn into_message(self) -> Result<(String, Usage)> {
        self.validate()?;
        let text = self
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message)
            .and_then(|m| m.content)
            .filter(|s| !s.trim().is_empty())
            .context(IncompleteResponse("正文为空"))?;
        Ok((text, self.usage.map(Usage::from).unwrap_or_default()))
    }
}

#[derive(Default)]
struct Stream {
    merged: String,
    usage: Usage,
    finished: bool,
    reasoning_seen: usize,
}

impl Stream {
    fn consume(
        &mut self,
        lines: &str,
        on_delta: &mut impl FnMut(&str),
        on_thinking: &mut impl FnMut(&str),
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
                    return Err(IncompleteResponse("流中出现错误事件").into());
                }
                continue;
            }
            let data = line
                .strip_prefix("data:")
                .context(IncompleteResponse("无法识别流数据行"))?
                .trim();
            if data == "[DONE]" {
                self.finished = true;
                continue;
            }
            if data.is_empty() {
                continue;
            }
            let event: Response =
                serde_json::from_str(data).map_err(|_| IncompleteResponse("流数据帧损坏"))?;
            event.validate()?;
            if event.choices.is_empty() && event.usage.is_none() {
                return Err(IncompleteResponse("流数据帧缺少回复和用量").into());
            }
            if let Some(usage) = event.usage {
                self.usage = usage.into();
            }
            // 一些接口在最后一个正文片段之后单独返回用量，无需再传 delta。
            let Some(choice) = event.choices.into_iter().next() else {
                continue;
            };
            if choice.message.is_some() {
                return Err(IncompleteResponse("流数据帧不应混入非流式回复").into());
            }
            let stopped = choice.finish_reason.is_some();
            if let Some(delta) = choice.delta {
                if let Some(text) = delta.content.filter(|s| !s.is_empty()) {
                    if self.finished {
                        return Err(IncompleteResponse("结束标记后仍有正文").into());
                    }
                    self.merged.push_str(&text);
                    on_delta(&text);
                }
                if let Some(thinking) = delta
                    .reasoning_content
                    .or(delta.reasoning)
                    .filter(|s| !s.is_empty())
                {
                    on_thinking(&thinking);
                }
                // MiniMax 的思考内容是累计值，只推送新增加的部分。
                if let Some(detail) = delta.reasoning_details.and_then(|v| v.into_iter().next())
                    && let Some(part) = detail.text.get(self.reasoning_seen..)
                    && !part.is_empty()
                {
                    on_thinking(part);
                    self.reasoning_seen = detail.text.len();
                }
            } else if !stopped {
                return Err(IncompleteResponse("缺少流数据片段").into());
            }
            self.finished |= stopped;
        }
        Ok(())
    }

    fn finish(self) -> Result<(String, Usage)> {
        if !self.finished {
            return Err(IncompleteResponse("流在收到结束标记前中断").into());
        }
        if self.merged.trim().is_empty() {
            return Err(IncompleteResponse("正文为空").into());
        }
        Ok((self.merged, self.usage))
    }
}

pub(super) async fn read_response(
    mut resp: reqwest::Response,
    mut on_delta: impl FnMut(&str),
    mut on_thinking: impl FnMut(&str),
) -> Result<(String, Usage)> {
    if !resp.status().is_success() {
        return Err(anyhow!("API error {}", resp.status()));
    }
    let streaming = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if !streaming {
        return resp
            .json::<Response>()
            .await
            .map_err(|_| IncompleteResponse("无法解析接口回复"))?
            .into_message();
    }

    let mut stream = Stream::default();
    let mut decoder = Utf8StreamDecoder::new();
    let mut pending = String::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context(IncompleteResponse("读取流数据失败"))?
    {
        decoder.decode_chunk(&chunk, &mut pending);
        if decoder.invalid {
            return Err(IncompleteResponse("流数据包含无效的 UTF-8 字符").into());
        }
        // 每次只消费完整数据行，保留跨网络分包的半行。
        if let Some(end) = pending.rfind('\n') {
            stream.consume(&pending[..=end], &mut on_delta, &mut on_thinking)?;
            pending.drain(..=end);
        }
    }
    decoder.finish(&mut pending);
    if decoder.invalid {
        return Err(IncompleteResponse("流在 UTF-8 字符中途截断").into());
    }
    stream.consume(&pending, &mut on_delta, &mut on_thinking)?;
    stream.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARTIAL: &str =
        "data: {\"choices\":[{\"delta\":{\"content\":\"<tool>write</tool>\"}}]}\n\n";

    fn stream_reply(input: &str) -> Result<(String, Usage)> {
        let mut stream = Stream::default();
        stream.consume(input, &mut |_| {}, &mut |_| {})?;
        stream.finish()
    }

    fn message_reply(input: &str) -> Result<(String, Usage)> {
        serde_json::from_str::<Response>(input)?.into_message()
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
        assert_eq!(text, "答案");
        assert_eq!(usage.total_tokens, 42);
    }

    #[test]
    fn explicit_stop_is_enough_with_or_without_last_delta() {
        for last in [
            r#"data: {"choices":[{"finish_reason":"stop"}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ] {
            let (text, _) = stream_reply(&format!("{PARTIAL}{last}")).unwrap();
            assert_eq!(text, "<tool>write</tool>");
        }
        let reply = r#"data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#;
        assert_eq!(stream_reply(reply).unwrap().0, "ok");
    }

    #[test]
    fn missing_terminator_rejects_even_complete_looking_content() {
        let input = r#"data: {"choices":[{"delta":{"content":"<final>ok</final>"}}]}"#;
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
                    &mut |s| thinking.push_str(s),
                )
                .unwrap();
            assert_eq!(content, "答案");
            assert_eq!(thinking, "思考");
            assert_eq!(stream.finish().unwrap().0, "答案");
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
                &mut |s| thinking.push(s.to_string()),
            )
            .unwrap();
        assert_eq!(thinking, ["甲", "乙"]);
        assert_eq!(stream.finish().unwrap().0, "答");
    }

    #[test]
    fn reasoning_only_is_not_a_reply() {
        let stream =
            "data: {\"choices\":[{\"delta\":{\"reasoning\":\"thought\"}}]}\n\ndata: [DONE]";
        assert!(is_incomplete_response(&stream_reply(stream).unwrap_err()));
        let body =
            r#"{"choices":[{"message":{"reasoning_details":[{"text":"<final>ok</final>"}]}}]}"#;
        assert!(is_incomplete_response(&message_reply(body).unwrap_err()));
    }

    #[test]
    fn non_stream_accepts_legacy_message_and_explicit_stop() {
        let body =
            r#"{"choices":[{"message":{"content":"answer","reasoning_content":"thought"}}]}"#;
        assert_eq!(message_reply(body).unwrap().0, "answer");
        let body = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"completion_tokens":3}}"#;
        let (text, usage) = message_reply(body).unwrap();
        assert_eq!(text, "ok");
        assert_eq!(usage.completion_tokens, 3);
    }

    #[test]
    fn non_stream_failure_rejects_partial_body() {
        for body in [
            r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"sensitive"}]}"#,
            r#"{"choices":[{"message":{"content":"partial"}}],"error":{"code":500}}"#,
        ] {
            assert!(is_incomplete_response(&message_reply(body).unwrap_err()));
        }
    }
}
