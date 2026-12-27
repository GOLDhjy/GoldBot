//! 旧文件只读。首次打开后按同一 ID 写入共享目录，源文件始终保留。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::{
    HistoryEvent, Result, SessionContext, SessionError, SessionInfo, Turn, TurnStatus,
    history::{FORMAT_VERSION, Record},
};
use crate::{agent::provider::Message, memory::project::project_key};

/// 列表、打开和按 ID 删除共用同一套旧文件识别规则。
fn markdown_entries(base: &Path, key: &str) -> Vec<(String, String, fs::DirEntry)> {
    let dir = base.join("memory").join(key).join("sessions");
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(files) = fs::read_dir(dir) else {
        return Vec::new();
    };
    files
        .flatten()
        .filter_map(|file| {
            let path = file.path();
            if path.extension()? != "md" || !file.file_type().ok()?.is_file() {
                return None;
            }
            let stem = path.file_stem()?.to_str()?;
            if !is_markdown_id(stem) {
                return None;
            }
            let name = format!("goldbot:markdown/{key}/{stem}");
            let id = Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string();
            Some((id, stem.to_owned(), file))
        })
        .collect()
}

/// ACP 的删除请求只有 ID。仅在确有未导入的旧会话时才写入删除标记。
pub(super) fn has_markdown(base: &Path, id: &str) -> bool {
    let Ok(projects) = fs::read_dir(base.join("memory")) else {
        return false;
    };
    projects.flatten().any(|project| {
        project.file_type().is_ok_and(|kind| kind.is_dir())
            && project.file_name().to_str().is_some_and(|key| {
                markdown_entries(base, key)
                    .iter()
                    .any(|entry| entry.0 == id)
            })
    })
}

pub(super) fn markdown_files(base: &Path, cwd: &Path) -> Vec<(SessionInfo, PathBuf)> {
    // 旧版 Windows 终端用普通路径，新客户端的目录可能带扩展前缀。
    let mut keys = vec![
        project_key(cwd),
        project_key(&crate::paths::display_path(cwd)),
    ];
    keys.sort();
    keys.dedup();
    let mut output = Vec::new();
    for key in keys {
        for (id, stem, file) in markdown_entries(base, &key) {
            let modified = file
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            let info = SessionInfo {
                version: FORMAT_VERSION,
                id,
                cwd: cwd.to_owned(),
                mode: "agent".into(),
                model: None,
                thought_level: None,
                updated_at: DateTime::<Utc>::from(modified).to_rfc3339(),
                title: Some(stem),
                archived: false,
            };
            output.push((info, file.path()));
        }
    }
    output
}

