//! 主、子代理共用的 ReAct 状态机。宿主决定何时调度下一步、如何审批和展示工具结果。

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use serde_json::Value;

use super::context::TokenMeter;
use super::provider::{LlmBackend, Message, Usage, is_incomplete_response};
use super::react::{parse_llm_response, reply_to_tool};
use crate::tools::mcp::McpRegistry;
use crate::types::LlmAction;

const LLM_MAX_RETRIES: usize = 5;
const LLM_RETRY_BASE_DELAY_MS: u64 = 500;
pub(super) const MAX_INVALID_RESPONSE_RETRIES: usize = 2;
pub(super) const RETRY_INSTRUCTION: &str = "上一条回复不完整或格式无效，未执行其中的操作。请使用原生工具调用并提供完整的 JSON 对象参数。每次只发一个需要等待结果的调用，放在最后。完成后直接用正文答复。修改已有文件前先 read，write 需要 content，update 需要 new_string。长文件请分段 update，不要用 Shell 绕过文件检查。";

#[derive(Default)]
pub(crate) struct ReactEngine {
    pub steps: usize,
    pub(super) invalid: usize,
    pub(super) meter: TokenMeter,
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
}

pub(super) enum Step {
    Actions(Vec<LlmAction>),
    /// 仍有新的输入需要处理，这一批草稿不写入历史，也不执行任何调用。
    Defer,
    Retry,
    Failed(&'static str),
}

impl ReactEngine {
    pub(super) fn begin_turn(&mut self) {
        self.steps = 0;
        self.invalid = 0;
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
            Err(error) if is_incomplete_response(&error) => return Ok(self.retry(messages, policy)),
            Err(error) => return Err(error),
        };
        self.meter.observe_prompt(messages, usage.prompt_tokens);
        self.meter.observe_completion(usage.completion_tokens);
        let Ok(actions) = parse_llm_response(&mut response) else {
            return Ok(self.retry(messages, policy));
        };
        let valid = match policy {
            Policy::Main {
                sent,
                unclaimed,
                mcp,
            } => {
                if unclaimed
                    && matches!(
                        actions.last(),
                        Some(LlmAction::Final { .. } | LlmAction::Question { .. })
                    )
                {
                    return Ok(Step::Defer);
                }
                // 流式正文只能补发后缀，MCP 名称必须精确命中注册表。
                response.content.starts_with(sent)
                    && actions.iter().all(|action| match action {
                        LlmAction::Mcp { tool, .. } => {
                            mcp.model_tools().any(|spec| spec.action_name == *tool)
                        }
                        _ => true,
                    })
            }
            Policy::Worker { .. } => actions.len() == 1,
        };
        if !valid {
            return Ok(self.retry(messages, policy));
        }
        if let Policy::Worker { accept_final } = policy
            && matches!(actions.as_slice(), [LlmAction::Final { .. }])
            && !accept_final()
        {
            return Ok(Step::Defer);
        }
        self.invalid = 0;
        messages.push(response);
        Ok(Step::Actions(actions))
    }

    fn retry(&mut self, messages: &mut Vec<Message>, policy: Policy<'_>) -> Step {
        if matches!(policy, Policy::Main { sent, .. } if !sent.is_empty()) {
            return Step::Failed("流式答复不完整，已停止本轮，未执行后续操作");
        }
        self.invalid += 1;
        if self.invalid > MAX_INVALID_RESPONSE_RETRIES {
            return Step::Failed(
                "连续收到不完整或无效的模型回复，已停止重试，未执行这些回复中的操作。",
            );
        }
        messages.push(Message::user(RETRY_INSTRUCTION));
        Step::Retry
    }
}

/// 回填模型看到的原始结果，展示用的折叠内容和活动记录不进入上下文。
pub(super) fn observe(messages: &mut Vec<Message>, header: &str, body: &str, phase: Option<&str>) {
    let mut reply = format!("{header}\n");
    if let Some(phase) = phase.map(str::trim).filter(|s| !s.is_empty()) {
        reply.push_str("Current phase: ");
        reply.push_str(phase);
        reply.push_str("\nResult:\n");
    }
    reply.push_str(body);
    reply_to_tool(messages, reply);
}

