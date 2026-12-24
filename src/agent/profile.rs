//! 每次打开会话时由宿主提供。交互方式只决定输入输出，执行策略限定当前会话的权限上限。
//! 两者均不从会话文件恢复，运行中仍须按最新模式、路径和审批结果复核操作。

use crate::types::AssistMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InteractionMode {
    Interactive,
    Headless,
    Hosted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectScope {
    GitRoot,
    WorkspaceOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpSource {
    Local { allow_setup: bool },
    HostProvided,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExecutionPolicy {
    pub project_scope: ProjectScope,
    pub restrict_files: bool,
    pub allow_model_mode_change: bool,
    pub mcp_source: McpSource,
    pub worker_read_only: bool,
    pub allow_worker_model_override: bool,
}

impl ExecutionPolicy {
    pub const LOCAL: Self = Self {
        project_scope: ProjectScope::GitRoot,
        restrict_files: false,
        allow_model_mode_change: true,
        mcp_source: McpSource::Local { allow_setup: true },
        worker_read_only: false,
        allow_worker_model_override: true,
    };

    pub const HOSTED: Self = Self {
        project_scope: ProjectScope::WorkspaceOnly,
        restrict_files: true,
        allow_model_mode_change: false,
        mcp_source: McpSource::HostProvided,
        worker_read_only: true,
        allow_worker_model_override: false,
    };

    pub fn uses_local_mcp(self) -> bool {
        matches!(self.mcp_source, McpSource::Local { .. })
    }

    pub fn allows_mcp_setup(self) -> bool {
        self.mcp_source == McpSource::Local { allow_setup: true }
    }

    pub fn worker_read_only_in(self, mode: AssistMode) -> bool {
        self.worker_read_only || mode == AssistMode::Plan
    }
}

/// 只允许通过已适配的入口构造，避免声明宿主无法审批或执行的工具。
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostProfile {
    interaction: InteractionMode,
    policy: ExecutionPolicy,
    image_enabled: &'static str,
    image_disabled: &'static str,
}

impl HostProfile {
    pub const fn local(image_enabled: &'static str, image_disabled: &'static str) -> Self {
        Self {
            interaction: InteractionMode::Interactive,
            policy: ExecutionPolicy::LOCAL,
            image_enabled,
            image_disabled,
        }
    }

    pub const fn headless(hint: &'static str) -> Self {
        Self {
            interaction: InteractionMode::Headless,
            ..Self::local(hint, hint)
        }
    }

    pub const fn hosted(image_enabled: &'static str, image_disabled: &'static str) -> Self {
        Self {
            interaction: InteractionMode::Hosted,
            policy: ExecutionPolicy::HOSTED,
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
