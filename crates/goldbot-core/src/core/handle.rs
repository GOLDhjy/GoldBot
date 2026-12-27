//! 会话 Actor 与非阻塞控制句柄。
//! 所有对外异步通道均不依赖调用线程处于 Tokio 上下文，可直接被 GPUI 前台执行器 `.await`。

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::{
    SessionRemoval,
    events::{
        ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, ContextUsage, CoreEvent,
        McpConsentId, McpConsentRequest, McpStatusSummary, NoticeKind, NoticeLevel, QuestionId,
        QuestionRequest, SessionSnapshot,
    },
    history::{HistoryItem, ToolCallRecord, ToolStatus, TurnHistory, parse_tool_call},
    policy::HostBridges,
};
use crate::{
    agent::{
        approval::{Choice, Reviewer, Scope},
        events::EventSink,
        runtime::{AgentRuntime, Host, Interjection},
        state::AgentState,
    },
    session::{self, HistoryEvent, Session, SessionError, Turn, TurnInput, TurnStatus},
    tools::{
        file_edits::FileHost,
        mcp::{ProjectMcpBundle, trust_project_mcp},
        terminal::Terminal,
    },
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

pub(super) enum SessionCommand {
    SubmitTurn {
        input: TurnInput,
        cancel_rx: watch::Receiver<()>,
        ack: oneshot::Sender<session::Result<()>>,
    },
    SyncSettings,
    RefreshCredentials,
    SetUseMemory {
        enabled: bool,
    },
    ToggleThinking {
        reply: oneshot::Sender<session::Result<SessionSettings>>,
    },
    MergeProjectMcp(ProjectMcpBundle),
    Compact {
        cancel_rx: watch::Receiver<()>,
        reply: oneshot::Sender<session::Result<Option<(String, usize)>>>,
    },
    ClearContext {
        reply: oneshot::Sender<session::Result<()>>,
    },
    UndoPreview {
        reply: oneshot::Sender<session::Result<Vec<(PathBuf, bool)>>>,
    },
    Undo {
        reply: oneshot::Sender<session::Result<String>>,
    },
    Close {
        reply: oneshot::Sender<session::Result<()>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveWork {
    Idle,
    Turn,
    Compacting,
}

struct RunState {
    active: ActiveWork,
    cancel: Option<watch::Sender<()>>,
    interjections: Option<mpsc::Sender<Interjection>>,
    followups: VecDeque<String>,
}

struct TurnControl {
    id: String,
    cwd: PathBuf,
    session: Session,
    runtime: tokio::runtime::Handle,
    snapshot: watch::Sender<SessionSnapshot>,
    events_tx: mpsc::UnboundedSender<CoreEvent>,
    closed: AtomicBool,
    use_memory: AtomicBool,
    non_interactive: bool,
    run: Mutex<RunState>,
    pending_approvals: Mutex<HashMap<ApprovalId, oneshot::Sender<ApprovalDecision>>>,
    pending_questions: Mutex<HashMap<QuestionId, oneshot::Sender<QuestionReply>>>,
    pending_mcp_consents: Mutex<HashMap<McpConsentId, ProjectMcpBundle>>,
}

impl TurnControl {
    fn emit(&self, event: CoreEvent) {
        let _ = self.events_tx.send(event);
    }

    fn update_snapshot(&self, edit: impl FnOnce(&mut SessionSnapshot)) {
        self.snapshot.send_modify(edit);
    }

    fn is_running(&self) -> bool {
        self.run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            != ActiveWork::Idle
    }

    fn cancel_active(&self) {
        let guard = self
            .run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.cancel.as_ref() {
            tx.send_replace(());
        }
    }

    fn begin_shutdown(
        &self,
        tx: &mpsc::UnboundedSender<SessionCommand>,
    ) -> Option<oneshot::Receiver<session::Result<()>>> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return None;
        }
        self.cancel_active();
        let (reply, rx) = oneshot::channel();
        tx.send(SessionCommand::Close { reply }).ok()?;
        Some(rx)
    }

    /// 归档和删除都要通过活动会话校验版本。写入失败时保留句柄，供用户继续操作。
    async fn remove(
        &self,
        action: SessionRemoval,
        tx: &mpsc::UnboundedSender<SessionCommand>,
    ) -> session::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if self.is_running() {
            return Err(SessionError::Busy);
        }
        let session = self.session.clone();
        self.runtime
            .spawn_blocking(move || match action {
                SessionRemoval::Archive => session.archive(),
                SessionRemoval::Delete => session.delete(),
            })
            .await
            .map_err(super::map_join_error)??;
        if let Some(rx) = self.begin_shutdown(tx) {
            let _ = rx.await;
        }
        Ok(())
    }

    fn drain_followups(&self) {
        let unsent: Vec<String> = {
            let mut state = self
                .run
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.followups.is_empty() {
                return;
            }
            state.followups.drain(..).collect()
        };
        self.update_snapshot(|s| s.queued_messages.clear());
        self.emit(CoreEvent::QueuedMessagesReturned(unsent));
        self.emit(CoreEvent::QueueChanged(Vec::new()));
    }
}

