//! GoldBot 共享 Agent 核心库，不依赖终端界面（TUI）、剪贴板或 ACP 协议 SDK。
//! 终端、ACP 适配器和 GPUI Kit 桌面客户端均通过本 crate 复用同一套会话与运行时核心。

pub(crate) mod agent;
pub(crate) mod cancel;
pub mod core;
pub(crate) mod credentials;
pub(crate) mod memory;
pub mod paths;
pub(crate) mod session;
pub(crate) mod tools;
pub mod types;
pub mod usage;

pub use crate::agent::provider::{
    FailureSeverity, IMAGE_LABEL, ImageError, ImageInput, ImageLimits, LlmBackend, LlmError,
    TransportKind, Usage, model_display_name,
};
pub use crate::agent::sub_agent::AgentView;
pub use crate::cancel::TurnCancel;
pub use crate::core::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalPolicy, ApprovalRequest, AttachmentError,
    AttachmentInput, CodexServerInfo, ContextBreakdown, ContextUsage, CoreConfig, CoreEngine,
    CoreEvent, EventReceiver, ExternalFileOp, FileBoundaryPolicy, FileDiff, HistoryItem,
    HostBridges, HttpClient, LoadedAttachment, MAX_ATTACHMENTS, MAX_IMAGE_ATTACHMENT_BYTES,
    MAX_TEXT_ATTACHMENT_BYTES, ManagedSkill, McpConsentId, McpConsentRequest, McpPolicy,
    McpStatusSummary, ModelCatalog, ModelEntry, NoticeKind, NoticeLevel, OpenSessionRequest,
    OpenedSession, PageRequest, PreparedSession, ProjectConfiguration, ProjectScope,
    ProviderSettings, QuestionId, QuestionRequest, QueuedMessage, RuntimeHandle, ServerSetting,
    ServerTransport, SessionFileHostFactory, SessionFilter, SessionHandle, SessionPage,
    SessionPolicy, SessionSnapshot, SessionTerminalFactory, SettingsOverride, TerminalFactory,
    ToolCallRecord, ToolOrigin, ToolOutputPart, ToolStatus, ToolUpdateRecord, TurnHistory,
    automation, load_and_validate_attachments, load_attachment, validate_attachments,
};
pub use crate::credentials::{
    create_template as ensure_dot_env_template, ensure_default_dot_env, normalize_api_key_value,
};
pub use crate::memory::{
    project::{MemoryEntry, ProjectStore},
    source::{MemoryMessage, MemorySource},
};
pub use crate::session::{
    ActivityState, ConversationWatcher, EmbeddedText, HistoryEvent, Result as SessionResult,
    SessionError, SessionInfo, Turn, TurnInput, TurnStatus, WorkerEvent, WorkerFailure,
    WorkerMessageKind, WorkerPhase, WorkerReport, workspace,
};
pub use crate::tools::AdditionalDirectories;
pub use crate::tools::atomic_file::write_private_file;
pub use crate::tools::file_edits::{BufferRead, FileHost, TextFileReader};
pub use crate::tools::mcp::{LocalServerSpec, RemoteServerSpec, ServerSpec};
pub use crate::tools::workspace_index::{
    WORKSPACE_FILE_LIMIT, WORKSPACE_MAX_MATCHES, WorkspaceSearchHandle, WorkspaceSearchOptions,
    WorkspaceSearchReceiver, WorkspaceSearchResults, format_file_mention, list_workspace_files,
    start_workspace_search, start_workspace_search_with_options,
};
pub use crate::tools::{command, git, terminal};
pub use crate::types::{
    AgentEvent, AssistMode, CommandTiming, CompactionDetails, CompactionReason, ModelRetry,
    Question, QuestionReply, SessionSettings, TodoItem, TodoStatus, ToolCategory, ToolName,
    ToolResult, tool_action_verb,
};

/// 检查指定工作区（或其上级目录）是否存在项目级 `AGENTS.md` 指令文件。
pub fn has_project_agents_md(workspace: &std::path::Path) -> bool {
    crate::agent::react::find_nearest_agents_md(workspace).is_some()
}
