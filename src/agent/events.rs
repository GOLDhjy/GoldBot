//! 所有宿主通过同一条类型化事件流接收进度和结果。

use std::collections::VecDeque;

use super::state::AgentState;
use crate::{session::HistoryEvent, types::AgentEvent};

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

    pub(super) fn record_history(&self, out: &mut dyn EventSink, event: HistoryEvent) {
        if self.session.is_active()
            && let Err(error) = self.session.record(event)
        {
            self.turn_cancel.cancel();
            self.report_session_error(out, &error);
        }
    }

    /// 宿主已在审批时登记调用，轮询驱动在展示调用时登记。两端通过同一个入口配对回执。
    pub(crate) fn task_event(&mut self, out: &mut dyn EventSink, event: AgentEvent) {
        let hosted = self.profile.is_hosted();
        match &event {
            AgentEvent::ToolResult(result) if self.session.is_active() => {
                match self.session.tool_result(result) {
                    Ok(update) if hosted => return self.emit(out, AgentEvent::History(update)),
                    Ok(_) => {}
                    Err(error) => {
                        self.turn_cancel.cancel();
                        self.report_session_error(out, &error);
                        return;
                    }
                }
            }
            AgentEvent::ToolCall {
                name,
                label,
                command,
                ..
            } if !hosted => {
                let title = if label == "CreateMCP" || command.is_empty() {
                    label.clone()
                } else {
                    format!("{label} {command}")
                };
                self.record_history(out, HistoryEvent::named_tool(name, title));
            }
            AgentEvent::PhaseSummary { text } if !hosted => {
                self.record_history(out, HistoryEvent::assistant(text));
            }
            _ => {}
        }
        if !hosted {
            self.task_events.push(event.clone());
        }
        self.emit(out, event);
    }
}
