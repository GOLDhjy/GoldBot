use serde_json::Value;

use crate::agent::provider::LlmBackend;

/// 可回放的压缩信息仅包含原因和估算，不含任何模型消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Manual,
    Recovery,
    Budget,
    Images,
}

impl CompactionReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动压缩",
            Self::Recovery => "超限恢复",
            Self::Budget => "接近上下文上限",
            Self::Images => "历史图片过多",
        }
    }

    pub(crate) fn manual(self) -> bool {
        matches!(self, Self::Manual | Self::Recovery)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompactionDetails {
    pub reason: CompactionReason,
    pub before: u32,
    pub after: u32,
    pub fallback: bool,
    pub over_limit: bool,
}

/// 项目级配置、指令与技能发现范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectScope {
    GitRoot,
    WorkspaceOnly,
}

/// 所有入口共用的会话配置。单次模型请求使用开始时的快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSettings {
    pub mode: AssistMode,
    pub backend: LlmBackend,
}

/// 仅在当前打开的会话内有效，调用方不能构造或持久化重试许可。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelRetry {
    pub(crate) id: uuid::Uuid,
    pub(crate) message_count: usize,
    pub(crate) text_only: bool,
}

impl ModelRetry {
    /// 已有工具或多步进度时，仅允许取回文字答复。
    pub fn text_only(self) -> bool {
        self.text_only
    }
}

/// 仅保留参数解析失败的位置和已声明的名称，不保存原始调用或比较用的指纹。
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ArgumentDiagnostic {
    pub call: usize,
    pub kind: ArgumentIssue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArgumentIssue {
    InvalidJson,
    NotObject,
    DuplicateField,
    InvalidParameters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    Running,
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub label: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AssistMode {
    Off,
    #[default]
    Yolo,
    Plan,
}

impl AssistMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::Yolo,
            Self::Yolo => Self::Plan,
            Self::Plan => Self::Off,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Off => "agent",
            Self::Yolo => "yolo",
            Self::Plan => "plan",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Yolo => "Yolo",
            _ => self.id(),
        }
    }

    pub fn parse_llm_name(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase().replace(['-', ' '], "_");
        match normalized.as_str() {
            "agent" | "off" | "normal" => Some(Self::Off),
            "yolo" => Some(Self::Yolo),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }
}

/// 只有启动后的命令有计时数据。中断和超时分别记录。
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandTiming {
    pub duration_ms: u64,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub interrupted: bool,
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub exit_code: i32,
    pub output: String,
    pub timing: Option<CommandTiming>,
}

impl ToolResult {
    pub fn new(exit_code: i32, output: impl Into<String>) -> Self {
        Self {
            exit_code,
            output: output.into(),
            timing: None,
        }
    }

    pub(crate) fn interrupted(reason: &str, duration_ms: Option<u64>) -> Self {
        Self {
            exit_code: -1,
            output: reason.into(),
            timing: duration_ms.map(|duration_ms| CommandTiming {
                duration_ms,
                timed_out: false,
                interrupted: true,
            }),
        }
    }

    pub(crate) fn metadata(&self) -> Option<Value> {
        let timing = self.timing?;
        Some(if timing.interrupted {
            serde_json::json!({"exitCode":null, "durationMs":timing.duration_ms, "interrupted":true})
        } else {
            serde_json::json!({
                "exitCode": self.exit_code,
                "durationMs": timing.duration_ms,
                "timedOut": timing.timed_out
            })
        })
    }
}

/// 工具展示类别不参与授权判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    Read,
    Edit,
    Search,
    Execute,
    Fetch,
    Other,
}

/// 内置工具名单一真相来源；动态 MCP 工具继续使用运行时 `String`。
pub struct ToolName;

impl ToolName {
    pub const READ: &'static str = "read";
    pub const WRITE: &'static str = "write";
    pub const UPDATE: &'static str = "update";
    pub const SEARCH: &'static str = "search";
    pub const GLOB: &'static str = "glob";
    pub const SHELL: &'static str = "shell";
    pub const WEB_SEARCH: &'static str = "web_search";
    pub const MEMORY: &'static str = "memory";
    pub const MEMORY_SEARCH: &'static str = "memory_search";
    pub const MEMORY_ADD: &'static str = "memory_add";
    pub const MEMORY_UPDATE: &'static str = "memory_update";
    pub const MEMORY_INVALIDATE: &'static str = "memory_invalidate";

