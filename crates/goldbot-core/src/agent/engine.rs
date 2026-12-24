//! 主、子代理共用的 ReAct 状态机。宿主决定何时调度下一步、如何审批和展示工具结果。

use std::{
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use serde_json::Value;

use super::context::TokenMeter;
use super::protocol::ArgumentError;
use super::provider::{ChatOptions, LlmBackend, Message, ThinkingDelta, Usage, incomplete_reason};
use super::react::{parse_llm_response, reply_to_tool};
use crate::tools::mcp::McpRegistry;
use crate::types::{ArgumentIssue, LlmAction};

const LLM_MAX_RETRIES: usize = 5;
const LLM_RETRY_BASE_DELAY_MS: u64 = 500;
pub const MAX_INVALID_RESPONSE_RETRIES: usize = 2;
pub(super) const RETRY_INSTRUCTION: &str = "\
上一条回复未通过校验，未执行其中的操作。请使用原生工具调用并提供完整的 JSON 对象参数。\
同一回复可混用不同工具，每项操作单独调用。所有调用均按原顺序逐项执行，包括 read、search 和 glob。\
如需根据前一项的结果决定下一步，请等结果返回后再调用。完成后直接用正文答复。\
本轮首次修改已有文件前先 read，版本冲突或行号不确定时重新 read。\
write 需要 content，update 需要 new_string。长文件请分段 update，不要用 Shell 绕过文件检查。";

const DUPLICATE_ARGUMENT_INSTRUCTION: &str = "\
上一批操作均未执行。本次只发一个原生工具调用，先完成第一项操作，等结果返回后再继续。\
参数必须是一个完整的 JSON 对象，每个对象内同名字段只能出现一次。\
多个文件或多处修改要拆成独立调用，不能在同一个对象里重复填写参数。";

#[derive(Default)]
pub(crate) struct ReactEngine {
    pub steps: usize,
    pub(super) retry: Option<Retry>,
    pub(super) meter: TokenMeter,
}

#[derive(Clone)]
enum RetryKind {
    Incomplete,
    Arguments(ArgumentError),
    Invalid,
}

#[derive(Clone)]
pub(super) struct Retry {
    pub attempt: usize,
    reason: String,
    step: usize,
    kind: RetryKind,
    non_streaming: bool,
}

impl Retry {
    fn instruction(&self) -> Message {
        let instruction = match &self.kind {
            RetryKind::Arguments(error)
                if error.diagnostic.kind == ArgumentIssue::DuplicateField =>
            {
                DUPLICATE_ARGUMENT_INSTRUCTION
            }
            _ => RETRY_INSTRUCTION,
        };
        Message::user(format!(
            "第 {} 次回复校验失败，原因是{}。请只使用本次请求列出的工具。\n{instruction}",
            self.attempt, self.reason
        ))
    }

    pub fn status(&self) -> String {
        format!(
            "{}，正在重试 {}/{MAX_INVALID_RESPONSE_RETRIES}",
            self.reason, self.attempt
        )
    }
}

#[derive(Clone)]
pub(super) struct RetryLog {
    path: PathBuf,
    session_id: String,
    turn: Option<usize>,
}

impl RetryLog {
    pub fn new(session: &crate::session::Session) -> Self {
        Self {
            path: session.manager.data_dir().join("tool_retries.jsonl"),
            session_id: session.id().to_owned(),
            turn: session.active_turn_number(),
        }
    }

    /// 只序列化白名单字段，不写入原始响应、错误链、请求参数或指纹。
    async fn record(&self, retry: &Retry, worker: Option<u64>) {
        let RetryKind::Arguments(error) = &retry.kind else {
            return;
        };
        let mut row = serde_json::json!({
            "time": chrono::Utc::now().to_rfc3339(),
            "session_id": self.session_id,
            "turn": self.turn,
            "worker_id": worker,
            "step": retry.step,
            "retry": retry.attempt,
            "retry_stream": !retry.non_streaming,
            "error": error.diagnostic,
        })
        .to_string();
        row.push('\n');
        let path = self.path.clone();
        // 日志目录只读或文件被占用时，不影响模型纠错。
        let _ = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?
                .write_all(row.as_bytes())
        })
        .await;
    }
}

