//! ACP 只负责转换和回放前端事件。模型上下文由会话核心独立保存。

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        CompactionStatus, CompactionUpdate, ContentBlock, ContentChunk, EmbeddedResourceResource,
        ErrorStopReason, IdleStateUpdate, IdleStopReason, ListSessionsRequest,
        ListSessionsResponse, RunningStateUpdate, SessionId, SessionInfo, SessionUpdate,
        StateUpdate, SubagentUpdate, TextContent,
    },
};
use serde_json::{Value, json};

use goldbot_core::{
    ActivityState, CoreEngine, HistoryEvent, PageRequest, SessionFilter, TodoItem, TodoStatus,
    ToolCategory, Turn, TurnInput, WorkerEvent, workspace,
};

use super::{capabilities::Client, invalid, map_session_error, protocol_path};

pub(super) async fn parse_prompt(blocks: Vec<ContentBlock>) -> Result<TurnInput> {
    if blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Image(_)))
    {
        return tokio::task::spawn_blocking(move || prompt(blocks))
            .await
            .map_err(|_| Error::internal_error())?;
    }
    prompt(blocks)
}

fn prompt(blocks: Vec<ContentBlock>) -> Result<TurnInput> {
    let mut events = Vec::with_capacity(blocks.len());
    for block in blocks {
        let event = match block {
            ContentBlock::Text(text) => HistoryEvent::user(text.text),
            ContentBlock::Image(mut image) => {
                image.mime_type.make_ascii_lowercase();
                structured_event("image", &image)?
            }
            ContentBlock::ResourceLink(link) => structured_event("resource", &link)?,
            ContentBlock::Resource(embedded) => {
                let EmbeddedResourceResource::TextResourceContents(_) = &embedded.resource else {
                    return Err(invalid("不支持内嵌二进制资源，请改用文本或资源链接"));
                };
                structured_event("embedded_resource", &embedded)?
            }
            _ => return Err(invalid("当前支持文本、图片、资源链接及内嵌文本资源")),
        };
        events.push(event);
    }
    TurnInput::new(events).map_err(map_session_error)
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

pub(super) fn update_for(event: HistoryEvent) -> Result<SessionUpdate> {
    let content = |text| ContentChunk::new(ContentBlock::Text(TextContent::new(text)));
    let value = match event {
        HistoryEvent::User { text } => return Ok(SessionUpdate::UserMessageChunk(content(text))),
        HistoryEvent::Image { image, mut extra } => {
            let Value::Object(fields) = json!(image) else {
                return Err(Error::internal_error());
            };
            extra.extend(fields);
            extra.insert("type".into(), json!("image"));
            // 图片体积远大于文字，直接移动到内容块，避免再复制一份完整 Base64。
            let block = serde_json::from_value(Value::Object(extra))
                .map_err(|_| Error::internal_error())?;
            return Ok(SessionUpdate::UserMessageChunk(ContentChunk::new(block)));
        }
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
        HistoryEvent::EmbeddedResource {
            resource,
            mut extra,
        } => {
            extra.insert("type".into(), json!("resource"));
            extra.insert("resource".into(), json!(resource));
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
        HistoryEvent::Todo { items } => {
            let entries = acp_plan_entries(&items);
            json!({"sessionUpdate":"plan", "entries":entries})
        }
        HistoryEvent::Compaction {
            id, state, dropped, ..
        } => {
            let status = match state {
                ActivityState::Running => CompactionStatus::InProgress,
                ActivityState::Completed => CompactionStatus::Completed,
                ActivityState::Cancelled => CompactionStatus::Cancelled,
                ActivityState::Failed => CompactionStatus::Failed,
            };
            let mut update = CompactionUpdate::new(id, status);
            if matches!(state, ActivityState::Completed) {
                let text = format!("已压缩 {dropped} 条历史消息，原始记录可在会话中查看。");
                update = update.summary(vec![ContentBlock::Text(TextContent::new(text))]);
            }
            return Ok(SessionUpdate::CompactionUpdate(update));
        }
        HistoryEvent::WorkerDetail { detail, .. } => match detail {
            WorkerEvent::ToolStarted {
                call_id,
                name,
                category,
                target,
            } => {
                let kind = category
                    .or_else(|| ToolCategory::from_tool_name(&name))
                    .unwrap_or(ToolCategory::Other);
                let title =
                    target.map_or_else(|| name.clone(), |target| format!("{name} {target}"));
                json!({"sessionUpdate":"tool_call","toolCallId":call_id,"title":title,
                    "name":name,"kind":kind,"status":"in_progress"})
            }
            WorkerEvent::ToolFinished {
                call_id,
                exit_code,
                summary,
            } => {
                let status = if exit_code == 0 {
                    "completed"
                } else {
                    "failed"
                };
                json!({"sessionUpdate":"tool_call_update","toolCallId":call_id,
                    "status":status,"rawOutput":{"exitCode":exit_code},
                    "content":[{"type":"content","content":{"type":"text","text":summary}}]})
            }
            WorkerEvent::Message { text, .. } => {
                return Ok(SessionUpdate::AgentMessageChunk(content(text)));
            }
            WorkerEvent::Usage { used, size } => {
                json!({"sessionUpdate":"usage_update","used":used,"size":size})
            }
        },
        HistoryEvent::ContextCleared => {
            return Ok(SessionUpdate::AgentMessageChunk(content(
                "[会话上下文已清空]".into(),
            )));
        }
        HistoryEvent::Worker {
            id, title, state, ..
        } => {
            let idle = |why| StateUpdate::Idle(IdleStateUpdate::new().stop_reason(why));
            let state = match state {
                ActivityState::Running => StateUpdate::Running(RunningStateUpdate::new()),
                ActivityState::Completed => idle(IdleStopReason::EndTurn),
                ActivityState::Cancelled => idle(IdleStopReason::Cancelled),
                ActivityState::Failed => idle(IdleStopReason::Error(ErrorStopReason::new())),
            };
            return Ok(SessionUpdate::SubagentUpdate(
                SubagentUpdate::new(id).title(title).state(state),
            ));
        }
    };
    serde_json::from_value(value).map_err(|_| Error::internal_error())
}

/// 仅在 ACP 协议出口把领域待办映射为协议标准的 `plan` 条目格式。
fn acp_plan_entries(items: &[TodoItem]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            let status = match item.status {
                TodoStatus::Pending => "pending",
                TodoStatus::Running => "in_progress",
                TodoStatus::Done => "completed",
            };
            json!({"content": item.label, "priority": "medium", "status": status})
        })
        .collect()
}

