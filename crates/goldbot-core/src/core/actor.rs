//! 内部会话 Actor 运行时、审批/提问宿主桥接与事件转发。
//! 由 `CoreEngine` 内部调度，不直接暴露给外部前端。

use std::{
    collections::{HashMap, VecDeque},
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
        ApprovalId, ApprovalKind, ApprovalRequest, ContextUsage, CoreEvent, McpConsentId,
        McpConsentRequest, McpStatusSummary, NoticeKind, NoticeLevel, QuestionId, QuestionRequest,
        SessionSnapshot,
    },
    handle::{ActiveWork, EventReceiver, RunState, SessionCommand, SessionHandle, TurnControl},
    history::{HistoryItem, ToolCallRecord, ToolStatus, parse_tool_call},
    policy::HostBridges,
};
use crate::{
    agent::{
        approval::{ApprovalScope, Choice, Reviewer},
        events::EventSink,
        runtime::{AgentRuntime, Host, Interjection, TurnStart},
        state::AgentState,
    },
    session::{self, HistoryEvent, SessionError, TitleGuard, TurnInput, TurnStatus},
    tools::{file_edits::FileHost, mcp::ProjectMcpBundle, terminal::Terminal},
    types::{AgentEvent, Question, QuestionReply},
};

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
    pub(super) async fn rename(
        &self,
        title: String,
        guard: TitleGuard,
    ) -> Option<session::Result<String>> {
        let control = self.control.upgrade()?;
        if control.closed.load(Ordering::Acquire)
            || self.cmd_tx.upgrade().is_none_or(|tx| tx.is_closed())
        {
            return None;
        }
        Some(control.set_title(title, guard).await)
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
    let (used, size, left, should_compact) = crate::agent::compaction::current_context_usage(state);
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
        model_retry: None,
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

    (
        SessionHandle::new(cmd_tx, control),
        snapshot,
        EventReceiver::new(events_rx),
        actor_ref,
    )
}

type McpUpdate = (
    crate::cancel::TurnCancel,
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
        let _ = crate::agent::llm_worker::run_blocking_compat(|| self.state.session.close());
        self.unregister();
    }

    async fn handle_command(&mut self, cmd: SessionCommand) -> bool {
        // 被新操作替代的请求不能套用另一个模型、权限或上下文。
        if self.state.model_retry.is_some()
            && matches!(
                cmd,
                SessionCommand::SyncSettings
                    | SessionCommand::RefreshCredentials
                    | SessionCommand::ToggleThinking { .. }
                    | SessionCommand::MergeProjectMcp(_)
                    | SessionCommand::ClearContext { .. }
                    | SessionCommand::Undo { .. }
                    | SessionCommand::Compact { .. }
                    | SessionCommand::SetUseMemory { .. }
            )
        {
            self.state.model_retry = None;
            self.control.update_snapshot(|s| s.model_retry = None);
        }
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
                let res = crate::agent::llm_worker::run_blocking_compat(|| {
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
                require_model_summary,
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
                    _ = cancelled => {
                        let result = if require_model_summary {
                            Err(SessionError::Operation("已取消压缩，原上下文已保留。".into()))
                        } else {
                            Ok(None)
                        };
                        (result, true)
                    }
                    res = self.state.compact_with_policy(&mut sink, require_model_summary) => (res, false),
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
                    crate::agent::llm_worker::run_blocking_compat(|| self.state.clear_context());
                if res.is_ok() {
                    self.state.followup_suggestion = None;
                    self.control.emit(CoreEvent::FollowUpSuggestion(None));
                    self.control.emit(CoreEvent::TodosChanged(Vec::new()));
                }
                self.sync_snapshot();
                let _ = reply.send(res);
            }
            SessionCommand::UndoPreview { reply } => {
                let res =
                    crate::agent::llm_worker::run_blocking_compat(|| self.state.undo_preview());
                let _ = reply.send(res);
            }
            SessionCommand::Undo { reply } => {
                let mut sink = ActorSink::new(&self.control, false);
                let res =
                    crate::agent::llm_worker::run_blocking_compat(|| self.state.undo(&mut sink));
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
                    crate::agent::llm_worker::run_blocking_compat(|| self.state.session.close());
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
        input: TurnStart,
        cancel_rx: watch::Receiver<()>,
        ack: oneshot::Sender<session::Result<()>>,
    ) {
        self.drain_ready_mcp();
        self.sync_settings_from_session();
        self.state
            .set_use_memory(self.control.use_memory.load(Ordering::Acquire));
        if !matches!(input, TurnStart::Retry(_)) {
            self.state.model_retry = None;
        }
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
        let manual_recovery = !matches!(input, TurnStart::Submit(_));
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
                    let input = if manual_recovery {
                        TurnStart::Interactive(prepared)
                    } else {
                        TurnStart::Submit(prepared)
                    };
                    next = Some((input, cancel_rx));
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

    fn preflight_turn(&self, input: &TurnStart) -> session::Result<()> {
        if let TurnStart::Retry(token) = input {
            self.state.check_retry(*token)?;
        }
        self.state.session.check_turn_ready(input.input(), |error| {
            if !matches!(input, TurnStart::Submit(_)) {
                self.control.emit(CoreEvent::Failed {
                    message: error.user_message(),
                    llm_error: Some(error),
                });
            }
        })
    }

    async fn execute_turn(
        &mut self,
        input: TurnStart,
        mut cancel_rx: watch::Receiver<()>,
        inbox: mpsc::Receiver<Interjection>,
    ) -> TurnStatus {
        let items = input
            .input()
            .into_iter()
            .flat_map(TurnInput::events)
            .map(HistoryItem::from_event)
            .collect();
        let clear_todos = input.input().is_some() && self.state.pending_question.is_none();
        self.control.update_snapshot(|s| {
            s.model_retry = None;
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
                self.state.model_retry = None;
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
            s.model_retry = if running {
                None
            } else {
                self.state.model_retry
            };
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

    async fn choose(
        &mut self,
        event: HistoryEvent,
        scope: &ApprovalScope,
        worker: Option<Uuid>,
    ) -> Choice {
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
