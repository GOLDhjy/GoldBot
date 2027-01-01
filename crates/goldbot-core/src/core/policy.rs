//! 正交会话策略与宿主能力桥接。将执行策略与具体交互框架彻底解耦。

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use uuid::Uuid;

use crate::{
    agent::profile::{
        ApprovalPolicy, ExecutionPolicy, FileBoundaryPolicy, HostProfile, McpSource, ProjectScope,
    },
    tools::{file_edits::FileHost, mcp::ServerSpec, terminal::Terminal},
    types::{AssistMode, SessionSettings},
};

/// 宿主自定义命令执行桥接（默认使用本机终端执行器）。
pub type TerminalFactory = Arc<dyn Fn(&str, Option<Uuid>) -> Option<Terminal> + Send + Sync>;

/// 按会话 ID 延迟构造文件宿主桥接（适合新建会话前尚未生成会话 ID 的宿主，如 ACP）。
pub type SessionFileHostFactory = Arc<dyn Fn(&str) -> FileHost + Send + Sync>;

/// 按会话 ID 延迟构造终端桥接。
pub type SessionTerminalFactory =
    Arc<dyn Fn(&str, &str, Option<Uuid>) -> Option<Terminal> + Send + Sync>;

/// 会话配置覆盖回调（例如 ACP 在恢复历史会话后叠加 `configOptions`）。
pub type SettingsOverride = Arc<dyn Fn(&mut SessionSettings) + Send + Sync>;

/// 会话 MCP 来源策略。
#[derive(Debug, Clone, Default)]
pub enum McpPolicy {
    /// 发现本机配置的 MCP 服务（并随后端注入内置服务）；项目内未信任 MCP 会先请求确认。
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
    /// 工作区外原生文件边界策略（默认 `Standard`，交互桌面可选择 `ModeManagedExternal`）。
    pub file_boundary: FileBoundaryPolicy,
    /// 命令每次须持有主循环签发凭据；`AssistMode::Off` 下强制逐次单次授权，拒文件后本轮禁 Shell。
    pub one_time_command_approval: bool,
    /// `AssistMode::Plan` 下禁用 Shell、项目验证命令与 `/undo`。
    pub plan_blocks_shell_and_undo: bool,
    /// 新建或重新打开会话时强制将 `AssistMode::Yolo` 重置为 `AssistMode::Off`，禁止静默继承完全访问。
    pub reset_yolo_on_open: bool,
    pub allow_model_mode_change: bool,
    pub allow_worker_model_override: bool,
    pub allow_mcp_setup: bool,
    pub approval: ApprovalPolicy,
    pub mcp: McpPolicy,
    /// 兼容旧宿主，忽略旧的注入意愿，实际状态只取项目开关。
    pub use_memory_by_default: bool,
    pub explicit_yes: bool,
    /// `true` 表示无交互模式：遇到需人工审批的操作直接拒绝，提问回退为待文本回答。
    pub non_interactive: bool,
    /// `false` 表示新建会话先以草稿存在，首轮提交时再落盘；`true` 表示立即创建会话文件。
    pub eager_persist: bool,
    /// `true` 表示主代理在最终答复末尾顺带生成下一条追问建议。
    pub suggest_followup: bool,
    pub image_enabled_hint: &'static str,
    pub image_disabled_hint: &'static str,
}

impl SessionPolicy {
    /// 本机交互式严格策略：Git 根目录发现、限制文件越界、逐项审批与本地 MCP。
    pub fn interactive_local() -> Self {
        Self {
            project_scope: ProjectScope::GitRoot,
            restrict_files: true,
            file_boundary: FileBoundaryPolicy::Standard,
            one_time_command_approval: false,
            plan_blocks_shell_and_undo: false,
            reset_yolo_on_open: false,
            allow_model_mode_change: false,
            allow_worker_model_override: true,
            allow_mcp_setup: false,
            approval: ApprovalPolicy::HOSTED_STRICT,
            mcp: McpPolicy::Local,
            use_memory_by_default: false,
            explicit_yes: false,
            non_interactive: false,
            eager_persist: false,
            suggest_followup: true,
            image_enabled_hint: "This model accepts image attachments provided by the client.",
            image_disabled_hint: "This model cannot accept images. Select a vision model before attaching images.",
        }
    }