    pub(crate) fn is_memory(name: &str) -> bool {
        matches!(
            name,
            Self::MEMORY
                | Self::MEMORY_SEARCH
                | Self::MEMORY_ADD
                | Self::MEMORY_UPDATE
                | Self::MEMORY_INVALIDATE
        )
    }
    pub const SKILL: &'static str = "skill";
    pub const CREATE_MCP: &'static str = "create_mcp";
    pub const SUB_AGENT: &'static str = "sub_agent";
    pub const SPAWN_AGENT: &'static str = "spawn_agent";
    pub const SEND_MESSAGE: &'static str = "send_message";
    pub const RESUME_AGENT: &'static str = "resume_agent";
    pub const LIST_AGENTS: &'static str = "list_agents";
    pub const WAIT_AGENT: &'static str = "wait_agent";
    pub const CANCEL_AGENT: &'static str = "cancel_agent";
    pub const PLAN: &'static str = "plan";
    pub const TODO: &'static str = "todo";
    pub const SET_MODE: &'static str = "set_mode";
    pub const QUESTION: &'static str = "question";
    pub const FINAL: &'static str = "final";

    /// 判断是否为子智能体或任务图内部调度控制工具。
    /// 前端据此区分普通工具调用与由公开子任务事件呈现的控制协议，避免手工维护工具名白名单。
    pub fn is_worker_control(name: &str) -> bool {
        matches!(
            name,
            Self::SUB_AGENT
                | Self::SPAWN_AGENT
                | Self::SEND_MESSAGE
                | Self::RESUME_AGENT
                | Self::LIST_AGENTS
                | Self::WAIT_AGENT
                | Self::CANCEL_AGENT
        )
    }
}

impl ToolCategory {
    /// 按内置工具名返回默认展示类别；动态 MCP 工具或未知工具返回 `None`。
    pub fn from_tool_name(name: &str) -> Option<Self> {
        match name {
            ToolName::READ | ToolName::SKILL => Some(Self::Read),
            ToolName::WRITE | ToolName::UPDATE => Some(Self::Edit),
            ToolName::SEARCH | ToolName::GLOB => Some(Self::Search),
            ToolName::SHELL => Some(Self::Execute),
            ToolName::WEB_SEARCH => Some(Self::Fetch),
            name if ToolName::is_memory(name) => Some(Self::Other),
            ToolName::CREATE_MCP
            | ToolName::SUB_AGENT
            | ToolName::SPAWN_AGENT
            | ToolName::SEND_MESSAGE
            | ToolName::RESUME_AGENT
            | ToolName::LIST_AGENTS
            | ToolName::WAIT_AGENT
            | ToolName::CANCEL_AGENT
            | ToolName::PLAN
            | ToolName::TODO
            | ToolName::SET_MODE
            | ToolName::QUESTION
            | ToolName::FINAL => Some(Self::Other),
            _ => None,
        }
    }
}

/// 返回内置工具对应的中文展示动作动词，供子代理活动面板与前端时间线共用。
pub fn tool_action_verb(name: &str) -> Option<&'static str> {
    match name {
        ToolName::SHELL => Some("执行命令"),
        ToolName::READ => Some("读取文件"),
        ToolName::WRITE => Some("写入文件"),
        ToolName::UPDATE => Some("修改文件"),
        ToolName::SEARCH => Some("搜索内容"),
        ToolName::GLOB => Some("查找文件"),
        ToolName::WEB_SEARCH => Some("联网搜索"),
        ToolName::SKILL => Some("加载技能"),
        _ => None,
    }
}

/// 工作区外原生文件审批支持的操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalFileOp {
    Read,
    Search,
    Glob,
    Write,
    Update,
}

impl ExternalFileOp {
    /// 对应的内置工具名（与 `ToolName` 保持一致）。
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Read => ToolName::READ,
            Self::Search => ToolName::SEARCH,
            Self::Glob => ToolName::GLOB,
            Self::Write => ToolName::WRITE,
            Self::Update => ToolName::UPDATE,
        }
    }

    /// 是否属于写入或修改文件内容的编辑操作。
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write | Self::Update)
    }
}

impl std::fmt::Display for ExternalFileOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.tool_name())
    }
}

