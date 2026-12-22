use agent_client_protocol::{
    Result,
    v1::schema::{
        ContentBlock, ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionId,
        SessionNotification, SessionUpdate, TextContent, ToolCall, ToolCallContent, ToolCallId,
        ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    },
};

use super::Connection;
use crate::types::{TodoItem, TodoStatus};

const MAX_TOOL_OUTPUT: usize = 12_000;

/// 每轮只允许一个阻塞工具。所有状态和权限消息使用同一工具 ID。
pub(super) struct Turn {
    pub id: SessionId,
    pub cx: Connection,
    pub updates: Vec<SessionUpdate>,
    active: Option<(ToolCallId, Vec<ToolCallContent>)>,
}

impl Turn {
    pub fn new(id: SessionId, cx: Connection, prompt: Vec<ContentBlock>) -> Self {
        let updates = prompt
            .into_iter()
            .map(|block| SessionUpdate::UserMessageChunk(ContentChunk::new(block)))
            .collect();
        Self {
            id,
            cx,
            updates,
            active: None,
        }
    }

    pub fn send(&mut self, update: SessionUpdate) -> Result<()> {
        self.cx
            .send_notification(SessionNotification::new(self.id.clone(), update.clone()))?;
        // 落盘合并相邻正文，避免按 token 保存和恢复成许多条模型消息。
        if let SessionUpdate::AgentMessageChunk(chunk) = &update
            && let ContentBlock::Text(next) = &chunk.content
            && let Some(SessionUpdate::AgentMessageChunk(previous)) = self.updates.last_mut()
            && let ContentBlock::Text(current) = &mut previous.content
        {
            current.text.push_str(&next.text);
        } else {
            self.updates.push(update);
        }
        Ok(())
    }

    pub fn message(&mut self, text: String) -> Result<()> {
        let block = ContentBlock::Text(TextContent::new(text));
        self.send(SessionUpdate::AgentMessageChunk(ContentChunk::new(block)))
    }

    pub fn plan(&mut self, items: Vec<TodoItem>) -> Result<()> {
        let entries = items
            .into_iter()
            .map(|item| {
                let status = match item.status {
                    TodoStatus::Pending => PlanEntryStatus::Pending,
                    TodoStatus::Running => PlanEntryStatus::InProgress,
                    TodoStatus::Done => PlanEntryStatus::Completed,
                };
                PlanEntry::new(item.label, PlanEntryPriority::Medium, status)
            })
            .collect();
        self.send(SessionUpdate::Plan(Plan::new(entries)))
    }

    pub fn start(&mut self, call: ToolCall) -> Result<()> {
        self.active = Some((call.tool_call_id.clone(), call.content.clone()));
        self.send(SessionUpdate::ToolCall(call))
    }

    pub fn update_tool(&mut self, fields: ToolCallUpdateFields) -> Result<()> {
        if let Some((id, _)) = &self.active {
            self.send(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                id.clone(),
                fields,
            )))?;
        }
        Ok(())
    }

    pub fn complete(&mut self, code: i32, mut output: String) -> Result<()> {
        let status = if code == 0 {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        if output.len() > MAX_TOOL_OUTPUT {
            output.truncate(output.floor_char_boundary(MAX_TOOL_OUTPUT));
            output.push_str("\n…（输出已截断）");
        }
        let content = match &mut self.active {
            Some((_, preview)) if code == 0 && !preview.is_empty() => std::mem::take(preview),
            _ => vec![ToolCallContent::from(ContentBlock::Text(TextContent::new(
                output,
            )))],
        };
        self.update_tool(ToolCallUpdateFields::new().status(status).content(content))?;
        self.active = None;
        Ok(())
    }
}
