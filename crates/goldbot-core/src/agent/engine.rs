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
use super::provider::{
    ChatOptions, LlmBackend, LlmError, Message, ThinkingDelta, Usage, incomplete_reason,
};
use super::react::{parse_llm_response, reply_to_tool, strip_followup};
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
        suggest_followup: bool,
    },
    Worker {
        accept_final: &'a mut dyn FnMut() -> bool,
    },
    /// 子代理已停止收信，这一步只接受总结正文。
    Summary,
}

pub(super) enum Step {
    Actions(Vec<LlmAction>, Option<String>),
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
        let suggest_followup = matches!(
            policy,
            Policy::Main {
                suggest_followup: true,
                ..
            }
        );
        let mut followup = None;
        if suggest_followup {
            let (clean, suggested) = strip_followup(&response.content);
            response.content = clean;
            if response.tool_calls.is_empty() {
                followup = suggested;
            }
        }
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
        Ok(Step::Actions(actions, followup))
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
                    // 限流时遵守服务端的 Retry-After，其余按本地指数退避。
                    let retry_after = error
                        .downcast_ref::<LlmError>()
                        .and_then(LlmError::retry_after)
                        .unwrap_or_default();
                    tokio::time::sleep(retry_delay_for_attempt(retries).max(retry_after)).await;
                }
                result => return result,
            }
        }
    }
}

