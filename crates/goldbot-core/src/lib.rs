//! GoldBot 共享 Agent 核心库，不依赖终端界面（TUI）、剪贴板或 ACP 协议 SDK。
//! 终端、ACP 适配器和 GPUI Kit 桌面客户端均通过本 crate 复用同一套会话与运行时核心。

pub mod agent;
pub mod core;
pub mod memory;
pub mod paths;
pub mod session;
pub mod tools;
pub mod types;

pub use crate::agent::provider::{ImageError, ImageInput, ImageLimits, model_display_name};
pub use crate::core::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalPolicy, ApprovalRequest, AttachmentInput,
    CodexServerInfo, ContextUsage, CoreConfig, CoreEngine, CoreEvent, EventReceiver, FileDiff,
    HistoryItem, HostBridges, HttpClient, LoadedAttachment, MAX_ATTACHMENTS,
    MAX_IMAGE_ATTACHMENT_BYTES, MAX_TEXT_ATTACHMENT_BYTES, ManagedSkill, McpConsentId,
    McpConsentRequest, McpPolicy, McpStatusSummary, ModelCatalog, ModelEntry, NoticeKind,
    NoticeLevel, OpenSessionRequest, OpenedSession, PageRequest, PreparedSession,
    ProjectConfiguration, ProviderSettings, QuestionId, QuestionRequest,
    RECOMMENDED_SKILL_TEMPLATES, RuntimeHandle, ServerSetting, ServerTransport,
    SessionFileHostFactory, SessionFilter, SessionHandle, SessionPage, SessionPolicy,
    SessionSnapshot, SessionTerminalFactory, SettingsOverride, SkillTemplate, TerminalFactory,
    ToolCallRecord, ToolOrigin, ToolOutputPart, ToolStatus, ToolUpdateRecord, TurnHistory,
    automation, load_and_validate_attachments, load_attachment, validate_attachments,
};
pub use crate::session::{
    ActivityState, EmbeddedText, HistoryEvent, Result as SessionResult, SessionAutoApproval,
    SessionError, SessionInfo, TurnInput, TurnStatus, WorkerEvent, workspace,
};
pub use crate::tools::atomic_file::write_private_file;
pub use crate::tools::workspace_index::{
    WORKSPACE_FILE_LIMIT, WORKSPACE_MAX_MATCHES, WorkspaceSearchHandle, WorkspaceSearchOptions,
    WorkspaceSearchReceiver, WorkspaceSearchResults, format_file_mention, list_workspace_files,
    start_workspace_search, start_workspace_search_with_options,
};
pub use crate::tools::{command, git};