fn is_markdown_id(stem: &str) -> bool {
    let Some((stamp, suffix)) = stem.split_at_checked(15) else {
        return false;
    };
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S").is_ok()
        && (suffix.is_empty()
            || suffix
                .strip_prefix('-')
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
}

/// 旧日志以时间开头，摘要正文里的普通二级标题仍然属于摘要。
fn record_heading(line: &str) -> bool {
    let Some(label) = line.strip_prefix("## ") else {
        return false;
    };
    label.ends_with(" [diff]")
        || label
            .split_whitespace()
            .next()
            .is_some_and(|stamp| chrono::NaiveTime::parse_from_str(stamp, "%H:%M:%S").is_ok())
}

pub(super) fn markdown(info: SessionInfo, data: &str) -> Record {
    let mut events = Vec::new();
    let mut lines = data.lines().peekable();
    let mut command = String::new();
    while let Some(line) = lines.next() {
        let label = line.trim();
        if label.starts_with("## ") {
            command.clear();
        }
        if label.starts_with("## ") && label.contains("[context compacted") {
            let mut summary = Vec::new();
            while lines.peek().is_some_and(|line| !record_heading(line)) {
                summary.push(lines.next().unwrap_or_default());
            }
            events.push(HistoryEvent::user(format!(
                "[Context compacted]\n{}",
                summary.join("\n").trim()
            )));
            continue;
        }
        if let Some(text) = label.strip_prefix("- **Command**:") {
            command = text.trim().trim_matches('`').replace("``\\`", "```");
            continue;
        }
        if !matches!(label, "- **Task**" | "- **Final**") && !label.starts_with("- **File**:") {
            continue;
        }
        while lines.peek().is_some_and(|line| line.trim().is_empty()) {
            lines.next();
        }
        if !lines
            .peek()
            .is_some_and(|line| line.trim().starts_with("```"))
        {
            continue;
        }
        lines.next();
        let body = lines
            .by_ref()
            .take_while(|line| line.trim() != "```")
            .collect::<Vec<_>>()
            .join("\n")
            .replace("``\\`", "```");
        match label {
            "- **Task**" => events.push(HistoryEvent::user(body)),
            "- **Final**" => events.push(HistoryEvent::assistant(body)),
            _ => {
                let path = label.trim_start_matches("- **File**:").trim();
                let title = if command.is_empty() {
                    format!("Diff {path}")
                } else {
                    format!("Diff {path} ({command})")
                };
                let call = HistoryEvent::tool(title);
                if let HistoryEvent::Tool { id, .. } = &call {
                    let result = HistoryEvent::result(id.clone(), true, &body);
                    events.extend([call, result]);
                }
            }
        }
    }
    if events.is_empty() && !data.trim().is_empty() {
        events.push(HistoryEvent::user(format!("[历史会话]\n{data}")));
    }
    imported(info, events)
}

pub(super) fn acp(data: &str) -> Result<Record> {
    #[derive(Deserialize)]
    struct Legacy {
        #[serde(flatten)]
        info: SessionInfo,
        updates: Vec<Value>,
    }
    let legacy: Legacy = serde_json::from_str(data).map_err(|_| SessionError::Corrupt)?;
    let events = legacy
        .updates
        .into_iter()
        .map(decode_update)
        .collect::<Result<Vec<_>>>()?;
    Ok(imported(legacy.info, events))
}

/// 旧版协议记录没有轮次状态。只恢复已展示的消息和工具结果，绝不执行历史动作。
fn imported(mut info: SessionInfo, events: Vec<HistoryEvent>) -> Record {
    info.version = FORMAT_VERSION;
    let mut context = SessionContext::default();
    let mut tools = HashMap::new();
    for event in &events {
        if let Some(text) = event.user_text() {
            context.messages.push(Message::user(text));
        } else if let HistoryEvent::Assistant { text } = event {
            context
                .messages
                .push(Message::assistant(format!("[历史答复]\n{text}")));
        } else if let HistoryEvent::Tool { id, title, .. } = event {
            tools.insert(id, title.as_str());
        } else if let HistoryEvent::ToolUpdate { id, fields } = event {
            let text = HistoryEvent::tool_text(fields);
            if !text.is_empty() {
                let title = tools.get(id).copied().unwrap_or("工具");
                context
                    .messages
                    .push(Message::user(format!("[历史工具结果] {title}\n{text}")));
            }
        }
    }
    let history = vec![Turn {
        status: TurnStatus::Completed,
        duration_ms: None,
        events,
    }];
    Record {
        info,
        history,
        context,
    }
}

/// 兼容旧会话的可见事件。协议元数据只保留在回放记录里。
fn decode_update(update: Value) -> Result<HistoryEvent> {
    let Value::Object(mut obj) = update else {
        return Err(SessionError::Corrupt);
    };
    let kind = obj.remove("sessionUpdate").ok_or(SessionError::Corrupt)?;
    let event = match kind.as_str() {
        Some("user_message_chunk" | "agent_message_chunk") => {
            let mut content = obj.remove("content").ok_or(SessionError::Corrupt)?;
            if content["type"] == "resource_link" {
                let parts = content.as_object_mut().ok_or(SessionError::Corrupt)?;
                let name = take_string(parts, "name")?;
                let uri = take_string(parts, "uri")?;
                parts.remove("type");
                HistoryEvent::Resource {
                    name,
                    uri,
                    extra: std::mem::take(parts),
                }
            } else {
                let text = content["text"].as_str().ok_or(SessionError::Corrupt)?;
                if kind == "user_message_chunk" {
                    HistoryEvent::user(text)
                } else {
                    HistoryEvent::assistant(text)
                }
            }
        }
        Some("tool_call") => HistoryEvent::Tool {
            id: take_string(&mut obj, "toolCallId")?,
            title: take_string(&mut obj, "title")?,
            extra: obj,
        },
        Some("tool_call_update") => HistoryEvent::ToolUpdate {
            id: take_string(&mut obj, "toolCallId")?,
            fields: obj,
        },
        Some("plan") => {
            let Some(Value::Array(entries)) = obj.remove("entries") else {
                return Err(SessionError::Corrupt);
            };
            HistoryEvent::Todo {
                items: HistoryEvent::parse_legacy_plan_entries(&entries),
            }
        }
        _ => return Err(SessionError::Corrupt),
    };
    Ok(event)
}

fn take_string(fields: &mut serde_json::Map<String, Value>, key: &str) -> Result<String> {
    if let Some(Value::String(value)) = fields.remove(key) {
        Ok(value)
    } else {
        Err(SessionError::Corrupt)
    }
}
