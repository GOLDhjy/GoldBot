//! 主、子代理共用的待执行操作。每次只取一个，当前调用回执后再取下一项。

use super::{provider::Message, react::reply_to_tool};
use crate::types::LlmAction;

#[derive(Default)]
pub(super) struct ToolBatch {
    actions: std::vec::IntoIter<LlmAction>,
    edit_failed: bool,
}

impl ToolBatch {
    pub fn new(actions: Vec<LlmAction>) -> Self {
        Self {
            actions: actions.into_iter(),
            edit_failed: false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.len() == 0
    }

    pub fn fail_edit(&mut self) {
        self.edit_failed = true;
    }

    /// 失败后后续编辑的行号可能已失效。到达对应位置时才补回执，避免占用中间工具的调用 ID。
    pub fn next(&mut self, messages: &mut Vec<Message>) -> Option<LlmAction> {
        for action in self.actions.by_ref() {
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
