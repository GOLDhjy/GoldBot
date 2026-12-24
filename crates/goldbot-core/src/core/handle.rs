//! 会话 Actor 与非阻塞控制句柄。
//! 所有对外异步通道均不依赖调用线程处于 Tokio 上下文，可直接被 GPUI 前台执行器 `.await`。

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::{
    events::{
        ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, ContextUsage, CoreEvent,
        McpStatusSummary, NoticeLevel, QuestionId, QuestionRequest, SessionSnapshot,
    },
    history::{HistoryItem, ToolCallRecord, ToolStatus, TurnHistory, parse_tool_call},
    policy::HostBridges,
};
use crate::{
    agent::{
        approval::{Choice, Reviewer, Scope},
        events::EventSink,
        runtime::{AgentRuntime, Host},
        state::AgentState,
    },
    session::{self, HistoryEvent, Session, SessionError, Turn, TurnInput, TurnStatus},
    tools::{file_edits::FileHost, terminal::Terminal},
    types::{AgentEvent, AssistMode, Question, QuestionReply, SessionSettings},
};

/// 宿主消费核心事件的接收端。支持异步等待与单帧批量 `try_recv` 合并。
pub struct EventReceiver {
    rx: mpsc::UnboundedReceiver<CoreEvent>,
}

impl EventReceiver {
    pub(super) fn new(rx: mpsc::UnboundedReceiver<CoreEvent>) -> Self {
        Self { rx }
    }

    /// 异步接收下一条事件；在 GPUI 等非 Tokio 执行器上亦可直接 `.await`。
    pub async fn recv(&mut self) -> Option<CoreEvent> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> std::result::Result<CoreEvent, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn close(&mut self) {
        self.rx.close();
    }
}

enum SessionCommand {
    SubmitTurn {
        input: TurnInput,
        ack: oneshot::Sender<session::Result<()>>,
    },
    SetUseMemory {
        enabled: bool,
        reply: oneshot::Sender<session::Result<()>>,
    },
    Compact {
        reply: oneshot::Sender<session::Result<Option<(String, usize)>>>,
    },
    ClearContext {
        reply: oneshot::Sender<session::Result<()>>,
    },
    UndoPreview {
        reply: oneshot::Sender<session::Result<Vec<(PathBuf, bool)>>>,
    },
    Undo {
        reply: oneshot::Sender<anyhow::Result<String>>,
    },
    ApplyMcp {
        registry: crate::tools::mcp::McpRegistry,
        warnings: Vec<String>,
    },
    Close {
        reply: oneshot::Sender<session::Result<()>>,
    },
}

struct TurnControl {
    id: String,
    cwd: PathBuf,
    session: Session,
    runtime: tokio::runtime::Handle,
    snapshot: watch::Sender<SessionSnapshot>,
    events_tx: mpsc::UnboundedSender<CoreEvent>,
    running: AtomicBool,
    closed: AtomicBool,
    active_cancel: Mutex<Option<watch::Sender<()>>>,
    pending_approvals: Mutex<HashMap<ApprovalId, oneshot::Sender<ApprovalDecision>>>,
    pending_questions: Mutex<HashMap<QuestionId, oneshot::Sender<QuestionReply>>>,
    followup_queue: Mutex<VecDeque<String>>,
}

impl TurnControl {
    fn emit(&self, event: CoreEvent) {
        let _ = self.events_tx.send(event);
    }

    fn update_snapshot(&self, edit: impl FnOnce(&mut SessionSnapshot)) {
        self.snapshot.send_modify(edit);
    }

    fn cancel_active(&self) {
        if let Ok(guard) = self.active_cancel.lock()
            && let Some(tx) = guard.as_ref()
        {
            tx.send_replace(());
        }
    }

