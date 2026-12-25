//! 面向 GPUI、ACP 与其他异步宿主的强类型事件、快照与交互请求模型。

use std::path::PathBuf;

use serde_json::Value;
use uuid::Uuid;

use super::history::{HistoryItem, ToolCallRecord};
use crate::{
    agent::approval::{Choice, Scope},
    session::TurnStatus,
    tools::mcp::McpStartupStatus,
    types::{Question, SessionSettings},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApprovalId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QuestionId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct McpConsentId(pub Uuid);

/// 项目工作区内发现、需宿主显式授权后才允许启动的 MCP 服务清单。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConsentRequest {
    pub id: McpConsentId,
    pub workspace: PathBuf,
    pub servers: Vec<String>,
    pub config_paths: Vec<PathBuf>,
}

/// 供界面展示与分组的审批范围摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalKind {
    WriteFile(PathBuf),
    UpdateFile(PathBuf),
    ShellCommand(String),
    VerificationCommand(String),
    McpTool { name: String, arguments: Value },
    WebSearch(String),
    SaveMemory(String),
}

impl ApprovalKind {
    pub(crate) fn from_scope(scope: &Scope) -> Self {
        match scope {
            Scope::Write(path) => Self::WriteFile(path.clone()),
            Scope::Update(path) => Self::UpdateFile(path.clone()),
            Scope::Shell(cmd) => Self::ShellCommand(cmd.clone()),
            Scope::Verification(cmd) => Self::VerificationCommand(cmd.clone()),
            Scope::Mcp(name, args) => Self::McpTool {
                name: name.clone(),
                arguments: args.clone(),
            },
            Scope::Search(query) => Self::WebSearch(query.clone()),
            Scope::Memory(note) => Self::SaveMemory(note.clone()),
        }
    }

    /// 用于桌面端“本会话允许/拒绝…”按钮的中文动作说明。
    pub fn session_scope_label(&self) -> &'static str {
        match self {
            Self::WriteFile(_) => "写入此文件",
            Self::UpdateFile(_) => "按行修改此文件",
            Self::ShellCommand(_) => "执行完全相同的命令",
            Self::VerificationCommand(_) => "执行完全相同的项目验证命令",
            Self::McpTool { .. } => "以相同参数调用此工具",
            Self::WebSearch(_) => "搜索相同内容",
            Self::SaveMemory(_) => "保存相同记忆",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub id: ApprovalId,
    pub kind: ApprovalKind,
    /// 与时间线工具卡片共享同一个 `toolCallId`、标题、参数与强类型 diff 预览。
    pub tool_call: ToolCallRecord,
    pub worker_id: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    RejectOnce,
    AllowSession,
    RejectSession,
}

impl From<ApprovalDecision> for Choice {
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::AllowOnce => Self::AllowOnce,
            ApprovalDecision::RejectOnce => Self::RejectOnce,
            ApprovalDecision::AllowSession => Self::AllowSession,
            ApprovalDecision::RejectSession => Self::RejectSession,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuestionRequest {
    pub id: QuestionId,
    pub question: Question,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: u32,
    pub size: u32,
    pub left: u32,
    pub should_compact: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpStatusSummary {
    pub ok: Vec<(String, usize)>,
    pub failed: Vec<String>,
}

impl From<McpStartupStatus> for McpStatusSummary {
    fn from(status: McpStartupStatus) -> Self {
        Self {
            ok: status.ok,
            failed: status.failed,
        }
    }
}

/// 供界面零锁读取的会话运行态快照。
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub id: String,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub title: Option<String>,
    pub settings: SessionSettings,
    pub running: bool,
    pub use_memory: bool,
    pub pending_question: Option<(String, Vec<String>)>,
    pub queued_messages: Vec<String>,
    pub context_usage: Option<ContextUsage>,
    pub skills: Vec<String>,
    pub commands: Vec<crate::tools::command::Command>,
    pub mcp_status: McpStatusSummary,
    pub supports_images: bool,
}

/// 推送给宿主的统一核心事件流，不含终端渲染状态或协议特定字段。
/// 助手流式正文块统一经由 `HistoryAppended(HistoryItem::AssistantText { text })` 推送，与回放共用同一结构。
/// 每轮开始时通过 `TurnStarted { input }` 携带本轮用户输入（含手动提交与自动出队的排队追问）。
#[derive(Debug, Clone)]
pub enum CoreEvent {
    TurnStarted { input: Vec<HistoryItem> },
    TurnFinished { status: TurnStatus },
    ThoughtSummary(String),
    HistoryAppended(HistoryItem),
    ShellOutput { id: String, text: String },
    WorkerProgress(String),
    ContextUsage(ContextUsage),
    SettingsChanged(SessionSettings),
    TitleChanged(String),
    QueueChanged(Vec<String>),
    QueuedMessagesReturned(Vec<String>),
    ApprovalRequested(ApprovalRequest),
    ApprovalCancelled { id: ApprovalId },
    QuestionRequested(QuestionRequest),
    QuestionCancelled { id: QuestionId },
    McpConsentRequested(McpConsentRequest),
    McpStatusChanged(McpStatusSummary),
    Notice { level: NoticeLevel, message: String },
    Failed(String),
}
