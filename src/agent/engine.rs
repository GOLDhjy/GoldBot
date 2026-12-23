//! 主、子代理共用的 ReAct 状态机。宿主决定何时调度下一步、如何审批和展示工具结果。

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::Result;
use serde_json::Value;

use super::context::TokenMeter;
use super::provider::{ChatOptions, LlmBackend, Message, Usage, incomplete_reason};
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
    pub(super) retry: Option<Retry>,
    pub(super) meter: TokenMeter,
}

#[derive(Clone)]
pub(super) struct Retry {
    pub attempt: usize,
    reason: String,
    incomplete: usize,
}

impl Retry {
    fn instruction(&self) -> Message {
        Message::user(format!(
            "第 {} 次回复校验失败，原因是{}。请只使用本次请求列出的工具。\n{RETRY_INSTRUCTION}",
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
            Err(error) => match incomplete_reason(&error) {
                Some(reason) => return Ok(self.retry(policy, reason.into(), true)),
                None => return Err(error),
            },
        };
        self.meter.observe_prompt(messages, usage.prompt_tokens);
        self.meter.observe_completion(usage.completion_tokens);
        let actions = match parse_llm_response(&mut response) {
            Ok(actions) => actions,
            // 参数校验只返回预设字段名和原因，不能回传原始调用或底层错误链。
            Err(error) => return Ok(self.retry(policy, error.to_string(), false)),
        };
        match policy {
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
                    self.retry = None;
                    return Ok(Step::Defer);
                }
                // 流式正文只能补发后缀，MCP 名称必须精确命中注册表。
                if !response.content.starts_with(sent) {
                    return Ok(self.retry(policy, "流式正文与最终回复不一致".into(), false));
                }
                for action in &actions {
                    if let LlmAction::Mcp { tool, .. } = action
                        && !mcp.model_tools().any(|spec| spec.action_name == *tool)
                    {
                        return Ok(self.retry(policy, "MCP 工具未注册".into(), false));
                    }
                }
            }
            Policy::Worker { .. } if actions.len() != 1 => {
                return Ok(self.retry(policy, "子代理每次只能调用一个工具".into(), false));
            }
            Policy::Worker { .. } => {}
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

    fn retry(&mut self, policy: Policy<'_>, reason: String, incomplete: bool) -> Step {
        let previous = self.retry.take();
        if matches!(policy, Policy::Main { sent, .. } if !sent.is_empty()) {
            return Step::Failed(format!(
                "{reason}。已发送部分正文，停止本轮，未执行后续操作。"
            ));
        }
        let attempt = previous.as_ref().map_or(1, |r| r.attempt + 1);
        if attempt > MAX_INVALID_RESPONSE_RETRIES {
            return Step::Failed(format!(
                "连续 {attempt} 次模型回复未通过校验，已停止重试。最后一次失败原因是{reason}。未执行这些回复中的操作。"
            ));
        }
        self.retry = Some(Retry {
            attempt,
            reason,
            incomplete: if incomplete {
                previous.map_or(1, |r| r.incomplete + 1)
            } else {
                0
            },
        });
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
    pub retry: Option<&'a Retry>,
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
        // 纠错信息只随当前请求发送，避免在会话里累积伪装成用户输入的重试提示。
        let instruction = self.retry.map(Retry::instruction);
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
                        // 连续两次未能解析完整回复时尝试一次普通响应，仍须经过整批校验。
                        non_streaming: self.retry.is_some_and(|r| r.incomplete >= 2),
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
        assert_eq!(messages.len(), 1);
        let retry = engine.retry.as_ref().unwrap();
        assert!(
            retry
                .instruction()
                .content
                .contains("子代理每次只能调用一个工具")
        );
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
