//! 面向 GPUI / 桌面端 / 独立宿主的顶层引擎入口。
//! `CoreEngine` 内部持有独立的 Tokio 运行时句柄，外部前端无需处于 Tokio 上下文中即可安全调用。

mod actor;
mod attachments;
pub mod automation;
mod configuration;
pub use attachments::{
    AttachmentError, AttachmentInput, LoadedAttachment, MAX_ATTACHMENTS,
    MAX_IMAGE_ATTACHMENT_BYTES, MAX_TEXT_ATTACHMENT_BYTES, load_and_validate_attachments,
    load_attachment, validate_attachments,
};
pub use configuration::ProviderSettings;
mod events;
mod handle;
mod history;
mod policy;
mod project;
pub use project::{ManagedSkill, ProjectConfiguration, ServerSetting, ServerTransport};
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;

pub use events::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, ContextUsage, CoreEvent,
    ExternalFileOp, McpConsentId, McpConsentRequest, McpStatusSummary, NoticeKind, NoticeLevel,
    QuestionId, QuestionRequest, QueuedMessage, SessionSnapshot,
};
pub use handle::{EventReceiver, SessionHandle};
pub use history::{
    FileDiff, HistoryItem, ToolCallRecord, ToolOutputPart, ToolStatus, ToolUpdateRecord,
    TurnHistory,
};
pub use policy::{
    HostBridges, McpPolicy, OpenSessionRequest, SessionFileHostFactory, SessionPolicy,
    SessionTerminalFactory, SettingsOverride, TerminalFactory,
};
pub use reqwest::Client as HttpClient;
pub use tokio::runtime::Handle as RuntimeHandle;

pub use crate::agent::profile::{ApprovalPolicy, ProjectScope};
pub use crate::tools::mcp::CodexServerInfo;
pub use crate::types::{Question, ToolOrigin};
use crate::{
    agent::{
        provider::{LlmBackend, build_http_client},
        state::AgentState,
    },
    paths,
    session::{
        self, SessionAutoApproval, SessionError, SessionInfo, SessionManager, TitleGuard,
        settings::{configured, model_id},
        workspace,
    },
    tools::{
        AdditionalDirectories,
        mcp::{McpRegistry, ProjectMcpBundle},
    },
    types::{AssistMode, SessionSettings},
};

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub data_dir: PathBuf,
    pub http_client: Option<reqwest::Client>,
    /// 是否在启动引擎时从 `<data_dir>/.env` 线程安全加载配置与密钥。
    /// `CoreConfig::default()` 默认为 `true`（供独立桌面端直接复用本机 `.env`）；
    /// `CoreConfig::with_data_dir()` 默认为 `false`（便于测试隔离），可按需用 `.with_dot_env(true)` 开启。
    pub load_dot_env: bool,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            data_dir: paths::data_dir(),
            http_client: None,
            load_dot_env: true,
        }
    }
}