/// 供 `CoreEngine` 跟踪同进程活动会话的弱引用句柄，不延长 `SessionActor` 生命周期。
#[derive(Clone)]
pub(super) struct ActorRef {
    cmd_tx: mpsc::WeakUnboundedSender<SessionCommand>,
    control: Weak<TurnControl>,
}

impl ActorRef {
    pub(super) fn same_actor(&self, other: &Self) -> bool {
        self.control.ptr_eq(&other.control)
    }

    pub(super) fn is_alive(&self) -> bool {
        let Some(control) = self.control.upgrade() else {
            return false;
        };
        if control.closed.load(Ordering::Acquire) {
            return false;
        }
        self.cmd_tx.upgrade().is_some_and(|tx| !tx.is_closed())
    }

    pub(super) fn notify_credentials_refreshed(&self) -> bool {
        if !self.is_alive() {
            return false;
        }
        let Some(tx) = self.cmd_tx.upgrade() else {
            return false;
        };
        tx.send(SessionCommand::RefreshCredentials).is_ok()
    }

    pub(super) fn begin_shutdown(&self) -> Option<oneshot::Receiver<session::Result<()>>> {
        self.control
            .upgrade()?
            .begin_shutdown(&self.cmd_tx.upgrade()?)
    }

    /// 若会话仍在同进程打开，则经活动 `Session` 改名以同步修订号与快照，避免标签页 `Stale`。
    pub(super) async fn rename(&self, title: String) -> Option<session::Result<String>> {
        let control = self.control.upgrade()?;
        if control.closed.load(Ordering::Acquire)
            || self.cmd_tx.upgrade().is_none_or(|tx| tx.is_closed())
        {
            return None;
        }
        let session = control.session.clone();
        let saved = match control
            .runtime
            .spawn_blocking(move || session.set_title(&title))
            .await
            .map_err(super::map_join_error)
        {
            Ok(Ok(saved)) => saved,
            Ok(Err(err)) => return Some(Err(err)),
            Err(err) => return Some(Err(err)),
        };
        control.update_snapshot(|s| s.title = Some(saved.clone()));
        control.emit(CoreEvent::TitleChanged(saved.clone()));
        Some(Ok(saved))
    }

    pub(super) async fn remove(&self, action: SessionRemoval) -> Option<session::Result<()>> {
        let control = self.control.upgrade()?;
        let tx = self.cmd_tx.upgrade()?;
        if control.closed.load(Ordering::Acquire) || tx.is_closed() {
            return None;
        }
        Some(control.remove(action, &tx).await)
    }
}

/// 最后一个 `SessionHandle` 释放时自动取消活动轮次，确保 Actor 尽快退出并释放 `.lock`。
struct HandleLifetime {
    control: Arc<TurnControl>,
}

impl Drop for HandleLifetime {
    fn drop(&mut self) {
        self.control.closed.store(true, Ordering::Release);
        self.control.cancel_active();
    }
}