    /// 本机桌面交互策略：在严格交互基线上启用按模式管理的外部文件边界、
    /// 计划模式禁用命令与撤销、命令逐次单次授权及打开会话重置完全访问。
    pub fn desktop_interactive() -> Self {
        Self {
            file_boundary: FileBoundaryPolicy::ModeManagedExternal,
            one_time_command_approval: true,
            plan_blocks_shell_and_undo: true,
            reset_yolo_on_open: true,
            ..Self::interactive_local()
        }
    }

    /// 无人值守只读策略：限定工作区范围、禁用 MCP、无交互且禁止子代理覆写模型。
    pub fn unattended_readonly() -> Self {
        Self {
            project_scope: ProjectScope::WorkspaceOnly,
            restrict_files: true,
            file_boundary: FileBoundaryPolicy::Standard,
            one_time_command_approval: false,
            plan_blocks_shell_and_undo: false,
            reset_yolo_on_open: false,
            allow_model_mode_change: false,
            allow_worker_model_override: false,
            allow_mcp_setup: false,
            approval: ApprovalPolicy::HOSTED_STRICT,
            mcp: McpPolicy::Disabled,
            use_memory_by_default: false,
            explicit_yes: false,
            non_interactive: true,
            eager_persist: false,
            suggest_followup: false,
            image_enabled_hint: "This model accepts image attachments provided by the client.",
            image_disabled_hint: "This model cannot accept images. Select a vision model before attaching images.",
        }
    }

    /// 外部编辑器 / ACP 宿主策略（唯一真相来源，供 `src/acp/` 直接复用）。
    pub fn acp_hosted(servers: BTreeMap<String, ServerSpec>) -> Self {
        Self {
            project_scope: ProjectScope::WorkspaceOnly,
            restrict_files: true,
            file_boundary: FileBoundaryPolicy::Standard,
            one_time_command_approval: false,
            plan_blocks_shell_and_undo: false,
            reset_yolo_on_open: false,
            allow_model_mode_change: false,
            allow_worker_model_override: false,
            allow_mcp_setup: false,
            approval: ApprovalPolicy::HOSTED_STRICT,
            mcp: McpPolicy::HostProvided(servers),
            use_memory_by_default: false,
            explicit_yes: false,
            non_interactive: false,
            eager_persist: true,
            suggest_followup: false,
            image_enabled_hint: "This model accepts image blocks sent by the ACP client. Attachment controls depend on the client.",
            image_disabled_hint: "This model cannot accept images. Select a vision model in the ACP client before attaching images.",
        }
    }

    /// 交互式终端策略：Git 根目录、允许模式/子代理覆写、仅对需确认命令弹窗审批、本地 MCP。
    pub fn terminal_local(explicit_yes: bool) -> Self {
        Self {
            project_scope: ProjectScope::GitRoot,
            restrict_files: false,
            file_boundary: FileBoundaryPolicy::Standard,
            one_time_command_approval: false,
            plan_blocks_shell_and_undo: false,
            reset_yolo_on_open: false,
            allow_model_mode_change: true,
            allow_worker_model_override: true,
            allow_mcp_setup: true,
            approval: ApprovalPolicy::LOCAL_SHELL_CONFIRM,
            mcp: McpPolicy::Local,
            use_memory_by_default: false,
            explicit_yes,
            non_interactive: false,
            eager_persist: false,
            suggest_followup: true,
            image_enabled_hint: "This model accepts images. The user can paste clipboard images with Ctrl+V in the terminal.",
            image_disabled_hint: "This model cannot accept images. If the user asks to inspect an image, tell them to switch to a vision model with /model.",
        }
    }

    /// 无交互批处理/单次任务策略。
    pub fn headless(explicit_yes: bool) -> Self {
        Self {
            project_scope: ProjectScope::GitRoot,
            restrict_files: false,
            file_boundary: FileBoundaryPolicy::Standard,
            one_time_command_approval: false,
            plan_blocks_shell_and_undo: false,
            reset_yolo_on_open: false,
            allow_model_mode_change: true,
            allow_worker_model_override: true,
            allow_mcp_setup: true,
            approval: ApprovalPolicy::LOCAL_SHELL_CONFIRM,
            mcp: McpPolicy::Local,
            use_memory_by_default: false,
            explicit_yes,
            non_interactive: true,
            eager_persist: false,
            suggest_followup: false,
            image_enabled_hint: "Headless mode accepts only text for new input.",
            image_disabled_hint: "Headless mode accepts only text for new input.",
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
            file_boundary: self.file_boundary,
            one_time_command_approval: self.one_time_command_approval,
            plan_blocks_shell_and_undo: self.plan_blocks_shell_and_undo,
            allow_model_mode_change: self.allow_model_mode_change,
            mcp_source,
            allow_worker_model_override: self.allow_worker_model_override,
            approval: self.approval,
            suggest_followup: self.suggest_followup,
        }
    }