pub(super) enum Policy<'a> {
    Main {
        sent: &'a str,
        unclaimed: bool,
        mcp: &'a McpRegistry,
    },
    Worker {
        accept_final: &'a mut dyn FnMut() -> bool,
    },
    /// 子代理已停止收信，这一步只接受总结正文。
    Summary,
}

pub(super) enum Step {
    Actions(Vec<LlmAction>),
    /// 仍有新的输入需要处理，这一批草稿不写入历史，也不执行任何调用。
    Defer,
    Retry,
    Failed(String),
}

impl ReactEngine {
    pub(super) fn begin_turn(&mut self) {
        self.steps = 0;
        self.retry = None;
    }

    pub(crate) fn set_tools(&mut self, tools: &[Value]) {
        self.meter.set_tools(tools);
    }

    /// 只有先前的调用已全部配对后，宿主才会发起下一次请求。
    pub(super) fn advance(
        &mut self,
        messages: &mut Vec<Message>,
        result: Result<(Message, Usage)>,
        policy: Policy<'_>,
    ) -> Result<Step> {
        self.steps += 1;
        let (mut response, usage) = match result {
            Ok(pair) => pair,
            Err(error) if error.downcast_ref::<ArgumentError>().is_some() => {
                return Ok(self.retry_validation(policy, error));
            }
            Err(error) => match incomplete_reason(&error) {
                Some(reason) => {
                    return Ok(self.retry(policy, reason.into(), RetryKind::Incomplete));
                }
                None => return Err(error),
            },
        };
        self.meter.observe_prompt(messages, usage.prompt_tokens);
        self.meter.observe_completion(usage.completion_tokens);
        let registry = match &policy {
            Policy::Main { mcp, .. } => Some(*mcp),
            // 即使后端在没有工具定义时仍返回调用，也不能执行或写进恢复历史。
            Policy::Summary if !response.tool_calls.is_empty() => {
                return Ok(Step::Failed("最后一步只允许总结，已拒绝工具调用".into()));
            }
            Policy::Worker { .. } | Policy::Summary => None,
        };
        let actions = match parse_llm_response(&mut response, registry) {
            Ok(actions) => actions,
            // 只回传已校验的工具名、序号和预设原因，不能回传原始调用或底层错误链。
            Err(error) => return Ok(self.retry_validation(policy, error)),
        };
        if let Policy::Main {
            sent, unclaimed, ..
        } = policy
        {
            // 混合批次中可能有收取子代理结果的调用，交给执行器在提问时复核。
            if unclaimed
                && actions.iter().all(|action| {
                    matches!(action, LlmAction::Final { .. } | LlmAction::Question(_))
                })
            {
                self.retry = None;
                return Ok(Step::Defer);
            }
            // 流式正文只能补发后缀。
            if !response.content.starts_with(sent) {
                return Ok(self.retry(
                    policy,
                    "流式正文与最终回复不一致".into(),
                    RetryKind::Invalid,
                ));
            }
        }
        self.retry = None;
        if let Policy::Worker { accept_final } = policy
            && matches!(actions.as_slice(), [LlmAction::Final { .. }])
            && !accept_final()
        {
            return Ok(Step::Defer);
        }
        messages.push(response);
        Ok(Step::Actions(actions))
    }

    fn retry_validation(&mut self, policy: Policy<'_>, error: anyhow::Error) -> Step {
        let kind = error
            .downcast_ref::<ArgumentError>()
            .cloned()
            .map_or(RetryKind::Invalid, RetryKind::Arguments);
        self.retry(policy, error.to_string(), kind)
    }

