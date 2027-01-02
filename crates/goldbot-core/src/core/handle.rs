//! 非阻塞会话控制句柄与共享运行态控制器。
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

use super::{
    SessionRemoval,
    events::{ApprovalDecision, ApprovalId, CoreEvent, McpConsentId, QuestionId, SessionSnapshot},
    history::TurnHistory,
};
use crate::{
    agent::runtime::{Interjection, InterjectionReply, TurnStart},
    session::{self, HistoryEvent, Session, SessionError, TitleGuard, Turn, TurnInput},
    tools::mcp::{ProjectMcpBundle, trust_project_mcp},
    types::{AssistMode, QuestionReply, SessionSettings},
};

mod followups;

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
        input: TurnStart,
        cancel_rx: watch::Receiver<()>,
        ack: oneshot::Sender<session::Result<()>>,
    },
    SyncSettings,
    RefreshCredentials,

    ToggleThinking {
        reply: oneshot::Sender<session::Result<SessionSettings>>,
    },
    MergeProjectMcp(ProjectMcpBundle),
    Compact {
        require_model_summary: bool,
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
pub(super) enum ActiveWork {
    Idle,
    Turn,
    Compacting,
}

pub(super) struct RunState {
    pub(super) active: ActiveWork,
    pub(super) cancel: Option<watch::Sender<()>>,
    pub(super) interjections: Option<mpsc::Sender<Interjection>>,
    pub(super) followups: VecDeque<super::QueuedMessage>,
}

pub(super) struct TurnControl {
    pub(super) id: String,
    pub(super) cwd: PathBuf,
    pub(super) session: Session,
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) snapshot: watch::Sender<SessionSnapshot>,
    pub(super) summary_preview: Mutex<Option<String>>,
    pub(super) events_tx: mpsc::UnboundedSender<CoreEvent>,
    pub(super) closed: AtomicBool,
    pub(super) project: crate::memory::project::ProjectStore,
    pub(super) registry: Arc<Mutex<HashMap<String, super::actor::ActorRef>>>,
    pub(super) non_interactive: bool,
    pub(super) run: Mutex<RunState>,
    pub(super) pending_approvals: Mutex<HashMap<ApprovalId, oneshot::Sender<ApprovalDecision>>>,
    pub(super) pending_questions: Mutex<HashMap<QuestionId, oneshot::Sender<QuestionReply>>>,
    pub(super) pending_mcp_consents: Mutex<HashMap<McpConsentId, ProjectMcpBundle>>,
}

impl TurnControl {
    pub(super) fn emit(&self, event: CoreEvent) {
        let _ = self.events_tx.send(event);
    }

    pub(super) fn update_snapshot(&self, edit: impl FnOnce(&mut SessionSnapshot)) {
        self.snapshot.send_modify(edit);
    }

