use std::collections::VecDeque;

use tokio::{sync::mpsc, task::JoinHandle};

use super::executor::{
    LlmWorkerEvent, interrupt_active_llm_loop, maybe_spawn_llm_worker, poll_shell_exec_result,
    poll_subagents, poll_terminal_edit, process_llm_result, report_context_budget,
    shutdown_background_work,
};
use crate::{
    agent::{approval::Reviewer, events::EventSink, state::AgentState},
    session::{self, TurnStatus},
    types::{AgentEvent, LlmAction, Question, QuestionReply, SessionSettings},
};

#[derive(Default)]
pub(crate) struct ClientRun {
    pub(super) terminal: Option<crate::tools::terminal::Terminal>,
    pub(super) usage: Option<(u32, u32)>,
    pub(super) compaction: Option<String>,
    pub(super) pending: Option<(LlmAction, std::vec::IntoIter<LlmAction>)>,
    /// 已流式发给编辑器的正文前缀，最终只补齐未发送的尾部。
    pub(super) sent: String,
}

impl AgentState {
    pub(super) fn record_activity(
        &mut self,
        out: &mut dyn EventSink,
        event: session::HistoryEvent,
    ) {
        if !self.session.is_active() {
            return;
        }
        if self.session.record(event.clone()).is_err() {
            self.turn_cancel.cancel();
            self.emit(out, AgentEvent::Failed("无法记录任务状态".into()));
        } else {
            self.emit(out, AgentEvent::History(event));
        }
    }

    /// 先提交，再同步运行时。配置未能写入时，当前模型、界面与令牌预算都保持不变。
    pub(crate) fn change_settings(
        &mut self,
        out: &mut dyn EventSink,
        edit: impl FnOnce(&mut SessionSettings) -> session::Result<()>,
    ) -> session::Result<()> {
        self.session.change(edit)?;
        self.sync_session_settings(out);
        Ok(())
    }

    /// 执行中的请求保留原配置，在下一次模型调用前同步本会话最新的选择。
    pub(crate) fn sync_session_settings(&mut self, out: &mut dyn EventSink) {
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
                report_context_budget(self, out);
            }
        }
        if self.assist_mode != mode {
            self.assist_mode = mode;
            self.emit(out, AgentEvent::ModeChanged(mode));
            self.rebuild_system_message();
        }
    }
}

const MAX_TURN_REQUESTS: usize = 128;

/// 可异步询问和授权的交互宿主。循环、取消与会话提交由运行时统一负责。
pub(crate) trait Host: Reviewer {
    fn files(&self) -> crate::tools::file_edits::FileHost {
        Default::default()
    }

    async fn ask(&mut self, question: &Question) -> QuestionReply;
}

