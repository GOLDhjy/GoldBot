use std::collections::VecDeque;

use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

use super::context::{Compaction, MIN_RECENT_MESSAGES_AFTER_COMPACTION};
use super::executor::{
    LlmWorkerEvent, ShellExecResult, can_update_context, current_context_budget, execute_batch,
    interrupt_active_llm_loop, poll_shell_exec_result, poll_subagents, process_llm_result,
    report_context_budget, should_auto_compact, shutdown_background_work, spawn_llm_worker,
};
use super::provider::Message;
use crate::{
    agent::{approval::Reviewer, events::EventSink, state::AgentState},
    session::{self, ActivityState, CompactionGuard, HistoryEvent, TurnStatus},
    types::{AgentEvent, LlmAction, Question, QuestionReply, SessionSettings},
};

#[derive(Default)]
pub(crate) struct ClientRun {
    pub(super) answering: bool,
    pub(super) retry: Option<crate::ModelRetry>,
    pub(super) terminal: Option<crate::tools::terminal::Terminal>,
    pub(super) usage: Option<(u32, u32)>,
    pub(super) compaction: Option<String>,
    pub(super) pending: Option<LlmAction>,
    /// 已流式发给编辑器的正文前缀，最终只补齐未发送的尾部。
    pub(super) sent: String,
}

/// 恢复已提交的请求不创建第二条用户消息。
pub(crate) enum TurnStart {
    Submit(session::TurnInput),
    Interactive(session::TurnInput),
    Retry(crate::ModelRetry),
}

impl TurnStart {
    pub(crate) fn input(&self) -> Option<&session::TurnInput> {
        match self {
            Self::Submit(input) | Self::Interactive(input) => Some(input),
            Self::Retry(_) => None,
        }
    }
}

impl AgentState {
    /// 只有上一次操作完成后才能继续调度。批次有剩余时先执行工具，整批结束才请求模型。
    fn ready_to_advance(&self) -> bool {
        self.running
            && self.needs_agent_executor
            && !self.turn_cancel.is_cancelled()
            && !self.llm_calling
            && !self.compacting
            && !self.shell_task_running
            && self.pending_confirm.is_none()
            && self.pending_mcp.is_none()
            && !self.subagents.blocking()
            && self
                .client_run
                .as_ref()
                .is_none_or(|run| run.pending.is_none())
    }

    pub(super) fn has_pending_review(&self) -> bool {
        self.client_run
            .as_ref()
            .is_some_and(|run| run.pending.is_some())
            || self.pending_confirm.is_some()
            || self.subagents.has_pending_review()
    }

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
            self.emit(out, AgentEvent::failed("无法记录任务状态"));
        } else {
            self.emit(out, AgentEvent::History(event));
        }
    }

    /// 先提交，再同步运行时。配置未能写入时，当前模型、界面与令牌预算都保持不变。
    pub fn change_settings(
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
        let _ = self.sync_session_settings_inner(out, true);
    }

    /// 同步会话配置到运行态，返回是否需要重新执行本地 MCP 发现。
    pub(crate) fn sync_session_settings_inner(
        &mut self,
        out: &mut dyn EventSink,
        spawn_local_mcp: bool,
    ) -> bool {
        let next = self.session.settings();
        let mode = next.mode;
        let mut needs_mcp_discovery = false;
        if self.backend != next.backend {
            let changed_model = self.backend.backend_label() != next.backend.backend_label()
                || self.backend.model_name() != next.backend.model_name();
            self.backend = next.backend;
            self.show_thinking = self.backend.thought_level() != Some("off");
            if changed_model {
                self.previous_effort = None;
                self.engine.meter.scale = 1.0;
                self.engine.meter.recent = 0;
                if spawn_local_mcp {
                    self.refresh_model_tools();
                } else {
                    needs_mcp_discovery = self.prepare_model_tools_refresh();
                }
                report_context_budget(self, out);
            }
        }
        if self.assist_mode != mode {
            self.assist_mode = mode;
            self.emit(out, AgentEvent::ModeChanged(mode));
            self.rebuild_system_message();
        }
        needs_mcp_discovery
    }
}

const MAX_TURN_REQUESTS: usize = 128;

pub(crate) struct Interjection {
    pub input: session::TurnInput,
    pub accepted: oneshot::Sender<session::Result<()>>,
}

/// 可异步询问和授权的交互宿主。循环、取消与会话提交由运行时统一负责。
#[allow(async_fn_in_trait)]
pub trait Host: Reviewer {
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
        if matches!(
            event,
            AgentEvent::History(
                session::HistoryEvent::Compaction { .. }
                    | session::HistoryEvent::Worker { .. }
                    | session::HistoryEvent::WorkerDetail { .. }
            )
        ) {
            if let Err(error) = self.host.present_event(event) {
                state.turn_cancel.cancel();
                self.error.get_or_insert(error);
            }
        } else {
            self.pending.push_back(event);
        }
    }
}

