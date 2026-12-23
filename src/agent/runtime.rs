use std::collections::VecDeque;

use tokio::{sync::mpsc, task::JoinHandle};

use super::executor::{
    LlmWorkerEvent, handle_llm_stream_delta, interrupt_active_llm_loop, maybe_spawn_llm_worker,
    poll_shell_exec_result, poll_subagents, process_llm_result, shutdown_background_work,
    sync_context_budget,
};
use crate::{
    App, session,
    types::{AgentEvent, SessionSettings},
    ui::screen::Screen,
};

#[derive(Default)]
pub(crate) struct ClientRun {
    pub events: VecDeque<AgentEvent>,
    /// 已流式发给编辑器的正文前缀，最终只补齐未发送的尾部。
    pub(super) sent: String,
}

impl App {
    /// 先提交，再同步运行时。配置未能写入时，当前模型、界面与令牌预算都保持不变。
    pub(crate) fn change_settings(
        &mut self,
        screen: &mut Screen,
        edit: impl FnOnce(&mut SessionSettings) -> session::Result<()>,
    ) -> session::Result<()> {
        self.session.change(edit)?;
        self.sync_session_settings(screen);
        Ok(())
    }

    /// 执行中的请求保留原配置，在下一次模型调用前同步本会话最新的选择。
    pub(crate) fn sync_session_settings(&mut self, screen: &mut Screen) {
        let next = self.session.settings();
        let mode = next.mode;
        if self.backend != next.backend {
            let changed_model = self.backend.backend_label() != next.backend.backend_label()
                || self.backend.model_name() != next.backend.model_name();
            self.backend = next.backend;
            self.show_thinking = self.backend.thought_level() != Some("off");
            if changed_model {
                self.previous_effort = None;
                self.engine.meter.scale = 1.0;
                self.engine.meter.recent = 0;
                if !self.external {
                    self.refresh_model_tools();
                }
                sync_context_budget(self, screen);
            }
        }
        if self.assist_mode != mode {
            self.assist_mode = mode;
            screen.assist_mode = mode;
            self.rebuild_system_message();
        }
    }

    pub(crate) fn next_client_event(&mut self) -> Option<AgentEvent> {
        self.client_run.as_mut()?.events.pop_front()
    }

    pub(crate) fn publish(&mut self, event: AgentEvent) {
        if let Some(run) = &mut self.client_run {
            run.events.push_back(event);
        }
    }
}

/// 一个执行循环拥有自己的模型消息通道，取消后不能把旧回复带入下一轮。
pub(crate) struct AgentRuntime {
    tx: mpsc::Sender<LlmWorkerEvent>,
    rx: mpsc::Receiver<LlmWorkerEvent>,
    worker: Option<JoinHandle<()>>,
}

impl AgentRuntime {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel(64);
        Self {
            tx,
            rx,
            worker: None,
        }
    }

    pub(crate) fn interrupt(&mut self, app: &mut App, screen: &mut Screen) {
        interrupt_active_llm_loop(app, screen, &mut self.worker);
        // 已排队的回复也属于被取消的轮次。换掉通道，防止旧工具调用在新会话中执行。
        (self.tx, self.rx) = mpsc::channel(64);
    }

    pub(crate) fn poll(&mut self, app: &mut App, screen: &mut Screen) {
        if app.interrupt_llm_loop_requested {
            self.interrupt(app, screen);
        }
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                LlmWorkerEvent::Delta(delta) => {
                    if let Some(run) = &mut app.client_run {
                        run.sent.push_str(&delta);
                        run.events.push_back(AgentEvent::TextDelta(delta));
                    } else if !app.show_thinking {
                        handle_llm_stream_delta(app, screen, &delta);
                    }
                }
                LlmWorkerEvent::ThinkingDelta(chunk) => {
                    if app.show_thinking && app.client_run.is_none() {
                        handle_llm_stream_delta(app, screen, &chunk);
                    }
                }
                LlmWorkerEvent::Done(result) => {
                    self.worker = None;
                    app.llm_calling = false;
                    app.llm_call_started_at = None;
                    app.llm_stream_preview.clear();
                    app.llm_preview_shown.clear();
                    screen.status.clear();
                    process_llm_result(app, screen, result);
                }
            }
        }
        poll_shell_exec_result(app, screen);
        poll_subagents(app, screen);
    }

    pub(crate) async fn advance(
        &mut self,
        app: &mut App,
        screen: &mut Screen,
        http: &reqwest::Client,
    ) {
        if let Some(handle) = maybe_spawn_llm_worker(app, screen, &self.tx, http).await {
            self.worker = Some(handle);
        }
    }

    pub(crate) async fn shutdown(&mut self, app: &mut App, screen: &mut Screen) {
        shutdown_background_work(app, screen, &mut self.worker).await;
    }
}

impl Drop for AgentRuntime {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::{Message, ToolCall};

    #[test]
    fn cancellation_discards_an_already_queued_tool_call() {
        let mut runtime = AgentRuntime::new();
        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        let mut message = Message::assistant("");
        message
            .tool_calls
            .push(ToolCall::new("old", "phase", r#"{"text":"旧进度"}"#));
        let old = runtime.tx.clone();
        old.try_send(LlmWorkerEvent::Done(Ok((message, Default::default()))))
            .unwrap();
        app.interrupt_llm_loop_requested = true;
        runtime.poll(&mut app, &mut screen);
        assert!(old.is_closed());
        assert!(app.current_phase_summary.is_none());
        assert_eq!(app.engine.steps, 0);
        assert!(!app.needs_agent_executor);
    }

    #[test]
    fn hidden_thinking_never_enters_the_text_preview() {
        let mut runtime = AgentRuntime::new();
        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        app.llm_calling = true;
        app.show_thinking = false;
        runtime
            .tx
            .try_send(LlmWorkerEvent::ThinkingDelta("hidden".into()))
            .unwrap();
        runtime
            .tx
            .try_send(LlmWorkerEvent::Delta("Vec<String>".into()))
            .unwrap();
        runtime.poll(&mut app, &mut screen);
        assert_eq!(app.llm_stream_preview, "Vec<String>");
        assert_eq!(app.llm_preview_shown, "Vec<String>");
    }
}
