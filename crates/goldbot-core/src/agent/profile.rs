//! 每次打开会话时由宿主提供。交互方式只决定输入输出，执行策略限定当前会话的权限上限。
//! 两者均不从会话文件恢复，运行中仍须按最新模式、路径和审批结果复核操作。

pub use crate::types::ProjectScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractionMode {
    #[cfg(test)]
    Interactive,
    Headless,
    Hosted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSource {
    Local { allow_setup: bool },
    HostProvided,
}

/// `AssistMode::Off`（Agent 模式）下需要人工审批的工具类别。
/// 通过策略显式声明，避免同一种会话模式因交互形态不同而隐式分叉。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalPolicy {
    pub file_edits: bool,
    pub safe_shell: bool,
    pub confirm_shell: bool,
    pub web_search: bool,
    pub memory: bool,
    pub mcp: bool,
}

impl ApprovalPolicy {
    /// 异步托管宿主默认策略（ACP / GPUI 桌面端）：Agent 模式下所有变更与外部工具逐项审批。
    pub const HOSTED_STRICT: Self = Self {
        file_edits: true,
        safe_shell: true,
        confirm_shell: true,
        web_search: true,
        memory: true,
        mcp: true,
    };

    /// 本地终端策略（TUI / `-p`）：Agent 模式下仅拦截需确认的 Shell 命令，其余常规操作直接执行。
    pub const LOCAL_SHELL_CONFIRM: Self = Self {
        file_edits: false,
        safe_shell: false,
        confirm_shell: true,
        web_search: false,
        memory: false,
        mcp: false,
    };
}

/// 工作区外原生文件访问边界策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FileBoundaryPolicy {
    /// 沿用基础 `restrict_files` 开关（终端、ACP 与通用托管预设）。
    #[default]
    Standard,
    /// 按会话模式动态管理工作区外原生文件边界：
    /// 计划模式允许内外只读，需要审批模式按目标/目录审批，完全访问放开内外读写，全程以能力凭据复核路径。
    ModeManagedExternal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionPolicy {
    pub project_scope: ProjectScope,
    pub restrict_files: bool,
    /// 工作区外原生文件边界模式。
    pub file_boundary: FileBoundaryPolicy,
    /// 命令每次须持有主循环签发的凭据；`AssistMode::Off` 下逐次单次授权，且拒绝文件访问后本轮禁 Shell。
    pub one_time_command_approval: bool,
    /// `AssistMode::Plan` 下禁用 Shell、项目验证命令与 `/undo`。
    pub plan_blocks_shell_and_undo: bool,
    pub allow_model_mode_change: bool,
    pub mcp_source: McpSource,
    pub allow_worker_model_override: bool,
    pub approval: ApprovalPolicy,
    /// 允许主代理在最终答复末尾顺带生成下一条用户追问建议。
    pub suggest_followup: bool,
}

impl ExecutionPolicy {
    pub const LOCAL: Self = Self {
        project_scope: ProjectScope::GitRoot,
        restrict_files: false,
        file_boundary: FileBoundaryPolicy::Standard,
        one_time_command_approval: false,
        plan_blocks_shell_and_undo: false,
        allow_model_mode_change: true,
        mcp_source: McpSource::Local { allow_setup: true },
        allow_worker_model_override: true,
        approval: ApprovalPolicy::LOCAL_SHELL_CONFIRM,
        suggest_followup: true,
    };

    pub const HOSTED: Self = Self {
        project_scope: ProjectScope::WorkspaceOnly,
        restrict_files: true,
        file_boundary: FileBoundaryPolicy::Standard,
        one_time_command_approval: false,
        plan_blocks_shell_and_undo: false,
        allow_model_mode_change: false,
        mcp_source: McpSource::HostProvided,
        allow_worker_model_override: false,
        approval: ApprovalPolicy::HOSTED_STRICT,
        suggest_followup: false,
    };

    /// 本机严格交互策略：异步统一审批 + 限制文件越界 + 保留 Git 根目录发现与子代理模型覆写。
    pub const INTERACTIVE_LOCAL: Self = Self {
        project_scope: ProjectScope::GitRoot,
        restrict_files: true,
        file_boundary: FileBoundaryPolicy::Standard,
        one_time_command_approval: false,
        plan_blocks_shell_and_undo: false,
        allow_model_mode_change: false,
        mcp_source: McpSource::Local { allow_setup: false },
        allow_worker_model_override: true,
        approval: ApprovalPolicy::HOSTED_STRICT,
        suggest_followup: true,
    };

    /// 是否按会话模式动态管理工作区外原生文件权限（并全程签发 `FilePermit` 复核）。
    pub fn uses_mode_managed_external_files(self) -> bool {
        self.file_boundary == FileBoundaryPolicy::ModeManagedExternal
    }

    /// 只判断宿主是否允许在当前模式下执行命令。启用逐次授权时执行前还需核对本次命令凭据。
    pub fn check_shell(self, mode: crate::types::AssistMode) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.plan_blocks_shell_and_undo || mode != crate::types::AssistMode::Plan,
            "计划模式不能执行 Shell 或项目验证命令"
        );
        Ok(())
    }

    pub fn uses_local_mcp(self) -> bool {
        matches!(self.mcp_source, McpSource::Local { .. })
    }

    pub fn allows_mcp_setup(self) -> bool {
        self.mcp_source == McpSource::Local { allow_setup: true }
    }
}

/// 只允许通过已适配的入口构造，避免声明宿主无法审批或执行的工具。
#[derive(Debug, Clone, Copy)]
pub struct HostProfile {
    interaction: InteractionMode,
    policy: ExecutionPolicy,
    image_enabled: &'static str,
    image_disabled: &'static str,
}

impl HostProfile {
    #[cfg(test)]
    pub const fn local(image_enabled: &'static str, image_disabled: &'static str) -> Self {
        Self {
            interaction: InteractionMode::Interactive,
            policy: ExecutionPolicy::LOCAL,
            image_enabled,
            image_disabled,
        }
    }

    #[cfg(test)]
    pub const fn headless(hint: &'static str) -> Self {
        Self {
            interaction: InteractionMode::Headless,
            ..Self::local(hint, hint)
        }
    }

    #[cfg(test)]
    pub const fn hosted(image_enabled: &'static str, image_disabled: &'static str) -> Self {
        Self::with_hosted_policy(ExecutionPolicy::HOSTED, image_enabled, image_disabled)
    }

    /// 供自研异步宿主（如 GPUI 桌面端）按正交执行策略构造，与 ACP 宿主策略解耦。
    pub const fn with_hosted_policy(
        policy: ExecutionPolicy,
        image_enabled: &'static str,
        image_disabled: &'static str,
    ) -> Self {
        Self {
            interaction: InteractionMode::Hosted,
            policy,
            image_enabled,
            image_disabled,
        }
    }

    pub fn policy(self) -> ExecutionPolicy {
        self.policy
    }

    pub fn image_hint(self, supported: bool) -> &'static str {
        if supported {
            self.image_enabled
        } else {
            self.image_disabled
        }
    }

    pub fn is_hosted(self) -> bool {
        self.interaction == InteractionMode::Hosted
    }

    pub fn is_headless(self) -> bool {
        self.interaction == InteractionMode::Headless
    }
}

#[cfg(test)]
impl Default for HostProfile {
    fn default() -> Self {
        Self::local(
            "This model accepts images.",
            "This model cannot accept images.",
        )
    }
}
