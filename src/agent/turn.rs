//! 所有交互入口在此处启动、结束和恢复 Agent 轮次。网络传输和界面渲染不参与快照。

use super::{executor, provider::Message, react::reply_to_tool, runtime::ClientRun};
use crate::{
    agent::{events::EventSink, state::AgentState},
    session::{HistoryEvent, Result, SessionContext, SessionError, TurnInput, TurnStatus},
    types::{AgentEvent, Question, QuestionReply, TodoItem, ToolResult},
};

impl AgentState {
    pub(crate) fn change_mode(&mut self, out: &mut dyn EventSink, mode: crate::types::AssistMode) {
        if let Err(error) = self.change_settings(out, |settings| {
            settings.mode = mode;
            Ok(())
        }) {
            self.report_session_error(out, &error);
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

    pub(super) fn ask_question(&mut self, question: Question) -> String {
        let Question {
            text,
            mut options,
            allow_custom,
        } = question;
        let mut body = text.clone();
        for option in &options {
            body.push_str(&format!("\n- {option}"));
        }
        // 兼容已有的待答问题快照和终端菜单。协议与模型只接触真实选项。
        if allow_custom {
            options.push("<user_input>".into());
        }
        reply_to_tool(&mut self.messages, "[question shown]");
        self.pending_question = Some((text, options));
        self.running = false;
        body
    }

    fn answer_question(&mut self, out: &mut dyn EventSink, mut input: Message) {
        self.pending_question = None;
        self.rebuild_system_message();
        input.prepend("[回答]: ");
        self.messages.push(input);
        self.running = true;
        self.needs_agent_executor = true;
        executor::report_context_budget(self, out);
    }

    /// 同轮回答和下轮补答共享消息配对与上下文更新。同轮回答保留原租约、文件版本和步数。
    pub(crate) fn resolve_question(
        &mut self,
        out: &mut dyn EventSink,
        question: Question,
        reply: QuestionReply,
    ) -> Result<()> {
        match reply {
            QuestionReply::Answer(answer) => {
                let question = self.ask_question(question);
                self.session.record(HistoryEvent::assistant(question))?;
                self.session.record(HistoryEvent::user(&answer))?;
                self.answer_question(out, Message::user(answer));
            }
            QuestionReply::Declined => {
                self.running = false;
                reply_to_tool(&mut self.messages, "[用户已跳过该问题]");
                self.emit(
                    out,
                    AgentEvent::Final {
                        summary: "用户已跳过该问题。".into(),
                    },
                );
            }
            QuestionReply::Cancelled => self.emit(out, AgentEvent::Cancelled),
            QuestionReply::AwaitText => {
                let body = self.ask_question(question);
                self.emit(out, AgentEvent::Final { summary: body });
            }
        }
        Ok(())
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

    pub(crate) fn submit_text(&mut self, out: &mut dyn EventSink, text: String) -> Result<()> {
        self.submit_turn(out, TurnInput::new(vec![HistoryEvent::user(text)])?)
    }

    /// 排队的追问和中断后的补充使用同一入口。工具执行中不得插入用户消息。
    pub(crate) fn submit_interjection(
        &mut self,
        out: &mut dyn EventSink,
        text: &str,
    ) -> Result<()> {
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
            self.emit(out, AgentEvent::Agents(Vec::new()));
            self.engine.begin_turn();
            self.task_started_at = Some(std::time::Instant::now());
        }
        self.running = true;
        self.needs_agent_executor = true;
        self.final_summary = None;
        let wrapped = super::react::build_interjection_user_message(text);
        super::react::close_pending_calls(&mut self.messages, "用户中断任务");
        self.messages.push(Message::user(wrapped));
        executor::report_context_budget(self, out);
        let event = AgentEvent::UserTask {
            text: text.to_owned(),
        };
        self.task_event(out, event);
        self.emit(out, AgentEvent::Status("已收到补充信息，继续执行。".into()));

        Ok(())
    }

    /// 所有入口直接提交有序的用户事件，由同一份输入生成模型正文和可回放历史。
    pub(crate) fn submit_turn(
        &mut self,
        out: &mut dyn EventSink,
        prepared: TurnInput,
    ) -> Result<()> {
        let (events, mut input) = prepared.into_parts();
        let text = input.content.clone();
        if text.trim().is_empty() {
            return Err(SessionError::Invalid("请输入任务内容"));
        }
        // 历史保留用户输入。附件、分块消息和待答问题都不参与命令展开。
        let expanded = if self.pending_question.is_none()
            && matches!(events.as_slice(), [HistoryEvent::User { .. }])
        {
            crate::tools::command::expand(&self.user_commands, &text)
        } else {
            None
        };
        self.turn_cancel = self.session.begin(events)?;
        self.subagents = Default::default();
        self.emit(out, AgentEvent::Agents(Vec::new()));
        if self.external {
            self.client_run = Some(ClientRun::default());
        }
        self.sync_session_settings(out);
        if self.pending_question.is_some() {
            self.engine.begin_turn();
            self.task_started_at = Some(std::time::Instant::now());
            self.answer_question(out, input);
        } else {
            if let Some(expanded) = expanded {
                input = Message::user(expanded);
            }
            executor::start_task(self, out, text, input);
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

    pub(crate) fn finish_terminal_turn(&mut self, out: &mut dyn EventSink, status: TurnStatus) {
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
            self.report_session_error(out, &error);
        }
    }

    pub(crate) fn report_session_error(
        &mut self,
        out: &mut dyn EventSink,
        error: &crate::session::SessionError,
    ) {
        let message = format!("会话操作失败，{error}");
        if self.non_interactive {
            self.emit(out, AgentEvent::Failed(message));
        } else {
            self.emit(out, AgentEvent::Notice(message));
        }
    }

    pub(crate) fn record_terminal(&self, event: HistoryEvent) {
        if !self.external && self.session.is_active() {
            let _ = self.session.record(event);
        }
    }

    pub(crate) fn record_terminal_result(&self, result: &ToolResult) {
        if !self.external && self.session.is_active() {
            let _ = self.session.tool_result(result);
        }
    }

    /// 只收集可展示的语义事件，不把终端 ANSI、思考片段、审批选择写入历史。
    pub(crate) fn push_task_event(&mut self, event: AgentEvent) {
        if !self.external && self.session.is_active() {
            match &event {
                AgentEvent::ToolCall {
                    name,
                    label,
                    command,
                    ..
                } => {
                    let title = if label == "CreateMCP" || command.is_empty() {
                        label.clone()
                    } else {
                        format!("{label} {command}")
                    };
                    self.record_terminal(HistoryEvent::named_tool(name, title));
                }
                AgentEvent::ToolResult(result) => self.record_terminal_result(result),
                AgentEvent::PhaseSummary { text } => {
                    self.record_terminal(HistoryEvent::assistant(text.clone()))
                }
                _ => {}
            }
        }
        self.task_events.push(event);
    }
}