    fn register_cancel(&self) -> watch::Receiver<()> {
        let (tx, rx) = watch::channel(());
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(tx);
        }
        rx
    }

    fn clear_cancel(&self) {
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = None;
        }
    }

    fn pop_followup(&self) -> Option<String> {
        let mut queue = self.followup_queue.lock().ok()?;
        let next = queue.pop_front()?;
        let remaining: Vec<String> = queue.iter().cloned().collect();
        drop(queue);
        self.update_snapshot(|s| s.queued_messages = remaining.clone());
        self.emit(CoreEvent::QueueChanged(remaining));
        Some(next)
    }

    fn drain_followups(&self) {
        let Ok(mut queue) = self.followup_queue.lock() else {
            return;
        };
        if queue.is_empty() {
            return;
        }
        let unsent: Vec<String> = queue.drain(..).collect();
        drop(queue);
        self.update_snapshot(|s| s.queued_messages.clear());
        self.emit(CoreEvent::QueuedMessagesReturned(unsent));
        self.emit(CoreEvent::QueueChanged(Vec::new()));
    }
}

/// 可 `Clone`、跨线程安全、全非阻塞的会话控制句柄。
#[derive(Clone)]
pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    control: Arc<TurnControl>,
}

impl SessionHandle {
    pub fn id(&self) -> &str {
        &self.control.id
    }

    pub fn cwd(&self) -> &Path {
        &self.control.cwd
    }

    /// 零锁读取当前会话快照，适合 UI 随时渲染状态栏或工具栏。
    pub fn snapshot(&self) -> SessionSnapshot {
        self.control.snapshot.borrow().clone()
    }

    pub fn subscribe_snapshot(&self) -> watch::Receiver<SessionSnapshot> {
        self.control.snapshot.subscribe()
    }

    /// 立即请求取消当前轮次（非阻塞）。
    pub fn cancel_turn(&self) {
        self.control.cancel_active();
    }

    pub async fn history(&self) -> session::Result<Vec<TurnHistory>> {
        let session = self.control.session.clone();
        self.control
            .runtime
            .spawn_blocking(move || Ok(session.history()?.iter().map(TurnHistory::from).collect()))
            .await
            .map_err(|_| SessionError::Storage)?
    }

    pub async fn raw_history(&self) -> session::Result<Vec<Turn>> {
        let session = self.control.session.clone();
        self.control
            .runtime
            .spawn_blocking(move || session.history())
            .await
            .map_err(|_| SessionError::Storage)?
    }