    fn retry(&mut self, policy: Policy<'_>, reason: String, kind: RetryKind) -> Step {
        let previous = self.retry.take();
        if matches!(policy, Policy::Summary) {
            return Step::Failed(format!("最后一步未收到有效的总结正文，{reason}"));
        }
        if matches!(policy, Policy::Main { sent, .. } if !sent.is_empty()) {
            return Step::Failed(format!(
                "{reason}。已发送部分正文，停止本轮，未执行后续操作。"
            ));
        }
        let attempt = previous.as_ref().map_or(1, |r| r.attempt + 1);
        // 首次 JSON 解析失败后已经请求普通响应。原样重发仍然失败时不再请求相同参数。
        if let RetryKind::Arguments(current) = &kind
            && current.diagnostic.kind != ArgumentIssue::InvalidParameters
            && let Some(RetryKind::Arguments(last)) = previous.as_ref().map(|r| &r.kind)
            && last.fingerprint == current.fingerprint
        {
            return Step::Failed(format!(
                "{reason}。连续两次收到相同的无效工具参数，已停止重试。这两批操作均未执行。"
            ));
        }
        if attempt > MAX_INVALID_RESPONSE_RETRIES {
            return Step::Failed(format!(
                "连续 {attempt} 次模型回复未通过校验，已停止重试。最后一次失败原因是{reason}。未执行这些回复中的操作。"
            ));
        }
        let non_streaming = match &kind {
            RetryKind::Arguments(error) => {
                error.diagnostic.kind != ArgumentIssue::InvalidParameters
            }
            RetryKind::Incomplete => {
                previous.is_some_and(|r| matches!(r.kind, RetryKind::Incomplete))
            }
            RetryKind::Invalid => false,
        };
        self.retry = Some(Retry {
            attempt,
            reason,
            step: self.steps,
            kind,
            non_streaming,
        });
        Step::Retry
    }
}

/// 回填模型看到的原始结果，展示用的折叠内容和活动记录不进入上下文。
pub(super) fn observe(messages: &mut Vec<Message>, header: &str, body: &str) {
    reply_to_tool(messages, format!("{header}\n{body}"));
}

/// 请求由宿主在可取消的任务中驱动。流式响应一旦开始就不能透明重放。
pub(super) struct ModelRequest<'a> {
    pub backend: &'a LlmBackend,
    pub client: &'a reqwest::Client,
    pub messages: &'a [Message],
    pub tools: &'a [Value],
    pub retry: Option<&'a Retry>,
    pub retry_log: &'a RetryLog,
    pub worker_id: Option<u64>,
    pub step_instruction: Option<&'a Message>,
}

impl ModelRequest<'_> {
    pub async fn send(
        &self,
        show_thinking: bool,
        mut text: impl FnMut(&str),
        mut thinking: impl FnMut(ThinkingDelta<'_>),
    ) -> Result<(Message, Usage)> {
        let mut retries = 0;
        let streamed = AtomicBool::new(false);
        // 仅在允许调用工具时发送工具纠错提示，避免与最后一步的总结要求冲突。
        let instruction = if let Some(retry) = self.retry.filter(|_| !self.tools.is_empty()) {
            self.retry_log.record(retry, self.worker_id).await;
            Some(retry.instruction())
        } else {
            None
        };
        loop {
            let result = self
                .backend
                .chat_with(
                    self.client,
                    self.messages,
                    self.tools,
                    ChatOptions {
                        show_thinking,
                        retry_instruction: instruction.as_ref(),
                        step_instruction: self.step_instruction,
                        non_streaming: self.retry.is_some_and(|r| r.non_streaming),
                    },
                    |part| {
                        streamed.store(true, Ordering::Relaxed);
                        text(part);
                    },
                    |part| {
                        streamed.store(true, Ordering::Relaxed);
                        thinking(part);
                    },
                )
                .await;
            match result {
                Err(error)
                    if retries < LLM_MAX_RETRIES
                        && should_retry_llm_error(&error, streamed.load(Ordering::Relaxed)) =>
                {
                    retries += 1;
                    tokio::time::sleep(retry_delay_for_attempt(retries)).await;
                }
                result => return result,
            }
        }
    }
}