/// 请求由宿主在可取消的任务中驱动。流式响应一旦开始就不能透明重放。
pub(super) struct ModelRequest<'a> {
    pub backend: &'a LlmBackend,
    pub client: &'a reqwest::Client,
    pub messages: &'a [Message],
    pub tools: &'a [Value],
}

impl ModelRequest<'_> {
    pub async fn send(
        &self,
        show_thinking: bool,
        mut text: impl FnMut(&str),
        mut thinking: impl FnMut(&str),
    ) -> Result<(Message, Usage)> {
        let mut retries = 0;
        let streamed = AtomicBool::new(false);
        loop {
            let result = self
                .backend
                .chat_stream_with(
                    self.client,
                    self.messages,
                    self.tools,
                    show_thinking,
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
                        && should_retry_llm_error(
                            &error.to_string(),
                            streamed.load(Ordering::Relaxed),
                        ) =>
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

fn should_retry_llm_error(message: &str, streamed_any: bool) -> bool {
    if streamed_any {
        return false;
    }
    if let Some(status) = parse_retryable_http_status(message) {
        // 5xx 通常是服务端瞬时故障；403 常见于网关/鉴权服务短暂抖动（如限流误判）；
        // 429 在多账号中转站场景下往往只是当前上游账号额度用完，重试会路由到其他账号
        return (500..600).contains(&status) || status == 403 || status == 429;
    }
    [
        "HTTP request failed",
        "failed reading stream chunk",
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
    fn worker_rejects_a_spawn_batch_without_recording_any_calls() {
        let mut engine = ReactEngine::default();
        let mut messages = vec![Message::user("检查模块")];
        let mut response = Message::assistant("");
        for id in ["a", "b"] {
            response.tool_calls.push(ToolCall::new(
                id,
                "spawn_agent",
                r#"{"description":"委派","prompt":"继续检查"}"#,
            ));
        }
        let policy = Policy::Worker {
            accept_final: &mut || true,
        };
        let step = engine
            .advance(&mut messages, Ok((response, Usage::default())), policy)
            .unwrap();
        assert!(matches!(step, Step::Retry));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, RETRY_INSTRUCTION);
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
            observe(&mut messages, "Tool result (exit=0):", "样本内容", None);
            assert_eq!(engine.steps, 3);
            assert_eq!(engine.invalid, 0);
            assert_eq!(messages.len(), 4);
            assert_eq!(messages[1].content, RETRY_INSTRUCTION);
            assert_eq!(messages[3].tool_call_id.as_deref(), Some("tool-1"));
            histories.push(serde_json::to_value(messages).unwrap());
        }
        assert_eq!(histories[0], histories[1]);
    }

    #[test]
    fn retries_server_errors_before_streaming() {
        assert!(should_retry_llm_error(
            "API error 500 Internal Server Error: boom",
            false,
        ));
        assert!(should_retry_llm_error(
            "API error 503 Service Unavailable: boom",
            false,
        ));
    }

    #[test]
    fn retries_forbidden_errors() {
        assert!(should_retry_llm_error(
            "API error 403 Forbidden: boom",
            false,
        ));
        // 已经开始流式输出后不重试，403 也不例外
        assert!(!should_retry_llm_error(
            "API error 403 Forbidden: boom",
            true,
        ));
    }

    #[test]
    fn retries_rate_limited_errors() {
        // 多账号中转站场景：429 多为当前上游账号额度用完，重试会路由到其他账号
        assert!(should_retry_llm_error(
            "API error 429 Too Many Requests: quota exceeded",
            false,
        ));
        assert!(!should_retry_llm_error(
            "API error 429 Too Many Requests: quota exceeded",
            true,
        ));
    }

    #[test]
    fn does_not_retry_client_errors() {
        assert!(!should_retry_llm_error(
            "API error 400 Bad Request: boom",
            false,
        ));
        assert!(!should_retry_llm_error(
            "API error 401 Unauthorized: boom",
            false,
        ));
    }

    #[test]
    fn does_not_retry_after_streaming_started() {
        assert!(!should_retry_llm_error("failed reading stream chunk", true,));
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
