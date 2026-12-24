//! 正交会话策略与宿主能力桥接。将执行策略与具体交互框架彻底解耦。

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use uuid::Uuid;

use crate::{
    agent::profile::{ExecutionPolicy, HostProfile, McpSource, ProjectScope},
    tools::{file_edits::FileHost, mcp::ServerSpec, terminal::Terminal},
    types::SessionSettings,
};

/// 宿主自定义命令执行桥接（默认使用本机终端执行器）。
pub type TerminalFactory = Arc<dyn Fn(&str, Option<Uuid>) -> Option<Terminal> + Send + Sync>;

/// 会话 MCP 来源策略。
#[derive(Debug, Clone, Default)]
pub enum McpPolicy {
    /// 发现本机配置的 MCP 服务（并随后端注入内置服务）。
    #[default]
    Local,
    /// 仅连接宿主显式传入的 MCP 服务列表（用于 ACP 等外部宿主）。
    HostProvided(BTreeMap<String, ServerSpec>),
    /// 禁用所有 MCP 服务。
    Disabled,
}

/// 正交会话执行策略，不与终端/ACP/GPUI 形态绑定。
#[derive(Debug, Clone)]
pub struct SessionPolicy {
    pub project_scope: ProjectScope,
    pub restrict_files: bool,
    pub allow_model_mode_change: bool,
    pub allow_worker_model_override: bool,
    pub allow_mcp_setup: bool,
    pub mcp: McpPolicy,
    pub use_memory_by_default: bool,
    pub explicit_yes: bool,
    /// `false` 表示新建会话先以草稿存在，首轮提交时再落盘；`true` 表示立即创建会话文件。
    pub eager_persist: bool,
}

impl SessionPolicy {
    /// GPUI 等本机自研桌面客户端的推荐默认策略。
    pub fn desktop_local() -> Self {
        Self {
            project_scope: ProjectScope::GitRoot,
            restrict_files: true,
            allow_model_mode_change: false,
            allow_worker_model_override: true,
            allow_mcp_setup: false,
            mcp: McpPolicy::Local,
            use_memory_by_default: false,
            explicit_yes: false,
            eager_persist: false,
        }
    }

    /// 外部编辑器 / ACP 宿主策略。
    pub fn acp_hosted(servers: BTreeMap<String, ServerSpec>) -> Self {
        Self {
            project_scope: ProjectScope::WorkspaceOnly,
            restrict_files: true,
            allow_model_mode_change: false,
            allow_worker_model_override: false,
            allow_mcp_setup: false,
            mcp: McpPolicy::HostProvided(servers),
            use_memory_by_default: false,
            explicit_yes: false,
            eager_persist: false,
        }
    }

    /// 无交互批处理/单次任务策略。
    pub fn headless(explicit_yes: bool) -> Self {
        Self {
            project_scope: ProjectScope::GitRoot,
            restrict_files: false,
            allow_model_mode_change: true,
            allow_worker_model_override: true,
            allow_mcp_setup: explicit_yes,
            mcp: McpPolicy::Local,
            use_memory_by_default: false,
            explicit_yes,
            eager_persist: false,
        }
    }

    pub fn to_execution_policy(&self) -> ExecutionPolicy {
        let mcp_source = match &self.mcp {
            McpPolicy::Local => McpSource::Local {
                allow_setup: self.allow_mcp_setup,
            },
            McpPolicy::HostProvided(_) | McpPolicy::Disabled => McpSource::HostProvided,
        };
        ExecutionPolicy {
            project_scope: self.project_scope,
            restrict_files: self.restrict_files,
            allow_model_mode_change: self.allow_model_mode_change,
            mcp_source,
            allow_worker_model_override: self.allow_worker_model_override,
        }
    }

    pub(crate) fn to_host_profile(&self) -> HostProfile {
        HostProfile::with_hosted_policy(
            self.to_execution_policy(),
            "This model accepts image attachments provided by the client.",
            "This model cannot accept images. Select a vision model before attaching images.",
        )
    }
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self::desktop_local()
    }
}

/// 可选宿主文件/终端桥接。留空时统一使用本机磁盘和本机终端。
#[derive(Default, Clone)]
pub struct HostBridges {
    pub fs: Option<FileHost>,
    pub terminal: Option<TerminalFactory>,
}

/// 创建或重新打开会话的参数。附加目录、追加指令与策略仅在本次打开期间生效。
#[derive(Clone)]
pub struct OpenSessionRequest {
    pub cwd: PathBuf,
    pub initial_settings: Option<SessionSettings>,
    pub additional_directories: Vec<PathBuf>,
    pub system_prompt_append: Option<String>,
    pub policy: SessionPolicy,
    pub bridges: HostBridges,
}

impl OpenSessionRequest {
    pub fn desktop(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            initial_settings: None,
            additional_directories: Vec::new(),
            system_prompt_append: None,
            policy: SessionPolicy::desktop_local(),
            bridges: HostBridges::default(),
        }
    }

    pub fn with_initial_settings(mut self, settings: SessionSettings) -> Self {
        self.initial_settings = Some(settings);
        self
    }

    pub fn with_additional_directories(mut self, dirs: Vec<PathBuf>) -> Self {
        self.additional_directories = dirs;
        self
    }

    pub fn with_system_prompt_append(mut self, append: impl Into<String>) -> Self {
        self.system_prompt_append = Some(append.into());
        self
    }

    pub fn with_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_bridges(mut self, bridges: HostBridges) -> Self {
        self.bridges = bridges;
        self
    }
}