/// 传输层重试只看结构化错误：限流、瞬时服务端故障、连接类错误与首块前的流读取失败
/// 可在尚未流出内容时重试；其余不完整情形交给 ReactEngine 降级非流式。
fn should_retry_llm_error(error: &anyhow::Error, streamed_any: bool) -> bool {
    !streamed_any
        && error
            .downcast_ref::<LlmError>()
            .is_some_and(LlmError::is_retryable)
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
                suggest_followup: false,
            };
            let step = engine
                .advance(&mut messages, Ok((response, Usage::default())), policy)
                .unwrap();
            if lone_question {
                assert!(matches!(step, Step::Defer));
                assert_eq!(messages.len(), 1);
            } else {
                assert!(matches!(step, Step::Actions(actions, None) if actions.len() == 2));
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
                assert!(matches!(step, Step::Actions(actions, None) if actions.len() == 2));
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
                        suggest_followup: false,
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
            assert!(matches!(step(call, false), Step::Actions(_, None)));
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
            suggest_followup: false,
        };
        let step = engine
            .advance(&mut messages, Ok((response, Usage::default())), policy)
            .unwrap();
        assert!(matches!(step, Step::Failed(reason) if reason.contains("MCP 工具未注册")));
        assert!(engine.retry.is_none());
        assert_eq!(messages.len(), 1);
    }

    fn http(status: u16, detail: &str) -> anyhow::Error {
        LlmError::Http {
            status,
            detail: detail.to_owned(),
            request_id: None,
        }
        .into()
    }

    fn stream_read() -> anyhow::Error {
        LlmError::StreamRead {
            message: "connection reset".into(),
        }
        .into()
    }

    #[test]
    fn retries_server_errors_before_streaming() {
        assert!(should_retry_llm_error(&http(500, "boom"), false));
        assert!(should_retry_llm_error(&http(503, "boom"), false));
        assert!(should_retry_llm_error(&http(408, "request timeout"), false));
        assert!(should_retry_llm_error(&stream_read(), false));
    }

    #[test]
    fn retries_transient_forbidden_errors() {
        // 国内厂商 WAF 的瞬时 403 沿用可重试语义；鉴权失败已在分类阶段归为 InvalidCredential。
        assert!(should_retry_llm_error(
            &http(403, "Request blocked by WAF"),
            false
        ));
        assert!(!should_retry_llm_error(&http(403, "boom"), true));
        let rejected = LlmError::InvalidCredential {
            provider: "GLM".into(),
            detail: "Invalid API key".into(),
        };
        assert!(!should_retry_llm_error(&rejected.clone().into(), false));
        assert_eq!(
            incomplete_reason(&rejected.into()),
            None,
            "凭据问题不走纠错重试"
        );
    }

    #[test]
    fn retries_rate_limited_errors_but_not_quota() {
        // 多账号中转站场景：429 多为当前上游账号额度用完，重试会路由到其他账号
        let limited = LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(3)),
            request_id: None,
            detail: "quota exceeded".into(),
        };
        assert!(should_retry_llm_error(&limited.clone().into(), false));
        assert_eq!(limited.retry_after(), Some(Duration::from_secs(3)));
        assert!(!should_retry_llm_error(&limited.into(), true));
        let quota = LlmError::QuotaExhausted {
            detail: "insufficient_quota".into(),
        };
        assert!(!should_retry_llm_error(&quota.into(), false));
    }

    #[test]
    fn does_not_retry_client_or_context_errors() {
        assert!(!should_retry_llm_error(&http(400, "boom"), false));
        assert!(!should_retry_llm_error(&http(401, "boom"), false));
        assert!(!should_retry_llm_error(&http(413, "too large"), false));
        assert!(!should_retry_llm_error(
            &LlmError::ContextWindowExceeded {
                detail: "context_length_exceeded".into()
            }
            .into(),
            false
        ));
        assert!(!should_retry_llm_error(
            &LlmError::UnknownModel {
                provider: "GLM".into(),
                model: "x".into(),
                detail: String::new(),
            }
            .into(),
            false
        ));
    }

    #[test]
    fn does_not_retry_after_streaming_started() {
        assert!(!should_retry_llm_error(&stream_read(), true));
        assert!(!should_retry_llm_error(&http(503, "boom"), true));
    }

    #[test]
    fn only_typed_provider_errors_drive_retries() {
        // 非 LlmError（图片校验、参数错误等）与其他不完整情形不会被传输层重试。
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("API error 503"),
            false
        ));
        assert!(!should_retry_llm_error(
            &anyhow::anyhow!("HTTP request failed"),
            false
        ));
        let incomplete = LlmError::Incomplete("流在收到结束标记前中断");
        assert!(!should_retry_llm_error(&incomplete.clone().into(), false));
        // 它们仍交给纠错重试，且只暴露解析器标注的固定原因。
        assert_eq!(
            incomplete_reason(&incomplete.into()),
            Some("流在收到结束标记前中断")
        );
        assert_eq!(incomplete_reason(&stream_read()), Some("读取流数据失败"));
        assert_eq!(
            incomplete_reason(
                &LlmError::EmptyResponse {
                    reason: "缺少正文或工具调用"
                }
                .into()
            ),
            Some("缺少正文或工具调用")
        );
        assert_eq!(incomplete_reason(&http(500, "boom")), None);
        // anyhow 按整条错误链查找；参数错误外层包着 Incomplete 时由 advance 先匹配 ArgumentError。
        let wrapped = anyhow::Error::new(LlmError::Incomplete("工具参数不是完整的 JSON 对象"))
            .context(crate::agent::protocol::ArgumentError::new(
                1,
                "glob",
                "",
                crate::types::ArgumentIssue::InvalidJson,
                None,
            ));
        assert!(
            wrapped
                .downcast_ref::<crate::agent::protocol::ArgumentError>()
                .is_some()
        );
        assert_eq!(
            incomplete_reason(&wrapped),
            Some("工具参数不是完整的 JSON 对象")
        );
    }

    #[test]
    fn backs_off_between_retries() {
        assert_eq!(retry_delay_for_attempt(1), Duration::from_millis(500));
        assert_eq!(retry_delay_for_attempt(2), Duration::from_secs(1));
        assert_eq!(retry_delay_for_attempt(3), Duration::from_secs(2));
    }

    #[test]
    fn followup_tag_is_stripped_from_final_answer_and_ignored_on_tool_calls() {
        use super::super::react::FollowUpFilter;

        let mcp = McpRegistry::default();
        let raw = "改动已经生效。\n\n<goldbot_followup>帮我运行测试并提交</goldbot_followup>\n";
        let mut filter = FollowUpFilter::new();
        let mut streamed = String::new();
        for ch in raw.chars() {
            let mut buf = [0u8; 4];
            streamed.push_str(&filter.push(ch.encode_utf8(&mut buf)));
        }
        assert!(!streamed.contains("<goldbot_followup>"));

        let mut engine = ReactEngine::default();
        let mut messages = vec![Message::user("修改文件")];
        let policy = Policy::Main {
            sent: &streamed,
            unclaimed: false,
            mcp: &mcp,
            suggest_followup: true,
        };
        let step = engine
            .advance(
                &mut messages,
                Ok((Message::assistant(raw), Usage::default())),
                policy,
            )
            .unwrap();
        let Step::Actions(actions, followup) = step else {
            panic!("应返回最终动作");
        };
        assert_eq!(followup.as_deref(), Some("帮我运行测试并提交"));
        assert!(matches!(
            actions.as_slice(),
            [LlmAction::Final { summary }] if summary == "改动已经生效。"
        ));
        assert_eq!(messages[1].content, "改动已经生效。");

        // 带工具调用的中间步骤即使附带标签，也会剥离正文但不会产生追问建议。
        let mut tool_msg =
            Message::assistant("先查文件。\n<goldbot_followup>不应采用</goldbot_followup>");
        tool_msg
            .tool_calls
            .push(ToolCall::new("c1", "read", r#"{"path":"a.rs"}"#));
        let step = engine
            .advance(
                &mut messages,
                Ok((tool_msg, Usage::default())),
                Policy::Main {
                    sent: "先查文件。",
                    unclaimed: false,
                    mcp: &mcp,
                    suggest_followup: true,
                },
            )
            .unwrap();
        let Step::Actions(_, tool_followup) = step else {
            panic!("应返回工具调用");
        };
        assert_eq!(tool_followup, None);
        assert_eq!(messages[2].content, "先查文件。");
    }
}