    pub(crate) fn to_host_profile(&self) -> HostProfile {
        HostProfile::with_hosted_policy(
            self.to_execution_policy(),
            self.image_enabled_hint,
            self.image_disabled_hint,
        )
    }
}

impl Default for SessionPolicy {
    fn default() -> Self {
        Self::interactive_local()
    }
}

/// 可选宿主文件/终端桥接。留空时统一使用本机磁盘和本机终端。
#[derive(Default, Clone)]
pub struct HostBridges {
    pub fs: Option<FileHost>,
    pub terminal: Option<TerminalFactory>,
    pub fs_for_session: Option<SessionFileHostFactory>,
    pub terminal_for_session: Option<SessionTerminalFactory>,
}

impl HostBridges {
    pub fn with_session_fs(mut self, factory: SessionFileHostFactory) -> Self {
        self.fs_for_session = Some(factory);
        self
    }

    pub fn with_session_terminal(mut self, factory: SessionTerminalFactory) -> Self {
        self.terminal_for_session = Some(factory);
        self
    }

    pub(crate) fn bind_session(self, session_id: &str) -> Self {
        let fs = self
            .fs
            .or_else(|| self.fs_for_session.as_ref().map(|f| f(session_id)));
        let terminal = self.terminal.or_else(|| {
            self.terminal_for_session.map(|factory| {
                let sid = session_id.to_owned();
                Arc::new(move |tool_id: &str, worker: Option<Uuid>| factory(&sid, tool_id, worker))
                    as TerminalFactory
            })
        });
        Self {
            fs,
            terminal,
            fs_for_session: None,
            terminal_for_session: None,
        }
    }
}

/// 创建或重新打开会话的参数。附加目录、追加指令与策略仅在本次打开期间生效。
#[derive(Clone)]
pub struct OpenSessionRequest {
    pub cwd: PathBuf,
    pub initial_settings: Option<SessionSettings>,
    pub settings_override: Option<SettingsOverride>,
    pub additional_directories: Vec<PathBuf>,
    pub system_prompt_append: Option<String>,
    pub policy: SessionPolicy,
    pub bridges: HostBridges,
}

impl OpenSessionRequest {
    /// 本机严格交互会话预设（使用 `SessionPolicy::interactive_local()`）。
    pub fn interactive_local(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            initial_settings: None,
            settings_override: None,
            additional_directories: Vec::new(),
            system_prompt_append: None,
            policy: SessionPolicy::interactive_local(),
            bridges: HostBridges::default(),
        }
    }

    /// 本机桌面交互会话预设：新窗口与重开均重置完全访问，并启用外部文件边界与逐次命令授权。
    pub fn desktop_interactive(cwd: impl Into<PathBuf>) -> Self {
        Self::interactive_local(cwd).with_policy(SessionPolicy::desktop_interactive())
    }

    /// 终端（TUI 或 `-p` 无头模式）会话预设。
    pub fn terminal(cwd: impl Into<PathBuf>, headless: bool, explicit_yes: bool) -> Self {
        Self {
            cwd: cwd.into(),
            initial_settings: None,
            settings_override: None,
            additional_directories: Vec::new(),
            system_prompt_append: None,
            policy: if headless {
                SessionPolicy::headless(explicit_yes)
            } else {
                SessionPolicy::terminal_local(explicit_yes)
            },
            bridges: HostBridges::default(),
        }
    }

    /// 无人值守只读会话预设：强制 `AssistMode::Plan` 并使用 `SessionPolicy::unattended_readonly()`。
    pub fn unattended_readonly(cwd: impl Into<PathBuf>) -> Self {
        let mut settings = SessionSettings::defaults();
        settings.mode = AssistMode::Plan;
        Self {
            cwd: cwd.into(),
            initial_settings: Some(settings),
            settings_override: None,
            additional_directories: Vec::new(),
            system_prompt_append: None,
            policy: SessionPolicy::unattended_readonly(),
            bridges: HostBridges::default(),
        }
    }

    pub fn with_initial_settings(mut self, settings: SessionSettings) -> Self {
        self.initial_settings = Some(settings);
        self
    }

    pub fn with_settings_override(mut self, override_fn: SettingsOverride) -> Self {
        self.settings_override = Some(override_fn);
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
