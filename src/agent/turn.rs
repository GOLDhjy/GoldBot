//! 所有交互入口在此处启动、结束和恢复 Agent 轮次。网络传输和界面渲染不参与快照。

use super::{executor, provider::Message, react::reply_to_tool, runtime::ClientRun};
use crate::{
    App,
    session::{HistoryEvent, Result, SessionContext, TurnStatus},
    types::{Event, TodoItem},
    ui::screen::Screen,
};

impl App {
    pub(crate) fn change_mode(&mut self, screen: &mut Screen, mode: crate::types::AssistMode) {
        if let Err(error) = self.change_settings(screen, |settings| {
            settings.mode = mode;
            Ok(())
        }) {
            self.report_session_error(screen, &error);
        }
    }

    pub(crate) fn restore_context(&mut self) -> Result<()> {
        let context = self.session.context()?;
        context.restore(&mut self.messages);
        self.pending_question = context.question;
        self.task = context.task;
        self.rebuild_system_message();
        Ok(())
    }

    pub(crate) fn ask_question(&mut self, text: String, options: Vec<String>) -> String {
        let mut body = text.clone();
        for option in options.iter().filter(|s| *s != "<user_input>") {
            body.push_str(&format!("\n- {option}"));
        }
        reply_to_tool(&mut self.messages, "[question shown]");
        self.pending_question = Some((text, options));
        self.running = false;
        body
    }

    pub(crate) fn update_todos(&mut self, items: Vec<TodoItem>) -> HistoryEvent {
        self.todo_items = items;
        reply_to_tool(&mut self.messages, "[todo updated]");
        HistoryEvent::plan(&self.todo_items)
    }

    pub(crate) fn save_project_memory(&mut self, note: &str) -> (i32, &'static str) {
        let saved = self.project.append_memory(note);
        let (code, result) = match saved {
            Ok(_) => (0, "已保存项目记忆"),
            Err(_) => (-1, "无法保存项目记忆"),
        };
        reply_to_tool(&mut self.messages, result);
        (code, result)
    }

    pub(crate) fn submit_text(&mut self, screen: &mut Screen, text: String) -> Result<()> {
        let events = vec![HistoryEvent::user(text.clone())];
        self.submit_turn(screen, text, events)
    }

    /// 排队的追问和中断后的补充使用同一入口。工具执行中不得插入用户消息。
    pub(crate) fn submit_interjection(&mut self, screen: &mut Screen, text: &str) -> Result<()> {
        if self.interrupt_llm_loop_requested
            || self.shell_task_running
            || self.subagents.busy()
            || self.llm_calling
            || self.pending_confirm.is_some()
            || self.pending_mcp.is_some()
        {
            return Err(crate::session::SessionError::Busy);
        }
        let input = HistoryEvent::user(text);
        if self.session.is_active() {
            self.session.record(input)?;
        } else {
            self.turn_cancel = self.session.begin(vec![input])?;
            self.subagents = Default::default();
            screen.clear_agents();
            self.engine.begin_turn();
            self.task_started_at = Some(std::time::Instant::now());
        }
        self.interjection_mode = false;
        self.running = true;
        self.needs_agent_executor = true;
        self.llm_stream_preview.clear();
        self.llm_preview_shown.clear();
        self.final_summary = None;
        let wrapped = super::react::build_interjection_user_message(text);
        super::react::close_pending_calls(&mut self.messages, "用户中断任务");
        self.messages.push(Message::user(wrapped));
        executor::sync_context_budget(self, screen);
        let event = Event::UserTask {
            text: text.to_owned(),
        };
        crate::ui::format::emit_live_event(screen, &event);
        self.task_events.push(event);
        screen.status = "已收到补充信息，继续执行。".into();
        screen.refresh();
        Ok(())
    }

    pub(crate) fn submit_turn(
        &mut self,
        screen: &mut Screen,
        text: String,
        events: Vec<HistoryEvent>,
    ) -> Result<()> {
        self.turn_cancel = self.session.begin(events)?;
        self.subagents = Default::default();
        screen.clear_agents();
        if self.external {
            self.client_run = Some(ClientRun::default());
        }
        self.sync_session_settings(screen);
        if self.pending_question.take().is_some() {
            self.rebuild_system_message();
            self.messages.push(Message::user(format!("[回答]: {text}")));
            self.running = true;
            self.needs_agent_executor = true;
            self.engine.begin_turn();
            self.answering_question = false;
            self.task_started_at = Some(std::time::Instant::now());
            executor::sync_context_budget(self, screen);
        } else {
            executor::start_task(self, screen, text);
        }
        Ok(())
    }

    pub(crate) fn finish_turn(&mut self, status: TurnStatus) -> Result<()> {
        let reason = status
            .interruption()
            .unwrap_or("任务已中止，未获得工具结果");
        super::react::close_pending_calls(&mut self.messages, reason);
        if let Some(reason) = status.interruption() {
            self.pending_question = None;
            self.messages.push(Message::user(format!("[{reason}]")));
        }
        let context =
            SessionContext::capture(&self.messages, self.pending_question.clone(), &self.task);
        self.client_run = None;
        if let Err(error) = self.session.finish(status, context) {
            // 保存失败时恢复最近一次已提交的上下文，不能带着未保存的状态继续执行。
            self.restore_context()?;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn finish_terminal_turn(&mut self, screen: &mut Screen, status: TurnStatus) {
        if self.external || !self.session.is_active() {
            return;
        }
        // 主模型出错时，等后台文件操作真正退出再释放会话。
        if self.subagents.busy() {
            self.turn_cancel.cancel();
            self.subagents.cancel();
            self.subagents.closing.get_or_insert(status);
            return;
        }
        let status = self.subagents.closing.take().unwrap_or(status);
        if let Err(error) = self.finish_turn(status) {
            self.report_session_error(screen, &error);
        }
    }

    pub(crate) fn report_session_error(
        &mut self,
        screen: &mut Screen,
        error: &crate::session::SessionError,
    ) {
        let message = format!("会话操作失败，{error}");
        if self.headless {
            self.headless_error = Some(message);
            self.quit = true;
        } else {
            screen.emit(&[message]);
        }
    }

    pub(crate) fn record_terminal(&self, event: HistoryEvent) {
        if !self.external && self.session.is_active() {
            let _ = self.session.record(event);
        }
    }

    pub(crate) fn record_terminal_result(&self, code: i32, output: &str) {
        if !self.external && self.session.is_active() {
            let _ = self.session.tool_result(code, output);
        }
    }

    /// 只收集可展示的语义事件，不把终端 ANSI、思考片段、审批选择写入历史。
    pub(crate) fn push_task_event(&mut self, event: Event) {
        if !self.external && self.session.is_active() {
            match &event {
                Event::ToolCall { label, command, .. } => {
                    let title = if label == "CreateMCP" || command.is_empty() {
                        label.clone()
                    } else {
                        format!("{label} {command}")
                    };
                    self.record_terminal(HistoryEvent::tool(title));
                }
                Event::ToolResult { exit_code, output } => {
                    self.record_terminal_result(*exit_code, output)
                }
                Event::PhaseSummary { text } => {
                    self.record_terminal(HistoryEvent::assistant(text.clone()))
                }
                _ => {}
            }
        }
        self.task_events.push(event);
    }
}
