//! GoldBot 共享 Agent 核心库，不依赖终端界面（TUI）、剪贴板或 ACP 协议 SDK。
//! 终端、ACP 适配器以及未来的 GPUI 客户端均通过本 crate 复用同一套会话与运行时核心。

pub mod agent;
pub mod core;
pub mod memory;
pub mod paths;
pub mod session;
pub mod tools;
pub mod types;

pub use crate::agent::provider::{ImageError, ImageInput, ImageLimits};
pub use crate::core::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalPolicy, ApprovalRequest, ContextUsage,
    CoreConfig, CoreEngine, CoreEvent, EventReceiver, FileDiff, HistoryItem, HostBridges,
    HttpClient, McpConsentId, McpConsentRequest, McpPolicy, McpStatusSummary, ModelCatalog,
    ModelEntry, NoticeLevel, OpenSessionRequest, OpenedSession, PageRequest, PreparedSession,
    QuestionId, QuestionRequest, RuntimeHandle, SessionFileHostFactory, SessionFilter,
    SessionHandle, SessionPage, SessionPolicy, SessionSnapshot, SessionTerminalFactory,
    SettingsOverride, TerminalFactory, ToolCallRecord, ToolOutputPart, ToolStatus,
    ToolUpdateRecord, TurnHistory,
};
pub use crate::session::{
    ActivityState, EmbeddedText, HistoryEvent, SessionError, SessionInfo, TurnInput, TurnStatus,
    WorkerEvent,
};
