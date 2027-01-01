//! 面向 GPUI、ACP 与其他异步宿主的强类型事件、快照与交互请求模型。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use serde_json::Value;
use uuid::Uuid;

use super::history::{HistoryItem, ToolCallRecord};
pub use crate::types::ExternalFileOp;
use crate::{
    agent::{
        approval::{ApprovalScope, Choice, CommandApproval},
        provider::{LlmError, Usage},
        sub_agent::AgentView,
    },
    session::TurnStatus,
    tools::mcp::McpStartupStatus,
    types::{Question, SessionSettings, TodoItem},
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
    /// 外部文件在用户允许前不可读取或生成差异。会话授权仅适用于同类操作。
    ExternalFile {
        operation: ExternalFileOp,
        target: PathBuf,
        directory: PathBuf,
        write: bool,
    },
    WriteFile(PathBuf),
    UpdateFile(PathBuf),
    ShellCommand {
        command: String,
        /// 由核心绑定并复核的实际命令工作目录；未绑定时交互端应拒绝批准。
        cwd: Option<PathBuf>,
        /// 为 `true` 时只允许单次批准（`ApprovalDecision::AllowOnce`）。
        once_only: bool,
    },
    VerificationCommand {
        command: String,
        /// 由核心绑定并复核的实际命令工作目录；未绑定时交互端应拒绝批准。
        cwd: Option<PathBuf>,
        /// 为 `true` 时只允许单次批准（`ApprovalDecision::AllowOnce`）。
        once_only: bool,
    },
    McpTool {
        name: String,
        arguments: Value,
    },
    CreateMcp {
        summary: String,
    },
    WebSearch(String),
    SaveMemory(String),
}

impl ApprovalKind {
    pub(crate) fn from_scope(scope: &ApprovalScope, command: Option<&CommandApproval>) -> Self {
        match scope {
            ApprovalScope::ExternalFile {
                operation,
                target,
                directory,
                write,
            } => Self::ExternalFile {
                operation: *operation,
                target: target.clone(),
                directory: directory.clone(),
                write: *write,
            },
            ApprovalScope::Write(path) => Self::WriteFile(path.clone()),
            ApprovalScope::Update(path) => Self::UpdateFile(path.clone()),
            ApprovalScope::Shell(cmd) => Self::ShellCommand {
                command: cmd.clone(),
                cwd: command.map(|meta| meta.cwd.clone()),
                once_only: command.is_some_and(|meta| meta.once_only),
            },
            ApprovalScope::Verification(cmd) => Self::VerificationCommand {
                command: cmd.clone(),
                cwd: command.map(|meta| meta.cwd.clone()),
                once_only: command.is_some_and(|meta| meta.once_only),
            },
            ApprovalScope::Mcp(name, args) => Self::McpTool {
                name: name.clone(),
                arguments: args.clone(),
            },
            ApprovalScope::CreateMcp { summary, .. } => Self::CreateMcp {
                summary: summary.clone(),
            },
            ApprovalScope::Search(query) => Self::WebSearch(query.clone()),
            ApprovalScope::Memory(_, _, note) => Self::SaveMemory(note.clone()),
        }
    }

