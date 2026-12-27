//! 仅转换 `CoreEvent` 协议消息。调用配对、终态、输出裁剪和历史保存均由核心运行时处理。

use agent_client_protocol::{
    Result,
    v1::schema::{
        ContentBlock, ContentChunk, SessionId, SessionUpdate, TextContent, ToolCallContent,
        ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
    },
};
use goldbot_core::{CoreEvent, HistoryEvent};

use super::{capabilities::Client, history};

pub(super) fn send_core_event(id: &SessionId, client: &Client, event: CoreEvent) -> Result<()> {
    let update = match event {
        CoreEvent::HistoryAppended(item) => {
            return history::send_event(id, client, item.to_history_event());
        }
        CoreEvent::TodosChanged(items) => {
            return history::send_event(id, client, HistoryEvent::todo(items));
        }
        CoreEvent::ContextUsage(usage) => {
            SessionUpdate::UsageUpdate(UsageUpdate::new(usage.used.into(), usage.size.into()))
        }
        CoreEvent::ThoughtSummary(text) => SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(text)),
        )),
        CoreEvent::WorkerProgress(message) => {
            return client.worker_progress(id, message);
        }
        CoreEvent::ShellOutput { id: tool_id, text } => {
            let fields = ToolCallUpdateFields::new()
                .status(ToolCallStatus::InProgress)
                .content(vec![ToolCallContent::from(ContentBlock::Text(
                    TextContent::new(text),
                ))]);
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tool_id, fields))
        }
        _ => return Ok(()),
    };
    client.send(id, update)
}
