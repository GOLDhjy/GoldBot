//! 可见事件用于回放，下一轮请求只从上下文快照恢复。两者的生命周期相互独立。

use std::{collections::HashSet, path::PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    agent::provider::{Message, Role},
    types::{SessionSettings, TodoItem, TodoStatus},
};

pub(super) const FORMAT_VERSION: u32 = 1;

/// 保留资源和工具的结构化附加字段，供支持富文本、文件差异等能力的前端使用。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum HistoryEvent {
    User {
        text: String,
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
    Plan {
        entries: Vec<Value>,
    },
}

impl HistoryEvent {
    pub fn plan(items: &[TodoItem]) -> Self {
        let entries = items
            .iter()
            .map(|item| {
                let status = match item.status {
                    TodoStatus::Pending => "pending",
                    TodoStatus::Running => "in_progress",
                    TodoStatus::Done => "completed",
                };
                json!({"content":item.label, "priority":"medium", "status":status})
            })
            .collect();
        Self::Plan { entries }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::User { text: text.into() }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::Assistant { text: text.into() }
    }

    pub fn tool(title: String) -> Self {
        Self::Tool {
            id: Uuid::new_v4().to_string(),
            title,
            extra: Map::from_iter([("status".into(), json!("in_progress"))]),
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
            Self::Resource { name, uri, .. } => Some(format!("[资源引用] {name} ({uri})")),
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
pub(crate) enum TurnStatus {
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
pub(crate) struct Turn {
    pub status: TurnStatus,
    pub events: Vec<HistoryEvent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionContext {
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<(String, Vec<String>)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task: String,
}

impl SessionContext {
    /// 每批调用的结果必须在下一条用户或助手消息之前返回，恢复时不能重试历史动作。
    pub(super) fn validate(&self) -> super::Result<()> {
        use super::SessionError;
        let mut pending = HashSet::new();
        for message in &self.messages {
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

    pub fn capture(
        messages: &[Message],
        question: Option<(String, Vec<String>)>,
        task: &str,
    ) -> Self {
        // 系统提示、工具注册和权限由当前入口重新构建。仅保存可用于续聊的消息。
        let messages = messages
            .iter()
            .filter(|m| m.role != Role::System)
            .map(Message::session_snapshot)
            .collect();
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
pub(crate) struct SessionInfo {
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
}

impl SessionInfo {
    pub fn update(&mut self, settings: &SessionSettings) {
        // Yolo 是终端本次运行的授权，永远不随会话转移。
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
            self.info.title = turn
                .events
                .iter()
                .filter_map(HistoryEvent::user_text)
                .find_map(|text| {
                    text.trim()
                        .lines()
                        .next()
                        .map(|line| line.chars().take(72).collect())
                });
        }
        self.history.push(turn);
    }
}