    /// 用于交互界面“本会话允许/拒绝…”按钮的中文动作说明。
    pub fn session_scope_label(&self) -> &'static str {
        match self {
            Self::ExternalFile { write: true, .. } => "修改此目录及子目录中的文件",
            Self::ExternalFile { write: false, .. } => "读取此目录及子目录中的文件",
            Self::WriteFile(_) => "写入此文件",
            Self::UpdateFile(_) => "修改此文件",
            Self::ShellCommand { .. } => "执行完全相同的命令",
            Self::VerificationCommand { .. } => "执行完全相同的项目验证命令",
            Self::McpTool { .. } => "以相同参数调用此工具",
            Self::CreateMcp { .. } => "保存此 MCP 服务配置",
            Self::WebSearch(_) => "搜索相同内容",
            Self::SaveMemory(_) => "相同的记忆操作",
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    AllowOnce,
    RejectOnce,
    AllowSession,
    RejectSession,
    Revise(String),
}

impl From<ApprovalDecision> for Choice {
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::AllowOnce => Self::AllowOnce,
            ApprovalDecision::RejectOnce => Self::RejectOnce,
            ApprovalDecision::AllowSession => Self::AllowSession,
            ApprovalDecision::RejectSession => Self::RejectSession,
            ApprovalDecision::Revise(note) => Self::Revise(note),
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

/// 通知事件的语义类别，供前端做结构化分流，避免匹配自然语言文案。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NoticeKind {
    #[default]
    General,
    McpDiscoveryFailed,
}

/// 单次输入的互斥估算分项。只含数字，不包含原始提示、路径、工具参数或私有推理。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub system: u32,
    pub conversation: u32,
    pub summaries: u32,
    pub tool_definitions: u32,
    pub tool_calls: u32,
    pub tool_results: u32,
    pub attachments: u32,
    /// 消息封装、协议固定成本与当前供应商实际回放的推理。
    pub overhead: u32,
}

impl ContextBreakdown {
    pub fn total(self) -> u32 {
        [
            self.system,
            self.conversation,
            self.summaries,
            self.tool_definitions,
            self.tool_calls,
            self.tool_results,
            self.attachments,
            self.overhead,
        ]
        .into_iter()
        .fold(0, u32::saturating_add)
    }
}

/// 会话当前的输入估算。真实用量仅由供应商回执计入 usage。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: u32,
    pub size: u32,
    /// 保留旧接口语义，尚未扣除输出预留的输入余量。
    pub left: u32,
    pub should_compact: bool,
    pub breakdown: ContextBreakdown,
    /// 最近一次收到正常响应的任务请求，包含临时提示与当次允许的记忆。重开或换模后为空。
    pub last_request: Option<ContextBreakdown>,
    pub reserved: u32,
    pub input_limit: u32,
    pub available: u32,
    pub fallback_window: bool,
    pub output_known: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpStatusSummary {
    pub ok: Vec<(String, usize)>,
    pub failed: Vec<String>,
    /// 按服务分组的已发现工具原名，仅用于展示，不包含工具描述、参数或配置。
    pub tools: Arc<BTreeMap<String, Vec<String>>>,
    /// 使用远程传输的服务名，包含发现失败和由宿主停用的服务。
    pub remote: Arc<BTreeSet<String>>,
    /// 本次打开时，宿主按名停用且在有效配置中实际存在的服务。
    pub disabled: Arc<BTreeSet<String>>,
    /// 由当前工作区根目录 mcp_servers.json 提供且已通过信任检查的服务。
    pub project: Arc<BTreeSet<String>>,
    /// 当前模型后端实际注入的内置服务，包含被宿主停用的条目。
    pub builtin: Arc<BTreeSet<String>>,
    /// 每个服务最近一次实际发现工具的耗时，单位为毫秒。未发现时不填。
    pub startup_ms: Arc<BTreeMap<String, u64>>,
    /// 全部已发现工具的声明估算，实际请求还受会话模式和工具数量上限影响。
    pub tool_tokens: Arc<BTreeMap<String, usize>>,
}

impl From<McpStartupStatus> for McpStatusSummary {
    fn from(status: McpStartupStatus) -> Self {
        Self {
            ok: status.ok,
            failed: status.failed,
            tools: status.tools,
            remote: status.remote,
            disabled: status.disabled,
            project: status.project,
            builtin: status.builtin,
            startup_ms: status.startup_ms,
            tool_tokens: status.tool_tokens,
        }
    }
}

impl McpStatusSummary {
    /// 判断指定名称的服务是否已在当前会话中登记（在线、失败或停用）。
    pub fn contains_server(&self, name: &str) -> bool {
        self.ok.iter().any(|(n, _)| n == name)
            || self.failed.iter().any(|n| n == name)
            || self.disabled.contains(name)
    }