impl CoreConfig {
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            http_client: None,
            load_dot_env: false,
        }
    }

    pub fn with_dot_env(mut self, load: bool) -> Self {
        self.load_dot_env = load;
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionFilter {
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PageRequest {
    pub offset: usize,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SessionPage {
    pub sessions: Vec<SessionInfo>,
    pub total: usize,
    pub has_more: bool,
}

#[derive(Debug, Clone)]
pub struct ModelEntry {
    pub id: String,
    pub provider: &'static str,
    pub model: String,
    /// 该模型所属后端所需的 API Key 环境变量名（可直接传给 `CoreEngine::update_api_key`）。
    pub required_key_name: &'static str,
    pub thought_levels: &'static [&'static str],
    pub default_thought_level: Option<&'static str>,
    pub supports_images: bool,
    pub configured: bool,
    pub deprecated: bool,
}

impl ModelEntry {
    /// 面向界面展示的模型名称（由核心统一映射）。
    pub fn display_name(&self) -> &str {
        crate::agent::provider::model_display_name(self.provider, &self.model)
    }

    /// 内置目录是否已将此模型标为废弃。选择器仍保留可选，仅向用户标注。
    pub fn is_deprecated(&self) -> bool {
        self.deprecated
    }
}

#[derive(Debug, Clone)]
pub struct ModelCatalog {
    pub models: Vec<ModelEntry>,
}

impl ModelCatalog {
    pub fn current() -> Self {
        let models = LlmBackend::session_models()
            .into_iter()
            .map(|backend| ModelEntry {
                id: model_id(&backend),
                provider: backend.backend_label(),
                model: backend.model_name().to_owned(),
                required_key_name: backend.required_key_name(),
                thought_levels: backend.thought_levels(),
                default_thought_level: backend.thought_level(),
                supports_images: backend.supports_images(),
                configured: configured(&backend),
                deprecated: backend.is_deprecated(),
            })
            .collect();
        Self { models }
    }
}

pub struct OpenedSession {
    pub handle: SessionHandle,
    pub snapshot: SessionSnapshot,
    pub events: EventReceiver,
}

/// 预加载完成的会话（尚未激活或落盘），供需要可取消两阶段接管的宿主（如 ACP）使用。
pub struct PreparedSession {
    state: AgentState,
    pending_settings: SessionSettings,
    bridges: HostBridges,
    discover_local_mcp: bool,
    non_interactive: bool,
    pending_project_mcp: Option<ProjectMcpBundle>,
    startup_warnings: Vec<(NoticeKind, String)>,
    eager_persist: bool,
}

impl PreparedSession {
    pub fn id(&self) -> &str {
        self.state.session.id()
    }

    pub fn settings(&self) -> &SessionSettings {
        &self.pending_settings
    }
}

struct OwnedRuntime {
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        // 使用 shutdown_background，保证即使在 Tokio 异步上下文中释放也不会 panic。
        if let Ok(mut guard) = self.runtime.lock()
            && let Some(rt) = guard.take()
        {
            rt.shutdown_background();
        }
    }
}

struct CoreInner {
    manager: SessionManager,
    http: reqwest::Client,
    runtime: tokio::runtime::Handle,
    sessions: Arc<Mutex<HashMap<String, actor::ActorRef>>>,
    _owned: Option<OwnedRuntime>,
}

#[derive(Clone, Copy)]
enum SessionRemoval {
    Archive,
    Delete,
}

pub(super) fn map_join_error(error: tokio::task::JoinError) -> SessionError {
    if error.is_panic() {
        SessionError::Invalid("核心后台任务异常中止")
    } else {
        SessionError::Storage
    }
}

/// 进程级可 `Clone` 引擎单例（适合注册到 GPUI `Global`）。
#[derive(Clone)]
pub struct CoreEngine {
    inner: Arc<CoreInner>,
    inherit_user_mcp: bool,
    disabled_mcp_servers: Arc<BTreeSet<String>>,
}

impl CoreEngine {
    /// 启动独立 Tokio 后台运行时，供 GPUI 等非 Tokio 前端直接调用。
    pub fn start(config: CoreConfig) -> Result<Self> {
        if config.load_dot_env {
            crate::credentials::load_dotenv(&config.data_dir.join(".env"));
        }
        crate::agent::provider::load_model_config(&config.data_dir)?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("goldbot-core")
            .build()?;
        let handle = rt.handle().clone();
        let http = match config.http_client {
            Some(client) => client,
            None => build_http_client()?,
        };
        Ok(Self {
            inherit_user_mcp: true,
            disabled_mcp_servers: Arc::default(),
            inner: Arc::new(CoreInner {
                manager: SessionManager::new(config.data_dir),
                http,
                runtime: handle,
                sessions: Arc::new(Mutex::new(HashMap::new())),
                _owned: Some(OwnedRuntime {
                    runtime: Mutex::new(Some(rt)),
                }),
            }),
        })
    }

    /// 复用调用方已有的 Tokio 运行时（适合 TUI / ACP / 异步测试）。
    pub fn with_runtime(config: CoreConfig, runtime: tokio::runtime::Handle) -> Result<Self> {
        if config.load_dot_env {
            crate::credentials::load_dotenv(&config.data_dir.join(".env"));
        }
        crate::agent::provider::load_model_config(&config.data_dir)?;
        let http = match config.http_client {
            Some(client) => client,
            None => build_http_client()?,
        };
        Ok(Self {
            inherit_user_mcp: true,
            disabled_mcp_servers: Arc::default(),
            inner: Arc::new(CoreInner {
                manager: SessionManager::new(config.data_dir),
                http,
                runtime,
                sessions: Arc::new(Mutex::new(HashMap::new())),
                _owned: None,
            }),
        })
    }

    pub fn data_dir(&self) -> &Path {
        self.inner.manager.data_dir()
    }

    /// 查询当前数据目录的本地用量，按查询时的当地日期返回最近一年和边界日所在周、月。
    pub async fn token_usage(&self) -> crate::usage::UsageReport {
        self.inner.manager.usage.query().await
    }

    pub fn runtime(&self) -> &RuntimeHandle {
        &self.inner.runtime
    }

    /// 保存或清除指定会话的自动批准（Yolo）目录范围记录。
    pub fn save_session_auto_approval(
        &self,
        id: &str,
        mode: AssistMode,
        cwd: &Path,
        additional_directories: &[PathBuf],
    ) -> std::io::Result<()> {
        SessionAutoApproval::save(self.data_dir(), id, mode, cwd, additional_directories)
    }

    /// 删除指定会话的自动批准记录（含旧 `goldesk-modes` 路径）。
    pub fn forget_session_auto_approval(&self, id: &str) -> std::io::Result<()> {
        SessionAutoApproval::forget(self.data_dir(), id)
    }

    /// 核对指定会话是否记录了与当前工作区及附加目录完全匹配的自动批准范围。
    pub fn matches_session_auto_approval(
        &self,
        id: &str,
        cwd: &Path,
        additional_directories: &[PathBuf],
    ) -> bool {
        SessionAutoApproval::matches(self.data_dir(), id, cwd, additional_directories)
    }

    /// 仅为此引擎句柄新打开的本机会话跳过主目录与环境变量中的 MCP 配置。
    /// 项目配置仍需确认。完全禁用 MCP 请使用 McpPolicy::Disabled。
    #[must_use]
    pub fn without_user_mcp(mut self) -> Self {
        self.inherit_user_mcp = false;
        self
    }

    /// 替换此句柄后续本机会话按名称停用的 MCP 服务。保留项目授权检查，
    /// 不修改原配置、已打开的会话或由外部宿主显式提供的服务。
    #[must_use]
    pub fn with_disabled_mcp_servers(mut self, names: impl IntoIterator<Item = String>) -> Self {
        self.disabled_mcp_servers = Arc::new(names.into_iter().collect());
        self
    }

    pub fn catalog(&self) -> ModelCatalog {
        ModelCatalog::current()
    }

    /// 优雅关闭全部活动会话：并行取消运行中轮次、等待子代理与工具回收并释放全部 `.lock` 文件锁，
    /// 随后按实例 `data_dir` 统一清理调试日志（当 `GOLDBOT_DEBUG_LOG` 启用时）。
    /// 适合桌面端退出窗口前调用，不要求调用线程处于 Tokio 上下文。
    pub async fn shutdown(&self) {
        let actors: Vec<actor::ActorRef> = {
            let mut map = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.drain().map(|(_, actor)| actor).collect()
        };
        let mut pending = Vec::new();
        for actor in actors {
            if let Some(rx) = actor.begin_shutdown() {
                pending.push(rx);
            }
        }
        for rx in pending {
            let _ = rx.await;
        }
        self.inner.manager.usage.flush().await;
        crate::agent::provider::cleanup_debug_log(Some(self.data_dir()));
    }

    fn active_actor(&self, id: &str) -> Option<actor::ActorRef> {
        let mut map = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, actor| actor.is_alive());
        map.get(id).cloned()
    }

    /// 持久化并立即在进程内生效指定后端的 API Key（不使用 `unsafe set_var`），并通知活动会话刷新内建 MCP 凭据。
    pub fn update_api_key(&self, key_name: &str, key_value: &str) -> Result<()> {
        crate::credentials::persist_api_key(self.data_dir(), key_name, key_value)?;
        self.refresh_credentials();
        Ok(())
    }

    fn refresh_credentials(&self) {
        let mut map = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, actor| actor.notify_credentials_refreshed());
    }

    pub async fn list_sessions(
        &self,
        filter: SessionFilter,
        page: PageRequest,
    ) -> session::Result<SessionPage> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || {
                let all = manager.list(filter.cwd.as_deref());
                let total = all.len();
                let iter = all.into_iter().skip(page.offset);
                let sessions: Vec<_> = match page.limit {
                    Some(limit) => iter.take(limit).collect(),
                    None => iter.collect(),
                };
                let has_more = page.offset + sessions.len() < total;
                SessionPage {
                    sessions,
                    total,
                    has_more,
                }
            })
            .await
            .map_err(map_join_error)
    }

    /// 跨工作区发现已有对话，不把仅有配置的空会话当成新项目。
    pub async fn list_conversations(&self) -> session::Result<Vec<SessionInfo>> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.list_conversations())
            .await
            .map_err(map_join_error)
    }

    /// 跨工作区列出可恢复的归档会话，不包含已删除的记录。
    pub async fn list_archived_sessions(&self) -> session::Result<Vec<SessionInfo>> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.list_archived())
            .await
            .map_err(map_join_error)
    }

    /// 用列表中的原始绝对路径和 ID 回放已保存的对话。无需工作区仍存在，也不会创建会话句柄。
    pub async fn read_saved_history(
        &self,
        cwd: PathBuf,
        id: String,
    ) -> session::Result<Vec<TurnHistory>> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || {
                let turns = manager.read_saved_history(&cwd, &id)?;
                Ok(turns.iter().map(TurnHistory::from).collect())
            })
            .await
            .map_err(map_join_error)?
    }

    pub async fn inspect_session(
        &self,
        cwd: PathBuf,
        id: String,
    ) -> session::Result<(SessionInfo, Vec<TurnHistory>)> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || {
                let session = manager.inspect(&cwd, &id)?;
                let turns = session.history()?.iter().map(TurnHistory::from).collect();
                Ok((session.info()?, turns))
            })
            .await
            .map_err(map_join_error)?
    }

    pub async fn inspect_session_settings(
        &self,
        cwd: PathBuf,
        id: String,
    ) -> session::Result<SessionSettings> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || Ok(manager.inspect(&cwd, &id)?.settings()))
            .await
            .map_err(map_join_error)?
    }

    pub async fn rename_session(&self, id: String, title: String) -> session::Result<String> {
        self.rename(id, title, TitleGuard::Any).await
    }

    /// 仅当标题仍与开始编辑时一致才改名。None 表示原本未命名，冲突时返回 SessionError::Stale。
    pub async fn rename_session_if_unchanged(
        &self,
        id: String,
        expected_title: Option<String>,
        title: String,
    ) -> session::Result<String> {
        self.rename(id, title, TitleGuard::Matches(expected_title))
            .await
    }

    async fn rename(
        &self,
        id: String,
        title: String,
        guard: TitleGuard,
    ) -> session::Result<String> {
        if let Some(actor) = self.active_actor(&id)
            && let Some(result) = actor.rename(title.clone(), guard.clone()).await
        {
            return result;
        }
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.set_title(&id, &title, guard))
            .await
            .map_err(map_join_error)?
    }

    pub async fn delete_session(&self, id: String) -> session::Result<()> {
        self.remove_session(id, SessionRemoval::Delete).await
    }

    /// 从共享列表归档会话。若本进程已打开它，成功后会关闭对应句柄。
    pub async fn archive_session(&self, id: String) -> session::Result<()> {
        self.remove_session(id, SessionRemoval::Archive).await
    }

    async fn remove_session(&self, id: String, action: SessionRemoval) -> session::Result<()> {
        if let Some(actor) = self.active_actor(&id)
            && let Some(result) = actor.remove(action).await
        {
            return result;
        }
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || match action {
                SessionRemoval::Archive => manager.archive(&id),
                SessionRemoval::Delete => manager.delete(&id),
            })
            .await
            .map_err(map_join_error)?
    }

    /// 将归档会话放回共享列表。继续对话仍需按原有流程打开会话。
    pub async fn restore_session(&self, id: String) -> session::Result<()> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.restore(&id))
            .await
            .map_err(map_join_error)?
    }

    pub async fn create_session(&self, req: OpenSessionRequest) -> session::Result<OpenedSession> {
        let prepared = self.prepare_internal(None, req).await?;
        self.activate_prepared(prepared).await
    }

    pub async fn open_session(
        &self,
        id: String,
        req: OpenSessionRequest,
    ) -> session::Result<OpenedSession> {
        let prepared = self.prepare_internal(Some(id), req).await?;
        self.activate_prepared(prepared).await
    }

    /// 阶段 1：校验工作区/附加目录、检查会话空闲并连接 MCP，但不修改磁盘或激活会话。
    pub async fn prepare_open_session(
        &self,
        id: String,
        req: OpenSessionRequest,
    ) -> session::Result<PreparedSession> {
        self.prepare_internal(Some(id), req).await
    }

    /// 阶段 2：将已准备好的会话激活（如需落盘）并启动 `SessionActor`。
    /// 同一进程内若该会话 ID 仍有活动句柄未关闭，返回 `SessionError::Busy`，防止双标签互相写脏。
    pub async fn activate_prepared(
        &self,
        prepared: PreparedSession,
    ) -> session::Result<OpenedSession> {
        let session_id = prepared.state.session.id().to_owned();
        if self.active_actor(&session_id).is_some() {
            return Err(SessionError::Busy);
        }

        let runtime = self.inner.runtime.clone();
        let http = self.inner.http.clone();
        let PreparedSession {
            mut state,
            pending_settings,
            bridges,
            discover_local_mcp,
            non_interactive,
            pending_project_mcp,
            startup_warnings,
            eager_persist,
        } = prepared;

        if eager_persist {
            let session = state.session.clone();
            let settings = pending_settings.clone();
            runtime
                .spawn_blocking(move || session.activate(settings))
                .await
                .map_err(map_join_error)??;
            // 激活后可能更新了初始模式或模型，同步到运行时状态。
            let mut sink = std::collections::VecDeque::new();
            let _ = state.sync_session_settings_inner(&mut sink, false);
        }

        let (handle, snapshot, events, actor_ref) =
            actor::spawn_session_actor(actor::ActorConfig {
                runtime,
                state,
                http,
                bridges,
                discover_local_mcp,
                non_interactive,
                pending_project_mcp,
                startup_warnings,
                registry: Arc::clone(&self.inner.sessions),
            });
        let duplicated = {
            let mut map = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.retain(|_, actor| actor.is_alive());
            if map.contains_key(&session_id) {
                true
            } else {
                map.insert(session_id, actor_ref);
                false
            }
        };
        if duplicated {
            let _ = handle.close().await;
            return Err(SessionError::Busy);
        }
        Ok(OpenedSession {
            handle,
            snapshot,
            events,
        })
    }

    async fn prepare_internal(
        &self,
        id: Option<String>,
        req: OpenSessionRequest,
    ) -> session::Result<PreparedSession> {
        let manager = self.inner.manager.clone();
        let data_dir = manager.data_dir().to_path_buf();
        let http = self.inner.http.clone();
        let runtime = self.inner.runtime.clone();
        let OpenSessionRequest {
            cwd,
            initial_settings,
            settings_override,
            additional_directories,
            system_prompt_append,
            policy,
            bridges,
        } = req;

        let opening_existing = id.is_some();
        // 历史 Yolo、默认值、工作树复制和旧偏好都不能静默开启完全访问。
        let desktop_files = policy.desktop_files;
        let apply_settings = move |settings: &mut SessionSettings| {
            if let Some(override_fn) = &settings_override {
                override_fn(settings);
            }
            if desktop_files && settings.mode == AssistMode::Yolo {
                settings.mode = AssistMode::Off;
            }
        };
        // 预先验证工作区、附加目录和历史会话空闲状态，避免在无效或占用会话上启动 MCP。
        let (cwd, extra_dirs, session, pending_settings) = runtime
            .spawn_blocking(move || -> session::Result<_> {
                let cwd = workspace(&cwd)?;
                let extra_dirs = AdditionalDirectories::new(&cwd, &additional_directories)?;
                let session = match id {
                    Some(id) => {
                        let session = manager.inspect(&cwd, &id)?;
                        session.check_idle()?;
                        session
                    }
                    None => {
                        let mut settings =
                            initial_settings.unwrap_or_else(SessionSettings::defaults);
                        apply_settings(&mut settings);
                        manager.draft(cwd.clone(), settings)?
                    }
                };
                let mut pending_settings = session.settings();
                apply_settings(&mut pending_settings);
                Ok((cwd, extra_dirs, session, pending_settings))
            })
            .await
            .map_err(map_join_error)??;

        let (mcp_registry, pending_project_mcp, startup_warnings, discover_local_mcp) =
            match &policy.mcp {
                McpPolicy::Local => {
                    let cwd_for_mcp = cwd.clone();
                    let data_dir_for_mcp = data_dir.clone();
                    let inherit_user_mcp = self.inherit_user_mcp;
                    let auto_trust = policy.explicit_yes;
                    let (registry, pending, warnings) = runtime
                        .spawn_blocking(move || {
                            McpRegistry::for_workspace_with_user_config(
                                &cwd_for_mcp,
                                &data_dir_for_mcp,
                                auto_trust,
                                inherit_user_mcp,
                            )
                        })
                        .await
                        .map_err(map_join_error)?;
                    let warnings = warnings
                        .into_iter()
                        .map(|message| (NoticeKind::General, message))
                        .collect();
                    (registry, pending, warnings, true)
                }
                McpPolicy::HostProvided(specs) => {
                    let specs = specs.clone();
                    let (registry, failed) = runtime
                        .spawn(async move { McpRegistry::for_client(specs).await })
                        .await
                        .map_err(map_join_error)?;
                    let warnings = if failed > 0 {
                        vec![(
                            NoticeKind::McpDiscoveryFailed,
                            format!("无法获取 {failed} 个 MCP 服务的工具列表，已跳过。"),
                        )]
                    } else {
                        Vec::new()
                    };
                    (registry, None, warnings, false)
                }
                McpPolicy::Disabled => (McpRegistry::default(), None, Vec::new(), false),
            };

        let profile = policy.to_host_profile();
        let use_memory = policy.use_memory_by_default;
        let explicit_yes = policy.explicit_yes;
        let non_interactive = policy.non_interactive;
        let eager_persist = policy.eager_persist || opening_existing;
        let http_for_state = http.clone();
        let settings_label = pending_settings.backend.backend_label().to_owned();
        let disabled_mcp_servers = self.disabled_mcp_servers.clone();

        let state = runtime
            .spawn_blocking(move || -> session::Result<AgentState> {
                let mut registry = mcp_registry;
                if discover_local_mcp {
                    registry.inject_builtin_for_backend(&settings_label);
                    registry.disable_servers(disabled_mcp_servers);
                }
                let mut state = AgentState::for_session(session, registry, profile)?;
                state.set_http_client(http_for_state);
                state.set_use_memory(use_memory);
                state.set_explicit_yes(explicit_yes);
                state.configure_host_grants(extra_dirs, system_prompt_append.unwrap_or_default());
                Ok(state)
            })
            .await
            .map_err(map_join_error)??;

        Ok(PreparedSession {
            state,
            pending_settings,
            bridges,
            discover_local_mcp,
            non_interactive,
            pending_project_mcp,
            startup_warnings,
            eager_persist,
        })
    }
}
