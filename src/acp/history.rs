//! ACP 只负责转换和回放前端事件。模型上下文由会话核心独立保存。

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, ContentChunk, ListSessionsRequest, ListSessionsResponse, SessionId,
        SessionInfo, SessionNotification, SessionUpdate, TextContent,
    },
};
use serde_json::{Value, json};

use super::{Connection, invalid, protocol_path};
use crate::session::{HistoryEvent, Session, SessionManager, workspace};

pub(super) fn prompt(blocks: Vec<ContentBlock>) -> Result<(String, Vec<HistoryEvent>)> {
    let mut events = Vec::new();
    let mut parts = Vec::new();
    for block in blocks {
        let event = match block {
            ContentBlock::Text(text) => HistoryEvent::user(text.text),
            ContentBlock::ResourceLink(link) => structured_event("resource", &link)?,
            _ => return Err(invalid("当前支持文本及资源链接")),
        };
        // 链接只作为用户引用，不隐式下载内容。
        parts.push(event.user_text().ok_or_else(Error::internal_error)?);
        events.push(event);
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(invalid("请输入任务内容"));
    }
    Ok((text, events))
}

// 在适配器边界保留结构化附加字段，核心只识别自己的事件类型。
fn structured_event(kind: &str, data: &impl serde::Serialize) -> Result<HistoryEvent> {
    let mut value = serde_json::to_value(data).map_err(|_| Error::internal_error())?;
    value
        .as_object_mut()
        .ok_or_else(Error::internal_error)?
        .insert("event".into(), json!(kind));
    serde_json::from_value(value).map_err(|_| Error::internal_error())
}

pub(super) fn event_for(update: &SessionUpdate) -> Result<HistoryEvent> {
    match update {
        SessionUpdate::ToolCall(call) => structured_event("tool", call),
        SessionUpdate::ToolCallUpdate(update) => structured_event("tool_update", update),
        _ => Err(Error::internal_error()),
    }
}

pub(super) fn update_for(event: HistoryEvent) -> Result<SessionUpdate> {
    let content = |text| ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    let value = match event {
        HistoryEvent::User { text } => return Ok(SessionUpdate::UserMessageChunk(content(text))),
        HistoryEvent::Assistant { text } => {
            return Ok(SessionUpdate::AgentMessageChunk(content(text)));
        }
        HistoryEvent::Resource {
            name,
            uri,
            mut extra,
        } => {
            extra.insert("type".into(), json!("resource_link"));
            extra.insert("name".into(), json!(name));
            extra.insert("uri".into(), json!(uri));
            json!({"sessionUpdate":"user_message_chunk", "content":extra})
        }
        HistoryEvent::Tool {
            id,
            title,
            mut extra,
        } => {
            extra.insert("sessionUpdate".into(), json!("tool_call"));
            extra.insert("toolCallId".into(), json!(id));
            extra.insert("title".into(), json!(title));
            Value::Object(extra)
        }
        HistoryEvent::ToolUpdate { id, mut fields } => {
            fields.insert("sessionUpdate".into(), json!("tool_call_update"));
            fields.insert("toolCallId".into(), json!(id));
            Value::Object(fields)
        }
        HistoryEvent::Plan { entries } => json!({"sessionUpdate":"plan", "entries":entries}),
    };
    serde_json::from_value(value).map_err(|_| Error::internal_error())
}

pub(super) fn replay(session: &Session, cx: &Connection) -> Result<()> {
    let id = SessionId::new(session.id().to_owned());
    for turn in session.history()? {
        for event in turn.events {
            cx.send_notification(SessionNotification::new(id.clone(), update_for(event)?))?;
        }
        // 重新加载时客户端收不到原 prompt 的停止原因，补充标记以区分部分输出和完整答复。
        if let Some(reason) = turn.status.interruption() {
            let status = HistoryEvent::assistant(format!("\n\n[{reason}]"));
            cx.send_notification(SessionNotification::new(id.clone(), update_for(status)?))?;
        }
    }
    Ok(())
}

pub(super) fn list(
    manager: &SessionManager,
    req: ListSessionsRequest,
) -> Result<ListSessionsResponse> {
    if req.cursor.is_some() {
        return Err(invalid("未知的会话游标"));
    }
    let cwd = req.cwd.as_deref().map(workspace).transpose()?;
    let sessions = manager
        .list(cwd.as_deref())
        .into_iter()
        .map(|s| {
            SessionInfo::new(SessionId::new(s.id), protocol_path(&s.cwd))
                .title(s.title)
                .updated_at(s.updated_at)
        })
        .collect::<Vec<_>>();
    Ok(ListSessionsResponse::new(sessions))
}