    /// 提交一轮已校验的输入。校验通过并接受后立即返回 `Ok(())`，过程与结果通过 `EventReceiver` 推送。
    pub async fn submit_turn(&self, input: TurnInput) -> session::Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if self
            .control
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(SessionError::Busy);
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::SubmitTurn { input, ack: ack_tx })
            .is_err()
        {
            self.control.running.store(false, Ordering::Release);
            return Err(SessionError::NotFound);
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.control.running.store(false, Ordering::Release);
                Err(error)
            }
            Err(_) => {
                self.control.running.store(false, Ordering::Release);
                Err(SessionError::NotFound)
            }
        }
    }

    pub async fn submit_text(&self, text: impl Into<String>) -> session::Result<()> {
        let input = TurnInput::new(vec![HistoryEvent::user(text.into())])?;
        self.submit_turn(input).await
    }

    /// 在任务运行期间排队追问；当前轮次成功提交 `Completed` 后自动继续执行。
    pub fn enqueue_followup(&self, text: impl Into<String>) -> session::Result<usize> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if !self.control.running.load(Ordering::Acquire) {
            return Err(SessionError::Busy);
        }
        let text = text.into();
        if text.trim().is_empty() {
            return Err(SessionError::Invalid("请输入追问内容"));
        }
        let mut queue = self
            .control
            .followup_queue
            .lock()
            .map_err(|_| SessionError::Storage)?;
        queue.push_back(text);
        let list: Vec<String> = queue.iter().cloned().collect();
        let len = list.len();
        drop(queue);
        self.control
            .update_snapshot(|s| s.queued_messages = list.clone());
        self.control.emit(CoreEvent::QueueChanged(list));
        Ok(len)
    }

    /// 响应 `CoreEvent::ApprovalRequested`，轮次执行期间亦可随时无阻塞调用。
    pub fn respond_approval(
        &self,
        id: ApprovalId,
        decision: ApprovalDecision,
    ) -> session::Result<()> {
        let sender = self
            .control
            .pending_approvals
            .lock()
            .map_err(|_| SessionError::Storage)?
            .remove(&id)
            .ok_or(SessionError::NotFound)?;
        sender.send(decision).map_err(|_| SessionError::NotFound)
    }

    /// 响应 `CoreEvent::QuestionRequested`，轮次执行期间亦可随时无阻塞调用。
    pub fn respond_question(&self, id: QuestionId, reply: QuestionReply) -> session::Result<()> {
        let sender = self
            .control
            .pending_questions
            .lock()
            .map_err(|_| SessionError::Storage)?
            .remove(&id)
            .ok_or(SessionError::NotFound)?;
        sender.send(reply).map_err(|_| SessionError::NotFound)
    }

    pub async fn set_mode(&self, mode: AssistMode) -> session::Result<SessionSettings> {
        self.change_settings(move |settings| {
            settings.mode = mode;
            Ok(())
        })
        .await
    }

    pub async fn set_model(&self, model_id: impl Into<String>) -> session::Result<SessionSettings> {
        let model_id = model_id.into();
        self.change_settings(move |settings| settings.set("model", &model_id))
            .await
    }

    pub async fn set_thought_level(
        &self,
        level: impl Into<String>,
    ) -> session::Result<SessionSettings> {
        let level = level.into();
        self.change_settings(move |settings| settings.set("thought_level", &level))
            .await
    }

    async fn change_settings(
        &self,
        edit: impl FnOnce(&mut SessionSettings) -> session::Result<()> + Send + 'static,
    ) -> session::Result<SessionSettings> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let session = self.control.session.clone();
        let updated = self
            .control
            .runtime
            .spawn_blocking(move || session.change(edit))
            .await
            .map_err(|_| SessionError::Storage)??;
        self.control.update_snapshot(|s| {
            s.supports_images = updated.backend.supports_images();
            s.settings = updated.clone();
        });
        self.control
            .emit(CoreEvent::SettingsChanged(updated.clone()));
        Ok(updated)
    }

    pub async fn set_title(&self, title: impl Into<String>) -> session::Result<String> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let title = title.into();
        let session = self.control.session.clone();
        let saved = self
            .control
            .runtime
            .spawn_blocking(move || session.set_title(&title))
            .await
            .map_err(|_| SessionError::Storage)??;
        self.control
            .update_snapshot(|s| s.title = Some(saved.clone()));
        self.control.emit(CoreEvent::TitleChanged(saved.clone()));
        Ok(saved)
    }

    pub async fn set_use_memory(&self, enabled: bool) -> session::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SetUseMemory { enabled, reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn compact(&self) -> session::Result<Option<(String, usize)>> {
        if self.control.running.load(Ordering::Acquire) {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::Compact { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn clear_context(&self) -> session::Result<()> {
        if self.control.running.load(Ordering::Acquire) {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ClearContext { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn undo_preview(&self) -> session::Result<Vec<(PathBuf, bool)>> {
        if self.control.running.load(Ordering::Acquire) {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::UndoPreview { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn undo(&self) -> anyhow::Result<String> {
        if self.control.running.load(Ordering::Acquire) {
            return Err(SessionError::Busy.into());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::Undo { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    /// 优雅关闭会话：取消进行中轮次、等待回收子任务与工具，再提交并释放会话文件锁。
    pub async fn close(&self) -> session::Result<()> {
        if self.control.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.control.cancel_active();
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::Close { reply: tx })
            .is_err()
        {
            return Ok(());
        }
        rx.await.unwrap_or(Ok(()))
    }
}

pub(super) fn spawn_session_actor(
    runtime: tokio::runtime::Handle,
    state: AgentState,
    http: reqwest::Client,
    bridges: HostBridges,
    discover_local_mcp: bool,
) -> (SessionHandle, SessionSnapshot, EventReceiver) {
    let info = state.session.info().ok();
    let settings = state.session.settings();
    let snapshot = SessionSnapshot {
        id: state.session.id().to_owned(),
        cwd: state.workspace.clone(),
        title: info.and_then(|i| i.title),
        supports_images: settings.backend.supports_images(),
        settings,
        running: false,
        use_memory: state.use_memory,
        pending_question: state.pending_question.clone(),
        queued_messages: Vec::new(),
        context_usage: None,
        skills: state.skills.iter().map(|s| s.name.clone()).collect(),
        mcp_status: state.mcp_registry.startup_status().into(),
    };
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (snap_tx, _) = watch::channel(snapshot.clone());
    let control = Arc::new(TurnControl {
        id: snapshot.id.clone(),
        cwd: snapshot.cwd.clone(),
        session: state.session.clone(),
        runtime: runtime.clone(),
        snapshot: snap_tx,
        events_tx,
        running: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        active_cancel: Mutex::new(None),
        pending_approvals: Mutex::new(HashMap::new()),
        pending_questions: Mutex::new(HashMap::new()),
        followup_queue: Mutex::new(VecDeque::new()),
    });

    if discover_local_mcp && state.mcp_registry.has_servers() {
        let registry = state.mcp_registry.clone();
        let tx = cmd_tx.clone();
        runtime.spawn_blocking(move || {
            let (discovered, warnings) = registry.run_discovery();
            let _ = tx.send(SessionCommand::ApplyMcp {
                registry: discovered,
                warnings,
            });
        });
    }

    let actor = SessionActor {
        state,
        http,
        bridges,
        control: Arc::clone(&control),
        cmd_rx,
    };
    runtime.spawn(actor.run());

    (
        SessionHandle { cmd_tx, control },
        snapshot,
        EventReceiver::new(events_rx),
    )
}

struct SessionActor {
    state: AgentState,
    http: reqwest::Client,
    bridges: HostBridges,
    control: Arc<TurnControl>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
}

impl SessionActor {
    async fn run(mut self) {
        while let Some(cmd) = self.cmd_rx.recv().await {
            match cmd {
                SessionCommand::SubmitTurn { input, ack } => {
                    self.handle_submit(input, ack).await;
                }
                SessionCommand::SetUseMemory { enabled, reply } => {
                    self.state.set_use_memory(enabled);
                    self.control.update_snapshot(|s| s.use_memory = enabled);
                    let _ = reply.send(Ok(()));
                }
                SessionCommand::Compact { reply } => {
                    let mut sink = ActorSink::new(&self.control);
                    let res = self.state.compact(&mut sink).await;
                    self.sync_snapshot();
                    let _ = reply.send(res);
                }
                SessionCommand::ClearContext { reply } => {
                    let res = self.state.clear_context();
                    self.sync_snapshot();
                    let _ = reply.send(res);
                }
                SessionCommand::UndoPreview { reply } => {
                    let _ = reply.send(self.state.undo_preview());
                }
                SessionCommand::Undo { reply } => {
                    let mut sink = ActorSink::new(&self.control);
                    let res = self.state.undo(&mut sink);
                    self.sync_snapshot();
                    let _ = reply.send(res);
                }
                SessionCommand::ApplyMcp { registry, warnings } => {
                    self.state.mcp_registry = registry;
                    self.state.rebuild_system_message();
                    let status: McpStatusSummary = self.state.mcp_registry.startup_status().into();
                    self.control
                        .update_snapshot(|s| s.mcp_status = status.clone());
                    self.control.emit(CoreEvent::McpStatusChanged(status));
                    for message in warnings {
                        self.control.emit(CoreEvent::Notice {
                            level: NoticeLevel::Warning,
                            message,
                        });
                    }
                }
                SessionCommand::Close { reply } => {
                    self.control.drain_followups();
                    let res = self.state.session.close();
                    let _ = reply.send(res);
                    return;
                }
            }
        }
        self.control.drain_followups();
        let _ = self.state.session.close();
    }

    async fn handle_submit(&mut self, input: TurnInput, ack: oneshot::Sender<session::Result<()>>) {
        if let Err(error) = self.preflight_turn() {
            self.control.running.store(false, Ordering::Release);
            let _ = ack.send(Err(error));
            return;
        }
        let _ = ack.send(Ok(()));
        let mut next_input = Some(input);
        while let Some(current) = next_input.take() {
            let status = self.execute_turn(current).await;
            if status == TurnStatus::Completed && !self.control.closed.load(Ordering::Acquire) {
                if let Some(followup) = self.control.pop_followup() {
                    match TurnInput::new(vec![HistoryEvent::user(followup.clone())]) {
                        Ok(prepared) => next_input = Some(prepared),
                        Err(error) => {
                            self.control.emit(CoreEvent::Notice {
                                level: NoticeLevel::Warning,
                                message: format!("排队追问无效，{error}"),
                            });
                            self.control.drain_followups();
                        }
                    }
                }
            } else {
                self.control.drain_followups();
            }
        }
        self.control.running.store(false, Ordering::Release);
        self.sync_snapshot();
    }

    fn preflight_turn(&self) -> session::Result<()> {
        self.state.session.settings().check_ready()?;
        self.state.session.check_idle()?;
        Ok(())
    }

    async fn execute_turn(&mut self, input: TurnInput) -> TurnStatus {
        self.control.update_snapshot(|s| s.running = true);
        self.control.emit(CoreEvent::TurnStarted);
        let mut cancel_rx = self.control.register_cancel();
        let mut host = ActorHost {
            control: Arc::clone(&self.control),
            bridges: self.bridges.clone(),
        };
        let cancelled = async move {
            let _ = cancel_rx.changed().await;
        };
        let status =
            match AgentRuntime::run_turn(&mut self.state, input, &mut host, &self.http, cancelled)
                .await
            {
                Ok(status) => status,
                Err(error) => {
                    self.control.emit(CoreEvent::Failed(error.to_string()));
                    TurnStatus::Failed
                }
            };
        self.control.clear_cancel();
        self.sync_snapshot();
        self.control.emit(CoreEvent::TurnFinished { status });
        status
    }

    fn sync_snapshot(&self) {
        let info = self.state.session.info().ok();
        let settings = self.state.session.settings();
        let running = self.control.running.load(Ordering::Acquire);
        self.control.update_snapshot(|s| {
            if let Some(title) = info.and_then(|i| i.title) {
                s.title = Some(title);
            }
            s.supports_images = settings.backend.supports_images();
            s.settings = settings;
            s.running = running;
            s.use_memory = self.state.use_memory;
            s.pending_question = self.state.pending_question.clone();
        });
    }
}

struct ActorSink<'a> {
    control: &'a Arc<TurnControl>,
}

impl<'a> ActorSink<'a> {
    fn new(control: &'a Arc<TurnControl>) -> Self {
        Self { control }
    }
}

impl EventSink for ActorSink<'_> {
    fn on_event(&mut self, _state: &AgentState, event: AgentEvent) {
        forward_agent_event(self.control, event);
    }
}

struct ActorHost {
    control: Arc<TurnControl>,
    bridges: HostBridges,
}

struct PendingApprovalGuard {
    control: Arc<TurnControl>,
    id: ApprovalId,
    active: bool,
}

impl Drop for PendingApprovalGuard {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut map) = self.control.pending_approvals.lock() {
                map.remove(&self.id);
            }
            self.control
                .emit(CoreEvent::ApprovalCancelled { id: self.id });
        }
    }
}

struct PendingQuestionGuard {
    control: Arc<TurnControl>,
    id: QuestionId,
    active: bool,
}

impl Drop for PendingQuestionGuard {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut map) = self.control.pending_questions.lock() {
                map.remove(&self.id);
            }
            self.control
                .emit(CoreEvent::QuestionCancelled { id: self.id });
        }
    }
}

impl Reviewer for ActorHost {
    type Error = SessionError;

    async fn choose(&mut self, event: HistoryEvent, scope: &Scope, worker: Option<Uuid>) -> Choice {
        let id = ApprovalId(Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.control.pending_approvals.lock() {
            map.insert(id, tx);
        } else {
            return Choice::RejectOnce;
        }
        let mut guard = PendingApprovalGuard {
            control: Arc::clone(&self.control),
            id,
            active: true,
        };
        let tool_call = match &event {
            HistoryEvent::Tool { id, title, extra } => parse_tool_call(id, title, extra),
            _ => ToolCallRecord {
                id: Uuid::new_v4().to_string(),
                name: None,
                title: "工具调用".into(),
                status: ToolStatus::Pending,
                category: None,
                input: None,
                locations: Vec::new(),
                outputs: Vec::new(),
            },
        };
        let request = ApprovalRequest {
            id,
            kind: ApprovalKind::from_scope(scope),
            tool_call,
            worker_id: worker,
        };
        if self
            .control
            .events_tx
            .send(CoreEvent::ApprovalRequested(request))
            .is_err()
        {
            return Choice::RejectOnce;
        }
        match rx.await {
            Ok(decision) => {
                guard.active = false;
                decision.into()
            }
            Err(_) => {
                guard.active = false;
                Choice::RejectOnce
            }
        }
    }

    fn present_event(&mut self, event: AgentEvent) -> session::Result<()> {
        forward_agent_event(&self.control, event);
        Ok(())
    }

    fn terminal(&self, id: &str, worker: Option<Uuid>) -> Option<Terminal> {
        self.bridges
            .terminal
            .as_ref()
            .and_then(|factory| factory(id, worker))
    }
}

impl Host for ActorHost {
    fn files(&self) -> FileHost {
        self.bridges.fs.clone().unwrap_or_default()
    }

    async fn ask(&mut self, question: &Question) -> QuestionReply {
        let id = QuestionId(Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.control.pending_questions.lock() {
            map.insert(id, tx);
        } else {
            return QuestionReply::AwaitText;
        }
        let mut guard = PendingQuestionGuard {
            control: Arc::clone(&self.control),
            id,
            active: true,
        };
        let request = QuestionRequest {
            id,
            question: question.clone(),
        };
        if self
            .control
            .events_tx
            .send(CoreEvent::QuestionRequested(request))
            .is_err()
        {
            return QuestionReply::AwaitText;
        }
        match rx.await {
            Ok(reply) => {
                guard.active = false;
                reply
            }
            Err(_) => {
                guard.active = false;
                QuestionReply::Cancelled
            }
        }
    }
}

fn forward_agent_event(control: &Arc<TurnControl>, event: AgentEvent) {
    match event {
        AgentEvent::History(item) => {
            control.emit(CoreEvent::HistoryAppended(HistoryItem::from_event(&item)))
        }
        AgentEvent::TextDelta(text) => control.emit(CoreEvent::TextDelta(text)),
        AgentEvent::ThoughtSummary(text) => control.emit(CoreEvent::ThoughtSummary(text)),
        AgentEvent::ShellOutput { id, text } => control.emit(CoreEvent::ShellOutput { id, text }),
        AgentEvent::WorkerProgress(text) => control.emit(CoreEvent::WorkerProgress(text)),
        AgentEvent::Usage {
            used,
            size,
            left,
            compact,
        } => {
            let usage = ContextUsage {
                used,
                size,
                left,
                should_compact: compact,
            };
            control.update_snapshot(|s| s.context_usage = Some(usage));
            control.emit(CoreEvent::ContextUsage(usage));
        }
        AgentEvent::ModeChanged(_) => {
            let settings = control.session.settings();
            control.update_snapshot(|s| {
                s.supports_images = settings.backend.supports_images();
                s.settings = settings.clone();
            });
            control.emit(CoreEvent::SettingsChanged(settings));
        }
        AgentEvent::Notice(message) => control.emit(CoreEvent::Notice {
            level: NoticeLevel::Info,
            message,
        }),
        AgentEvent::Failed(message) => control.emit(CoreEvent::Failed(message)),
        _ => {}
    }
}
