//! 强类型领域历史视图，供 GPUI 与其他前端直接渲染，不再解析 ACP v1 弱类型 JSON 键。
//! 底层磁盘仍兼容 `FORMAT_VERSION = 1` 的 `HistoryEvent` 快照。

use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::{
    agent::provider::ImageInput,
    session::{ActivityState, EmbeddedText, HistoryEvent, Turn, TurnStatus, WorkerEvent},
    types::{CommandTiming, TodoItem, TodoStatus, ToolCategory},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl ToolStatus {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub old_text: Option<String>,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutputPart {
    Text(String),
    Diff(FileDiff),
}

#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub id: String,
    pub name: Option<String>,
    pub title: String,
    pub status: ToolStatus,
    pub category: Option<ToolCategory>,
    pub input: Option<Value>,
    pub locations: Vec<PathBuf>,
    pub outputs: Vec<ToolOutputPart>,
}

#[derive(Debug, Clone)]
pub struct ToolUpdateRecord {
    pub id: String,
    pub status: Option<ToolStatus>,
    pub outputs: Vec<ToolOutputPart>,
    pub exit_code: Option<i32>,
    pub timing: Option<CommandTiming>,
}

#[derive(Debug, Clone)]
pub enum HistoryItem {
    UserText {
        text: String,
    },
    UserImage {
        image: ImageInput,
    },
    UserResource {
        name: String,
        uri: String,
    },
    UserEmbeddedResource {
        resource: EmbeddedText,
    },
    AssistantText {
        text: String,
    },
    ToolCall(ToolCallRecord),
    ToolUpdate(ToolUpdateRecord),
    Plan {
        items: Vec<TodoItem>,
    },
    Compaction {
        id: String,
        state: ActivityState,
        dropped: usize,
    },
    Worker {
        id: String,
        title: String,
        state: ActivityState,
    },
    WorkerDetail {
        id: String,
        detail: WorkerEvent,
    },
}

#[derive(Debug, Clone)]
pub struct TurnHistory {
    pub status: TurnStatus,
    pub items: Vec<HistoryItem>,
}

impl From<&Turn> for TurnHistory {
    fn from(turn: &Turn) -> Self {
        Self {
            status: turn.status,
            items: turn.events.iter().map(HistoryItem::from_event).collect(),
        }
    }
}

impl HistoryItem {
    pub fn from_event(event: &HistoryEvent) -> Self {
        match event {
            HistoryEvent::User { text } => Self::UserText { text: text.clone() },
            HistoryEvent::Image { image, .. } => Self::UserImage {
                image: image.clone(),
            },
            HistoryEvent::Resource { name, uri, .. } => Self::UserResource {
                name: name.clone(),
                uri: uri.clone(),
            },
            HistoryEvent::EmbeddedResource { resource, .. } => Self::UserEmbeddedResource {
                resource: resource.clone(),
            },
            HistoryEvent::Assistant { text } => Self::AssistantText { text: text.clone() },
            HistoryEvent::Tool { id, title, extra } => {
                Self::ToolCall(parse_tool_call(id, title, extra))
            }
            HistoryEvent::ToolUpdate { id, fields } => {
                Self::ToolUpdate(parse_tool_update(id, fields))
            }
            HistoryEvent::Plan { entries } => Self::Plan {
                items: parse_plan_entries(entries),
            },
            HistoryEvent::Compaction { id, state, dropped } => Self::Compaction {
                id: id.clone(),
                state: *state,
                dropped: *dropped,
            },
            HistoryEvent::Worker { id, title, state } => Self::Worker {
                id: id.clone(),
                title: title.clone(),
                state: *state,
            },
            HistoryEvent::WorkerDetail { id, detail } => Self::WorkerDetail {
                id: id.clone(),
                detail: detail.clone(),
            },
        }
    }
}

pub(crate) fn parse_tool_call(id: &str, title: &str, extra: &Map<String, Value>) -> ToolCallRecord {
    let name = extra.get("name").and_then(Value::as_str).map(str::to_owned);
    let status = extra
        .get("status")
        .and_then(Value::as_str)
        .and_then(ToolStatus::parse)
        .unwrap_or(ToolStatus::InProgress);
    let category = extra
        .get("kind")
        .and_then(Value::as_str)
        .and_then(parse_category);
    let input = extra.get("rawInput").cloned();
    let locations = extra
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|loc| loc.get("path").and_then(Value::as_str).map(PathBuf::from))
        .collect();
    let outputs = parse_outputs(extra);
    ToolCallRecord {
        id: id.to_owned(),
        name,
        title: title.to_owned(),
        status,
        category,
        input,
        locations,
        outputs,
    }
}

fn parse_tool_update(id: &str, fields: &Map<String, Value>) -> ToolUpdateRecord {
    let status = fields
        .get("status")
        .and_then(Value::as_str)
        .and_then(ToolStatus::parse);
    let outputs = parse_outputs(fields);
    let raw = fields.get("rawOutput");
    let exit_code = raw
        .and_then(|v| v.get("exitCode"))
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let timing = raw.and_then(|v| serde_json::from_value::<CommandTiming>(v.clone()).ok());
    ToolUpdateRecord {
        id: id.to_owned(),
        status,
        outputs,
        exit_code,
        timing,
    }
}

fn parse_outputs(fields: &Map<String, Value>) -> Vec<ToolOutputPart> {
    fields
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| match part.get("type").and_then(Value::as_str)? {
            "content" => part
                .get("content")
                .and_then(|inner| inner.get("text"))
                .and_then(Value::as_str)
                .map(|text| ToolOutputPart::Text(text.to_owned())),
            "diff" => Some(ToolOutputPart::Diff(FileDiff {
                path: PathBuf::from(part.get("path").and_then(Value::as_str)?),
                old_text: part
                    .get("oldText")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                new_text: part.get("newText").and_then(Value::as_str)?.to_owned(),
            })),
            _ => None,
        })
        .collect()
}

fn parse_category(raw: &str) -> Option<ToolCategory> {
    match raw {
        "read" => Some(ToolCategory::Read),
        "edit" => Some(ToolCategory::Edit),
        "search" => Some(ToolCategory::Search),
        "execute" => Some(ToolCategory::Execute),
        "fetch" => Some(ToolCategory::Fetch),
        "other" => Some(ToolCategory::Other),
        _ => None,
    }
}

fn parse_plan_entries(entries: &[Value]) -> Vec<TodoItem> {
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
