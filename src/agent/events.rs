//! 所有宿主通过同一条类型化事件流接收进度和结果。

use std::collections::VecDeque;

use super::state::AgentState;
use crate::types::AgentEvent;

pub(crate) trait EventSink: Send {
    fn on_event(&mut self, state: &AgentState, event: AgentEvent);
}

impl EventSink for VecDeque<AgentEvent> {
    fn on_event(&mut self, _: &AgentState, event: AgentEvent) {
        self.push_back(event);
    }
}

impl AgentState {
    pub(crate) fn emit(&self, out: &mut dyn EventSink, event: AgentEvent) {
        out.on_event(self, event);
    }

    /// 先记录可回放的语义，再将同一事件交给宿主展示。
    pub(crate) fn task_event(&mut self, out: &mut dyn EventSink, event: AgentEvent) {
        if !self.external {
            self.push_task_event(event.clone());
        }
        self.emit(out, event);
    }
}
