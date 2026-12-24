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
    McpStatusSummary, NoticeLevel, QuestionId, QuestionRequest, SessionSnapshot,
};
pub use handle::{EventReceiver, SessionHandle};
pub use history::{
    FileDiff, HistoryItem, ToolCallRecord, ToolOutputPart, ToolStatus, ToolUpdateRecord,
    TurnHistory,
};
pub use policy::{HostBridges, McpPolicy, OpenSessionRequest, SessionPolicy, TerminalFactory};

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
    tools::{AdditionalDirectories, mcp::McpRegistry},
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
    _owned: Option<OwnedRuntime>,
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
            .map_err(|_| SessionError::Storage)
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
            .map_err(|_| SessionError::Storage)?
    }

    pub async fn rename_session(&self, id: String, title: String) -> session::Result<String> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.set_title(&id, &title))
            .await
            .map_err(|_| SessionError::Storage)?
    }

    pub async fn delete_session(&self, id: String) -> session::Result<()> {
        let manager = self.inner.manager.clone();
        self.inner
            .runtime
            .spawn_blocking(move || manager.delete(&id))
            .await
            .map_err(|_| SessionError::Storage)?
    }

    pub async fn create_session(&self, req: OpenSessionRequest) -> session::Result<OpenedSession> {
        self.open_internal(None, req).await
    }

    pub async fn open_session(
        &self,
        id: String,
        req: OpenSessionRequest,
    ) -> session::Result<OpenedSession> {
        self.open_internal(Some(id), req).await
    }

    async fn open_internal(
        &self,
        id: Option<String>,
        req: OpenSessionRequest,
    ) -> session::Result<OpenedSession> {
        let manager = self.inner.manager.clone();
        let http = self.inner.http.clone();
        let runtime = self.inner.runtime.clone();
        let OpenSessionRequest {
            cwd,
            initial_settings,
            additional_directories,
            system_prompt_append,
            policy,
            bridges,
        } = req;

        let (mcp_registry, discover_local_mcp) = match &policy.mcp {
            McpPolicy::Local => {
                let (registry, _warnings) = runtime
                    .spawn_blocking(McpRegistry::from_env)
                    .await
                    .map_err(|_| SessionError::Storage)?;
                (registry, true)
            }
            McpPolicy::HostProvided(specs) => {
                let specs = specs.clone();
                let (registry, _) = runtime
                    .spawn(async move { McpRegistry::for_client(specs).await })
                    .await
                    .map_err(|_| SessionError::Storage)?;
                (registry, false)
            }
            McpPolicy::Disabled => (McpRegistry::default(), false),
        };

        let profile = policy.to_host_profile();
        let use_memory = policy.use_memory_by_default;
        let explicit_yes = policy.explicit_yes;
        let eager_persist = policy.eager_persist;
        let http_for_state = http.clone();

        let state = runtime
            .spawn_blocking(move || -> session::Result<AgentState> {
                let cwd = workspace(&cwd)?;
                let extra_dirs = AdditionalDirectories::new(&cwd, &additional_directories)?;
                let session = match id {
                    Some(id) => manager.open(&cwd, &id)?,
                    None => {
                        let settings = initial_settings.unwrap_or_else(SessionSettings::defaults);
                        if eager_persist {
                            manager.create(cwd.clone(), settings)?
                        } else {
                            manager.draft(cwd.clone(), settings)?
                        }
                    }
                };
                let mut registry = mcp_registry;
                if discover_local_mcp {
                    let label = session.settings().backend.backend_label();
                    registry.inject_builtin_for_backend(label);
                }
                let mut state = AgentState::for_session(session, registry, profile)?;
                state.set_http_client(http_for_state);
                state.set_use_memory(use_memory);
                state.set_explicit_yes(explicit_yes);
                state.configure_host_grants(extra_dirs, system_prompt_append.unwrap_or_default());
                Ok(state)
            })
            .await
            .map_err(|_| SessionError::Storage)??;

        let (handle, snapshot, events) =
            handle::spawn_session_actor(runtime, state, http, bridges, discover_local_mcp);
        Ok(OpenedSession {
            handle,
            snapshot,
            events,
        })
    }
}
