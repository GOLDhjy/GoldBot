//! 强类型领域历史视图，供 GPUI 与其他前端直接渲染，不再解析 ACP v1 弱类型 JSON 键。
//! 底层磁盘仍兼容 `FORMAT_VERSION = 1` 的 `HistoryEvent` 快照。

use std::{path::PathBuf, time::Duration};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    agent::provider::ImageInput,
    session::{
        ActivityState, EmbeddedText, HistoryEvent, Turn, TurnStatus, WorkerEvent, WorkerReport,
    },
    types::{CommandTiming, TodoItem, ToolCategory, ToolOrigin},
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

const DIFF_STAT_MAX_BYTES: usize = 256 * 1024;
const DIFF_STAT_TIMEOUT: Duration = Duration::from_millis(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub path: PathBuf,
    pub old_text: Option<String>,
    pub new_text: String,
}

impl FileDiff {
    /// 生成 unified diff 补丁文本（不含 `---`/`+++` 文件头）。
    pub fn unified_diff(&self) -> String {
        similar::TextDiff::from_lines(self.old_text.as_deref().unwrap_or(""), &self.new_text)
            .unified_diff()
            .to_string()
    }

    /// 统计新增和删除行数；单文件文本总长超过 256 KiB 时返回 `None` 避免阻塞渲染。
    pub fn line_stats(&self) -> Option<(usize, usize)> {
        let old = self.old_text.as_deref().unwrap_or_default();
        if old.len() + self.new_text.len() > DIFF_STAT_MAX_BYTES {
            return None;
        }
        let changes = similar::TextDiff::configure()
            .timeout(DIFF_STAT_TIMEOUT)
            .diff_lines(old, self.new_text.as_str());
        let (mut added, mut removed) = (0, 0);
        for change in changes.iter_all_changes() {
            match change.tag() {
                similar::ChangeTag::Insert => added += 1,
                similar::ChangeTag::Delete => removed += 1,
                similar::ChangeTag::Equal => {}
            }
        }
        Some((added, removed))
    }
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
    pub origin: ToolOrigin,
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
    pub raw_output: Option<Value>,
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
    Todo {
        items: Vec<TodoItem>,
    },
    Compaction {
        id: String,
        state: ActivityState,
        dropped: usize,
        details: Option<crate::CompactionDetails>,
    },
    Worker {
        id: String,
        title: String,
        state: ActivityState,
        report: Option<Box<WorkerReport>>,
    },
    WorkerDetail {
        id: String,
        /// 所属派发，旧版记录为 0。
        dispatch: u32,
        detail: WorkerEvent,
    },
    ContextCleared,
}

const LEGACY_CONTEXT_CLEARED_TEXT: &str = "[会话上下文已清空]";

#[derive(Debug, Clone)]
pub struct TurnHistory {
    pub status: TurnStatus,
    pub duration_ms: Option<u64>,
    pub items: Vec<HistoryItem>,
}

impl TurnHistory {
    /// 从本轮结构化历史恢复子代理面板快照（不重建运行态任务、收件箱或模型上下文）。
    pub fn agent_views(&self) -> Vec<crate::agent::sub_agent::AgentView> {
        let events: Vec<HistoryEvent> = self
            .items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    HistoryItem::Worker { .. } | HistoryItem::WorkerDetail { .. }
                )
            })
            .map(HistoryItem::to_history_event)
            .collect();
        crate::agent::sub_agent::AgentView::from_history(&events)
    }
}

impl From<&Turn> for TurnHistory {
    fn from(turn: &Turn) -> Self {
        let items = if turn.status == TurnStatus::ContextCleared
            && matches!(
                turn.events.as_slice(),
                [HistoryEvent::Assistant { text }] if text == LEGACY_CONTEXT_CLEARED_TEXT
            ) {
            vec![HistoryItem::ContextCleared]
        } else {
            turn.events.iter().map(HistoryItem::from_event).collect()
        };
        Self {
            status: turn.status,
            duration_ms: turn.duration_ms,
            items,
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
            HistoryEvent::Todo { items } => Self::Todo {
                items: items.clone(),
            },
            HistoryEvent::Compaction {
                id,
                state,
                dropped,
                details,
            } => Self::Compaction {
                id: id.clone(),
                state: *state,
                dropped: *dropped,
                details: *details,
            },
            HistoryEvent::Worker {
                id,
                title,
                state,
                report,
            } => Self::Worker {
                id: id.clone(),
                title: title.clone(),
                state: *state,
                report: report.clone(),
            },
            HistoryEvent::WorkerDetail {
                id,
                dispatch,
                detail,
            } => Self::WorkerDetail {
                id: id.clone(),
                dispatch: *dispatch,
                detail: detail.clone(),
            },
            HistoryEvent::ContextCleared => Self::ContextCleared,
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
        .and_then(|value| ToolCategory::deserialize(value).ok());
    let origin = match extra.get("origin").and_then(Value::as_str) {
        Some("mcp") => ToolOrigin::Mcp,
        Some("builtin") => ToolOrigin::Builtin,
        // 兼容未保存结构化 origin 字段的历史旧会话快照。
        _ if name.as_deref().is_some_and(|n| n.starts_with("mcp__"))
            || title.starts_with("MCP ") =>
        {
            ToolOrigin::Mcp
        }
        _ => ToolOrigin::Builtin,
    };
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
        origin,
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
    let raw_output = fields.get("rawOutput").cloned();
    let exit_code = raw_output
        .as_ref()
        .and_then(|v| v.get("exitCode"))
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok());
    let timing = raw_output
        .as_ref()
        .and_then(|v| serde_json::from_value::<CommandTiming>(v.clone()).ok());
    ToolUpdateRecord {
        id: id.to_owned(),
        status,
        outputs,
        exit_code,
        timing,
        raw_output,
    }
}

fn encode_outputs(outputs: &[ToolOutputPart]) -> Value {
    let items: Vec<Value> = outputs
        .iter()
        .map(|part| match part {
            ToolOutputPart::Text(text) => serde_json::json!({
                "type": "content",
                "content": { "type": "text", "text": text }
            }),
            ToolOutputPart::Diff(diff) => {
                let mut obj = serde_json::json!({
                    "type": "diff",
                    "path": crate::paths::display_path(&diff.path),
                    "newText": diff.new_text,
                });
                if let Some(old_text) = &diff.old_text {
                    obj["oldText"] = serde_json::json!(old_text);
                }
                obj
            }
        })
        .collect();
    Value::Array(items)
}

impl ToolCallRecord {
    pub fn is_mcp(&self) -> bool {
        self.origin == ToolOrigin::Mcp
    }