/// 压缩和子会话登记须在异步调用开始前送达。其他事件按顺序处理，询问时允许暂停循环。
struct HostOutput<'a, H: Host> {
    host: &'a mut H,
    pending: &'a mut VecDeque<AgentEvent>,
    error: Option<H::Error>,
}
impl<H: Host + Send> EventSink for HostOutput<'_, H>
where
    H::Error: Send,
{
    fn on_event(&mut self, state: &AgentState, event: AgentEvent) {
        if matches!(event, AgentEvent::History(_)) {
            if let Err(error) = self.host.present_event(event) {
                state.turn_cancel.cancel();
                self.error.get_or_insert(error);
            }
        } else {
            self.pending.push_back(event);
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
    /// 异步宿主只负责提供输入、能力和取消信号。每轮重新建通道，隔离上轮的迟到响应。
    pub(crate) async fn run_turn<H: Host + Send>(
        state: &mut AgentState,
        input: session::TurnInput,
        host: &mut H,
        http: &reqwest::Client,
        cancelled: impl Future<Output = ()>,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        if !state.external {
            return Err(session::SessionError::Invalid("异步轮次要求使用外部宿主").into());
        }
        let mut events = VecDeque::new();
        state.submit_turn(&mut events, input)?;
        state.http_client = Some(http.clone());
        state.file_edits.set_host(host.files());
        Self::new().run(state, events, host, http, cancelled).await
    }

    async fn run<H: Host + Send>(
        &mut self,
        state: &mut AgentState,
        mut events: VecDeque<AgentEvent>,
        host: &mut H,
        http: &reqwest::Client,
        cancelled: impl Future<Output = ()>,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        let mut result = tokio::select! {
            biased;
            _ = cancelled => Ok(TurnStatus::Cancelled),
            result = self.drive(state, &mut events, host, http) => result,
        };
        let status = result.as_ref().copied().unwrap_or(TurnStatus::Failed);
        let mut output = HostOutput {
            host,
            pending: &mut events,
            error: None,
        };
        self.settle_turn(state, &mut output, status).await;
        if let Some(reason) = status.interruption() {
            match state.session.interrupt_tools(reason) {
                Ok(updates) => {
                    for update in updates {
                        output.on_event(state, AgentEvent::History(update));
                    }
                }
                Err(error) => result = Err(error.into()),
            }
        }
        if let Some(error) = output.error {
            result = Err(error);
        }
        state.finish_turn(status)?;
        result
    }

    async fn drive<H: Host + Send>(
        &mut self,
        state: &mut AgentState,
        events: &mut VecDeque<AgentEvent>,
        host: &mut H,
        http: &reqwest::Client,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        loop {
            let mut output = HostOutput {
                host,
                pending: events,
                error: None,
            };
            self.poll(state, &mut output);
            if let Some(error) = output.error {
                return Err(error);
            }
            while let Some(event) = events.pop_front() {
                match event {
                    // 这些是本地宿主的交互提示。异步宿主已收到带相同调用 ID 的完整审批事件。
                    AgentEvent::ToolCall { .. } | AgentEvent::NeedsConfirmation { .. } => {}
                    AgentEvent::Question(question) => {
                        let reply = host.ask(&question).await;
                        state.resolve_question(events, question, reply)?;
                    }
                    AgentEvent::Cancelled => return Ok(TurnStatus::Cancelled),
                    AgentEvent::Final { summary } => {
                        if !summary.is_empty() {
                            Self::deliver(state, host, session::HistoryEvent::assistant(summary))?;
                        }
                        return Ok(if state.pending_question.is_some() {
                            TurnStatus::WaitingForAnswer
                        } else {
                            TurnStatus::Completed
                        });
                    }
                    AgentEvent::Failed(_) => {
                        host.present_event(event)?;
                        return Ok(TurnStatus::Failed);
                    }
                    AgentEvent::TextDelta(text) => {
                        Self::deliver(state, host, session::HistoryEvent::assistant(text))?
                    }
                    AgentEvent::Plan(plan) => Self::deliver(state, host, plan)?,
                    AgentEvent::ToolResult(mut result) => {
                        const MAX_OUTPUT: usize = 12_000;
                        if result.output.len() > MAX_OUTPUT {
                            result
                                .output
                                .truncate(result.output.floor_char_boundary(MAX_OUTPUT));
                            result.output.push_str("\n…（输出已截断）");
                        }
                        let update = state.session.tool_result(&result)?;
                        host.present_event(AgentEvent::History(update))?;
                    }
                    event => host.present_event(event)?,
                }
            }
            if self.review_tools(state, events, host).await? {
                continue;
            }
            if state.needs_agent_executor && state.engine.steps >= MAX_TURN_REQUESTS {
                return Ok(TurnStatus::LimitReached);
            }
            let mut output = HostOutput {
                host,
                pending: events,
                error: None,
            };
            self.advance(state, &mut output, http).await;
            if let Some(error) = output.error {
                return Err(error);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn deliver<H: Host>(
        state: &AgentState,
        host: &mut H,
        event: session::HistoryEvent,
    ) -> Result<(), H::Error> {
        host.present_event(AgentEvent::History(event.clone()))?;
        state.session.record_chunk(event)?;
        Ok(())
    }

    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel(64);
        Self {
            tx,
            rx,
            worker: None,
        }
    }

    pub(crate) fn interrupt(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        interrupt_active_llm_loop(app, out, &mut self.worker);
        // 已排队的回复也属于被取消的轮次。换掉通道，防止旧工具调用在新会话中执行。
        (self.tx, self.rx) = mpsc::channel(64);
    }

    pub(crate) fn poll(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        if app.interrupt_llm_loop_requested {
            self.interrupt(app, out);
        }
        poll_terminal_edit(app, out);
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                LlmWorkerEvent::Delta(delta) => {
                    if let Some(run) = &mut app.client_run {
                        run.sent.push_str(&delta);
                        app.emit(out, AgentEvent::TextDelta(delta));
                    } else if !app.external && !app.show_thinking && app.llm_calling {
                        app.emit(out, AgentEvent::LocalPreview(delta));
                    }
                }
                LlmWorkerEvent::ThinkingDelta(chunk) => {
                    if !app.external
                        && app.show_thinking
                        && app.client_run.is_none()
                        && app.llm_calling
                    {
                        app.emit(out, AgentEvent::LocalPreview(chunk));
                    }
                }
                LlmWorkerEvent::ThoughtSummary(chunk) => {
                    app.emit(out, AgentEvent::ThoughtSummary(chunk));
                }
                LlmWorkerEvent::Done(result) => {
                    self.worker = None;
                    app.llm_calling = false;
                    app.llm_call_started_at = None;
                    app.emit(out, AgentEvent::Status(String::new()));
                    process_llm_result(app, out, result);
                }
            }
        }
        poll_shell_exec_result(app, out);
        poll_subagents(app, out);
    }

    pub(crate) async fn advance(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        http: &reqwest::Client,
    ) {
        if let Some(handle) = maybe_spawn_llm_worker(app, out, &self.tx, http).await {
            self.worker = Some(handle);
        }
    }

    /// 宿主先送出已有事件，再恢复工具分派。命中授权记忆也要让取消和模式变更有机会生效。
    async fn review_tools<R: super::approval::Reviewer>(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        ui: &mut R,
    ) -> Result<bool, R::Error> {
        if let Some((action, remaining)) =
            app.client_run.as_mut().and_then(|run| run.pending.take())
        {
            tokio::task::yield_now().await;
            super::executor::resume_batch(app, out, ui, action, remaining).await?;
        } else if app.pending_confirm.is_some() {
            super::executor::review_verification(app, out, ui).await?;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) async fn shutdown(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        shutdown_background_work(app, out, &mut self.worker).await;
    }

    /// 自动修复中断也可能产出最终答复。提交轮次前必须等子任务退出，避免它们继续使用旧宿主。
    async fn settle_turn(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        status: session::TurnStatus,
    ) {
        let interrupted = status.interruption().is_some();
        if interrupted || app.subagents.busy() || app.shell_task_running || self.worker.is_some() {
            self.shutdown(app, out).await;
        }
        if interrupted {
            app.pending_question = None;
        }
        if let Some(id) = app
            .client_run
            .as_mut()
            .and_then(|run| run.compaction.take())
        {
            let state = if matches!(status, TurnStatus::Cancelled) {
                crate::session::ActivityState::Cancelled
            } else {
                crate::session::ActivityState::Failed
            };
            app.record_activity(
                out,
                session::HistoryEvent::Compaction {
                    id,
                    state,
                    dropped: 0,
                },
            );
        }
        app.file_edits.set_host(Default::default());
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

    #[derive(Default)]
    struct RecordingHost(Vec<session::HistoryEvent>);

    impl Reviewer for RecordingHost {
        type Error = session::SessionError;

        async fn choose(
            &mut self,
            _: session::HistoryEvent,
            _: &crate::agent::approval::Scope,
        ) -> crate::agent::approval::Choice {
            crate::agent::approval::Choice::RejectOnce
        }

        fn present_event(&mut self, event: AgentEvent) -> session::Result<()> {
            if let AgentEvent::History(event) = event {
                self.0.push(event);
            }
            Ok(())
        }
    }

    impl Host for RecordingHost {
        async fn ask(&mut self, _: &Question) -> QuestionReply {
            QuestionReply::AwaitText
        }
    }

    #[tokio::test]
    async fn standalone_host_gets_the_same_turn_as_replay_without_a_frontend() {
        use session::HistoryEvent;
        let root = std::env::temp_dir().join(format!("goldbot-host-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let manager = session::SessionManager::new(root.clone());
        let session = manager
            .create(
                root.clone(),
                SessionSettings {
                    mode: crate::types::AssistMode::Off,
                    ..SessionSettings::defaults()
                },
            )
            .unwrap();
        let mut state =
            AgentState::for_session(session, Vec::new(), Default::default(), true).unwrap();
        // 模拟模型已收到请求，无需真实凭证或网络连接。
        state.turn_cancel = state
            .session
            .begin_edit(vec![HistoryEvent::user("问题")])
            .unwrap();
        state.client_run = Some(ClientRun::default());
        state.running = true;
        state.messages.push(Message::user("问题"));
        let mut runtime = AgentRuntime::new();
        let mut host = RecordingHost::default();
        let mut action = LlmAction::Shell {
            command: "echo test".into(),
        };
        let rejection = state
            .authorize(&mut host, &mut action)
            .await
            .unwrap()
            .unwrap();
        let events = VecDeque::from([AgentEvent::ToolResult(crate::types::ToolResult::new(
            -1, rejection,
        ))]);
        runtime
            .tx
            .try_send(LlmWorkerEvent::Delta("答".into()))
            .unwrap();
        runtime
            .tx
            .try_send(LlmWorkerEvent::Done(Ok((
                Message::assistant("答复"),
                Default::default(),
            ))))
            .unwrap();
        let status = runtime
            .run(
                &mut state,
                events,
                &mut host,
                &reqwest::Client::new(),
                std::future::pending(),
            )
            .await
            .unwrap();
        assert!(matches!(status, TurnStatus::Completed));
        assert!(!state.session.is_active() && state.client_run.is_none());
        let saved = manager
            .open(&root, state.session.id())
            .unwrap()
            .history()
            .unwrap();
        let [
            HistoryEvent::Tool { id, .. },
            HistoryEvent::ToolUpdate { id: result, fields },
            HistoryEvent::Assistant { text: first },
            HistoryEvent::Assistant { text: tail },
        ] = &host.0[..]
        else {
            panic!("实时事件不完整")
        };
        assert_eq!(id, result);
        assert_eq!(fields["status"], "failed");
        assert_eq!(format!("{first}{tail}"), "答复");
        let replay = &saved[0].events;
        assert_eq!(
            serde_json::to_value(&replay[1..3]).unwrap(),
            serde_json::to_value(&host.0[..2]).unwrap()
        );
        assert!(matches!(replay.last(),Some(HistoryEvent::Assistant{text}) if text=="答复"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_discards_an_already_queued_tool_call() {
        let mut runtime = AgentRuntime::new();
        let mut app = crate::agent::state::test_state();
        let mut events = VecDeque::new();
        let mut message = Message::assistant("");
        message
            .tool_calls
            .push(ToolCall::new("old", "todo", r#"{"items":[]}"#));
        let old = runtime.tx.clone();
        old.try_send(LlmWorkerEvent::Done(Ok((message, Default::default()))))
            .unwrap();
        app.interrupt_llm_loop_requested = true;
        runtime.poll(&mut app, &mut events);
        assert!(old.is_closed());
        assert!(app.current_phase_summary.is_none());
        assert_eq!(app.engine.steps, 0);
        assert!(!app.needs_agent_executor);
    }

    #[test]
    fn terminal_preview_and_public_summary_remain_separate() {
        let mut runtime = AgentRuntime::new();
        let mut app = crate::agent::state::test_state();
        let mut events = VecDeque::new();
        app.llm_calling = true;
        app.show_thinking = true;
        for external in [false, true] {
            app.client_run = external.then(ClientRun::default);
            events.clear();
            for event in [
                LlmWorkerEvent::ThinkingDelta("终端思考".into()),
                LlmWorkerEvent::ThoughtSummary("公开摘要".into()),
                LlmWorkerEvent::Delta("正文".into()),
            ] {
                runtime.tx.try_send(event).unwrap();
            }
            runtime.poll(&mut app, &mut events);
            if external {
                assert!(
                    matches!(events.pop_front(), Some(AgentEvent::ThoughtSummary(s)) if s == "公开摘要")
                );
                assert!(
                    matches!(events.pop_front(), Some(AgentEvent::TextDelta(s)) if s == "正文")
                );
                assert_eq!(app.client_run.as_ref().unwrap().sent, "正文");
            } else {
                assert!(
                    matches!(events.pop_front(), Some(AgentEvent::LocalPreview(s)) if s == "终端思考")
                );
                assert!(
                    matches!(events.pop_front(), Some(AgentEvent::ThoughtSummary(s)) if s == "公开摘要")
                );
            }
            if external {
                assert!(events.pop_front().is_none());
            }
        }
    }

    #[test]
    fn hidden_thinking_never_enters_the_text_preview() {
        let mut runtime = AgentRuntime::new();
        let mut app = crate::agent::state::test_state();
        let mut events = VecDeque::new();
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
        runtime.poll(&mut app, &mut events);
        assert!(
            matches!(events.pop_front(), Some(AgentEvent::LocalPreview(s)) if s == "Vec<String>")
        );
        assert!(events.is_empty());
    }
}
