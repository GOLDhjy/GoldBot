use std::collections::VecDeque;

use serde_json::Value;

use crate::agent::provider::LlmBackend;

/// 所有入口共用的会话配置。单次模型请求使用开始时的快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSettings {
    pub mode: AssistMode,
    pub backend: LlmBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    Running,
    Done,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub label: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedInput {
    pub(crate) text: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct InputQueue {
    items: VecDeque<QueuedInput>,
}

impl InputQueue {
    pub(crate) fn push(&mut self, text: String) -> usize {
        self.items.push_back(QueuedInput { text });
        self.items.len()
    }

    pub(crate) fn pop(&mut self) -> Option<QueuedInput> {
        self.items.pop_front()
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn labels(&self) -> Vec<String> {
        self.items.iter().map(|item| item.text.clone()).collect()
    }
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

    pub(crate) fn id(self) -> &'static str {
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
    pub(crate) fn new(exit_code: i32, output: impl Into<String>) -> Self {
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
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolCategory {
    Read,
    Edit,
    Search,
    Execute,
    Fetch,
    Other,
}

#[derive(Debug, Clone)]
pub(crate) enum AgentEvent {
    /// 核心产生的可回放事件，实时交付与重新加载使用同一份数据。
    History(crate::session::HistoryEvent),
    TaskStarted,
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
    Plan(crate::session::HistoryEvent),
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
    Failed(String),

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
    /// 上下文压缩完成后向 TUI 面板发出的持久事件。
    ConversationCompacted {
        summary: String,
        messages_dropped: usize,
    },
}

#[derive(Debug, Clone)]
pub struct Question {
    pub text: String,
    pub options: Vec<String>,
    pub allow_custom: bool,
}

impl Question {
    pub(crate) const MAX_ANSWER_CHARS: u32 = 8192;

    pub(crate) fn valid_answer(s: &str) -> bool {
        !s.trim().is_empty()
            && s.trim() != "<user_input>"
            && s.chars().count() <= Self::MAX_ANSWER_CHARS as usize
            && !s
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    }
}

pub(crate) enum QuestionReply {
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

    pub(crate) fn title(&self, description: &str) -> String {
        match self.name.as_deref().or(self.template.as_deref()) {
            Some(name) => format!("{name} · {description}"),
            None => description.to_owned(),
        }
    }
}

/// 主代理在当前轮次中管理后台子代理的操作。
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
        message: String,
    },
    List,
    Wait {
        /// 未指定时领取任意一个尚未领取的结果。
        agent_id: Option<u64>,
    },
    Cancel {
        agent_id: u64,
    },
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
        line_start: usize,
        line_end: usize,
        new_string: String,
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
    /// 将一条长期记忆保存到当前项目。
    Memory {
        note: String,
    },
    Final {
        summary: String,
    },
}

impl LlmAction {
    /// 跟随模型调用使用的函数名，供所有界面关联工具定义和执行事件。
    pub(crate) fn tool_name(&self) -> &str {
        match self {
            Self::ReadFile { .. } => "read",
            Self::WriteFile { .. } => "write",
            Self::UpdateFile { .. } => "update",
            Self::SearchFiles { .. } => "search",
            Self::GlobFiles { .. } => "glob",
            Self::Shell { .. } => "shell",
            Self::WebSearch { .. } => "web_search",
            Self::Memory { .. } => "memory",
            Self::Skill { .. } => "skill",
            Self::Mcp { tool, .. } => tool,
            Self::CreateMcp { .. } => "create_mcp",
            Self::SubAgent { .. } => "sub_agent",
            Self::Agent(action) => match action {
                AgentAction::Spawn { .. } => "spawn_agent",
                AgentAction::Send { .. } => "send_message",
                AgentAction::Resume { .. } => "resume_agent",
                AgentAction::List => "list_agents",
                AgentAction::Wait { .. } => "wait_agent",
                AgentAction::Cancel { .. } => "cancel_agent",
            },
            Self::Plan { .. } => "plan",
            Self::Todo { .. } => "todo",
            Self::SetMode { .. } => "set_mode",
            Self::Question(_) => "question",
            Self::Final { .. } => "final",
        }
    }

    /// 只并行执行本地只读操作。技能会改变上下文，外部工具另有审批和执行规则。
    pub(crate) fn is_parallel_read(&self) -> bool {
        matches!(
            self,
            Self::ReadFile { .. } | Self::SearchFiles { .. } | Self::GlobFiles { .. }
        )
    }

    pub(crate) fn is_file_edit(&self) -> bool {
        matches!(self, Self::WriteFile { .. } | Self::UpdateFile { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::{AssistMode, InputQueue};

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
    fn input_queue_preserves_fifo_order() {
        let mut queue = InputQueue::default();
        queue.push("first".to_string());
        queue.push("second".to_string());

        assert_eq!(queue.pop().map(|item| item.text), Some("first".to_string()));
        assert_eq!(
            queue.pop().map(|item| item.text),
            Some("second".to_string())
        );
        assert!(queue.pop().is_none());
    }

    #[test]
    fn input_queue_labels_reflect_pending_items() {
        let mut queue = InputQueue::default();
        queue.push("alpha".to_string());
        queue.push("beta".to_string());

        assert_eq!(
            queue.labels(),
            vec!["alpha".to_string(), "beta".to_string()]
        );
        assert_eq!(queue.len(), 2);
        assert!(!queue.is_empty());
    }
}