    pub fn to_history_event(&self) -> HistoryEvent {
        let mut extra = Map::new();
        if let Some(name) = &self.name {
            extra.insert("name".into(), serde_json::json!(name));
        }
        extra.insert("status".into(), serde_json::json!(self.status.as_str()));
        if let Some(category) = self.category {
            extra.insert("kind".into(), serde_json::json!(category));
        }
        if self.origin != ToolOrigin::Builtin {
            extra.insert("origin".into(), serde_json::json!(self.origin));
        }
        if let Some(input) = &self.input {
            extra.insert("rawInput".into(), input.clone());
        }
        if !self.locations.is_empty() {
            let locs: Vec<Value> = self
                .locations
                .iter()
                .map(|path| serde_json::json!({ "path": crate::paths::display_path(path) }))
                .collect();
            extra.insert("locations".into(), Value::Array(locs));
        }
        if !self.outputs.is_empty() {
            extra.insert("content".into(), encode_outputs(&self.outputs));
        }
        HistoryEvent::Tool {
            id: self.id.clone(),
            title: self.title.clone(),
            extra,
        }
    }
}

impl ToolUpdateRecord {
    /// 将结构化输出合并为纯文本摘要（供终端等纯文本宿主展示文本与文件差异）。
    pub fn plain_output(&self) -> String {
        self.outputs
            .iter()
            .map(|part| match part {
                ToolOutputPart::Text(text) => text.clone(),
                ToolOutputPart::Diff(diff) => {
                    format!("{}:\n{}", diff.path.display(), diff.new_text)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn to_history_event(&self) -> HistoryEvent {
        let mut fields = Map::new();
        if let Some(status) = self.status {
            fields.insert("status".into(), serde_json::json!(status.as_str()));
        }
        if !self.outputs.is_empty() {
            fields.insert("content".into(), encode_outputs(&self.outputs));
        }
        if let Some(raw_output) = &self.raw_output {
            fields.insert("rawOutput".into(), raw_output.clone());
        }
        HistoryEvent::ToolUpdate {
            id: self.id.clone(),
            fields,
        }
    }
}

impl HistoryItem {
    /// 提取用户输入条目的可读文本（覆盖纯文本、图片占位与资源引用）。
    pub fn user_text(&self) -> Option<String> {
        match self {
            Self::UserText { text } => Some(text.clone()),
            Self::UserImage { .. } => Some(crate::agent::provider::IMAGE_LABEL.into()),
            Self::UserResource { name, uri } => Some(format!("[资源引用] {name} ({uri})")),
            Self::UserEmbeddedResource { resource } => {
                let mime = resource.mime_type().unwrap_or("text/plain");
                Some(format!(
                    "[用户引用的文本资源] {} ({mime})\n{}\n[资源引用结束]",
                    resource.uri(),
                    resource.text()
                ))
            }
            _ => None,
        }
    }

    /// 转换回 `HistoryEvent`（供 ACP 等兼容层转发实时事件）。
    pub fn to_history_event(&self) -> HistoryEvent {
        match self {
            Self::UserText { text } => HistoryEvent::User { text: text.clone() },
            Self::UserImage { image } => HistoryEvent::Image {
                image: image.clone(),
                extra: Map::new(),
            },
            Self::UserResource { name, uri } => HistoryEvent::Resource {
                name: name.clone(),
                uri: uri.clone(),
                extra: Map::new(),
            },
            Self::UserEmbeddedResource { resource } => HistoryEvent::EmbeddedResource {
                resource: resource.clone(),
                extra: Map::new(),
            },
            Self::AssistantText { text } => HistoryEvent::Assistant { text: text.clone() },
            Self::ToolCall(record) => record.to_history_event(),
            Self::ToolUpdate(record) => record.to_history_event(),
            Self::Todo { items } => HistoryEvent::todo(items.clone()),
            Self::Compaction {
                id,
                state,
                dropped,
                details,
            } => HistoryEvent::Compaction {
                id: id.clone(),
                state: *state,
                dropped: *dropped,
                details: *details,
            },
            Self::Worker {
                id,
                title,
                state,
                report,
            } => HistoryEvent::Worker {
                id: id.clone(),
                title: title.clone(),
                state: *state,
                report: report.clone(),
            },
            Self::WorkerDetail {
                id,
                dispatch,
                detail,
            } => HistoryEvent::WorkerDetail {
                id: id.clone(),
                dispatch: *dispatch,
                detail: detail.clone(),
            },
            Self::ContextCleared => HistoryEvent::ContextCleared,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_history_without_estimates_remains_readable() {
        let old = serde_json::json!({
            "event":"compaction", "id":"old", "state":"completed", "dropped":12
        });
        let event: HistoryEvent = serde_json::from_value(old.clone()).unwrap();
        let item = HistoryItem::from_event(&event);
        assert!(matches!(
            item,
            HistoryItem::Compaction { details: None, .. }
        ));
        assert_eq!(serde_json::to_value(item.to_history_event()).unwrap(), old);
    }

    #[test]
    fn parse_tool_call_deserializes_kind_via_tool_category() {
        for (raw, expected) in [
            ("read", Some(ToolCategory::Read)),
            ("edit", Some(ToolCategory::Edit)),
            ("search", Some(ToolCategory::Search)),
            ("execute", Some(ToolCategory::Execute)),
            ("fetch", Some(ToolCategory::Fetch)),
            ("other", Some(ToolCategory::Other)),
            ("legacy_unknown", None),
        ] {
            let extra = Map::from_iter([("kind".into(), serde_json::json!(raw))]);
            let record = parse_tool_call("id-1", "标题", &extra);
            assert_eq!(record.category, expected, "kind={raw}");
        }
    }

    #[test]
    fn context_cleared_turn_uses_structured_item_and_normalizes_legacy_snapshot() {
        let structured = Turn {
            status: TurnStatus::ContextCleared,
            duration_ms: None,
            events: vec![HistoryEvent::ContextCleared],
        };
        let encoded = serde_json::to_string(&structured).unwrap();
        assert!(
            encoded.contains(r#""event":"context_cleared""#),
            "{encoded}"
        );
        let decoded: Turn = serde_json::from_str(&encoded).unwrap();
        let history = TurnHistory::from(&decoded);
        assert_eq!(history.status, TurnStatus::ContextCleared);
        assert!(matches!(
            history.items.as_slice(),
            [HistoryItem::ContextCleared]
        ));
        assert!(matches!(
            history.items[0].to_history_event(),
            HistoryEvent::ContextCleared
        ));

        let legacy = Turn {
            status: TurnStatus::ContextCleared,
            duration_ms: None,
            events: vec![HistoryEvent::assistant(LEGACY_CONTEXT_CLEARED_TEXT)],
        };
        let legacy_history = TurnHistory::from(&legacy);
        assert!(matches!(
            legacy_history.items.as_slice(),
            [HistoryItem::ContextCleared]
        ));
    }

    #[test]
    fn typed_history_helpers_match_user_text_plain_output_and_agent_views() {
        let embedded =
            EmbeddedText::new("untitled:notes", "正文内容", Some("text/markdown".into()));
        let item = HistoryItem::UserEmbeddedResource {
            resource: embedded.clone(),
        };
        assert_eq!(
            item.user_text(),
            HistoryEvent::embedded_resource(embedded).user_text()
        );

        let update = ToolUpdateRecord {
            id: "call-1".into(),
            status: Some(ToolStatus::Completed),
            outputs: vec![
                ToolOutputPart::Text("ok".into()),
                ToolOutputPart::Diff(FileDiff {
                    path: PathBuf::from("src/lib.rs"),
                    old_text: Some("old".into()),
                    new_text: "new".into(),
                }),
            ],
            exit_code: Some(0),
            timing: None,
            raw_output: None,
        };
        assert_eq!(update.plain_output(), "ok\nsrc/lib.rs:\nnew");

        let turn = TurnHistory {
            status: TurnStatus::Completed,
            duration_ms: None,
            items: vec![
                HistoryItem::Worker {
                    id: "w-1".into(),
                    title: "审查模块".into(),
                    state: ActivityState::Running,
                    report: None,
                },
                HistoryItem::Worker {
                    id: "w-1".into(),
                    title: "审查模块".into(),
                    state: ActivityState::Completed,
                    report: Some(Box::new(WorkerReport {
                        phase: crate::WorkerPhase::Completed,
                        ..Default::default()
                    })),
                },
            ],
        };
        let views = turn.agent_views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].title, "审查模块");
        assert_eq!(views[0].phase(), crate::WorkerPhase::Completed);
    }
}