struct PendingCompaction {
    id: String,
    plan: Compaction,
    standalone: Option<CompactionGuard>,
    auto_then_llm: bool,
    rx: oneshot::Receiver<String>,
    worker: JoinHandle<()>,
}

/// 一个执行循环拥有自己的模型消息通道，取消后不能把旧回复带入下一轮。
pub struct AgentRuntime {
    tx: mpsc::Sender<LlmWorkerEvent>,
    rx: mpsc::Receiver<LlmWorkerEvent>,
    buffered_llm: Option<LlmWorkerEvent>,
    worker: Option<JoinHandle<()>>,
    compaction: Option<PendingCompaction>,
}

impl AgentRuntime {
    pub(crate) async fn run_turn_with_interjections<H: Host + Send>(
        state: &mut AgentState,
        input: TurnStart,
        host: &mut H,
        http: &reqwest::Client,
        cancelled: impl Future<Output = ()>,
        inbox: Option<mpsc::Receiver<Interjection>>,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        if !state.profile.is_hosted() {
            return Err(session::SessionError::Invalid("异步轮次要求使用外部宿主").into());
        }
        let mut events = VecDeque::new();
        let manual_recovery = !matches!(input, TurnStart::Submit(_));
        let answering = state.pending_question.is_some();
        match input {
            TurnStart::Submit(input) | TurnStart::Interactive(input) => {
                state.submit_turn(&mut events, input)?
            }
            TurnStart::Retry(token) => state.resume_model(&mut events, token)?,
        }
        state.engine.manual_recovery = manual_recovery;
        if let Some(run) = &mut state.client_run {
            run.answering = answering;
        }
        state.http_client = Some(http.clone());
        state.file_edits.set_host(host.files());
        Self::new()
            .run(state, events, host, http, cancelled, inbox)
            .await
    }

    async fn run<H: Host + Send>(
        &mut self,
        state: &mut AgentState,
        mut events: VecDeque<AgentEvent>,
        host: &mut H,
        http: &reqwest::Client,
        cancelled: impl Future<Output = ()>,
        inbox: Option<mpsc::Receiver<Interjection>>,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        let result = tokio::select! {
            biased;
            _ = cancelled => Ok(TurnStatus::Cancelled),
            result = self.drive(state, &mut events, host, http, inbox) => result,
        };
        let status = result.as_ref().copied().unwrap_or(TurnStatus::Failed);
        // 丢弃中断前尚未展示的预览。即使宿主断开，也先回收任务并提交中断回执。
        events.clear();
        self.settle_turn(state, &mut events, status).await;
        state.finish_turn(&mut events, status)?;
        for event in events {
            if matches!(event, AgentEvent::History(_) | AgentEvent::Todo(_)) {
                host.present_event(event)?;
            }
        }
        result
    }