/// 可 `Clone`、跨线程安全、全非阻塞的会话控制句柄。
#[derive(Clone)]
pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    control: Arc<TurnControl>,
    _lifetime: Arc<HandleLifetime>,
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
            .map_err(super::map_join_error)?
    }

    pub async fn raw_history(&self) -> session::Result<Vec<Turn>> {
        let session = self.control.session.clone();
        self.control
            .runtime
            .spawn_blocking(move || session.history())
            .await
            .map_err(super::map_join_error)?
    }

    /// 提交一轮已校验的输入。校验通过并接受后立即返回 `Ok(())`，过程与结果通过 `EventReceiver` 推送。
    pub async fn submit_turn(&self, input: TurnInput) -> session::Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let cancel_rx = {
            let mut state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
            if state.active != ActiveWork::Idle {
                return Err(SessionError::Busy);
            }
            let (cancel_tx, cancel_rx) = watch::channel(());
            state.active = ActiveWork::Turn;
            state.cancel = Some(cancel_tx);
            cancel_rx
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::SubmitTurn {
                input,
                cancel_rx,
                ack: ack_tx,
            })
            .is_err()
        {
            self.reset_run_state();
            return Err(SessionError::NotFound);
        }
        match ack_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.reset_run_state();
                Err(error)
            }
            Err(_) => {
                self.reset_run_state();
                Err(SessionError::NotFound)
            }
        }
    }

    fn reset_run_state(&self) {
        let mut state = self
            .control
            .run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active = ActiveWork::Idle;
        state.cancel = None;
    }

    pub async fn submit_text(&self, text: impl Into<String>) -> session::Result<()> {
        let input = TurnInput::new(vec![HistoryEvent::user(text.into())])?;
        self.submit_turn(input).await
    }

    /// 向当前轮次发送纯文本消息。
    pub async fn interject(&self, text: impl Into<String>) -> session::Result<()> {
        let input = TurnInput::new(vec![HistoryEvent::user(text.into())])?;
        self.interject_input(input).await
    }

    /// 向当前轮次发送已校验的输入。工具执行或审批期间等待安全点，轮次先结束则返回错误。
    /// 等待回执的同时仍需消费事件，以便响应审批和提问。
    pub async fn interject_input(&self, input: TurnInput) -> session::Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        if input.is_blank() {
            return Err(SessionError::Invalid("请输入补充信息"));
        }
        let (accepted, reply) = oneshot::channel();
        {
            let state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
            let sender = state.interjections.as_ref().ok_or(SessionError::Busy)?;
            sender
                .try_send(Interjection { input, accepted })
                .map_err(|_| SessionError::Busy)?;
        }
        reply
            .await
            .map_err(|_| SessionError::Invalid("当前轮次已结束，补充信息未发送"))?
    }

    /// 在任务运行期间排队追问；当前轮次成功提交 `Completed` 后自动继续执行。
    /// 独立压缩期间不允许排队追问（避免压缩结束后队列孤立滞留）。
    pub fn enqueue_followup(&self, text: impl Into<String>) -> session::Result<usize> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let text = text.into();
        if text.trim().is_empty() {
            return Err(SessionError::Invalid("请输入追问内容"));
        }
        let list = {
            let mut state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
            if state.active != ActiveWork::Turn {
                return Err(SessionError::Busy);
            }
            state.followups.push_back(text);
            state.followups.iter().cloned().collect::<Vec<_>>()
        };
        let len = list.len();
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

    /// 响应 `CoreEvent::McpConsentRequested`，确认是否信任并启动项目仓库内的 MCP 服务。
    /// 若 `remember` 为真，会先完成信任指纹落盘再通知 Actor 合并发现，避免立即重开会话读不到信任记录。
    pub async fn respond_mcp_consent(
        &self,
        id: McpConsentId,
        approved: bool,
        remember: bool,
    ) -> session::Result<()> {
        let bundle = self
            .control
            .pending_mcp_consents
            .lock()
            .map_err(|_| SessionError::Storage)?
            .remove(&id)
            .ok_or(SessionError::NotFound)?;
        if !approved {
            return Ok(());
        }
        if remember {
            let data_dir = self.control.session.manager.data_dir().to_path_buf();
            let workspace = bundle.workspace.clone();
            let fingerprint = bundle.fingerprint.clone();
            self.control
                .runtime
                .spawn_blocking(move || trust_project_mcp(&data_dir, &workspace, &fingerprint))
                .await
                .map_err(super::map_join_error)?
                .map_err(|_| SessionError::Storage)?;
        }
        self.cmd_tx
            .send(SessionCommand::MergeProjectMcp(bundle))
            .map_err(|_| SessionError::NotFound)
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

    /// 切换到目录中的任意模型（允许尚未配置 API Key，后续由宿主提示补录）并可选同步思考等级。
    pub async fn select_catalog_model(
        &self,
        model_id: impl Into<String>,
        thought_level: Option<String>,
    ) -> session::Result<SessionSettings> {
        let model_id = model_id.into();
        self.change_settings(move |settings| {
            let selected = crate::agent::provider::LlmBackend::session_models()
                .into_iter()
                .find(|b| crate::session::settings::model_id(b) == model_id)
                .ok_or(SessionError::Invalid("未知的模型"))?;
            settings.select_model(selected);
            if let Some(level) = thought_level {
                settings.set("thought_level", &level)?;
            }
            Ok(())
        })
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

    pub async fn set_option(
        &self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> session::Result<SessionSettings> {
        let key = key.into();
        let value = value.into();
        self.change_settings(move |settings| settings.set(&key, &value))
            .await
    }

    /// 校验会话空闲后删除会话记录并关闭当前句柄。
    pub async fn delete(&self) -> session::Result<()> {
        self.control
            .remove(SessionRemoval::Delete, &self.cmd_tx)
            .await
    }

    /// 校验会话空闲后归档并关闭当前句柄。
    pub async fn archive(&self) -> session::Result<()> {
        self.control
            .remove(SessionRemoval::Archive, &self.cmd_tx)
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
            .map_err(super::map_join_error)??;
        self.control.update_snapshot(|s| {
            s.supports_images = updated.backend.supports_images();
            s.settings = updated.clone();
        });
        self.control
            .emit(CoreEvent::SettingsChanged(updated.clone()));
        let _ = self.cmd_tx.send(SessionCommand::SyncSettings);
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
            .map_err(super::map_join_error)??;
        self.control
            .update_snapshot(|s| s.title = Some(saved.clone()));
        self.control.emit(CoreEvent::TitleChanged(saved.clone()));
        Ok(saved)
    }

    pub async fn set_use_memory(&self, enabled: bool) -> session::Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        self.control.use_memory.store(enabled, Ordering::Release);
        self.control.update_snapshot(|s| s.use_memory = enabled);
        let _ = self.cmd_tx.send(SessionCommand::SetUseMemory { enabled });
        Ok(())
    }

    /// 切换思考展示或提交模型思考等级（支持 `off` 档位的模型会同步提交会话设置）。
    pub async fn toggle_thinking(&self) -> session::Result<SessionSettings> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ToggleThinking { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn compact(&self) -> session::Result<Option<(String, usize)>> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let cancel_rx = {
            let mut state = self.control.run.lock().map_err(|_| SessionError::Storage)?;
            if state.active != ActiveWork::Idle {
                return Err(SessionError::Busy);
            }
            let (cancel_tx, cancel_rx) = watch::channel(());
            state.active = ActiveWork::Compacting;
            state.cancel = Some(cancel_tx);
            cancel_rx
        };
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::Compact {
                cancel_rx,
                reply: tx,
            })
            .is_err()
        {
            self.reset_run_state();
            return Err(SessionError::NotFound);
        }
        match rx.await {
            Ok(result) => result,
            Err(_) => {
                self.reset_run_state();
                Err(SessionError::NotFound)
            }
        }
    }

    pub async fn clear_context(&self) -> session::Result<()> {
        if self.control.is_running() {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ClearContext { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn undo_preview(&self) -> session::Result<Vec<(PathBuf, bool)>> {
        if self.control.is_running() {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::UndoPreview { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    pub async fn undo(&self) -> session::Result<String> {
        if self.control.is_running() {
            return Err(SessionError::Busy);
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::Undo { reply: tx })
            .map_err(|_| SessionError::NotFound)?;
        rx.await.map_err(|_| SessionError::NotFound)?
    }

    /// 优雅关闭会话：取消进行中轮次、等待回收子任务与工具，再提交并释放会话文件锁。
    pub async fn close(&self) -> session::Result<()> {
        match self.control.begin_shutdown(&self.cmd_tx) {
            Some(rx) => rx.await.unwrap_or(Ok(())),
            None => Ok(()),
        }
    }
}

pub(super) struct ActorConfig {
    pub runtime: tokio::runtime::Handle,
    pub state: AgentState,
    pub http: reqwest::Client,
    pub bridges: HostBridges,
    pub discover_local_mcp: bool,
    pub non_interactive: bool,
    pub pending_project_mcp: Option<ProjectMcpBundle>,
    pub startup_warnings: Vec<(NoticeKind, String)>,
    pub registry: Arc<Mutex<HashMap<String, ActorRef>>>,
}

fn compute_context_usage(state: &AgentState) -> ContextUsage {
    let (used, size, left, should_compact) = crate::agent::executor::current_context_usage(state);
    ContextUsage {
        used,
        size,
        left,
        should_compact,
    }
}

pub(super) fn spawn_session_actor(
    config: ActorConfig,
) -> (SessionHandle, SessionSnapshot, EventReceiver, ActorRef) {
    let ActorConfig {
        runtime,
        state,
        http,
        bridges,
        discover_local_mcp,
        non_interactive,
        pending_project_mcp,
        startup_warnings,
        registry,
    } = config;
    let info = state.session.info().ok();
    let settings = state.session.settings();
    let snapshot = SessionSnapshot {
        id: state.session.id().to_owned(),
        cwd: state.workspace.clone(),
        additional_directories: state.additional_directories.paths().to_vec(),
        title: info.and_then(|i| i.title),
        supports_images: settings.backend.supports_images(),
        settings,
        running: false,
        compacting: false,
        show_thinking: state.show_thinking,
        message_count: state.messages.len(),
        total_usage: state.total_usage.clone(),
        verification_failed: state.verification_failed,
        verification_label: state.verification_label(),
        use_memory: state.use_memory,
        pending_question: state.pending_question.clone(),
        todos: state.todo_items.clone(),
        queued_messages: Vec::new(),
        context_usage: Some(compute_context_usage(&state)),
        skills: state.skills.iter().map(|s| s.name.clone()).collect(),
        commands: state.user_commands.clone(),
        mcp_status: state.mcp_registry.startup_status().into(),
    };
    let bridges = bridges.bind_session(&snapshot.id);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (mcp_tx, mcp_rx) = mpsc::unbounded_channel();
    let (snap_tx, _) = watch::channel(snapshot.clone());
    let control = Arc::new(TurnControl {
        id: snapshot.id.clone(),
        cwd: snapshot.cwd.clone(),
        session: state.session.clone(),
        runtime: runtime.clone(),
        snapshot: snap_tx,
        events_tx,
        closed: AtomicBool::new(false),
        use_memory: AtomicBool::new(state.use_memory),
        non_interactive,
        run: Mutex::new(RunState {
            active: ActiveWork::Idle,
            cancel: None,
            interjections: None,
            followups: VecDeque::new(),
        }),
        pending_approvals: Mutex::new(HashMap::new()),
        pending_questions: Mutex::new(HashMap::new()),
        pending_mcp_consents: Mutex::new(HashMap::new()),
    });

    for (kind, message) in startup_warnings {
        control.emit(CoreEvent::Notice {
            level: NoticeLevel::Warning,
            kind,
            message,
        });
    }

    if let Some(bundle) = pending_project_mcp {
        let id = McpConsentId(Uuid::new_v4());
        let request = McpConsentRequest {
            id,
            workspace: bundle.workspace.clone(),
            servers: bundle.servers.keys().cloned().collect(),
            config_paths: bundle.config_paths.clone(),
        };
        if let Ok(mut map) = control.pending_mcp_consents.lock() {
            map.insert(id, bundle);
        }
        control.emit(CoreEvent::McpConsentRequested(request));
    }

    let actor_ref = ActorRef {
        cmd_tx: cmd_tx.downgrade(),
        control: Arc::downgrade(&control),
    };
    let mut actor = SessionActor {
        state,
        http,
        bridges,
        control: Arc::clone(&control),
        cmd_rx,
        mcp_tx,
        mcp_rx,
        registry,
        self_ref: actor_ref.clone(),
    };
    if discover_local_mcp {
        actor.spawn_mcp_discovery();
    }
    runtime.spawn(actor.run());

    let lifetime = Arc::new(HandleLifetime {
        control: Arc::clone(&control),
    });
    (
        SessionHandle {
            cmd_tx,
            control,
            _lifetime: lifetime,
        },
        snapshot,
        EventReceiver::new(events_rx),
        actor_ref,
    )
}

type McpUpdate = (
    session::TurnCancel,
    (
        crate::tools::mcp::McpRegistry,
        Vec<crate::tools::mcp::McpDiscoveryWarning>,
    ),
);

struct SessionActor {
    state: AgentState,
    http: reqwest::Client,
    bridges: HostBridges,
    control: Arc<TurnControl>,
    cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
    mcp_tx: mpsc::UnboundedSender<McpUpdate>,
    mcp_rx: mpsc::UnboundedReceiver<McpUpdate>,
    registry: Arc<Mutex<HashMap<String, ActorRef>>>,
    self_ref: ActorRef,
}

impl SessionActor {
    fn unregister(&self) {
        let mut map = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map
            .get(&self.control.id)
            .is_some_and(|entry| entry.same_actor(&self.self_ref))
        {
            map.remove(&self.control.id);
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                biased;
                Some(update) = self.mcp_rx.recv() => {
                    self.apply_mcp(update);
                }
                cmd = self.cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    if !self.handle_command(cmd).await {
                        self.unregister();
                        return;
                    }
                }
            }
        }
        self.control.drain_followups();
        self.state.shutdown_model_tools().await;
        let _ = crate::agent::executor::run_blocking_compat(|| self.state.session.close());
        self.unregister();
    }

    async fn handle_command(&mut self, cmd: SessionCommand) -> bool {
        match cmd {
            SessionCommand::SubmitTurn {
                input,
                cancel_rx,
                ack,
            } => {
                self.handle_submit(input, cancel_rx, ack).await;
            }
            SessionCommand::SyncSettings => {
                self.sync_settings_from_session();
            }
            SessionCommand::RefreshCredentials => {
                if self.state.profile.policy().uses_local_mcp() {
                    let prev: McpStatusSummary = self.state.mcp_registry.startup_status().into();
                    let needs_discovery = self.state.prepare_model_tools_refresh();
                    if needs_discovery {
                        self.spawn_mcp_discovery();
                    } else {
                        let next: McpStatusSummary =
                            self.state.mcp_registry.startup_status().into();
                        if next != prev {
                            self.control
                                .update_snapshot(|s| s.mcp_status = next.clone());
                            self.control.emit(CoreEvent::McpStatusChanged(next));
                        }
                    }
                    self.sync_snapshot();
                }
            }
            SessionCommand::SetUseMemory { enabled } => {
                self.state.set_use_memory(enabled);
                self.control.update_snapshot(|s| s.use_memory = enabled);
            }
            SessionCommand::ToggleThinking { reply } => {
                let before = self.state.session.settings();
                let mut sink = ActorSink::new(&self.control, false);
                let res = crate::agent::executor::run_blocking_compat(|| {
                    self.state.toggle_thinking(&mut sink)
                });
                let settings = self.state.session.settings();
                self.sync_snapshot();
                if res.is_ok() && settings != before {
                    self.control
                        .emit(CoreEvent::SettingsChanged(settings.clone()));
                }
                let _ = reply.send(res.map(|()| settings));
            }
            SessionCommand::MergeProjectMcp(bundle) => {
                self.state.mcp_registry.merge_project(bundle);
                if self.state.mcp_registry.has_servers() {
                    self.spawn_mcp_discovery();
                } else {
                    // 全部停用时不会收到发现回执，仍需让界面看到本次获准的配置。
                    self.publish_mcp_status();
                }
            }
            SessionCommand::Compact {
                mut cancel_rx,
                reply,
            } => {
                self.sync_settings_from_session();
                self.control.update_snapshot(|s| {
                    s.running = true;
                    s.compacting = true;
                });
                let events_tx = self.control.events_tx.clone();
                let mut sink = ActorSink::new(&self.control, false);
                let cancelled = async move {
                    if cancel_rx.has_changed().unwrap_or(false) || events_tx.is_closed() {
                        return;
                    }
                    tokio::select! {
                        _ = cancel_rx.changed() => {}
                        _ = events_tx.closed() => {}
                    }
                };
                let (res, aborted) = tokio::select! {
                    biased;
                    _ = cancelled => (Ok(None), true),
                    res = self.state.compact(&mut sink) => (res, false),
                };
                if aborted && let Some(id) = sink.running_compaction.take() {
                    self.control
                        .emit(CoreEvent::HistoryAppended(HistoryItem::Compaction {
                            id,
                            state: crate::session::ActivityState::Cancelled,
                            dropped: 0,
                        }));
                }
                {
                    let mut state = self
                        .control
                        .run
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state.active = ActiveWork::Idle;
                    state.cancel = None;
                }
                self.control.drain_followups();
                self.sync_snapshot();
                let _ = reply.send(res);
            }
            SessionCommand::ClearContext { reply } => {
                self.sync_settings_from_session();
                let res =
                    crate::agent::executor::run_blocking_compat(|| self.state.clear_context());
                if res.is_ok() {
                    self.state.followup_suggestion = None;
                    self.control.emit(CoreEvent::FollowUpSuggestion(None));
                    self.control.emit(CoreEvent::TodosChanged(Vec::new()));
                }
                self.sync_snapshot();
                let _ = reply.send(res);
            }
            SessionCommand::UndoPreview { reply } => {
                let res = crate::agent::executor::run_blocking_compat(|| self.state.undo_preview());
                let _ = reply.send(res);
            }
            SessionCommand::Undo { reply } => {
                let mut sink = ActorSink::new(&self.control, false);
                let res =
                    crate::agent::executor::run_blocking_compat(|| self.state.undo(&mut sink));
                if res.is_ok() {
                    self.state.followup_suggestion = None;
                    self.control.emit(CoreEvent::FollowUpSuggestion(None));
                }
                self.sync_snapshot();
                let _ = reply.send(res);
            }
            SessionCommand::Close { reply } => {
                self.control.drain_followups();
                self.state.shutdown_model_tools().await;
                let res =
                    crate::agent::executor::run_blocking_compat(|| self.state.session.close());
                self.unregister();
                let _ = reply.send(res);
                return false;
            }
        }
        true
    }

    fn publish_mcp_status(&self) {
        let status: McpStatusSummary = self.state.mcp_registry.startup_status().into();
        self.control
            .update_snapshot(|s| s.mcp_status = status.clone());
        self.control.emit(CoreEvent::McpStatusChanged(status));
    }

    fn apply_mcp(&mut self, (token, (registry, warnings)): McpUpdate) {
        // 事件可能在切换模型前已入队，在新配置生效后才被处理。
        if token.is_cancelled() {
            return;
        }
        self.state.mcp_registry = registry;
        self.state.rebuild_system_message();
        self.publish_mcp_status();
        for warning in warnings {
            self.control.emit(CoreEvent::Notice {
                level: NoticeLevel::Warning,
                kind: NoticeKind::McpDiscoveryFailed,
                message: warning.message,
            });
        }
    }

    fn drain_ready_mcp(&mut self) {
        while let Ok(update) = self.mcp_rx.try_recv() {
            self.apply_mcp(update);
        }
    }

    fn spawn_mcp_discovery(&mut self) {
        if !self.state.profile.policy().uses_local_mcp() || !self.state.mcp_registry.has_servers() {
            return;
        }
        let registry = self.state.mcp_registry.clone();
        let tx = self.mcp_tx.clone();
        self.state.discovery.start(registry, move |token, result| {
            let _ = tx.send((token, result));
        });
    }

    fn bridge_pending_mcp_rx(&mut self) {
        let Some(rx) = self.state.take_mcp_discovery_rx() else {
            return;
        };
        let tx = self.mcp_tx.clone();
        let token = self.state.discovery.token();
        self.control.runtime.spawn_blocking(move || {
            if let Ok(result) = rx.recv() {
                let _ = tx.send((token, result));
            }
        });
    }

    fn sync_settings_from_session(&mut self) {
        let prev_mcp: McpStatusSummary = self.state.mcp_registry.startup_status().into();
        let mut sink = ActorSink::new(&self.control, true);
        let needs_discovery = self.state.sync_session_settings_inner(&mut sink, false);
        if needs_discovery {
            self.spawn_mcp_discovery();
        } else {
            let next_mcp: McpStatusSummary = self.state.mcp_registry.startup_status().into();
            if next_mcp != prev_mcp {
                self.control
                    .update_snapshot(|s| s.mcp_status = next_mcp.clone());
                self.control.emit(CoreEvent::McpStatusChanged(next_mcp));
            }
        }
        self.sync_snapshot();
    }

    async fn handle_submit(
        &mut self,
        input: TurnInput,
        cancel_rx: watch::Receiver<()>,
        ack: oneshot::Sender<session::Result<()>>,
    ) {
        self.drain_ready_mcp();
        self.sync_settings_from_session();
        self.state
            .set_use_memory(self.control.use_memory.load(Ordering::Acquire));
        if let Err(error) = self.preflight_turn(&input) {
            let mut state = self
                .control
                .run
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.active = ActiveWork::Idle;
            state.cancel = None;
            drop(state);
            self.sync_snapshot();
            let _ = ack.send(Err(error));
            return;
        }
        let mut ack = Some(ack);
        let mut next = Some((input, cancel_rx));
        while let Some((current_input, current_cancel_rx)) = next.take() {
            self.drain_ready_mcp();
            self.state
                .set_use_memory(self.control.use_memory.load(Ordering::Acquire));
            // 每轮独立通道，迟到的插话不能落到下一轮追问。
            let (sender, inbox) = mpsc::channel(1);
            self.control
                .run
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .interjections = Some(sender);
            if let Some(ack) = ack.take() {
                let _ = ack.send(Ok(()));
            }
            let status = self
                .execute_turn(current_input, current_cancel_rx, inbox)
                .await;
            let duration_ms = self.state.completed_duration_ms(status);
            self.bridge_pending_mcp_rx();

            let can_continue = status == TurnStatus::Completed
                && !self.control.closed.load(Ordering::Acquire)
                && !self.control.events_tx.is_closed();

            enum StepOutcome {
                Continue {
                    prepared: TurnInput,
                    cancel_rx: watch::Receiver<()>,
                    remaining: Vec<String>,
                },
                Stop {
                    unsent: Vec<String>,
                    invalid_followup: Option<String>,
                },
            }

            let outcome = {
                let mut state = self
                    .control
                    .run
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.interjections = None;
                if can_continue && let Some(followup) = state.followups.pop_front() {
                    match TurnInput::new(vec![HistoryEvent::user(followup)]) {
                        Ok(prepared) => {
                            let (next_tx, next_rx) = watch::channel(());
                            state.cancel = Some(next_tx);
                            let remaining = state.followups.iter().cloned().collect();
                            StepOutcome::Continue {
                                prepared,
                                cancel_rx: next_rx,
                                remaining,
                            }
                        }
                        Err(error) => {
                            let unsent = state.followups.drain(..).collect();
                            state.active = ActiveWork::Idle;
                            state.cancel = None;
                            StepOutcome::Stop {
                                unsent,
                                invalid_followup: Some(format!("排队追问无效，{error}")),
                            }
                        }
                    }
                } else {
                    let unsent = state.followups.drain(..).collect();
                    state.active = ActiveWork::Idle;
                    state.cancel = None;
                    StepOutcome::Stop {
                        unsent,
                        invalid_followup: None,
                    }
                }
            };

            match outcome {
                StepOutcome::Continue {
                    prepared,
                    cancel_rx,
                    remaining,
                } => {
                    self.state.followup_suggestion = None;
                    self.sync_snapshot();
                    self.control.emit(CoreEvent::QueueChanged(remaining));
                    self.control.emit(CoreEvent::TurnFinished {
                        status,
                        duration_ms,
                    });
                    next = Some((prepared, cancel_rx));
                }
                StepOutcome::Stop {
                    unsent,
                    invalid_followup,
                } => {
                    let suggestion = if status == TurnStatus::Completed {
                        self.state.followup_suggestion.clone()
                    } else {
                        None
                    };
                    self.sync_snapshot();
                    if let Some(message) = invalid_followup {
                        self.control.emit(CoreEvent::Notice {
                            level: NoticeLevel::Warning,
                            kind: NoticeKind::General,
                            message,
                        });
                    }
                    if !unsent.is_empty() {
                        self.control.emit(CoreEvent::QueuedMessagesReturned(unsent));
                        self.control.emit(CoreEvent::QueueChanged(Vec::new()));
                    }
                    self.control.emit(CoreEvent::FollowUpSuggestion(suggestion));
                    self.control.emit(CoreEvent::TurnFinished {
                        status,
                        duration_ms,
                    });
                }
            }
        }
    }

    fn preflight_turn(&self, input: &TurnInput) -> session::Result<()> {
        self.state.session.check_turn_ready(input)
    }

    async fn execute_turn(
        &mut self,
        input: TurnInput,
        mut cancel_rx: watch::Receiver<()>,
        inbox: mpsc::Receiver<Interjection>,
    ) -> TurnStatus {
        let items: Vec<HistoryItem> = input.events().iter().map(HistoryItem::from_event).collect();
        let clear_todos = self.state.pending_question.is_none();
        self.control.update_snapshot(|s| {
            s.running = true;
            if clear_todos {
                s.todos.clear();
            }
        });
        self.control.emit(CoreEvent::TurnStarted { input: items });
        let mut host = ActorHost {
            control: Arc::clone(&self.control),
            bridges: self.bridges.clone(),
        };
        let events_tx = self.control.events_tx.clone();
        let cancelled = async move {
            if cancel_rx.has_changed().unwrap_or(false) || events_tx.is_closed() {
                return;
            }
            tokio::select! {
                _ = cancel_rx.changed() => {}
                _ = events_tx.closed() => {}
            }
        };
        match AgentRuntime::run_turn_with_interjections(
            &mut self.state,
            input,
            &mut host,
            &self.http,
            cancelled,
            Some(inbox),
        )
        .await
        {
            Ok(status) => status,
            Err(error) => {
                self.control.emit(CoreEvent::Failed {
                    message: error.to_string(),
                    llm_error: None,
                });
                TurnStatus::Failed
            }
        }
    }

    fn sync_snapshot(&self) {
        let info = self.state.session.info().ok();
        let settings = self.state.session.settings();
        let (running, compacting, queued_messages) = {
            let state = self
                .control
                .run
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                state.active != ActiveWork::Idle,
                state.active == ActiveWork::Compacting,
                state.followups.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let use_memory = self.control.use_memory.load(Ordering::Acquire);
        let mcp_status: McpStatusSummary = self.state.mcp_registry.startup_status().into();
        let usage = compute_context_usage(&self.state);
        let show_thinking = self.state.show_thinking;
        let message_count = self.state.messages.len();
        let total_usage = self.state.total_usage.clone();
        let verification_failed = self.state.verification_failed;
        let verification_label = self.state.verification_label();
        let mut new_title: Option<String> = None;
        let mut new_usage: Option<ContextUsage> = None;
        self.control.update_snapshot(|s| {
            if let Some(title) = info.and_then(|i| i.title)
                && s.title.as_deref() != Some(title.as_str())
            {
                new_title = Some(title.clone());
                s.title = Some(title);
            }
            if s.context_usage != Some(usage) {
                new_usage = Some(usage);
                s.context_usage = Some(usage);
            }
            s.supports_images = settings.backend.supports_images();
            s.settings = settings;
            s.running = running;
            s.compacting = compacting;
            s.show_thinking = show_thinking;
            s.message_count = message_count;
            s.total_usage = total_usage;
            s.verification_failed = verification_failed;
            s.verification_label = verification_label;
            s.use_memory = use_memory;
            s.pending_question = self.state.pending_question.clone();
            s.todos = self.state.todo_items.clone();
            s.queued_messages = queued_messages;
            s.mcp_status = mcp_status;
        });
        if let Some(title) = new_title {
            self.control.emit(CoreEvent::TitleChanged(title));
        }
        if let Some(usage) = new_usage {
            self.control.emit(CoreEvent::ContextUsage(usage));
        }
    }
}

struct ActorSink<'a> {
    control: &'a Arc<TurnControl>,
    suppress_mode_event: bool,
    running_compaction: Option<String>,
}

impl<'a> ActorSink<'a> {
    fn new(control: &'a Arc<TurnControl>, suppress_mode_event: bool) -> Self {
        Self {
            control,
            suppress_mode_event,
            running_compaction: None,
        }
    }
}

impl EventSink for ActorSink<'_> {
    fn on_event(&mut self, _state: &AgentState, event: AgentEvent) {
        if self.suppress_mode_event && matches!(event, AgentEvent::ModeChanged(_)) {
            return;
        }
        if let AgentEvent::History(HistoryEvent::Compaction { id, state, .. }) = &event {
            match state {
                crate::session::ActivityState::Running => {
                    self.running_compaction = Some(id.clone());
                }
                crate::session::ActivityState::Completed
                | crate::session::ActivityState::Failed
                | crate::session::ActivityState::Cancelled => {
                    if self.running_compaction.as_deref() == Some(id.as_str()) {
                        self.running_compaction = None;
                    }
                }
            }
        }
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
        if self.control.non_interactive {
            return Choice::NonInteractive;
        }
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
                origin: crate::types::ToolOrigin::Builtin,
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
        tokio::select! {
            biased;
            _ = self.control.events_tx.closed() => Choice::RejectOnce,
            result = rx => match result {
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
        if self.control.non_interactive {
            return QuestionReply::AwaitText;
        }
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
        tokio::select! {
            biased;
            _ = self.control.events_tx.closed() => QuestionReply::Cancelled,
            result = rx => match result {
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
}

fn forward_agent_event(control: &Arc<TurnControl>, event: AgentEvent) {
    match event {
        AgentEvent::History(item) => {
            control.emit(CoreEvent::HistoryAppended(HistoryItem::from_event(&item)))
        }
        AgentEvent::ModelStarted => control.emit(CoreEvent::ModelStarted),
        AgentEvent::ModelProgress(retry) => control.emit(CoreEvent::ModelProgress(retry)),
        AgentEvent::Status(status) => control.emit(CoreEvent::Status(status)),
        AgentEvent::ThoughtSummary(text) => control.emit(CoreEvent::ThoughtSummary(text)),
        AgentEvent::Agents(views) => control.emit(CoreEvent::AgentsChanged(views)),
        AgentEvent::Todo(items) => {
            control.update_snapshot(|s| s.todos = items.clone());
            control.emit(CoreEvent::TodosChanged(items));
        }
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
            kind: NoticeKind::General,
            message,
        }),
        AgentEvent::Failed { message, llm_error } => {
            control.emit(CoreEvent::Failed { message, llm_error })
        }
        _ => {}
    }
}
