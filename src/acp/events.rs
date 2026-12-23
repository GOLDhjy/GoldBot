use agent_client_protocol::{
    Result,
    v1::schema::{
        ContentBlock, SessionId, SessionNotification, SessionUpdate, TextContent, ToolCall,
        ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    },
};

use super::{Connection, history};
use crate::session::{HistoryEvent, Session};

const MAX_TOOL_OUTPUT: usize = 12_000;

/// 每轮只允许一个阻塞工具。所有状态和权限消息使用同一工具 ID。
pub(super) struct Turn {
    pub id: SessionId,
    pub cx: Connection,
    session: Session,
    active: Option<(ToolCallId, Vec<ToolCallContent>)>,
}

impl Turn {
    pub fn new(id: SessionId, cx: Connection, session: Session) -> Self {
        Self {
            id,
            cx,
            session,
            active: None,
        }
    }

    pub fn send(&mut self, update: SessionUpdate) -> Result<()> {
        let event = history::event_for(&update)?;
        self.cx
            .send_notification(SessionNotification::new(self.id.clone(), update))?;
        self.session.record_chunk(event)?;
        Ok(())
    }

    pub fn present(&mut self, event: HistoryEvent) -> Result<()> {
        let update = history::update_for(event.clone())?;
        self.cx
            .send_notification(SessionNotification::new(self.id.clone(), update))?;
        self.session.record_chunk(event)?;
        Ok(())
    }

    pub fn message(&mut self, text: String) -> Result<()> {
        self.present(HistoryEvent::assistant(text))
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
