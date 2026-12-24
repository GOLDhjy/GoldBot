//! 仅转换协议消息。调用配对、终态、输出裁剪和历史保存均由运行时处理。

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, ContentChunk, SessionId, SessionUpdate, TextContent, ToolCallContent,
        ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
    },
};

use super::{capabilities::Client, history};
use goldbot_core::types::AgentEvent;

pub(super) struct Turn {
    pub id: SessionId,
    pub client: Client,
}

impl Turn {
    pub fn new(id: SessionId, client: Client) -> Self {
        Self { id, client }
    }

    pub fn send(&self, event: AgentEvent) -> Result<()> {
        let update = match event {
            AgentEvent::History(event) => {
                return history::send_event(&self.id, &self.client, event);
            }
            AgentEvent::Usage { used, size, .. } => {
                SessionUpdate::UsageUpdate(UsageUpdate::new(used.into(), size.into()))
            }
            AgentEvent::ThoughtSummary(text) => SessionUpdate::AgentThoughtChunk(
                ContentChunk::new(ContentBlock::Text(TextContent::new(text))),
            ),
            AgentEvent::WorkerProgress(message) => {
                return self.client.worker_progress(&self.id, message);
            }
            AgentEvent::ShellOutput { id, text } => {
                let fields = ToolCallUpdateFields::new()
                    .status(ToolCallStatus::InProgress)
                    .content(vec![ToolCallContent::from(ContentBlock::Text(
                        TextContent::new(text),
                    ))]);
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, fields))
            }
            AgentEvent::Failed(reason) => return Err(Error::new(-32603, reason)),
            _ => return Ok(()),
        };
        self.client.send(&self.id, update)
    }
}