    async fn drive<H: Host + Send>(
        &mut self,
        state: &mut AgentState,
        events: &mut VecDeque<AgentEvent>,
        host: &mut H,
        http: &reqwest::Client,
        mut inbox: Option<mpsc::Receiver<Interjection>>,
    ) -> Result<TurnStatus, H::Error>
    where
        H::Error: Send,
    {
        let started = state.task_started_at;
        let mut pending = None;
        loop {
            // 等待子任务审批或压缩时，旧模型回复和插话可能同时到达。先处理插话。
            if state.llm_calling
                && let Some(request) = pending.take().or_else(|| inbox.as_mut()?.try_recv().ok())
            {
                self.interject(state, events, host, request).await?;
            }
            if pending.is_some() {
                state.subagents.wake_for_input(&mut state.batch);
            }
            let mut output = HostOutput {
                host,
                pending: events,
                error: None,
            };
            self.poll(state, &mut output);
            if let Some(error) = output.error {
                return Err(error);
            }
            let mut finished = false;
            while let Some(event) = events.pop_front() {
                match event {
                    // 这些是本地宿主的交互提示。异步宿主已收到带相同调用 ID 的完整审批事件。
                    AgentEvent::ToolCall { .. } | AgentEvent::NeedsConfirmation { .. } => {}
                    AgentEvent::Question(question) => {
                        let reply = host.ask(&question).await;
                        if !matches!(reply, QuestionReply::Answer(_)) {
                            // 跳过或结束提问不能因插话恢复本批剩余的调用。
                            inbox = None;
                            pending = None;
                        }
                        state.resolve_question(events, question, reply)?;
                    }
                    AgentEvent::Cancelled => return Ok(TurnStatus::Cancelled),
                    AgentEvent::Final { summary } => {
                        if !summary.is_empty() {
                            Self::deliver(state, host, session::HistoryEvent::assistant(summary))?;
                        }
                        if state.pending_question.is_some() {
                            return Ok(TurnStatus::WaitingForAnswer);
                        }
                        finished = true;
                        break;
                    }
                    AgentEvent::Failed { .. } => {
                        host.present_event(event)?;
                        return Ok(TurnStatus::Failed);
                    }
                    AgentEvent::TextDelta(text) => {
                        Self::deliver(state, host, session::HistoryEvent::assistant(text))?
                    }
                    AgentEvent::Todo(items) => {
                        state.session.record_todo(items.clone())?;
                        host.present_event(AgentEvent::Todo(items))?;
                    }
                    event => host.present_event(event)?,
                }
            }
            // 工具批次和审批必须先配齐回执。最后一个验证工具也可能直接产出最终答复。
            if state.batch.is_empty()
                && (finished || state.ready_to_advance())
                && let Some(request) = pending.take().or_else(|| inbox.as_mut()?.try_recv().ok())
                && self.interject(state, events, host, request).await?
            {
                if finished {
                    state.task_started_at = started;
                    state.last_task_elapsed = None;
                }
                continue;
            }
            if finished {
                return Ok(TurnStatus::Completed);
            }
            if self.review_tools(state, events, host).await? {
                continue;
            }
            let mut output = HostOutput {
                host,
                pending: events,
                error: None,
            };
            let status = self.advance(state, &mut output, http).await;
            if let Some(error) = output.error {
                return Err(error);
            }
            if let Some(status) = status {
                return Ok(status);
            }
            if state.turn_cancel.is_cancelled() {
                return Ok(TurnStatus::Cancelled);
            }
            if !events.is_empty()
                || state.ready_to_advance()
                || state.has_pending_review()
                || self.buffered_llm.is_some()
                || state.buffered_shell.is_some()
                || state.buffered_preview.is_some()
                || state.subagents.has_pending_joined()
            {
                continue;
            }
            // 耗时工具期间保留已收到的插话，不让后续输入越过它。
            if pending.is_some() {
                self.wait_for_progress(state, None).await;
            } else {
                pending = self.wait_for_progress(state, inbox.as_mut()).await;
            }
        }
    }

    /// 只替换主模型请求。原轮次的写锁、审批、工具、子任务和请求预算继续有效。
    async fn interject<H: Host>(
        &mut self,
        state: &mut AgentState,
        events: &mut VecDeque<AgentEvent>,
        host: &mut H,
        request: Interjection,
    ) -> Result<bool, H::Error> {
        let Interjection { input, accepted } = request;
        if accepted.is_closed() || state.turn_cancel.is_cancelled() {
            return Ok(false);
        }
        if state.engine.steps + usize::from(state.llm_calling) >= MAX_TURN_REQUESTS {
            let _ = accepted.send(Err(session::SessionError::Invalid(
                "本轮请求次数已达上限，消息未发送",
            )));
            return Ok(false);
        }
        // 拒绝不兼容的附件时保留原请求。记录、切换上下文和确认接收之间不挂起。
        if let Err(error) = state.session.record_interjection(&input) {
            let _ = accepted.send(Err(error));
            return Ok(false);
        }
        let sent = if state.llm_calling {
            if let Some(worker) = &self.worker {
                worker.abort();
            }
            self.reset_llm_channel();
            state.llm_calling = false;
            state.llm_call_started_at = None;
            state.engine.steps += 1;
            state
                .client_run
                .as_mut()
                .map(|run| std::mem::take(&mut run.sent))
                .unwrap_or_default()
        } else {
            String::new()
        };
        // 已展示的前缀（含先前重试保留的前言）已由 deliver 记入历史，只需补进模型上下文。
        let streamed = super::engine::join_paragraphs(
            state.engine.take_retry_preface().as_deref().unwrap_or(""),
            &sent,
        );
        if !streamed.is_empty() {
            state.messages.push(Message::assistant(streamed));
        }
        let (items, message) = input.into_parts();
        state.resume_with_interjection(events, message);
        for item in items {
            host.present_event(AgentEvent::History(item))?;
        }
        let _ = accepted.send(Ok(()));
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
        Ok(true)
    }

