//! 主、子代理共用的待执行操作。每次只取一个，当前调用回执后再取下一项。

use std::time::Duration;

use tokio::time::Instant;

use super::{provider::Message, react::reply_to_tool};
use crate::types::{AgentAction, LlmAction};

#[derive(Default)]
pub(super) struct ToolBatch {
    actions: std::vec::IntoIter<LlmAction>,
    worker_group: Option<uuid::Uuid>,
    edit_failed: bool,
    wait_deadline: Option<Instant>,
    wait_incomplete: bool,
}

impl ToolBatch {
    pub fn new(actions: Vec<LlmAction>) -> Self {
        Self {
            actions: actions.into_iter(),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.len() == 0
    }

    /// 只在该批第一次派发子任务时创建，工具调用间即使穿插等待也保持不变。
    pub fn worker_group(&mut self) -> String {
        self.worker_group
            .get_or_insert_with(uuid::Uuid::new_v4)
            .to_string()
    }

    pub fn fail_edit(&mut self) {
        self.edit_failed = true;
    }

    // 同一回复可能依次等待多个子任务。后续等待只能缩短截止时间，不能重新计时。
    pub fn wait_until(&mut self, timeout_ms: u64) -> Instant {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let until = self.wait_deadline.map_or(deadline, |old| old.min(deadline));
        self.wait_deadline = Some(until);
        until
    }

    pub fn interrupt_wait(&mut self) -> Instant {
        self.wait_incomplete = true;
        self.wait_until(0)
    }

    /// 到达对应位置时才补回执，避免占用中间工具的调用 ID。
    pub fn next(&mut self, messages: &mut Vec<Message>) -> Option<LlmAction> {
        for action in self.actions.by_ref() {
            // 后续操作可能依赖尚未完成的子任务，先让主模型重新决策。
            if self.wait_incomplete
                && !matches!(
                    action,
                    LlmAction::Agent(AgentAction::Wait { .. } | AgentAction::List)
                )
            {
                reply_to_tool(
                    messages,
                    "Tool result (exit=-1):\n子任务等待提前结束，本操作已跳过。请复核进度后按需重新发起。",
                );
                continue;
            }
            if !self.edit_failed || !action.is_file_edit() {
                return Some(action);
            }
            reply_to_tool(
                messages,
                "Tool result (exit=-1):\n同批前一项编辑失败或被拒绝，已跳过本次编辑。请核对文件版本和行号，不要重复被拒绝的操作。",
            );
        }
        None
    }
}