fn parse_retryable_http_status(message: &str) -> Option<u16> {
    let marker = "API error ";
    let start = message.find(marker)? + marker.len();
    let digits: String = message[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() != 3 {
        return None;
    }
    digits.parse().ok()
}

fn should_retry_llm_error(error: &anyhow::Error, streamed_any: bool) -> bool {
    if streamed_any {
        return false;
    }
    let message = error.to_string();
    if let Some(status) = parse_retryable_http_status(&message) {
        // 5xx 通常是服务端瞬时故障；403 常见于网关/鉴权服务短暂抖动（如限流误判）；
        // 429 在多账号中转站场景下往往只是当前上游账号额度用完，重试会路由到其他账号
        return (500..600).contains(&status) || status == 403 || status == 429;
    }
    // 仅对传输层/首块前的流读取失败直接重试；流提前结束（IncompleteResponse 其余情形）留给 ReactEngine 降级非流式。
    [
        "HTTP request failed",
        "failed reading stream chunk",
        "读取流数据失败",
        "error sending request for url",
        "connection error",
        "connection reset",
        "connection closed",
        "timed out",
        "dns error",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn retry_delay_for_attempt(retry_attempt: usize) -> Duration {
    let shift = retry_attempt.saturating_sub(1).min(3) as u32;
    Duration::from_millis(LLM_RETRY_BASE_DELAY_MS.saturating_mul(1u64 << shift))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::ToolCall;

    #[test]
    fn summary_rejects_empty_text_and_tool_calls_without_retry_or_history() {
        let mut call = Message::assistant("这只是进度");
        call.tool_calls.push(ToolCall::new(
            "w",
            "write",
            r#"{"path":"a","content":"private-data"}"#,
        ));
        for response in [Message::assistant("  "), call] {
            let mut engine = ReactEngine::default();
            let mut messages = vec![Message::user("请总结")];
            let result = Ok((response, Usage::default()));
            let step = engine
                .advance(&mut messages, result, Policy::Summary)
                .unwrap();
            assert!(matches!(step, Step::Failed(reason) if !reason.contains("private-data")));
            assert_eq!(messages.len(), 1);
            assert_eq!(engine.steps, 1);
            assert!(engine.retry.is_none());
        }
    }

    #[test]
    fn unclaimed_results_defer_a_lone_question_but_keep_calls_before_it() {
        let mcp = McpRegistry::default();
        let question = ToolCall::new(
            "q",
            "question",
            r#"{"text":"继续吗","options":["是","否"]}"#,
        );
        let wait = ToolCall::new("w", "wait_agent", "{}");
        for calls in [vec![question.clone()], vec![wait, question]] {
            let mut engine = ReactEngine::default();
            let mut messages = vec![Message::user("检查模块")];
            let mut response = Message::assistant("");
            let lone_question = calls.len() == 1;
            response.tool_calls = calls;
            let policy = Policy::Main {
                sent: "",
                unclaimed: true,
                mcp: &mcp,
            };
            let step = engine
                .advance(&mut messages, Ok((response, Usage::default())), policy)
                .unwrap();
            if lone_question {
                assert!(matches!(step, Step::Defer));
                assert_eq!(messages.len(), 1);
            } else {
                assert!(matches!(step, Step::Actions(actions) if actions.len() == 2));
                assert_eq!(messages[1].tool_calls.len(), 2);
            }
        }
    }

    #[test]
    fn worker_leaves_permissions_to_dispatch_but_retries_invalid_arguments() {
        let read = ToolCall::new("r", "read", r#"{"path":"a"}"#);
        let glob = ToolCall::new("g", "glob", r#"{"pattern":"*.rs"}"#);
        let write = ToolCall::new("w", "write", r#"{"path":"a","content":"hello"}"#);
        let update = ToolCall::new(
            "u",
            "update",
            r#"{"path":"a","line_start":1,"line_end":1,"new_string":"b"}"#,
        );
        let invalid = ToolCall::new("x", "write", r#"{"path":"private-file"}"#);
        let todo = ToolCall::new("t", "todo", r#"{"items":[]}"#);
        let spawn = ToolCall::new(
            "a",
            "spawn_agent",
            r#"{"description":"委派","prompt":"继续检查"}"#,
        );
        for (calls, accepted) in [
            (vec![read.clone(), glob], true),
            (vec![write.clone(), update], true),
            (vec![todo, read.clone()], true),
            (vec![spawn, read.clone()], true),
            (vec![read.clone(), write], true),
            (vec![read, invalid], false),
        ] {
            let mut engine = ReactEngine::default();
            let mut messages = vec![Message::user("检查模块")];
            let mut response = Message::assistant("");
            response.tool_calls = calls;
            let policy = Policy::Worker {
                accept_final: &mut || true,
            };
            let step = engine
                .advance(&mut messages, Ok((response, Usage::default())), policy)
                .unwrap();
            if accepted {
                assert!(matches!(step, Step::Actions(actions) if actions.len() == 2));
                assert_eq!(messages[1].tool_calls.len(), 2);
            } else {
                assert!(matches!(step, Step::Retry));
                assert_eq!(messages.len(), 1);
                let hint = engine.retry.unwrap().instruction().content;
                assert!(hint.contains("第 2 个调用") && !hint.contains("private-file"));
                assert!(hint.contains("同一回复可混用不同工具"));
                assert!(hint.contains("按原顺序逐项执行"));
            }
        }
    }

    #[test]
    fn both_drivers_commit_the_same_tool_exchange_and_defer_premature_answers() {
        let mcp = McpRegistry::default();
        let mut histories = Vec::new();
        for main in [true, false] {
            let mut engine = ReactEngine::default();
            let mut messages = vec![Message::user("读取样本")];
            let mut step = |reply, ready: bool| {
                let mut accept = || ready;
                let policy = if main {
                    Policy::Main {
                        sent: "",
                        unclaimed: !ready,
                        mcp: &mcp,
                    }
                } else {
                    Policy::Worker {
                        accept_final: &mut accept,
                    }
                };
                engine
                    .advance(&mut messages, Ok((reply, Usage::default())), policy)
                    .unwrap()
            };
            assert!(matches!(step(Message::assistant(""), false), Step::Retry));
            assert!(matches!(
                step(Message::assistant("过早完成"), false),
                Step::Defer
            ));
            let mut call = Message::assistant("");
            call.tool_calls
                .push(ToolCall::new("tool-1", "read", r#"{"path":"sample.txt"}"#));
            assert!(matches!(step(call, false), Step::Actions(_)));
            observe(&mut messages, "Tool result (exit=0):", "样本内容");
            assert_eq!(engine.steps, 3);
            assert!(engine.retry.is_none());
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[2].tool_call_id.as_deref(), Some("tool-1"));
            histories.push(serde_json::to_value(messages).unwrap());
        }
        assert_eq!(histories[0], histories[1]);
    }

    #[test]
    fn already_streamed_text_prevents_retrying_a_rejected_call() {
        let mut engine = ReactEngine::default();
        let mut messages = vec![Message::user("检查")];
        let mut response = Message::assistant("已显示");
        response
            .tool_calls
            .push(ToolCall::new("bad", "mcp_unregistered", "{}"));
        let policy = Policy::Main {
            sent: "已显示",
            unclaimed: false,
            mcp: &McpRegistry::default(),
        };
        let step = engine
            .advance(&mut messages, Ok((response, Usage::default())), policy)
            .unwrap();
        assert!(matches!(step, Step::Failed(reason) if reason.contains("MCP 工具未注册")));
        assert!(engine.retry.is_none());
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn retries_server_errors_before_streaming() {
        assert!(should_retry_llm_error(
            &anyhow::anyhow!("API error 500 Internal Server Error: boom"),
            false,
        ));
        assert!(should_retry_llm_error(
            &anyhow::anyhow!("API error 503 Service Unavailable: boom"),
            false,
        ));
        assert!(should_retry_llm_error(
            &anyhow::anyhow!("模型回复不完整：读取流数据失败"),
            false,
        ));
    }

    #[test]
    fn retries_forbidden_errors() {
        assert!(should_retry_llm_error(
            &anyhow::anyhow!("API error 403 Forbidden: boom"),
            false,
        ));
        // 已经开始流式输出后不重试，403 也不例外
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("API error 403 Forbidden: boom"),
            true,
        ));
    }

    #[test]
    fn retries_rate_limited_errors() {
        // 多账号中转站场景：429 多为当前上游账号额度用完，重试会路由到其他账号
        assert!(should_retry_llm_error(
            &anyhow::anyhow!("API error 429 Too Many Requests: quota exceeded"),
            false,
        ));
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("API error 429 Too Many Requests: quota exceeded"),
            true,
        ));
    }

    #[test]
    fn does_not_retry_client_errors() {
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("API error 400 Bad Request: boom"),
            false,
        ));
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("API error 401 Unauthorized: boom"),
            false,
        ));
    }

    #[test]
    fn does_not_retry_after_streaming_started() {
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("failed reading stream chunk"),
            true,
        ));
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("模型回复不完整：读取流数据失败"),
            true,
        ));
    }

    #[test]
    fn parses_http_status_from_provider_errors() {
        assert_eq!(
            parse_retryable_http_status("API error 502 Bad Gateway: upstream down"),
            Some(502)
        );
        assert_eq!(
            parse_retryable_http_status("HTTP request failed: timeout"),
            None
        );
    }

    #[test]
    fn backs_off_between_retries() {
        assert_eq!(retry_delay_for_attempt(1), Duration::from_millis(500));
        assert_eq!(retry_delay_for_attempt(2), Duration::from_secs(1));
        assert_eq!(retry_delay_for_attempt(3), Duration::from_secs(2));
    }
}
