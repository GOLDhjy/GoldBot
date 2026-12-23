use std::{
    collections::VecDeque,
    sync::{Arc, atomic::AtomicBool},
};

use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

use super::executor::{
    LlmWorkerEvent, handle_llm_stream_delta, handle_llm_thinking_delta, interrupt_active_llm_loop,
    maybe_spawn_llm_worker, poll_dag_result, poll_shell_exec_result, process_llm_result,
    shutdown_background_work, sync_context_budget,
};
use super::stream::AnswerStream;
use crate::{
    App,
    types::{AgentEvent, AssistMode, SessionSettings},
    ui::screen::Screen,
};

pub(crate) struct ClientRun {
    pub events: VecDeque<AgentEvent>,
    pub cancel: Arc<AtomicBool>,
    pub(super) stream: AnswerStream,
    pub(super) settings: watch::Receiver<SessionSettings>,
}

impl ClientRun {
    pub(crate) fn new(settings: watch::Receiver<SessionSettings>) -> Self {
        Self {
            events: VecDeque::new(),
            cancel: Arc::default(),
            stream: AnswerStream::default(),
            settings,
        }
    }
}

impl Drop for ClientRun {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl App {
    /// 审批可能跨越模式切换，执行前必须读取最新的权限选择。
    pub(crate) fn client_mode(&self) -> AssistMode {
        self.client_run
            .as_ref()
            .map_or(self.assist_mode, |run| run.settings.borrow().mode)
    }

    pub(crate) fn sync_client_settings(&mut self, screen: &mut Screen) {
        let Some(run) = &self.client_run else { return };
        let next = run.settings.borrow();
        let mode = next.mode;
        if self.backend != next.backend {
            self.backend = next.backend.clone();
            self.prompt_token_scale = 1.0;
            self.recent_completion_tokens_ema = 0;
            sync_context_budget(self, screen);
        }
        drop(next);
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
    }

    pub(crate) fn poll(&mut self, app: &mut App, screen: &mut Screen) {
        if app.interrupt_llm_loop_requested {
            self.interrupt(app, screen);
        }
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                LlmWorkerEvent::Delta(delta) => {
                    if let Some(run) = &mut app.client_run {
                        if let Some(chunk) = run.stream.push(&delta) {
                            run.events.push_back(AgentEvent::TextDelta(chunk));
                        }
                    } else {
                        handle_llm_stream_delta(app, screen, &delta);
                    }
                }
                LlmWorkerEvent::ThinkingDelta(chunk) => {
                    handle_llm_thinking_delta(app, screen, &chunk);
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
        poll_dag_result(app, screen);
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