    pub(super) async fn set_title(
        &self,
        title: String,
        guard: TitleGuard,
    ) -> session::Result<String> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let session = self.session.clone();
        let saved = self
            .runtime
            .spawn_blocking(move || session.set_title(&title, guard))
            .await
            .map_err(super::map_join_error)??;
        self.update_snapshot(|s| s.title = Some(saved.clone()));
        self.emit(CoreEvent::TitleChanged(saved.clone()));
        Ok(saved)
    }

    fn is_running(&self) -> bool {
        self.run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            != ActiveWork::Idle
    }

    fn cancel_active(&self) {
        let mut guard = self
            .run
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 模型可能已经返回，仍在提交本轮。记住此时的停止请求，避免继续自动出队。
        if let Some(tx) = guard.cancel.take() {
            tx.send_replace(());
        }
    }

    pub(super) fn begin_shutdown(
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
    pub(super) async fn remove(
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
    pub(super) fn new(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        control: Arc<TurnControl>,
    ) -> Self {
        let lifetime = Arc::new(HandleLifetime {
            control: Arc::clone(&control),
        });
        Self {
            cmd_tx,
            control,
            _lifetime: lifetime,
        }
    }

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

    /// 区分同一会话 ID 重新打开前后的两组句柄。
    pub fn same_handle(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.control, &other.control)
    }

    /// 只读探测其他入口提交的版本，不占用写锁，也不改变当前模型上下文。
    pub async fn has_external_changes(&self) -> session::Result<bool> {
        let session = self.control.session.clone();
        self.control
            .runtime
            .spawn_blocking(move || session.has_external_changes())
            .await
            .map_err(super::map_join_error)?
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
        self.start(TurnStart::Submit(input)).await
    }

    /// 同时向事件流报告结构化预检错误，把网络中断和限流交给用户处理。
    pub async fn submit_turn_with_recovery(&self, input: TurnInput) -> session::Result<()> {
        self.start(TurnStart::Interactive(input)).await
    }

    pub fn model_retry(&self) -> Option<crate::ModelRetry> {
        self.control.snapshot.borrow().model_retry
    }

    /// 单次恢复最后失败的模型请求，不重发用户输入。Actor 持有最终校验权。
    pub async fn retry_model(&self, token: crate::ModelRetry) -> session::Result<()> {
        if self.model_retry() != Some(token) {
            return Err(SessionError::Invalid(
                "此请求已失效，请核对会话中的最新进度。",
            ));
        }
        self.start(TurnStart::Retry(token)).await
    }

    async fn start(&self, input: TurnStart) -> session::Result<()> {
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
            // Actor 已在发送预检错误之前释放占用。迟到的回执不能清除下一轮的运行态。
            Ok(Err(error)) => Err(error),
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
                .try_send(Interjection {
                    input,
                    accepted: InterjectionReply::Direct(accepted),
                })
                .map_err(|_| SessionError::Busy)?;
        }
        reply
            .await
            .map_err(|_| SessionError::Invalid("当前轮次已结束，补充信息未发送"))?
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
            s.model_retry = None;
            s.supports_images = updated.backend.supports_images();
            s.settings = updated.clone();
        });
        self.control
            .emit(CoreEvent::SettingsChanged(updated.clone()));
        let _ = self.cmd_tx.send(SessionCommand::SyncSettings);
        Ok(updated)
    }

    pub async fn set_title(&self, title: impl Into<String>) -> session::Result<String> {
        self.control.set_title(title.into(), TitleGuard::Any).await
    }

    /// 仅由明确的用户操作调用。同步本引擎中同项目的全部活动快照。
    pub async fn set_use_memory(&self, enabled: bool) -> session::Result<()> {
        self.sync_memory(Some(enabled)).await
    }

    /// 刷新其他进程对同一项目的修改，不授权。
    pub async fn refresh_memory(&self) -> session::Result<()> {
        self.sync_memory(None).await
    }

    async fn sync_memory(&self, change: Option<bool>) -> session::Result<()> {
        if self.control.closed.load(Ordering::Acquire) {
            return Err(SessionError::NotFound);
        }
        let control = self.control.clone();
        self.control
            .runtime
            .spawn_blocking(move || {
                if let Some(enabled) = change {
                    control
                        .project
                        .set_enabled(enabled)
                        .map_err(|_| SessionError::Storage)?;
                }
                let peers = control.registry.lock().map_err(|_| SessionError::Storage)?;
                let current = control.project.enabled();
                for peer in peers
                    .values()
                    .filter_map(|p| p.control.upgrade())
                    .filter(|p| p.cwd == control.cwd)
                {
                    peer.update_snapshot(|s| s.use_memory = current);
                }
                Ok::<_, SessionError>(())
            })
            .await
            .map_err(super::map_join_error)??;
        if change.is_some() {
            let _ = self.cmd_tx.send(SessionCommand::SyncSettings);
        }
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

    /// 本机按需读取最近的安全摘要预览，不进入历史、通知或协议事件。
    pub fn context_summary_preview(&self) -> Option<String> {
        self.control.summary_preview.lock().ok()?.clone()
    }

    pub async fn compact(&self) -> session::Result<Option<(String, usize)>> {
        self.request_compaction(false).await
    }

    /// 从上下文超限恢复。没有可压缩的历史时返回 None，摘要失败时保留原消息。
    pub async fn compact_for_recovery(&self) -> session::Result<Option<(String, usize)>> {
        self.request_compaction(true).await
    }

    async fn request_compaction(
        &self,
        require_model_summary: bool,
    ) -> session::Result<Option<(String, usize)>> {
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
                require_model_summary,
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
