//! 可见事件用于回放，下一轮请求只从上下文快照恢复。两者的生命周期相互独立。

use std::{collections::HashSet, path::PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    agent::provider::{IMAGE_LABEL, ImageError, ImageInput, ImageLimits, Message, Role},
    types::{Question, SessionSettings, TodoItem, TodoStatus, ToolCategory},
};

pub(super) const FORMAT_VERSION: u32 = 1;
const MAX_EMBEDDED_BYTES: usize = 256 * 1024;

impl From<ImageError> for super::SessionError {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Invalid(reason) => Self::Invalid(reason),
            ImageError::Corrupt => Self::Corrupt,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityState {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// 仅正文和资源标识参与模型输入，前端附带的元数据只用于回放。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedText {
    uri: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime_type: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl EmbeddedText {
    pub fn new(uri: impl Into<String>, text: impl Into<String>, mime_type: Option<String>) -> Self {
        Self {
            uri: uri.into(),
            text: text.into(),
            mime_type,
            extra: Map::new(),
        }
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn mime_type(&self) -> Option<&str> {
        self.mime_type.as_deref()
    }

    pub(crate) fn byte_len(&self) -> usize {
        self.uri.len() + self.text.len() + self.mime_type.as_ref().map_or(0, String::len)
    }
}

/// 细分管理器实际观测到的状态。原 ActivityState 继续供旧版回放和协议映射使用。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPhase {
    Waiting,
    #[default]
    Queued,
    Running,
    Retrying,
    Cancelling,
    Completed,
    Incomplete,
    Failed,
    TimedOut,
    Cancelled,
    Skipped,
}

impl WorkerPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Waiting => "等待依赖",
            Self::Queued => "排队中",
            Self::Running => "运行中",
            Self::Retrying => "重试中",
            Self::Cancelling => "取消中",
            Self::Completed => "已完成",
            Self::Incomplete => "未完成",
            Self::Failed => "失败",
            Self::TimedOut => "已超时",
            Self::Cancelled => "已取消",
            Self::Skipped => "已跳过",
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Retrying | Self::Cancelling)
    }
}

/// 仅公开失败类别，底层错误可能带有请求内容、环境配置或私有参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerFailure {
    Initialization,
    ModelRequest,
    InvalidResponse,
    ToolExit,
    StepLimit,
    WorkerExit,
}

/// 公开快照。组标识独立于标题、轮内短编号和模型指定的节点名。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerReport {
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub dependencies: Vec<String>,
    /// 等待中的上游，或导致跳过的上游。
    pub waiting_for: Vec<String>,
    pub phase: WorkerPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<WorkerFailure>,
    /// 同一成员的派发序号（从 1 开始）。旧历史为 0，排队时取消也独立计次。
    #[serde(default)]
    pub dispatch: u32,
    /// 每次真正启动才增加，模型请求重试仍属同一次运行。
    pub runs: u32,
    pub elapsed_ms: u64,
    /// 跨继续执行累计已结束的请求。与 WorkerEvent::Usage 的上下文预算独立。
    pub usage: crate::usage::Counts,
}

/// 旧消息可能是进度或压缩提示，缺少类型时不能将其当作最终答复。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerMessageKind {
    #[default]
    Progress,
    Compaction,
    Final,
    Incomplete,
}

/// 子任务拥有独立时间线。仅保留公开结果、工具摘要和预算，不保存子代理的提示、原始思考或文件内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerEvent {
    ToolStarted {
        call_id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<ToolCategory>,
        target: Option<String>,
    },
    ToolFinished {
        call_id: String,
        exit_code: i32,
        summary: String,
    },
    Message {
        #[serde(default)]
        kind: WorkerMessageKind,
        text: String,
    },
    Usage {
        used: u32,
        size: u32,
    },
}