    /// 异步等待任意活跃事件源（LLM 流、工具执行、实时预览、后台子代理或取消），消除固定间隔轮询。
    async fn wait_for_progress(
        &mut self,
        state: &mut AgentState,
        inbox: Option<&mut mpsc::Receiver<Interjection>>,
    ) -> Option<Interjection> {
        let wait_llm = state.llm_calling || self.worker.is_some();
        let wait_shell = state.shell_exec_rx.is_some();
        let wait_preview = state.shell_preview_rx.is_some() && !state.turn_cancel.is_cancelled();
        let wait_workers = state.subagents.has_running_workers();
        if !wait_llm && !wait_shell && !wait_preview && !wait_workers {
            tokio::task::yield_now().await;
            return None;
        }
        tokio::select! {
            _ = state.turn_cancel.cancelled(), if !state.turn_cancel.is_cancelled() => {}
            Some(request) = async {
                inbox.expect("已检查存在").recv().await
            }, if (state.llm_calling || state.subagents.waiting_for_result()) && inbox.is_some() => return Some(request),
            msg = self.rx.recv(), if wait_llm => {
                match msg {
                    Some(msg) => self.buffered_llm = Some(msg),
                    None => {
                        self.worker = None;
                        state.llm_calling = false;
                    }
                }
            }
            result = async {
                state.shell_exec_rx.as_mut().expect("已检查存在").recv().await
            }, if wait_shell => {
                state.buffered_shell = Some(result.unwrap_or_else(|| ShellExecResult::Command {
                    result: Err("tool worker disconnected unexpectedly".to_string()),
                }));
            }
            changed = async {
                state.shell_preview_rx.as_mut().expect("已检查存在").changed().await
            }, if wait_preview => {
                match changed {
                    Ok(()) => {
                        if let Some(rx) = &state.shell_preview_rx {
                            state.buffered_preview = Some(rx.borrow().clone());
                        }
                    }
                    Err(_) => state.shell_preview_rx = None,
                }
            }
            _ = state.subagents.wait_next(), if wait_workers => {}
        }
        None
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

    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(64);
        Self {
            tx,
            rx,
            buffered_llm: None,
            worker: None,
            compaction: None,
        }
    }

    pub fn interrupt(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        if let Some(pending) = self.compaction.take() {
            pending.worker.abort();
            app.compacting = false;
            let cancelled = HistoryEvent::Compaction {
                id: pending.id,
                state: ActivityState::Cancelled,
                dropped: 0,
            };
            if pending.standalone.is_some() {
                app.emit(out, AgentEvent::History(cancelled));
            } else {
                app.record_activity(out, cancelled);
            }
            app.emit(out, AgentEvent::Status(String::new()));
            drop(pending.standalone);
            if !app.session.is_active() {
                app.interrupt_llm_loop_requested = false;
                return;
            }
        }
        interrupt_active_llm_loop(app, out, &mut self.worker);
        self.reset_llm_channel();
    }

    fn reset_llm_channel(&mut self) {
        // 已排队的回复也属于被取消的轮次。换掉通道，防止旧工具调用在新会话中执行。
        (self.tx, self.rx) = mpsc::channel(64);
        self.buffered_llm = None;
    }

