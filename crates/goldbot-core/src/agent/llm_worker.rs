//! 主代理 LLM 后台流式工作线程、状态刷新与运行期中断/停机回收。

use std::sync::Arc;

use super::{
    compaction::{maybe_compact_before_call, report_context_budget},
    engine::{self, ModelReply, ModelRequest},
    events::EventSink,
    provider::{Message, ThinkingDelta},
    state::AgentState,
    tool_runner::{cancel_web_search, poll_subagents, record_interrupted_command},
};
use crate::{session::TurnStatus, types::AgentEvent};

pub(crate) enum LlmWorkerEvent {
    Delta(String),
    ThinkingDelta(String),
    ThoughtSummary(String),
    Done(anyhow::Result<ModelReply>),
}

pub fn refresh_llm_status(app: &mut AgentState, out: &mut dyn EventSink) {
    if !app.llm_calling {
        return;
    }
    report_context_budget(app, out);
    app.emit(
        out,
        AgentEvent::ModelProgress(app.engine.retry.as_ref().map(|r| r.status())),
    );
}

pub fn run_blocking_compat<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

pub(super) async fn spawn_llm_worker(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    tx: &tokio::sync::mpsc::Sender<LlmWorkerEvent>,
    http_client: &reqwest::Client,
) -> Option<tokio::task::JoinHandle<()>> {
    app.sync_session_settings(out);
    let manual_recovery = app.engine.manual_recovery;
    let recovery = app.client_run.as_ref().and_then(|run| run.retry);
    if app.profile.is_hosted() && recovery.is_none() {
        maybe_compact_before_call(app, out).await;
    }
    if app.turn_cancel.is_cancelled() {
        app.needs_agent_executor = false;
        return None;
    }
    app.needs_agent_executor = false;
    app.llm_calling = true;
    app.llm_call_started_at = Some(std::time::Instant::now());
    app.emit(out, AgentEvent::ModelStarted);
    refresh_llm_status(app, out);

    let tx_done = tx.clone();
    let tx_delta = tx.clone();
    let client = http_client.clone();
    let mut messages = app.messages.clone();
    let tools = Arc::clone(&app.llm_tools);
    let show_thinking = app.show_thinking;
    let text_only = recovery.is_some_and(crate::ModelRetry::text_only);
    let memory = engine::RequestMemory {
        store: app.project.clone(),
        session: app.session.clone(),
        allow_write: !text_only && app.current_mode() != crate::types::AssistMode::Plan,
    };
    let suggest_followup = app.profile.policy().suggest_followup && !text_only;
    let preview = !app.profile.is_hosted();
    // 有待报成员时纯文字只作阶段答复，不会成为待验证的最终草稿。
    let mut forward_text = !text_only
        && (preview
            || app.subagents.manager.has_unclaimed()
            || app.verification.can_stream_answer());
    if let Some(run) = &mut app.client_run {
        run.sent.clear();
    }
    let backend = app.backend.clone();
    let retry = app.engine.retry.clone();
    let retry_log = engine::RetryLog::new(&app.session);
    let meter = app.session.meter();
    let token_meter = app.engine.meter;

    tokio::spawn(async move {
        let instruction = text_only.then(|| {
            Message::user(
                "请根据已有进度和工具回执直接用文字答复，说明尚未完成的部分，不要再次调用工具。",
            )
        });
        let request = ModelRequest {
            manual_recovery,
            resuming: recovery.is_some(),
            backend: &backend,
            client: &client,
            messages: &mut messages,
            memory: Some(memory),
            tools: if text_only { &[] } else { &tools },
            retry: retry.as_ref(),
            retry_log: &retry_log,
            meter: &meter,
            token_meter,
            worker_id: None,
            step_instruction: instruction.as_ref(),
        };
        let mut pending_summary = String::new();
        let mut followup_filter = suggest_followup.then(super::react::FollowUpFilter::new);
        let result = request
            .send(
                show_thinking,
                |piece| {
                    let filtered = match &mut followup_filter {
                        Some(filter) => filter.push(piece),
                        None => piece.to_string(),
                    };
                    if filtered.is_empty() {
                        return;
                    }
                    // 队列满时客户端停止预览，结束后从完整答案补齐剩余正文。
                    if forward_text
                        && tx_delta.try_send(LlmWorkerEvent::Delta(filtered)).is_err()
                        && !preview
                    {
                        forward_text = false;
                    }
                },
                |delta| match delta {
                    ThinkingDelta::Private(chunk) if preview => {
                        let _ = tx_delta.try_send(LlmWorkerEvent::ThinkingDelta(chunk.to_string()));
                    }
                    ThinkingDelta::Summary(chunk) if !preview && show_thinking => {
                        // 摘要不保存在最终回复中，队列满时合并待发片段。
                        pending_summary.push_str(chunk);
                        if let Ok(slot) = tx_delta.try_reserve() {
                            slot.send(LlmWorkerEvent::ThoughtSummary(std::mem::take(
                                &mut pending_summary,
                            )));
                        }
                    }
                    _ => {}
                },
                || {},
            )
            .await;
        if !pending_summary.is_empty() {
            let _ = tx_done
                .send(LlmWorkerEvent::ThoughtSummary(pending_summary))
                .await;
        }
        let _ = tx_done.send(LlmWorkerEvent::Done(result)).await;
    })
    .into()
}