/// 子会话的登记与终态在父会话发送，工具、结果和预算沿用子会话自身的标识。
pub(super) fn send_event(parent: &SessionId, client: &Client, event: HistoryEvent) -> Result<()> {
    if let HistoryEvent::WorkerDetail { id, .. } = &event {
        if client.capabilities.subagents.is_none() {
            return Ok(());
        }
        return client.send(&SessionId::new(id.clone()), update_for(event)?);
    }
    client.send(parent, update_for(event)?)
}

pub(super) fn replay(id: &SessionId, turns: Vec<Turn>, client: &Client) -> Result<()> {
    for turn in turns {
        for event in turn.events {
            send_event(id, client, event)?;
        }
        // 重新加载时客户端收不到原 prompt 的停止原因，补充标记以区分部分输出和完整答复。
        if let Some(reason) = turn.status.interruption() {
            let status = HistoryEvent::assistant(format!("\n\n[{reason}]"));
            client.send(id, update_for(status)?)?;
        }
    }
    Ok(())
}

const DEFAULT_LIST_PAGE_SIZE: usize = 50;
const MAX_LIST_PAGE_SIZE: usize = 500;

fn list_page_size() -> usize {
    std::env::var("GOLDBOT_ACP_LIST_PAGE_SIZE")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&size| size > 0)
        .map_or(DEFAULT_LIST_PAGE_SIZE, |size| size.min(MAX_LIST_PAGE_SIZE))
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize> {
    match cursor {
        None => Ok(0),
        Some(raw) => raw
            .strip_prefix("v1:")
            .and_then(|offset| offset.parse::<usize>().ok())
            .filter(|&offset| offset > 0)
            .ok_or_else(|| invalid("未知的会话游标")),
    }
}

