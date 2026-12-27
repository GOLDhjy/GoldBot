//! 所有交互入口在此处启动、结束和恢复 Agent 轮次。网络传输和界面渲染不参与快照。

use super::{
    executor, provider::Message, react::reply_to_tool, runtime::ClientRun,
    verification::Verification,
};
use crate::{
    agent::{events::EventSink, state::AgentState},
    session::{HistoryEvent, Result, SessionContext, SessionError, TurnInput, TurnStatus},
    types::{AgentEvent, Question, QuestionReply, TodoItem, TodoStatus},
};

impl AgentState {
    pub fn change_mode(&mut self, out: &mut dyn EventSink, mode: crate::types::AssistMode) {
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
        self.todo_items = self.session.latest_todos()?;
        // 跨端补答没有上一进程的验证状态。仅重新读取当前工作区的规则，不恢复旧任务。
        if self.pending_question.is_some() {
            self.verification =
                Verification::for_project(&self.workspace, self.profile.policy().project_scope);
        }
        self.rebuild_system_message();
        Ok(())
    }

    fn question_body(&mut self, question: Question) -> String {
        let Question {
            text,
            mut options,
            allow_custom,
            recommended,
        } = question;
        let mut body = text.clone();
        for (i, option) in options.iter().enumerate() {
            if recommended && i == 0 {
                body.push_str(&format!("\n- {option}（推荐）"));
            } else {
                body.push_str(&format!("\n- {option}"));
            }
        }
        // 兼容已有的待答问题快照和终端菜单。协议与模型只接触真实选项。
        if allow_custom {
            options.push("<user_input>".into());
        }
        self.pending_question = Some((text, options));
        self.running = false;
        body
    }

    pub(super) fn ask_question(&mut self, question: Question) -> String {
        reply_to_tool(&mut self.messages, "[question shown]");
        self.question_body(question)
    }