/// 工具来源分类，区分内置工具与 MCP 外部工具，避免前端通过标题前缀猜测语义。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOrigin {
    #[default]
    Builtin,
    Mcp,
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// 核心产生的可回放事件，实时交付与重新加载使用同一份数据。
    History(crate::session::HistoryEvent),
    TaskStarted,
    QueueChanged(Vec<String>),
    Stopped,
    Status(String),
    Notice(String),
    ModeChanged(AssistMode),
    ModelStarted,
    /// 仅在本地交互时使用，不写入历史，也不交给远程宿主。
    LocalPreview(String),
    ModelProgress(Option<String>),
    Agents(Vec<crate::agent::sub_agent::AgentView>),
    PlanText(String),

    TextDelta(String),
    /// 模型明确给出的可展示摘要，不包含原始推理。
    ThoughtSummary(String),
    Question(Question),
    Todo(Vec<TodoItem>),
    Usage {
        used: u32,
        size: u32,
        left: u32,
        compact: bool,
    },
    ShellOutput {
        id: String,
        text: String,
    },

    /// 供只能显示文本的宿主使用，不属于对话正文。
    WorkerProgress(String),

    Cancelled,
    Failed {
        message: String,
        llm_error: Option<crate::agent::provider::LlmError>,
    },

    /// 用户输入与模型收到的展开文本分开保存。
    UserTask {
        text: String,
    },
    Thinking {
        text: String,
    },
    PhaseSummary {
        text: String,
    },
    ToolCall {
        name: String,
        label: String,
        command: String,
        /// Show all lines of `command` in the live view (e.g. Explorer tree).
        /// When false only the first line is shown.
        multiline: bool,
    },
    ToolResult(ToolResult),
    NeedsConfirmation {
        command: String,
        #[allow(dead_code)]
        reason: String,
    },
    Final {
        summary: String,
    },
    /// 仅向本机宿主同步安全限长的预览，不可写入历史。
    ConversationCompacted {
        summary: String,
        messages_dropped: usize,
    },
}

impl AgentEvent {
    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            llm_error: None,
        }
    }
}

pub enum CommandReply {
    Run,
    Skip,
    Revise(String),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Question {
    pub text: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub allow_custom: bool,
    /// 第一项是否为模型推荐选项；回答仍使用干净选项文本，不附带推荐标签。
    #[serde(default)]
    pub recommended: bool,
}

impl Question {
    pub const MAX_ANSWER_CHARS: u32 = 8192;

    pub fn is_recommended(&self, index: usize) -> bool {
        self.recommended && index == 0
    }

    pub fn recommended_option(&self) -> Option<&str> {
        self.recommended
            .then(|| self.options.first().map(String::as_str))
            .flatten()
    }

    pub fn valid_answer(s: &str) -> bool {
        !s.trim().is_empty()
            && s.chars().count() <= Self::MAX_ANSWER_CHARS as usize
            && !s
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    }
}

pub enum QuestionReply {
    Answer(String),
    Declined,
    Cancelled,
    AwaitText,
}

/// 子代理的名称与工作指引，工具和权限仍由当前会话决定。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentIdentity {
    pub name: Option<String>,
    pub instructions: Option<String>,
    pub template: Option<String>,
}

impl AgentIdentity {
    pub(crate) fn valid_template_name(name: &str) -> bool {
        // 模板只接受无扩展名的单段名称，排除 Windows 设备名。
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        {
            return false;
        }
        let stem = name.to_ascii_uppercase();
        !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
            })
    }

    pub(crate) fn display_role(&self) -> Option<&str> {
        self.name.as_deref().or(self.template.as_deref())
    }

    pub(crate) fn title(&self, description: &str) -> String {
        match self.display_role() {
            Some(name) => format!("{name} · {description}"),
            None => description.to_owned(),
        }
    }
}

/// 主代理在当前会话中管理动态子智能体的操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    Spawn {
        description: String,
        prompt: String,
        identity: AgentIdentity,
    },
    Send {
        agent_id: u64,
        message: String,
    },
    Resume {
        agent_id: u64,
        description: Option<String>,
        message: String,
    },
    List,
    Wait {
        /// 未指定时领取任意一个尚未领取的结果。
        agent_id: Option<u64>,
        /// 等待回执的毫秒上限，到期只返回进度，不取消子代理。
        timeout_ms: Option<u64>,
    },
    Cancel {
        agent_id: u64,
    },
}

/// 单次精确或模糊文本替换块（对标 Pi `edit` 工具的 `edits[]` 项）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MemoryAction {
    Search { query: String },
    Add { note: String },
    Update { id: String, note: String },
    Invalidate { id: String },
}

impl MemoryAction {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Search { .. } => ToolName::MEMORY_SEARCH,
            Self::Add { .. } => ToolName::MEMORY_ADD,
            Self::Update { .. } => ToolName::MEMORY_UPDATE,
            Self::Invalidate { .. } => ToolName::MEMORY_INVALIDATE,
        }
    }
    pub(crate) fn writes(&self) -> bool {
        !matches!(self, Self::Search { .. })
    }
}