    /// 判断项目配置文件中的同名服务是否已在当前会话中作为项目来源加载。
    pub fn is_project_server_linked(&self, name: &str) -> bool {
        self.project.contains(name) && self.contains_server(name)
    }

    /// 判断 Codex 全局配置中的服务是否属于“未接入当前会话”的外部只读条目。
    /// 远程或停用的 Codex 服务不会被核心导入，与项目或内置服务同名的会话条目来自其他来源。
    pub fn is_external_codex_server(&self, server: &crate::tools::mcp::CodexServerInfo) -> bool {
        server.remote
            || !server.enabled
            || !self.contains_server(&server.name)
            || self.project.contains(&server.name)
            || self.builtin.contains(&server.name)
    }

    /// 过滤出未接入当前会话的外部 Codex 配置条目。
    pub fn external_codex_servers<'a>(
        &'a self,
        codex_servers: &'a [crate::tools::mcp::CodexServerInfo],
    ) -> impl Iterator<Item = &'a crate::tools::mcp::CodexServerInfo> {
        codex_servers
            .iter()
            .filter(|server| self.is_external_codex_server(server))
    }
}

/// 仅在当前会话中有效。自动开始下一轮时保留条目标识，更新操作凭据。
#[derive(Debug, Clone)]
pub struct QueuedMessage {
    pub id: Uuid,
    pub text: Arc<str>,
    pub sending: bool,
    /// 用于绑定该条的立即发送按钮，换轮后旧操作自动失效。
    pub request: Uuid,
}

/// 供界面零锁读取的会话运行态快照。
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    /// 只有失败轮次成功提交并释放占用后才可用。
    pub model_retry: Option<crate::ModelRetry>,
    pub id: String,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub title: Option<String>,
    pub settings: SessionSettings,
    pub running: bool,
    pub compacting: bool,
    pub show_thinking: bool,
    pub message_count: usize,
    pub total_usage: Usage,
    pub verification_failed: bool,
    pub verification_label: Option<String>,
    pub use_memory: bool,
    pub pending_question: Option<Question>,
    pub todos: Vec<TodoItem>,
    /// 仅当前打开句柄可续派的动态成员 UUID。历史回放不授予续派能力。
    pub resumable_workers: Vec<String>,
    pub queued_messages: Vec<String>,
    /// 与文本队列一同发布，供需要操作单条消息的宿主使用。
    pub queued_followups: Arc<[QueuedMessage]>,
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
    TurnStarted {
        input: Vec<HistoryItem>,
    },
    TurnFinished {
        status: TurnStatus,
        /// 仅成功提交的完成轮次可含最终模型正文。排除工具前言、验证报告和流式重复片段。
        /// 仅供实时展示，不应再次追加到历史。
        final_reply: Option<String>,
        /// 已完成轮次的总用时，与重新打开时的 TurnHistory 一致。
        duration_ms: Option<u64>,
    },
    ModelStarted,
    ModelProgress(Option<String>),
    Status(String),
    ThoughtSummary(String),
    AgentsChanged(Vec<AgentView>),
    TodosChanged(Vec<TodoItem>),
    HistoryAppended(HistoryItem),
    ShellOutput {
        id: String,
        text: String,
    },
    WorkerProgress(String),
    ContextUsage(ContextUsage),
    SettingsChanged(SessionSettings),
    TitleChanged(String),
    /// 模型在最终答复末尾顺带预测的下一条追问建议（仅内存保留，不写入历史）。
    FollowUpSuggestion(Option<String>),
    QueueChanged(Vec<String>),
    QueuedMessagesReturned(Vec<String>),
    ApprovalRequested(ApprovalRequest),
    ApprovalCancelled {
        id: ApprovalId,
    },
    QuestionRequested(QuestionRequest),
    QuestionCancelled {
        id: QuestionId,
    },
    McpConsentRequested(McpConsentRequest),
    McpStatusChanged(McpStatusSummary),
    Notice {
        level: NoticeLevel,
        kind: NoticeKind,
        message: String,
    },
    Failed {
        message: String,
        llm_error: Option<LlmError>,
    },
}