    fn answer_question(&mut self, out: &mut dyn EventSink, mut input: Message) {
        self.pending_question = None;
        input.prepend("[回答]: ");
        if self.batch.is_empty() {
            self.messages.push(input);
        } else {
            // 同轮表单在批次中间返回时不能插入 user 消息，否则后续回执无法配对。
            reply_to_tool(&mut self.messages, input.content);
        }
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
                let question = self.question_body(question);
                self.session.record(HistoryEvent::assistant(question))?;
                self.session.record(HistoryEvent::user(&answer))?;
                if self.batch.is_empty() {
                    reply_to_tool(&mut self.messages, "[question shown]");
                }
                self.answer_question(out, Message::user(answer));
            }
            QuestionReply::Declined => {
                self.running = false;
                self.followup_suggestion = None;
                reply_to_tool(&mut self.messages, "[用户已跳过该问题]");
                self.emit(
                    out,
                    AgentEvent::Final {
                        summary: "用户已跳过该问题。".into(),
                    },
                );
            }
            QuestionReply::Cancelled => {
                self.followup_suggestion = None;
                self.emit(out, AgentEvent::Cancelled);
            }
            QuestionReply::AwaitText => {
                self.followup_suggestion = None;
                let body = self.ask_question(question);
                self.emit(out, AgentEvent::Final { summary: body });
            }
        }
        Ok(())
    }

    pub(crate) fn update_todos(&mut self, items: Vec<TodoItem>) {
        self.todo_items = items;
        reply_to_tool(&mut self.messages, "[todo updated]");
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

    /// 先取得本轮租约，再替换临时状态。补答属于原任务，保留此前的文件版本和待验证改动。
    fn begin_turn(&mut self, out: &mut dyn EventSink, events: Vec<HistoryEvent>) -> Result<()> {
        self.turn_cancel = self.session.begin(events)?;
        self.client_run = self.profile.is_hosted().then(ClientRun::default);
        self.subagents = Default::default();
        self.emit(out, AgentEvent::Agents(Vec::new()));
        self.engine.begin_turn();
        self.task_started_at = Some(std::time::Instant::now());
        self.last_task_elapsed = None;
        self.final_summary = None;
        self.followup_suggestion = None;
        self.current_phase_summary = None;
        self.batch = Default::default();
        self.buffered_shell = None;
        self.buffered_preview = None;
        self.pending_confirm = None;
        self.pending_mcp = None;
        self.interrupt_llm_loop_requested = false;
        self.running = true;
        self.needs_agent_executor = true;
        if self.pending_question.is_none() {
            self.file_edits = Default::default();
            self.verification_failed = false;
            self.verification =
                Verification::for_project(&self.workspace, self.profile.policy().project_scope);
            self.active_skill_contents.clear();
        }
        self.sync_session_settings(out);
        self.rebuild_system_message();
        Ok(())
    }

    /// 轮询宿主可以在安全点插话。异步宿主由运行中的 AgentRuntime 接收插话。
    pub fn submit_interjection(&mut self, out: &mut dyn EventSink, text: &str) -> Result<()> {
        if self.profile.is_hosted() {
            return Err(SessionError::Invalid(
                "外部宿主请通过 run_turn 提交下一轮输入",
            ));
        }
        if !executor::can_update_context(self) || self.pending_question.is_some() {
            return Err(SessionError::Busy);
        }
        if text.trim().is_empty() {
            return Err(SessionError::Invalid("请输入补充信息"));
        }
        let input = HistoryEvent::user(text);
        if self.session.is_active() {
            self.session.record(input)?;
        } else {
            let (events, _) = TurnInput::new(vec![input])?.into_parts();
            self.begin_turn(out, events)?;
        }
        super::react::close_pending_calls(&mut self.messages, "用户中断任务");
        let wrapped = super::react::build_interjection_user_message(text);
        self.resume_with_interjection(out, Message::user(wrapped));
        let event = AgentEvent::UserTask {
            text: text.to_owned(),
        };
        self.task_event(out, event);
        self.emit(out, AgentEvent::Status("已收到补充信息，继续执行。".into()));

        Ok(())
    }

    pub(super) fn resume_with_interjection(&mut self, out: &mut dyn EventSink, message: Message) {
        self.running = true;
        self.needs_agent_executor = true;
        self.final_summary = None;
        self.followup_suggestion = None;
        self.engine.clear_retry();
        self.messages.push(message);
        executor::report_context_budget(self, out);
    }

    /// 所有入口直接提交有序的用户事件，由同一份输入生成模型正文和可回放历史。
    pub fn submit_turn(&mut self, out: &mut dyn EventSink, prepared: TurnInput) -> Result<()> {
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
        self.begin_turn(out, events)?;
        if self.pending_question.is_some() {
            self.answer_question(out, input);
        } else {
            if let Some(expanded) = expanded {
                input = Message::user(expanded);
            }
            executor::start_task(self, out, text, input);
        }
        Ok(())
    }

    pub fn finish_turn(&mut self, out: &mut dyn EventSink, status: TurnStatus) -> Result<()> {
        let reason = status
            .interruption()
            .unwrap_or("本轮已结束，未执行剩余调用");
        self.batch = Default::default();
        super::react::close_pending_calls(&mut self.messages, reason);
        if let Some(reason) = status.interruption() {
            for event in self.session.interrupt_tools(reason)? {
                self.emit(out, AgentEvent::History(event));
            }
            let mut todos_changed = false;
            for item in &mut self.todo_items {
                if item.status == TodoStatus::Running {
                    item.status = TodoStatus::Pending;
                    todos_changed = true;
                }
            }
            if todos_changed {
                self.session.record_todo(self.todo_items.clone())?;
                self.emit(out, AgentEvent::Todo(self.todo_items.clone()));
            }
            self.pending_question = None;
            if let Some(preface) = self.engine.take_retry_preface() {
                self.messages.push(Message::assistant(preface));
            }
            self.messages.push(Message::user(format!("[{reason}]")));
        }
        self.engine.clear_retry();
        self.client_run = None;
        self.running = false;
        self.needs_agent_executor = false;
        if status != TurnStatus::Completed {
            self.followup_suggestion = None;
        }
        if status != TurnStatus::WaitingForAnswer {
            self.verification = Verification::default();
        }
        if let Some(started) = self.task_started_at.take() {
            self.last_task_elapsed = Some(started.elapsed());
        }
        let result = self.save_context(status, self.completed_duration_ms(status));
        if result.is_err() || status.interruption().is_some() {
            self.pending_manual_compact = false;
        }
        if result.is_err() || status != TurnStatus::Completed {
            self.return_queued_messages(out);
        }
        result
    }

    pub(crate) fn completed_duration_ms(&self, status: TurnStatus) -> Option<u64> {
        if status != TurnStatus::Completed {
            return None;
        }
        self.last_task_elapsed?.as_millis().try_into().ok()
    }

    /// 撤销和独立压缩只提交快照，不沿用上一轮的计时。
    pub(super) fn commit_context(&mut self, status: TurnStatus) -> Result<()> {
        self.save_context(status, None)
    }

    fn save_context(&mut self, status: TurnStatus, duration_ms: Option<u64>) -> Result<()> {
        let context =
            SessionContext::capture(&self.messages, self.pending_question.clone(), &self.task);
        if let Err(error) = self
            .session
            .finish_with_duration(status, context, duration_ms)
        {
            // 保存失败时恢复最近一次已提交的上下文，不能带着未保存的状态继续执行。
            self.restore_context()?;
            return Err(error);
        }
        Ok(())
    }

    /// 本地驱动在后台工作退出后提交。只有成功写入的答复才允许触发下一条追问。
    pub(super) fn finish_polled_turn(
        &mut self,
        out: &mut dyn EventSink,
        status: TurnStatus,
        reply: Option<String>,
    ) {
        if self.profile.is_hosted() || !self.session.is_active() {
            return;
        }
        // 主模型出错时，等后台文件操作真正退出再释放会话。
        if self.subagents.busy() {
            self.turn_cancel.cancel();
            self.subagents.cancel();
            self.subagents.closing.get_or_insert((status, reply));
            self.running = false;
            self.needs_agent_executor = false;
            return;
        }
        let (status, reply) = self.subagents.closing.take().unwrap_or((status, reply));
        if let Some(text) = &reply {
            self.record_history(out, HistoryEvent::assistant(text));
        }
        if let Err(error) = self.finish_turn(out, status) {
            self.final_summary = None;
            self.emit(out, AgentEvent::Stopped);
            if let Some(text) = reply {
                self.emit(
                    out,
                    AgentEvent::Notice(format!("以下答复未保存，换端后不可见：\n{text}")),
                );
            }
            self.report_session_error(out, &error);
            return;
        }
        if let Some(summary) = reply {
            if status == TurnStatus::WaitingForAnswer {
                if self.profile.is_headless() {
                    self.final_summary = Some(summary);
                }
            } else if self.message_queue.is_empty() {
                self.final_summary = Some(summary.clone());
                executor::report_context_budget(self, out);
                self.emit(out, AgentEvent::Final { summary });
            } else {
                self.running = true;
                self.task_event(out, AgentEvent::Final { summary });
            }
        }
    }

    pub fn report_session_error(
        &self,
        out: &mut dyn EventSink,
        error: &crate::session::SessionError,
    ) {
        let message = format!("会话操作失败，{error}");
        if self.profile.is_headless() || self.profile.is_hosted() {
            self.emit(out, AgentEvent::failed(message));
        } else {
            self.emit(out, AgentEvent::Notice(message));
        }
    }
}