#[derive(Debug, Clone)]
pub enum LlmAction {
    Shell {
        command: String,
    },
    WebSearch {
        query: String,
    },
    Plan {
        content: String,
    },
    Question(Question),
    SetMode {
        mode: AssistMode,
    },
    Mcp {
        tool: String,
        arguments: Value,
    },
    Skill {
        name: String,
    },
    CreateMcp {
        config: Value,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    WriteFile {
        path: String,
        content: String,
    },
    UpdateFile {
        path: String,
        edits: Vec<TextEdit>,
    },
    SearchFiles {
        pattern: String,
        path: String,
    },
    GlobFiles {
        pattern: String,
        path: String,
    },
    ReadFile {
        path: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    /// 派发子Agent任务 DAG（一次性提交完整依赖图）
    SubAgent {
        graph: crate::agent::dag::TaskGraph,
    },
    Agent(AgentAction),
    /// 代号只取自产生调用的出站请求，不从模型参数读取。
    Memory {
        operation: MemoryAction,
        epoch: Option<uuid::Uuid>,
    },
    Final {
        summary: String,
    },
}

impl LlmAction {
    /// 跟随模型调用使用的函数名，供所有界面关联工具定义和执行事件。
    pub(crate) fn tool_name(&self) -> &str {
        match self {
            Self::ReadFile { .. } => ToolName::READ,
            Self::WriteFile { .. } => ToolName::WRITE,
            Self::UpdateFile { .. } => ToolName::UPDATE,
            Self::SearchFiles { .. } => ToolName::SEARCH,
            Self::GlobFiles { .. } => ToolName::GLOB,
            Self::Shell { .. } => ToolName::SHELL,
            Self::WebSearch { .. } => ToolName::WEB_SEARCH,
            Self::Memory { operation, .. } => operation.name(),
            Self::Skill { .. } => ToolName::SKILL,
            Self::Mcp { tool, .. } => tool,
            Self::CreateMcp { .. } => ToolName::CREATE_MCP,
            Self::SubAgent { .. } => ToolName::SUB_AGENT,
            Self::Agent(action) => match action {
                AgentAction::Spawn { .. } => ToolName::SPAWN_AGENT,
                AgentAction::Send { .. } => ToolName::SEND_MESSAGE,
                AgentAction::Resume { .. } => ToolName::RESUME_AGENT,
                AgentAction::List => ToolName::LIST_AGENTS,
                AgentAction::Wait { .. } => ToolName::WAIT_AGENT,
                AgentAction::Cancel { .. } => ToolName::CANCEL_AGENT,
            },
            Self::Plan { .. } => ToolName::PLAN,
            Self::Todo { .. } => ToolName::TODO,
            Self::SetMode { .. } => ToolName::SET_MODE,
            Self::Question(_) => ToolName::QUESTION,
            Self::Final { .. } => ToolName::FINAL,
        }
    }

    /// 内置动作的默认展示类别；动态 MCP 动作按其服务元数据决定，默认回落为 `Other`。
    pub(crate) fn tool_category(&self) -> ToolCategory {
        ToolCategory::from_tool_name(self.tool_name()).unwrap_or(ToolCategory::Other)
    }

    /// 原生文件操作的强类型枚举。动态工具名称不参与文件授权。
    pub(crate) fn file_operation(&self) -> Option<ExternalFileOp> {
        Some(match self {
            Self::ReadFile { .. } => ExternalFileOp::Read,
            Self::SearchFiles { .. } => ExternalFileOp::Search,
            Self::GlobFiles { .. } => ExternalFileOp::Glob,
            Self::WriteFile { .. } => ExternalFileOp::Write,
            Self::UpdateFile { .. } => ExternalFileOp::Update,
            _ => return None,
        })
    }

    pub(crate) fn is_file_edit(&self) -> bool {
        matches!(self, Self::WriteFile { .. } | Self::UpdateFile { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::{AssistMode, ExternalFileOp, LlmAction, ToolCategory, ToolName, tool_action_verb};

    #[test]
    fn assist_mode_default_is_yolo() {
        assert_eq!(AssistMode::default(), AssistMode::Yolo);
    }

    #[test]
    fn assist_mode_cycle_off_to_yolo() {
        assert_eq!(AssistMode::Off.cycle(), AssistMode::Yolo);
    }

    #[test]
    fn assist_mode_cycle_yolo_to_plan() {
        assert_eq!(AssistMode::Yolo.cycle(), AssistMode::Plan);
    }

    #[test]
    fn assist_mode_cycle_plan_to_off() {
        assert_eq!(AssistMode::Plan.cycle(), AssistMode::Off);
    }

    #[test]
    fn assist_mode_parse_llm_aliases() {
        assert_eq!(AssistMode::parse_llm_name("agent"), Some(AssistMode::Off));
        assert_eq!(AssistMode::parse_llm_name("normal"), Some(AssistMode::Off));
        assert_eq!(AssistMode::parse_llm_name("yolo"), Some(AssistMode::Yolo));
        assert_eq!(AssistMode::parse_llm_name("plan"), Some(AssistMode::Plan));
        assert_eq!(AssistMode::parse_llm_name("unknown"), None);
    }

    #[test]
    fn tool_category_serde_round_trips_all_variants() {
        let cases = [
            (ToolCategory::Read, "\"read\""),
            (ToolCategory::Edit, "\"edit\""),
            (ToolCategory::Search, "\"search\""),
            (ToolCategory::Execute, "\"execute\""),
            (ToolCategory::Fetch, "\"fetch\""),
            (ToolCategory::Other, "\"other\""),
        ];
        for (category, expected_json) in cases {
            let encoded = serde_json::to_string(&category).unwrap();
            assert_eq!(encoded, expected_json);
            let decoded: ToolCategory = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, category);
        }
        assert!(serde_json::from_str::<ToolCategory>("\"unknown\"").is_err());
    }

    #[test]
    fn tool_category_from_tool_name_and_action_verb_stay_consistent() {
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::READ),
            Some(ToolCategory::Read)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::SKILL),
            Some(ToolCategory::Read)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::WRITE),
            Some(ToolCategory::Edit)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::UPDATE),
            Some(ToolCategory::Edit)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::SEARCH),
            Some(ToolCategory::Search)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::GLOB),
            Some(ToolCategory::Search)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::SHELL),
            Some(ToolCategory::Execute)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::WEB_SEARCH),
            Some(ToolCategory::Fetch)
        );
        assert_eq!(
            ToolCategory::from_tool_name(ToolName::MEMORY),
            Some(ToolCategory::Other)
        );
        assert_eq!(ToolCategory::from_tool_name("mcp_custom_tool"), None);

        let verbs = [
            (ToolName::READ, "读取文件"),
            (ToolName::WRITE, "写入文件"),
            (ToolName::UPDATE, "修改文件"),
            (ToolName::SEARCH, "搜索内容"),
            (ToolName::GLOB, "查找文件"),
            (ToolName::SHELL, "执行命令"),
            (ToolName::WEB_SEARCH, "联网搜索"),
            (ToolName::SKILL, "加载技能"),
        ];
        for (name, expected) in verbs {
            assert_eq!(tool_action_verb(name), Some(expected));
        }
        assert_eq!(tool_action_verb(ToolName::MEMORY), None);
        assert_eq!(tool_action_verb("mcp_custom"), None);

        let read = LlmAction::ReadFile {
            path: "src/lib.rs".into(),
            offset: None,
            limit: None,
        };
        assert_eq!(read.tool_name(), ToolName::READ);
        assert_eq!(read.tool_category(), ToolCategory::Read);
        assert_eq!(read.file_operation(), Some(ExternalFileOp::Read));

        let ops = [
            (ExternalFileOp::Read, ToolName::READ, false),
            (ExternalFileOp::Search, ToolName::SEARCH, false),
            (ExternalFileOp::Glob, ToolName::GLOB, false),
            (ExternalFileOp::Write, ToolName::WRITE, true),
            (ExternalFileOp::Update, ToolName::UPDATE, true),
        ];
        for (op, name, is_write) in ops {
            assert_eq!(op.tool_name(), name);
            assert_eq!(op.to_string(), name);
            assert_eq!(op.is_write(), is_write);
        }
    }

    #[test]
    fn tool_name_is_worker_control_covers_only_delegation_tools() {
        for name in [
            ToolName::SUB_AGENT,
            ToolName::SPAWN_AGENT,
            ToolName::SEND_MESSAGE,
            ToolName::RESUME_AGENT,
            ToolName::LIST_AGENTS,
            ToolName::WAIT_AGENT,
            ToolName::CANCEL_AGENT,
        ] {
            assert!(ToolName::is_worker_control(name), "{name}");
        }
        for name in [
            ToolName::READ,
            ToolName::WRITE,
            ToolName::UPDATE,
            ToolName::SEARCH,
            ToolName::GLOB,
            ToolName::SHELL,
            ToolName::WEB_SEARCH,
            ToolName::MEMORY,
            ToolName::SKILL,
            ToolName::CREATE_MCP,
            ToolName::PLAN,
            ToolName::TODO,
            ToolName::SET_MODE,
            ToolName::QUESTION,
            ToolName::FINAL,
            "mcp_spawn_agent",
            "",
        ] {
            assert!(!ToolName::is_worker_control(name), "{name}");
        }
    }
}