    fn start_polled_compaction(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        manual: bool,
    ) -> bool {
        app.sync_session_settings(out);
        if manual {
            app.pending_manual_compact = false;
            if let Err(error) = app.backend.check_image_context(&app.messages) {
                let error: session::SessionError = error.into();
                app.report_session_error(out, &error);
                return false;
            }
            if app.messages.len() <= 1 + MIN_RECENT_MESSAGES_AFTER_COMPACTION {
                app.emit(out, AgentEvent::Notice("当前消息较少，无需压缩。".into()));
                return false;
            }
        }
        let Some(plan) = current_context_budget(app).plan(&app.messages, 1) else {
            return false;
        };
        let standalone = if app.session.is_active() {
            None
        } else {
            match app.session.begin_compaction(app.http_client.is_some()) {
                Ok(guard) => {
                    app.turn_cancel = guard.cancel.clone();
                    Some(guard)
                }
                Err(error) => {
                    app.report_session_error(out, &error);
                    return false;
                }
            }
        };
        let id = uuid::Uuid::new_v4().to_string();
        app.record_activity(
            out,
            HistoryEvent::Compaction {
                id: id.clone(),
                state: ActivityState::Running,
                dropped: 0,
            },
        );
        app.emit(out, AgentEvent::Status("🧠 compacting context...".into()));
        app.compacting = true;
        let older = plan.slice(&app.messages);
        let client = app.http_client.clone();
        let backend = app.backend.clone();
        let (tx, rx) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let summary = Compaction::summarize_slice(older, client, backend).await;
            let _ = tx.send(summary);
        });
        self.compaction = Some(PendingCompaction {
            id,
            plan,
            standalone,
            auto_then_llm: !manual,
            rx,
            worker,
        });
        true
    }

    fn poll_compaction(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        let Some(pending) = self.compaction.as_mut() else {
            return;
        };
        let summary = match pending.rx.try_recv() {
            Ok(summary) => summary,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => {
                let pending = self.compaction.take().unwrap();
                app.compacting = false;
                app.emit(out, AgentEvent::Status(String::new()));
                drop(pending.standalone);
                return;
            }
        };
        let mut pending = self.compaction.take().unwrap();
        app.sync_session_settings(out);
        let budget = current_context_budget(app);
        let Some(messages_dropped) = pending.plan.commit(&mut app.messages, &summary, budget)
        else {
            // 窗口变小需要扩大摘要范围时，继续以非阻塞方式再摘要一次。
            let older = pending.plan.slice(&app.messages);
            let client = app.http_client.clone();
            let backend = app.backend.clone();
            let (tx, rx) = oneshot::channel();
            pending.worker = tokio::spawn(async move {
                let summary = Compaction::summarize_slice(older, client, backend).await;
                let _ = tx.send(summary);
            });
            pending.rx = rx;
            self.compaction = Some(pending);
            return;
        };
        app.compacting = false;
        let completed = HistoryEvent::Compaction {
            id: pending.id.clone(),
            state: ActivityState::Completed,
            dropped: messages_dropped,
        };
        if pending.standalone.is_some() {
            if let Err(error) = app
                .session
                .record(completed.clone())
                .and_then(|()| app.commit_context(TurnStatus::Completed))
            {
                app.emit(
                    out,
                    AgentEvent::History(HistoryEvent::Compaction {
                        id: pending.id,
                        state: ActivityState::Failed,
                        dropped: 0,
                    }),
                );
                app.emit(out, AgentEvent::Status(String::new()));
                app.report_session_error(out, &error);
                drop(pending.standalone);
                return;
            }
            app.emit(out, AgentEvent::History(completed));
        } else {
            app.record_activity(out, completed);
        }
        drop(pending.standalone);
        report_context_budget(app, out);
        app.task_event(
            out,
            AgentEvent::ConversationCompacted {
                summary,
                messages_dropped,
            },
        );
        app.emit(out, AgentEvent::Status("🧠 context compacted".into()));
        if pending.auto_then_llm && !app.turn_cancel.is_cancelled() {
            app.needs_agent_executor = true;
        }
    }

    fn handle_llm_event(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        msg: LlmWorkerEvent,
    ) {
        match msg {
            LlmWorkerEvent::Delta(delta) => {
                if let Some(run) = &mut app.client_run {
                    run.sent.push_str(&delta);
                    app.emit(out, AgentEvent::TextDelta(delta));
                } else if !app.profile.is_hosted() && !app.show_thinking && app.llm_calling {
                    app.emit(out, AgentEvent::LocalPreview(delta));
                }
            }
            LlmWorkerEvent::ThinkingDelta(chunk) => {
                if !app.profile.is_hosted()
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

    pub fn poll(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        if app.interrupt_llm_loop_requested {
            self.interrupt(app, out);
        }
        self.poll_compaction(app, out);
        if !app.batch.is_empty() && app.ready_to_advance() {
            execute_batch(app, out, None);
        }
        if let Some(msg) = self.buffered_llm.take() {
            self.handle_llm_event(app, out, msg);
        }
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_llm_event(app, out, msg);
        }
        poll_shell_exec_result(app, out);
        poll_subagents(app, out);
    }

    /// 两种驱动在同一位置检查预算。最后一批工具必须全部收齐后才允许收尾。
    pub async fn advance(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        http: &reqwest::Client,
    ) -> Option<TurnStatus> {
        if self.compaction.is_some() {
            return None;
        }
        if !app.profile.is_hosted()
            && app.pending_manual_compact
            && can_update_context(app)
            && self.start_polled_compaction(app, out, true)
        {
            return None;
        }
        app.process_pending_operations(out).await;
        if !app.batch.is_empty() || !app.ready_to_advance() {
            return None;
        }
        if app.engine.steps >= MAX_TURN_REQUESTS {
            let status = TurnStatus::LimitReached;
            super::executor::stop_progress(app, out);
            if !app.profile.is_hosted() {
                app.finish_polled_turn(out, status, None);
                app.emit(out, AgentEvent::failed(status.interruption().unwrap()));
            }
            return Some(status);
        }
        if !app.profile.is_hosted()
            && should_auto_compact(app)
            && self.start_polled_compaction(app, out, false)
        {
            return None;
        }
        self.worker = spawn_llm_worker(app, out, &self.tx, http).await;
        None
    }

    /// 宿主先送出已有事件，再恢复工具分派。命中授权记忆也要让取消和模式变更有机会生效。
    async fn review_tools<R: super::approval::Reviewer>(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        ui: &mut R,
    ) -> Result<bool, R::Error> {
        if let Some(action) = app.client_run.as_mut().and_then(|run| run.pending.take()) {
            tokio::task::yield_now().await;
            super::executor::resume_batch(app, out, ui, action).await?;
        } else if app.pending_confirm.is_some() {
            super::executor::review_verification(app, out, ui).await?;
        } else if let Some((id, request)) = app.subagents.manager.next_review() {
            app.review_worker(ui, id, *request).await;
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    pub async fn shutdown(&mut self, app: &mut AgentState, out: &mut dyn EventSink) {
        if let Some(pending) = self.compaction.take() {
            pending.worker.abort();
            app.compacting = false;
            drop(pending.standalone);
        }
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
        if let Some(pending) = self.compaction.take() {
            pending.worker.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::agent::{
        executor::{ShellExecResult, emit_tool_result_event, handle_shell_exec_result},
        profile::HostProfile,
        provider::{Message, ToolCall},
    };
    use crate::session::{HistoryEvent, SessionManager};

    // 模拟模型已收到输入，不需要密钥或网络。每个用例独立持有真实的会话文件和写锁。
    fn polled_turn() -> AgentState {
        let root = std::env::temp_dir().join(format!("goldbot-turn-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let session = SessionManager::new(root.clone())
            .create(root, SessionSettings::defaults())
            .unwrap();
        let mut state =
            AgentState::for_session(session, Default::default(), HostProfile::default()).unwrap();
        state.turn_cancel = state
            .session
            .begin_edit(vec![HistoryEvent::user("检查")])
            .unwrap();
        state.messages.push(Message::user("检查"));
        state.running = true;
        state
    }

    #[test]
    fn committed_answer_keeps_followups_in_order_until_the_next_turn() {
        let mut app = polled_turn();
        let mut events = VecDeque::new();
        assert_eq!(
            app.enqueue_message(&mut events, "第一条".into()).unwrap(),
            1
        );
        assert_eq!(
            app.enqueue_message(&mut events, "第二条".into()).unwrap(),
            2
        );
        assert!(
            matches!(events.back(), Some(AgentEvent::QueueChanged(labels)) if labels == &["第一条", "第二条"])
        );
        process_llm_result(
            &mut app,
            &mut events,
            Ok((Message::assistant("本轮完成"), Default::default())),
        );
        assert!(
            matches!(events.back(), Some(AgentEvent::Final { summary }) if summary == "本轮完成")
        );
        assert!(!app.session.is_active() && app.running && !app.needs_agent_executor);
        assert_eq!(
            app.session.history().unwrap()[0].status,
            TurnStatus::Completed
        );
        assert_eq!(app.message_queue, ["第一条", "第二条"]);
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[test]
    fn skipping_one_command_continues_the_batch_but_new_instructions_stop_it() {
        use crate::agent::executor::resolve_command;
        use crate::types::{AssistMode, CommandReply};

        for revise in [false, true] {
            let mut app = polled_turn();
            let mut events = VecDeque::new();
            let mut runtime = AgentRuntime::new();
            app.change_mode(&mut events, AssistMode::Off);
            let mut response = Message::assistant("");
            response.tool_calls = vec![
                ToolCall::new("cmd", "shell", r#"{"command":"echo test > report.txt"}"#),
                ToolCall::new("tail", "plan", r#"{"content":"后续步骤"}"#),
            ];
            process_llm_result(&mut app, &mut events, Ok((response, Default::default())));
            runtime.poll(&mut app, &mut events);
            assert!(app.pending_confirm.is_some() && !app.batch.is_empty());
            assert!(app.messages.last().unwrap().tool_call_id.is_none());

            let decision = if revise {
                CommandReply::Revise("换个办法".into())
            } else {
                CommandReply::Skip
            };
            resolve_command(&mut app, &mut events, decision);
            runtime.poll(&mut app, &mut events);
            assert!(app.batch.is_empty() && app.needs_agent_executor);
            assert_eq!(app.engine.steps, 1);
            let ids: Vec<_> = app
                .messages
                .iter()
                .filter_map(|m| m.tool_call_id.as_deref())
                .collect();
            assert_eq!(ids, ["cmd", "tail"]);
            let shown = events
                .iter()
                .any(|event| matches!(event, AgentEvent::PlanText(_)));
            assert_eq!(shown, !revise);
            assert_eq!(
                app.messages.last().unwrap().content.contains("换个办法"),
                revise
            );
            assert!(!app.workspace.join("report.txt").exists());
            app.finish_turn(&mut events, TurnStatus::Completed).unwrap();
            fs::remove_dir_all(&app.workspace).unwrap();
        }
    }

    #[test]
    fn queued_text_cannot_answer_a_later_question() {
        let mut app = polled_turn();
        let mut events = VecDeque::new();
        app.enqueue_message(&mut events, "未发送的追问".into())
            .unwrap();
        let mut call = Message::assistant("");
        call.tool_calls.push(ToolCall::new(
            "ask",
            "question",
            r#"{"text":"继续吗？","options":["是","否"]}"#,
        ));
        process_llm_result(&mut app, &mut events, Ok((call, Default::default())));
        assert!(app.pending_question.is_some() && app.message_queue.is_empty());
        assert!(events.iter().any(|event| matches!(event,
            AgentEvent::Notice(text) if text.contains("未发送的追问"))));
        let history = app.session.history().unwrap();
        assert_eq!(history[0].status, TurnStatus::WaitingForAnswer);
        assert!(
            !serde_json::to_string(&history)
                .unwrap()
                .contains("未发送的追问")
        );
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[test]
    fn hosted_turns_require_the_driver_even_for_followups() {
        let mut app = polled_turn();
        app.profile = HostProfile::hosted("", "");
        let mut events = VecDeque::new();
        assert!(app.enqueue_message(&mut events, "排队".into()).is_err());
        assert!(app.submit_interjection(&mut events, "插话").is_err());
        app.finish_turn(&mut events, TurnStatus::Completed).unwrap();
        assert!(app.submit_interjection(&mut events, "另开一轮").is_err());
        assert!(!app.session.is_active() && app.message_queue.is_empty());
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[test]
    fn failed_save_never_publishes_success_or_starts_the_queue() {
        let mut app = polled_turn();
        let mut events = VecDeque::new();
        app.enqueue_message(&mut events, "未发送的追问".into())
            .unwrap();
        // 改动已取得租约时读到的版本，模拟提交时存储返回冲突。
        let file = app
            .workspace
            .join("sessions")
            .join(format!("{}.json", app.session.id()));
        let original = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{original} ")).unwrap();
        process_llm_result(
            &mut app,
            &mut events,
            Ok((Message::assistant("未保存的答案"), Default::default())),
        );
        assert!(!app.running && !app.needs_agent_executor && app.final_summary.is_none());
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Final { .. })));
        for expected in ["未保存的答案", "会话操作失败", "未发送的追问"] {
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, AgentEvent::Notice(text) if text.contains(expected)))
            );
        }
        assert!(app.message_queue.is_empty() && !app.session.is_active());
        assert!(app.session.history().unwrap().is_empty());
        assert_eq!(app.messages.len(), 1);
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[tokio::test]
    async fn limit_returns_all_unsent_followups_without_recording_them() {
        let mut app = polled_turn();
        let mut events = VecDeque::new();
        for text in ["追问一", "追问二"] {
            app.enqueue_message(&mut events, text.into()).unwrap();
        }
        app.engine.steps = MAX_TURN_REQUESTS;
        app.needs_agent_executor = true;
        let status = AgentRuntime::new()
            .advance(&mut app, &mut events, &reqwest::Client::new())
            .await;
        assert_eq!(status, Some(TurnStatus::LimitReached));
        assert!(app.message_queue.is_empty() && !app.running && !app.needs_agent_executor);
        let notices: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Notice(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            ["未发送的补充信息：追问一", "未发送的补充信息：追问二"]
        );
        let history = app.session.history().unwrap();
        assert_eq!(history[0].status, TurnStatus::LimitReached);
        assert!(!serde_json::to_string(&history).unwrap().contains("追问"));
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[test]
    fn interrupted_verification_does_not_consume_the_next_shell_result() {
        use crate::agent::verification::Verification;
        let mut app = polled_turn();
        let mut events = VecDeque::new();
        let mut runtime = AgentRuntime::new();
        fs::create_dir(app.workspace.join(".goldbot")).unwrap();
        fs::write(
            app.workspace.join(".goldbot/verify.toml"),
            "commands = ['cargo check']",
        )
        .unwrap();
        app.verification = Verification::new(&app.workspace);
        app.verification.record_paths(vec!["lib.rs".into()]);
        process_llm_result(
            &mut app,
            &mut events,
            Ok((Message::assistant("草稿"), Default::default())),
        );
        assert_eq!(app.pending_confirm.take().as_deref(), Some("cargo check"));
        let (tx, rx) = mpsc::unbounded_channel();
        app.shell_exec_rx = Some(rx);
        app.shell_task_running = true;
        app.enqueue_message(&mut events, "旧任务的追问".into())
            .unwrap();
        app.request_cancel();
        runtime.poll(&mut app, &mut events);
        assert!(app.session.is_active());
        tx.send(ShellExecResult::Command {
            result: Err("已中断".into()),
        })
        .unwrap();
        runtime.poll(&mut app, &mut events);
        assert!(!app.session.is_active() && !app.verification.is_running());
        assert!(app.message_queue.is_empty());

        app.turn_cancel = app.session.begin_edit(Vec::new()).unwrap();
        app.submit_interjection(&mut events, "继续").unwrap();
        let mut call = Message::assistant("");
        call.tool_calls.push(ToolCall::new(
            "ordinary",
            "shell",
            r#"{"command":"echo ok"}"#,
        ));
        app.messages.push(call);
        app.needs_agent_executor = false;
        handle_shell_exec_result(
            &mut app,
            &mut events,
            ShellExecResult::Command {
                result: Err("普通命令的回执".into()),
            },
        );
        let receipt = app.messages.last().unwrap();
        assert_eq!(receipt.tool_call_id.as_deref(), Some("ordinary"));
        assert!(receipt.content.contains("普通命令的回执") && app.needs_agent_executor);
        app.finish_turn(&mut events, TurnStatus::Completed).unwrap();
        fs::remove_dir_all(&app.workspace).unwrap();
    }

    #[derive(Default)]
    struct RecordingHost(Vec<session::HistoryEvent>);

    impl Reviewer for RecordingHost {
        type Error = session::SessionError;

        async fn choose(
            &mut self,
            _: session::HistoryEvent,
            _: &crate::agent::approval::Scope,
            _: Option<uuid::Uuid>,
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

    #[test]
    fn image_instructions_follow_the_input_channel_and_selected_model() {
        let root = std::env::temp_dir().join(format!("goldbot-images-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let manager = session::SessionManager::new(root.clone());
        for profile in [
            HostProfile::local("local-images", "local-text"),
            HostProfile::hosted("host-images", "host-text"),
            HostProfile::headless("text-only"),
        ] {
            let session = manager
                .draft(root.clone(), SessionSettings::defaults())
                .unwrap();
            let mut app = AgentState::for_session(session, Default::default(), profile).unwrap();
            for model in ["deepseek-flash", "deepseek-v4-pro"] {
                app.change_settings(&mut VecDeque::new(), |settings| {
                    settings.backend =
                        crate::agent::provider::LlmBackend::from_label("DeepSeek", model).unwrap();
                    Ok(())
                })
                .unwrap();
                let prompt = &app.messages[0].content;
                let images = app.backend.supports_images();
                let hint = profile.image_hint(images);
                assert!(prompt.contains(hint));
                if !profile.is_headless() {
                    assert!(!prompt.contains(profile.image_hint(!images)));
                }
            }
        }
        std::fs::remove_dir_all(root).unwrap();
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
            AgentState::for_session(session, Default::default(), HostProfile::hosted("", ""))
                .unwrap();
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
        let mut events = VecDeque::new();
        emit_tool_result_event(&mut state, &mut events, -1, rejection);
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
                None,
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
        let (_dir, mut app) = crate::agent::state::test_state();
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

    #[tokio::test]
    async fn interjection_discards_the_old_reply_but_keeps_the_request_budget() {
        let (_dir, mut state) = crate::agent::state::test_state();
        state.profile = HostProfile::hosted("", "");
        state.turn_cancel = state
            .session
            .begin_edit(vec![HistoryEvent::user("检查")])
            .unwrap();
        state.client_run = Some(ClientRun::default());
        state.engine.steps = MAX_TURN_REQUESTS - 2;
        let mut runtime = AgentRuntime::new();
        let old = runtime.tx.clone();
        runtime.buffered_llm = Some(LlmWorkerEvent::Done(Ok((
            Message::assistant("旧答复"),
            Default::default(),
        ))));
        let mut host = RecordingHost::default();
        let mut events = VecDeque::new();
        for (text, expected) in [("第一次补充", true), ("最后一次请求不能替换", false)]
        {
            state.llm_calling = true;
            let (accepted, reply) = oneshot::channel();
            let input = session::TurnInput::new(vec![HistoryEvent::user(text)]).unwrap();
            let request = Interjection { input, accepted };
            let applied = runtime
                .interject(&mut state, &mut events, &mut host, request)
                .await
                .unwrap();
            assert_eq!(applied, expected);
            assert_eq!(reply.await.unwrap().is_ok(), expected);
            assert_eq!(state.llm_calling, !expected);
            assert_eq!(state.engine.steps, MAX_TURN_REQUESTS - 1);
        }
        assert!(old.is_closed() && runtime.buffered_llm.is_none());
        assert!(matches!(host.0.as_slice(), [HistoryEvent::User { text }] if text == "第一次补充"));
        state
            .finish_turn(&mut events, TurnStatus::Cancelled)
            .unwrap();
    }

    #[test]
    fn terminal_preview_and_public_summary_remain_separate() {
        let mut runtime = AgentRuntime::new();
        let (_dir, mut app) = crate::agent::state::test_state();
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
        let (_dir, mut app) = crate::agent::state::test_state();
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
