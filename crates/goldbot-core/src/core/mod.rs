//! 面向 GPUI / 桌面端 / 独立宿主的顶层引擎入口。
//! `CoreEngine` 内部持有独立的 Tokio 运行时句柄，外部前端无需处于 Tokio 上下文中即可安全调用。

mod events;
mod handle;
mod history;
mod policy;
#[cfg(test)]
mod tests;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;

pub use events::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, ContextUsage, CoreEvent,
    McpConsentId, McpConsentRequest, McpStatusSummary, NoticeLevel, QuestionId, QuestionRequest,
    SessionSnapshot,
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

pub use crate::agent::profile::ApprovalPolicy;
use crate::{
    agent::{
        provider::{LlmBackend, build_http_client},
        state::AgentState,
    },
    paths,
    session::{
        self, SessionError, SessionInfo, SessionManager,
        settings::{configured, model_id},
        workspace,
    },
    tools::{
        AdditionalDirectories,
        mcp::{McpRegistry, ProjectMcpBundle},
    },
    types::SessionSettings,
};

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub data_dir: PathBuf,
    pub http_client: Option<reqwest::Client>,
}

impl Default for CoreConfig {
    fn default() -> Self {
        Self {
            data_dir: paths::data_dir(),
            http_client: None,
        }
    }
}

impl CoreConfig {
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            http_client: None,
        }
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
    pub thought_levels: &'static [&'static str],
    pub supports_images: bool,
    pub configured: bool,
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
                thought_levels: backend.thought_levels(),
                supports_images: backend.supports_images(),
                configured: configured(&backend),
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
    startup_warnings: Vec<String>,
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
    sessions: Mutex<Vec<tokio::sync::mpsc::WeakUnboundedSender<handle::SessionCommand>>>,
    _owned: Option<OwnedRuntime>,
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
}

impl CoreEngine {
    /// 启动独立 Tokio 后台运行时，供 GPUI 等非 Tokio 前端直接调用。
    pub fn start(config: CoreConfig) -> Result<Self> {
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
            inner: Arc::new(CoreInner {
                manager: SessionManager::new(config.data_dir),
                http,
                runtime: handle,
                sessions: Mutex::new(Vec::new()),
                _owned: Some(OwnedRuntime {
                    runtime: Mutex::new(Some(rt)),
                }),
            }),
        })
    }

    /// 复用调用方已有的 Tokio 运行时（适合 TUI / ACP / 异步测试）。
    pub fn with_runtime(config: CoreConfig, runtime: tokio::runtime::Handle) -> Result<Self> {
        let http = match config.http_client {
            Some(client) => client,
            None => build_http_client()?,
        };
        Ok(Self {
            inner: Arc::new(CoreInner {
                manager: SessionManager::new(config.data_dir),
                http,
                runtime,
                sessions: Mutex::new(Vec::new()),
                _owned: None,
            }),
        })
    }

    pub fn data_dir(&self) -> &Path {
        self.inner.manager.data_dir()
    }

    pub fn catalog(&self) -> ModelCatalog {
        ModelCatalog::current()
    }

    /// 持久化并立即在进程内生效指定后端的 API Key（不使用 `unsafe set_var`），并通知活动会话刷新内建 MCP 凭据。
    pub fn update_api_key(&self, key_name: &str, key_value: &str) -> Result<()> {
        crate::agent::credentials::persist_api_key(self.data_dir(), key_name, key_value)?;
        if let Ok(mut list) = self.inner.sessions.lock() {
            list.retain(|weak| {
                let Some(tx) = weak.upgrade() else {
                    return false;
                };
                tx.send(handle::SessionCommand::RefreshCredentials).is_ok()
            });
        }
        Ok(())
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
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.set_title(&id, &title))
            .await
            .map_err(map_join_error)?
    }

    pub async fn delete_session(&self, id: String) -> session::Result<()> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.delete(&id))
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
    pub async fn activate_prepared(
        &self,
        prepared: PreparedSession,
    ) -> session::Result<OpenedSession> {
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

        let (handle, snapshot, events, weak_cmd) =
            handle::spawn_session_actor(handle::ActorConfig {
                runtime,
                state,
                http,
                bridges,
                discover_local_mcp,
                non_interactive,
                pending_project_mcp,
                startup_warnings,
            });
        if let Ok(mut list) = self.inner.sessions.lock() {
            list.retain(|weak| weak.strong_count() > 0);
            list.push(weak_cmd);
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
                        if let Some(override_fn) = &settings_override {
                            override_fn(&mut settings);
                        }
                        manager.draft(cwd.clone(), settings)?
                    }
                };
                let mut pending_settings = session.settings();
                if let Some(override_fn) = &settings_override {
                    override_fn(&mut pending_settings);
                }
                Ok((cwd, extra_dirs, session, pending_settings))
            })
            .await
            .map_err(map_join_error)??;

        let (mcp_registry, pending_project_mcp, startup_warnings, discover_local_mcp) =
            match &policy.mcp {
                McpPolicy::Local => {
                    let cwd_for_mcp = cwd.clone();
                    let data_dir_for_mcp = data_dir.clone();
                    let auto_trust = policy.explicit_yes;
                    let (registry, pending, warnings) = runtime
                        .spawn_blocking(move || {
                            McpRegistry::for_workspace(&cwd_for_mcp, &data_dir_for_mcp, auto_trust)
                        })
                        .await
                        .map_err(map_join_error)?;
                    (registry, pending, warnings, true)
                }
                McpPolicy::HostProvided(specs) => {
                    let specs = specs.clone();
                    let (registry, failed) = runtime
                        .spawn(async move { McpRegistry::for_client(specs).await })
                        .await
                        .map_err(map_join_error)?;
                    let warnings = if failed > 0 {
                        vec![format!("无法获取 {failed} 个 MCP 服务的工具列表，已跳过。")]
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

        let state = runtime
            .spawn_blocking(move || -> session::Result<AgentState> {
                let mut registry = mcp_registry;
                if discover_local_mcp {
                    registry.inject_builtin_for_backend(&settings_label);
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