pub(crate) fn can_update_context(app: &AgentState) -> bool {
    !app.interrupt_llm_loop_requested
        && !app.compacting
        && app
            .client_run
            .as_ref()
            .is_none_or(|run| run.pending.is_none())
        && app.batch.is_empty()
        && app.pending_confirm.is_none()
        && app.pending_mcp.is_none()
        && !app.llm_calling
        && !app.shell_task_running
        && !app.subagents.busy()
}

pub(crate) fn interrupt_active_llm_loop(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    app.turn_cancel.cancel();
    app.batch = Default::default();
    app.buffered_shell = None;
    app.buffered_preview = None;
    cancel_web_search(app);
    if app.shell_task_running {
        app.verification.interrupt();
    }
    app.subagents.cancel();
    app.interrupt_llm_loop_requested = false;
    if !app.shell_task_running && !app.subagents.busy() {
        app.finish_polled_turn(out, TurnStatus::Cancelled, None);
    }
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.running = false;
    app.needs_agent_executor = false;
    app.llm_calling = false;
    app.llm_call_started_at = None;
    app.emit(out, AgentEvent::Status(String::new()));
    if let Some(handle) = llm_task_handle.take() {
        handle.abort();
    }
}

pub(crate) async fn shutdown_background_work(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    interrupt_active_llm_loop(app, out, llm_task_handle);
    // 命令真正退出前仍持有会话锁，不能让下一轮与上轮的文件操作交叠。
    app.shell_preview_rx = None;
    if let Some(mut rx) = app.shell_exec_rx.take()
        && let Some(result) = rx.recv().await
    {
        record_interrupted_command(app, out, result);
    }
    app.shell_task_running = false;
    app.subagents.manager.drain().await;
    poll_subagents(app, out);
    app.finish_polled_turn(out, TurnStatus::Cancelled, None);
}

#[cfg(test)]
mod tests {
    use super::can_update_context;
    use crate::agent::state::test_state;
    use crate::types::AgentAction;

    #[test]
    fn pending_manual_compact_waits_until_agent_is_idle() {
        let (_dir, mut app) = test_state();
        assert!(can_update_context(&app));

        app.llm_calling = true;
        assert!(!can_update_context(&app));
        app.llm_calling = false;

        app.shell_task_running = true;
        assert!(!can_update_context(&app));
        app.shell_task_running = false;

        app.subagents
            .manage(
                AgentAction::Spawn {
                    description: "检查".into(),
                    prompt: "示例".into(),
                    identity: Default::default(),
                },
                &mut app.batch,
            )
            .unwrap();
        assert!(!app.subagents.blocking());
        assert!(!can_update_context(&app));
        app.subagents
            .manage(
                AgentAction::Wait {
                    agent_id: None,
                    timeout_ms: None,
                },
                &mut app.batch,
            )
            .unwrap();
        assert!(app.subagents.blocking());
        assert!(!can_update_context(&app));
        app.subagents.cancel();
        assert!(can_update_context(&app));

        app.pending_confirm = Some("rm -rf target".to_string());
        assert!(!can_update_context(&app));
    }
}