pub(super) async fn list(
    engine: &CoreEngine,
    req: ListSessionsRequest,
) -> Result<ListSessionsResponse> {
    list_with_page_size(engine, req, list_page_size()).await
}

async fn list_with_page_size(
    engine: &CoreEngine,
    req: ListSessionsRequest,
    page_size: usize,
) -> Result<ListSessionsResponse> {
    let offset = parse_cursor(req.cursor.as_deref())?;
    let cwd = req
        .cwd
        .as_deref()
        .map(workspace)
        .transpose()
        .map_err(map_session_error)?;
    let page = engine
        .list_sessions(
            SessionFilter { cwd },
            PageRequest {
                offset,
                limit: Some(page_size.max(1)),
            },
        )
        .await
        .map_err(map_session_error)?;
    let sessions = page
        .sessions
        .into_iter()
        .map(|s| {
            SessionInfo::new(SessionId::new(s.id), protocol_path(&s.cwd))
                .title(s.title)
                .updated_at(s.updated_at)
        })
        .collect::<Vec<_>>();
    let next_offset = offset.saturating_add(sessions.len());
    let next_cursor = page.has_more.then(|| format!("v1:{next_offset}"));
    Ok(ListSessionsResponse::new(sessions).next_cursor(next_cursor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_limit_counts_utf8_bytes_across_the_prompt() {
        let uri = "untitled:例";
        let mime = "text/plain";
        let size = 128 * 1024 - uri.len() - mime.len();
        let resource = |n| {
            serde_json::from_value(json!({
                "type":"resource",
                "resource":{"uri":uri,"mimeType":mime,"text":"a".repeat(n)}
            }))
            .unwrap()
        };
        assert!(prompt(vec![resource(size), resource(size)]).is_ok());
        assert!(prompt(vec![resource(size), resource(size + 1)]).is_err());
    }

    #[test]
    fn parse_cursor_validates_opaque_v1_tokens() {
        assert_eq!(parse_cursor(None).unwrap(), 0);
        assert_eq!(parse_cursor(Some("v1:1")).unwrap(), 1);
        assert_eq!(parse_cursor(Some("v1:50")).unwrap(), 50);
        for bad in ["", "0", "50", "v1:", "v1:0", "v1:-1", "v2:10", "abc"] {
            let err = parse_cursor(Some(bad)).unwrap_err();
            assert_eq!(err.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
        }
    }

    #[test]
    fn worker_tool_started_prefers_category_and_falls_back_for_legacy_replay() {
        use agent_client_protocol::v1::schema::ToolKind;

        let render = |detail: WorkerEvent| {
            let update = update_for(HistoryEvent::WorkerDetail {
                dispatch: 0,
                id: "worker-1".into(),
                detail,
            })
            .unwrap();
            let SessionUpdate::ToolCall(call) = update else {
                panic!("应转换为 SessionUpdate::ToolCall");
            };
            call
        };

        // 结构化 category 优先于工具名回退。
        let explicit = render(WorkerEvent::ToolStarted {
            call_id: "c1".into(),
            name: "custom_worker_tool".into(),
            category: Some(ToolCategory::Edit),
            target: Some("lib.rs".into()),
        });
        assert_eq!(explicit.kind, ToolKind::Edit);
        assert_eq!(explicit.title, "custom_worker_tool lib.rs");

        // 旧回放（category == None）回退 ToolCategory::from_tool_name。
        for (name, expected_kind) in [
            ("read", ToolKind::Read),
            ("skill", ToolKind::Read),
            ("search", ToolKind::Search),
            ("glob", ToolKind::Search),
            ("write", ToolKind::Edit),
            ("update", ToolKind::Edit),
            ("web_search", ToolKind::Fetch),
            ("shell", ToolKind::Execute),
            ("unknown_legacy_tool", ToolKind::Other),
        ] {
            let legacy = render(WorkerEvent::ToolStarted {
                call_id: format!("legacy-{name}"),
                name: name.into(),
                category: None,
                target: None,
            });
            assert_eq!(legacy.kind, expected_kind, "name={name}");
        }
    }
}