/// 保留资源和工具的结构化附加字段，供支持富文本、文件差异等能力的前端使用。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HistoryEvent {
    User {
        text: String,
    },
    Image {
        #[serde(flatten)]
        image: ImageInput,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Assistant {
        text: String,
    },
    Resource {
        name: String,
        uri: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    EmbeddedResource {
        resource: EmbeddedText,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Tool {
        #[serde(rename = "toolCallId")]
        id: String,
        title: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ToolUpdate {
        #[serde(rename = "toolCallId")]
        id: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    Compaction {
        id: String,
        state: ActivityState,
        dropped: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<crate::CompactionDetails>,
    },
    WorkerDetail {
        id: String,
        #[serde(default)]
        dispatch: u32,
        detail: WorkerEvent,
    },
    Worker {
        id: String,
        title: String,
        state: ActivityState,
        #[serde(skip_serializing_if = "Option::is_none")]
        report: Option<Box<WorkerReport>>,
    },
    ContextCleared,
}

/// 兼容旧会话快照中以 ACP `plan` 结构保存的待办记录，反序列化时统一转换为 `HistoryEvent::Todo`。
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum HistoryEventWire {
    User {
        text: String,
    },
    Image {
        #[serde(flatten)]
        image: ImageInput,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Assistant {
        text: String,
    },
    Resource {
        name: String,
        uri: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    EmbeddedResource {
        resource: EmbeddedText,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Tool {
        #[serde(rename = "toolCallId")]
        id: String,
        title: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ToolUpdate {
        #[serde(rename = "toolCallId")]
        id: String,
        #[serde(flatten)]
        fields: Map<String, Value>,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    Plan {
        entries: Vec<Value>,
    },
    Compaction {
        id: String,
        state: ActivityState,
        dropped: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<crate::CompactionDetails>,
    },
    WorkerDetail {
        id: String,
        #[serde(default)]
        dispatch: u32,
        detail: WorkerEvent,
    },
    Worker {
        id: String,
        title: String,
        state: ActivityState,
        #[serde(default)]
        report: Option<Box<WorkerReport>>,
    },
    ContextCleared,
}

impl<'de> Deserialize<'de> for HistoryEvent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = HistoryEventWire::deserialize(deserializer)?;
        Ok(match wire {
            HistoryEventWire::User { text } => Self::User { text },
            HistoryEventWire::Image { image, extra } => Self::Image { image, extra },
            HistoryEventWire::Assistant { text } => Self::Assistant { text },
            HistoryEventWire::Resource { name, uri, extra } => Self::Resource { name, uri, extra },
            HistoryEventWire::EmbeddedResource { resource, extra } => {
                Self::EmbeddedResource { resource, extra }
            }
            HistoryEventWire::Tool { id, title, extra } => Self::Tool { id, title, extra },
            HistoryEventWire::ToolUpdate { id, fields } => Self::ToolUpdate { id, fields },
            HistoryEventWire::Todo { items } => Self::Todo { items },
            HistoryEventWire::Plan { entries } => Self::Todo {
                items: Self::parse_legacy_plan_entries(&entries),
            },
            HistoryEventWire::Compaction {
                id,
                state,
                dropped,
                details,
            } => Self::Compaction {
                id,
                state,
                dropped,
                details,
            },
            HistoryEventWire::WorkerDetail {
                id,
                dispatch,
                detail,
            } => Self::WorkerDetail {
                id,
                dispatch,
                detail,
            },
            HistoryEventWire::Worker {
                id,
                title,
                state,
                report,
            } => Self::Worker {
                id,
                title,
                state,
                report,
            },
            HistoryEventWire::ContextCleared => Self::ContextCleared,
        })
    }
}

/// 所有入口在获取会话锁前校验整轮输入。模型消息与可见历史从同一组块生成。
pub struct TurnInput {
    events: Vec<HistoryEvent>,
    message: Message,
}

impl TurnInput {
    /// 文本块沿用换行分隔，图片作为相邻的独立内容块，不改写原文。
    pub fn new(events: Vec<HistoryEvent>) -> super::Result<Self> {
        let mut images = ImageLimits::default();
        let mut embedded_bytes = 0;
        let mut message = Message::user("");
        let mut previous_text = false;
        for event in &events {
            if let HistoryEvent::EmbeddedResource { resource, .. } = event {
                embedded_bytes += resource.byte_len();
                if embedded_bytes > MAX_EMBEDDED_BYTES {
                    return Err(super::SessionError::Invalid(
                        "单次请求的内嵌文本资源合计不能超过 256 KiB",
                    ));
                }
            }
            if let HistoryEvent::Image { image, .. } = event {
                images.check(image)?;
                message.push_image(image.clone());
                previous_text = false;
            } else {
                let text = event
                    .user_text()
                    .ok_or(super::SessionError::Invalid("无效的用户输入"))?;
                if previous_text {
                    message.content.push('\n');
                }
                message.content.push_str(&text);
                previous_text = true;
            }
        }
        Ok(Self { events, message })
    }

    pub fn into_parts(self) -> (Vec<HistoryEvent>, Message) {
        (self.events, self.message)
    }

    pub fn is_blank(&self) -> bool {
        self.message.content.trim().is_empty()
    }

    pub fn events(&self) -> &[HistoryEvent] {
        &self.events
    }
}

impl HistoryEvent {
    pub fn todo(items: Vec<TodoItem>) -> Self {
        Self::Todo { items }
    }

    pub(super) fn parse_legacy_plan_entries(entries: &[Value]) -> Vec<TodoItem> {
        entries
            .iter()
            .filter_map(|entry| {
                let label = entry.get("content").and_then(Value::as_str)?.to_owned();
                let status = match entry.get("status").and_then(Value::as_str)? {
                    "pending" => TodoStatus::Pending,
                    "in_progress" => TodoStatus::Running,
                    "completed" => TodoStatus::Done,
                    _ => return None,
                };
                Some(TodoItem { label, status })
            })
            .collect()
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::User { text: text.into() }
    }

    pub fn image(image: ImageInput) -> Self {
        Self::Image {
            image,
            extra: Map::new(),
        }
    }

    pub fn resource(name: impl Into<String>, uri: impl Into<String>) -> Self {
        Self::Resource {
            name: name.into(),
            uri: uri.into(),
            extra: Map::new(),
        }
    }

    pub fn embedded_resource(resource: EmbeddedText) -> Self {
        Self::EmbeddedResource {
            resource,
            extra: Map::new(),
        }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::Assistant { text: text.into() }
    }

    pub fn tool(title: String) -> Self {
        Self::named_tool("", title)
    }

    pub fn pending_tool(name: &str, category: crate::types::ToolCategory, title: String) -> Self {
        let mut call = Self::named_tool(name, title);
        if let Self::Tool { extra, .. } = &mut call {
            extra.insert("status".into(), json!("pending"));
            extra.insert("kind".into(), json!(category));
        }
        call
    }

    pub fn with_input(mut self, input: Value) -> Self {
        if let Self::Tool { extra, .. } = &mut self {
            extra.insert("rawInput".into(), input);
        }
        self
    }

    pub fn with_origin(mut self, origin: crate::types::ToolOrigin) -> Self {
        if let Self::Tool { extra, .. } = &mut self
            && origin != crate::types::ToolOrigin::Builtin
        {
            extra.insert("origin".into(), json!(origin));
        }
        self
    }

    pub(crate) fn with_target(
        mut self,
        path: &std::path::Path,
        change: Option<&crate::tools::file_edits::Change>,
    ) -> Self {
        self.set_target(path, change);
        self
    }

    pub(super) fn set_target(
        &mut self,
        path: &std::path::Path,
        change: Option<&crate::tools::file_edits::Change>,
    ) {
        if let Self::Tool { extra, .. } = self {
            let path = crate::paths::display_path(path);
            extra.insert("locations".into(), json!([{"path":path}]));
            if let Some(change) = change {
                let mut diff = json!({"type":"diff","path":path,"newText":change.after.as_ref()});
                if let Some(previous) = change.before.as_deref() {
                    diff["oldText"] = json!(previous);
                }
                extra.insert("content".into(), Value::Array(vec![diff]));
            }
        }
    }

    pub fn named_tool(name: &str, title: String) -> Self {
        let mut extra = Map::from_iter([("status".into(), json!("in_progress"))]);
        if !name.is_empty() {
            extra.insert("name".into(), json!(name));
        }
        Self::Tool {
            id: Uuid::new_v4().to_string(),
            title,
            extra,
        }
    }

    pub fn result(id: String, success: bool, text: &str) -> Self {
        let status = if success { "completed" } else { "failed" };
        let content = json!([{"type":"content","content":{"type":"text","text":text}}]);
        Self::ToolUpdate {
            id,
            fields: Map::from_iter([
                ("status".into(), json!(status)),
                ("content".into(), content),
            ]),
        }
    }

    pub fn user_text(&self) -> Option<String> {
        match self {
            Self::User { text } => Some(text.clone()),
            Self::Image { .. } => Some(IMAGE_LABEL.into()),
            Self::Resource { name, uri, .. } => Some(format!("[资源引用] {name} ({uri})")),
            Self::EmbeddedResource { resource, .. } => {
                let mime = resource.mime_type.as_deref().unwrap_or("text/plain");
                Some(format!(
                    "[用户引用的文本资源] {} ({mime})\n{}\n[资源引用结束]",
                    resource.uri, resource.text
                ))
            }
            _ => None,
        }
    }

    /// 旧日志和纯文本终端都可以读取工具返回的文本及文件差异。
    pub fn tool_text(fields: &Map<String, Value>) -> String {
        fields
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| match part["type"].as_str()? {
                "content" => part["content"]["text"].as_str().map(str::to_owned),
                "diff" => Some(format!(
                    "{}:\n{}",
                    part["path"].as_str()?,
                    part["newText"].as_str()?
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    WaitingForAnswer,
    Cancelled,
    Failed,
    LimitReached,
    ContextCleared,
}

impl TurnStatus {
    pub fn interruption(self) -> Option<&'static str> {
        match self {
            Self::Cancelled => Some("任务已取消"),
            Self::Failed => Some("任务已停止"),
            Self::LimitReached => Some("任务已达到调用次数上限"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub status: TurnStatus,
    /// 整轮用时。旧记录和独立上下文操作没有计时。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub events: Vec<HistoryEvent>,
}

const LEGACY_CUSTOM_OPTION: &str = "<user_input>";

/// 兼容旧版磁盘快照中的元组格式或带 `<user_input>` 哨兵项的选项列表。
#[derive(Deserialize)]
#[serde(untagged)]
enum QuestionWire {
    Structured {
        text: String,
        options: Vec<String>,
        #[serde(default)]
        allow_custom: bool,
        #[serde(default)]
        recommended: bool,
    },
    LegacyTuple(String, Vec<String>),
}

impl From<QuestionWire> for Question {
    fn from(wire: QuestionWire) -> Self {
        match wire {
            QuestionWire::Structured {
                text,
                mut options,
                allow_custom,
                recommended,
            } => {
                let has_legacy_custom = options.iter().any(|o| o == LEGACY_CUSTOM_OPTION);
                options.retain(|o| o != LEGACY_CUSTOM_OPTION);
                Self {
                    text,
                    allow_custom: allow_custom || has_legacy_custom,
                    options,
                    recommended,
                }
            }
            QuestionWire::LegacyTuple(text, mut options) => {
                let has_legacy_custom = options.iter().any(|o| o == LEGACY_CUSTOM_OPTION);
                options.retain(|o| o != LEGACY_CUSTOM_OPTION);
                Self {
                    text,
                    allow_custom: has_legacy_custom || options.is_empty(),
                    options,
                    recommended: false,
                }
            }
        }
    }
}

fn deserialize_optional_question<'de, D>(deserializer: D) -> Result<Option<Question>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<QuestionWire>::deserialize(deserializer)?.map(Question::from))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionContext {
    pub messages: Vec<Message>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_question"
    )]
    pub question: Option<Question>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
}

impl SessionContext {
    /// 图片压缩后仍保留在回放中，只有待发送的模型消息和本轮输入会限制模型选择。
    pub(super) fn check_images(
        &self,
        settings: &SessionSettings,
        events: &[HistoryEvent],
    ) -> super::Result<()> {
        settings.backend.check_image_context(&self.messages)?;
        if events
            .iter()
            .any(|event| matches!(event, HistoryEvent::Image { .. }))
            && !settings.backend.supports_images()
        {
            return Err(super::SessionError::Invalid(
                "本轮包含图片，请选择支持图片的模型",
            ));
        }
        Ok(())
    }

    /// 每批调用的结果必须在下一条用户或助手消息之前返回，恢复时不能重试历史动作。
    pub(super) fn validate(&self) -> super::Result<()> {
        use super::SessionError;
        let mut pending = HashSet::new();
        for message in &self.messages {
            message.validate_images()?;
            if message.role == Role::Tool {
                let id = message
                    .tool_call_id
                    .as_deref()
                    .ok_or(SessionError::Corrupt)?;
                if !pending.remove(id) || !message.tool_calls.is_empty() {
                    return Err(SessionError::Corrupt);
                }
            } else {
                if !pending.is_empty()
                    || message.tool_call_id.is_some()
                    || message.role == Role::System
                {
                    return Err(SessionError::Corrupt);
                }
                for call in &message.tool_calls {
                    if message.role != Role::Assistant
                        || call.id.trim().is_empty()
                        || !pending.insert(call.id.as_str())
                    {
                        return Err(SessionError::Corrupt);
                    }
                }
            }
        }
        if !pending.is_empty() {
            return Err(SessionError::Corrupt);
        }
        Ok(())
    }

    pub fn capture(messages: &[Message], question: Option<Question>, task: &str) -> Self {
        // 系统提示、工具注册和权限由当前入口重新构建。仅保存可用于续聊的消息。
        let mut messages = messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(Message::session_snapshot)
            .collect();
        crate::agent::context::filter_memory(&mut messages, None);
        let task = if question.is_some() {
            task.to_owned()
        } else {
            String::new()
        };
        Self {
            messages,
            task,
            question,
        }
    }

    pub fn restore(&self, messages: &mut Vec<Message>) {
        messages.truncate(1);
        messages.extend(
            self.messages
                .iter()
                .filter(|m| m.role != Role::System)
                .cloned(),
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    #[serde(default)]
    pub(super) version: u32,
    pub id: String,
    pub cwd: PathBuf,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level: Option<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
}

impl SessionInfo {
    pub fn update(&mut self, settings: &SessionSettings) {
        // Yolo 授权仅在本次打开期间有效，不能随会话转移。
        self.mode = settings.persisted_mode().into();
        self.model = Some(settings.model_id());
        self.thought_level = settings.backend.thought_level().map(str::to_owned);
        self.updated_at = Utc::now().to_rfc3339();
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub history: Vec<Turn>,
    pub context: SessionContext,
}

impl Record {
    pub fn new(cwd: PathBuf, settings: &SessionSettings) -> Self {
        let mut info = SessionInfo {
            version: FORMAT_VERSION,
            id: Uuid::new_v4().to_string(),
            cwd,
            mode: String::new(),
            model: None,
            thought_level: None,
            updated_at: String::new(),
            title: None,
            archived: false,
        };
        info.update(settings);
        Self {
            info,
            history: Vec::new(),
            context: SessionContext::default(),
        }
    }

    pub fn append(&mut self, turn: Turn) {
        if self.info.title.is_none() {
            // 编辑器可能把附件排在问题之前，标题优先使用问题，避免带出附件正文。
            let first_line = |text: &str| {
                text.trim()
                    .lines()
                    .next()
                    .map(|line| line.chars().take(72).collect())
            };
            let question = turn.events.iter().find_map(|event| match event {
                HistoryEvent::User { text } => first_line(text),
                _ => None,
            });
            self.info.title = question.or_else(|| {
                turn.events.iter().find_map(|event| match event {
                    HistoryEvent::Image { .. } => Some("图片附件".into()),
                    HistoryEvent::EmbeddedResource { .. } => Some("内嵌文本资源".into()),
                    HistoryEvent::Resource { .. } => first_line(&event.user_text()?),
                    _ => None,
                })
            });
        }
        self.history.push(turn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_report_role_deserializes_legacy_json_and_round_trips() {
        let legacy = json!({
            "group_id": "dag-1",
            "node": "review",
            "dependencies": ["build"],
            "waiting_for": [],
            "phase": "completed",
            "dispatch": 1,
            "runs": 1,
            "elapsed_ms": 420,
            "usage": { "tokens": 100, "reported": 1, "missing": 0 }
        });
        let decoded: WorkerReport = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.node.as_deref(), Some("review"));
        assert_eq!(decoded.role, None);
        let encoded = serde_json::to_value(&decoded).unwrap();
        assert!(encoded.get("role").is_none());

        let with_role = WorkerReport {
            role: Some("代码评审".into()),
            ..decoded
        };
        let encoded = serde_json::to_value(&with_role).unwrap();
        assert_eq!(encoded["role"], "代码评审");
        let roundtrip: WorkerReport = serde_json::from_value(encoded).unwrap();
        assert_eq!(roundtrip, with_role);
    }
}
