//! 宿主发起的会话操作。沿用当前 AgentState 和 Session，不另建状态或写锁。

use std::path::PathBuf;

use super::{compaction, events::EventSink, llm_worker, provider::Message, state::AgentState};
use crate::{
    session::{HistoryEvent, Result, SessionError, TurnStatus},
    types::AgentEvent,
};

impl AgentState {
    pub fn ensure_idle(&self) -> Result<()> {
        // 已结束的会话允许重新打开，旧界面的确认提示不能代替活动轮次判断。
        if self.session.is_active()
            || self.running
            || self.llm_calling
            || self.compacting
            || self.shell_task_running
            || self.subagents.busy()
            || self.interrupt_llm_loop_requested
        {
            return Err(SessionError::Busy);
        }
        Ok(())
    }

    /// 清空只改变上下文。保留本次打开的目录、指令、宿主与审批边界。
    pub fn clear_context(&mut self) -> Result<()> {
        self.ensure_idle()?;
        self.session.clear_context()?;
        self.replace_session(self.session.clone())
    }

    /// 不支持关闭推理的模型只切换预览。可配置模型须先成功提交会话设置。
    pub fn toggle_thinking(&mut self, out: &mut dyn EventSink) -> Result<()> {
        self.sync_session_settings(out);
        let levels = self.backend.thought_levels();
        if !levels.contains(&"off") {
            self.show_thinking = !self.show_thinking;
            return Ok(());
        }
        let previous = self.backend.thought_level();
        let level = if self.show_thinking {
            "off"
        } else if levels.contains(&"on") {
            "on"
        } else {
            self.previous_effort.unwrap_or("high")
        };
        self.change_settings(out, |settings| settings.set("thought_level", level))?;
        if level == "off" {
            self.previous_effort = previous;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn request_cancel(&mut self) {
        self.turn_cancel.cancel();
        self.interrupt_llm_loop_requested = true;
        self.pending_confirm = None;
        self.pending_mcp = None;
        self.running = false;
        self.needs_agent_executor = false;
        self.llm_calling = false;
        self.pending_manual_compact = false;
    }

    #[cfg(test)]
    pub fn enqueue_message(&mut self, out: &mut dyn EventSink, text: String) -> Result<usize> {
        if self.profile.is_hosted() || !self.running {
            return Err(SessionError::Busy);
        }
        self.message_queue.push_back(text);
        self.notify_queue(out);
        Ok(self.message_queue.len())
    }

    fn notify_queue(&self, out: &mut dyn EventSink) {
        self.emit(
            out,
            AgentEvent::QueueChanged(self.message_queue.iter().cloned().collect()),
        );
    }

    /// 无法继续排队时把未发送的文字交还给本地用户，不写进历史，也不带到下一轮。
    pub(super) fn return_queued_messages(&mut self, out: &mut dyn EventSink) {
        if self.message_queue.is_empty() {
            return;
        }
        while let Some(text) = self.message_queue.pop_front() {
            self.emit(out, AgentEvent::Notice(format!("未发送的补充信息：{text}")));
        }
        self.notify_queue(out);
    }

    /// 同一时刻至多排队一次压缩。执行时还需重新检查工具和审批状态。
    #[cfg(test)]
    pub fn request_compaction(&mut self) -> bool {
        !std::mem::replace(&mut self.pending_manual_compact, true)
    }

    pub async fn compact(&mut self, out: &mut dyn EventSink) -> Result<Option<(String, usize)>> {
        self.compact_with_policy(out, false).await
    }

    pub(crate) async fn compact_with_policy(
        &mut self,
        out: &mut dyn EventSink,
        require_model_summary: bool,
    ) -> Result<Option<(String, usize)>> {
        if !llm_worker::can_update_context(self)
            || (require_model_summary
                && (self.session.is_active() || self.pending_question.is_some()))
        {
            return Err(SessionError::Busy);
        }
        self.pending_manual_compact = false;
        compaction::perform_manual_compact(self, out, require_model_summary).await
    }

    pub(super) async fn process_pending_operations(&mut self, out: &mut dyn EventSink) {
        if !llm_worker::can_update_context(self) {
            return;
        }
        // 非托管终端走 AgentRuntime 的后台非阻塞压缩，确保压缩期间可按 Esc 取消。
        if self.profile.is_hosted()
            && self.pending_manual_compact
            && let Err(error) = self.compact(out).await
        {
            self.report_session_error(out, &error);
        }
        // 只有前一轮已提交才可以出队。模型和工具都空闲时也可能仍在收尾。
        if self.running
            && !self.needs_agent_executor
            && !self.session.is_active()
            && let Some(text) = self.message_queue.pop_front()
        {
            if let Err(error) = self.submit_interjection(out, &text) {
                self.running = false;
                self.report_session_error(out, &error);
                self.message_queue.push_front(text);
                self.return_queued_messages(out);
            } else {
                self.notify_queue(out);
            }
        }
    }

    fn ensure_undo_allowed(&self) -> Result<()> {
        self.ensure_idle()?;
        if self.profile.policy().plan_blocks_shell_and_undo
            && self.current_mode() == crate::types::AssistMode::Plan
        {
            return Err(SessionError::Invalid("计划模式不能撤销文件修改"));
        }
        Ok(())
    }

    pub fn undo_preview(&self) -> Result<Vec<(PathBuf, bool)>> {
        self.ensure_undo_allowed()?;
        self.file_edits
            .undo_preview()
            .map_err(|_| SessionError::Storage)
    }

    /// 只撤销当前运行时记录的磁盘编辑。编辑器缓冲区沿用宿主自己的撤销栈。
    pub fn undo(&mut self, out: &mut dyn EventSink) -> Result<String> {
        self.ensure_undo_allowed()?;
        self.session.begin_edit(vec![HistoryEvent::user("/undo")])?;
        let result = llm_worker::run_blocking_compat(|| self.file_edits.undo())
            .map(|count| format!("已撤销本轮原生文件工具对 {count} 个文件的修改。"))
            .map_err(|error| SessionError::Operation(format!("撤销未完成，{error:#}")));
        let (status, notice) = match &result {
            Ok(notice) => (TurnStatus::Completed, notice.clone()),
            Err(error) => (TurnStatus::Failed, error.to_string()),
        };
        self.session.record(HistoryEvent::assistant(&notice))?;
        self.messages.push(Message::user(format!(
            "[GoldBot /undo] {notice} 后续编辑前请重新读取磁盘上的文件。"
        )));
        self.commit_context(status)?;
        compaction::sync_context_budget(self, out);
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, fs};

    use super::*;
    use crate::{
        agent::{profile::HostProfile, tool_runner::resolve_command},
        session::{SessionManager, workspace},
        tools::{AdditionalDirectories, file_edits::Edit},
        types::{AssistMode, CommandReply, Question, SessionSettings},
    };

    #[tokio::test]
    async fn recovery_compaction_requires_a_summary_and_preserves_the_failed_turn() {
        use crate::{agent::provider::LlmBackend, session::ActivityState};

        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::new(root.path().join("data"));
        let settings = SessionSettings {
            mode: AssistMode::Plan,
            backend: LlmBackend::from_label("GLM", "glm-5.4").unwrap(),
        };
        let session = manager
            .create(workspace(root.path()).unwrap(), settings)
            .unwrap();
        let mut state =
            AgentState::for_session(session, Default::default(), HostProfile::hosted("", ""))
                .unwrap();
        let mut events = VecDeque::new();
        assert!(
            state
                .compact_with_policy(&mut events, true)
                .await
                .unwrap()
                .is_none()
        );

        state
            .session
            .begin_edit(vec![HistoryEvent::user("任务")])
            .unwrap();
        state
            .messages
            .extend((0..24).map(|i| Message::user(format!("消息 {i}"))));
        state.finish_turn(&mut events, TurnStatus::Failed).unwrap();
        let before = serde_json::to_value(&state.messages).unwrap();
        let saved = serde_json::to_value(state.session.context().unwrap()).unwrap();

        state.pending_question = Some(Question {
            text: "选择方案".into(),
            options: vec!["继续".into()],
            allow_custom: false,
            recommended: false,
        });
        assert!(matches!(
            state.compact_with_policy(&mut events, true).await,
            Err(SessionError::Busy)
        ));
        assert!(state.pending_question.take().is_some());

        // 不提供 HTTP 客户端。普通压缩可以按本地规则提取，恢复压缩必须拒绝替换。
        let error = state
            .compact_with_policy(&mut events, true)
            .await
            .unwrap_err();
        assert!(matches!(error, SessionError::Operation(_)));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::History(HistoryEvent::Compaction {
                state: ActivityState::Failed,
                ..
            })
        )));
        assert_eq!(serde_json::to_value(&state.messages).unwrap(), before);
        state.session.check_idle().unwrap();
        let reopened = manager
            .inspect(&state.workspace, state.session.id())
            .unwrap();
        assert_eq!(
            serde_json::to_value(reopened.context().unwrap()).unwrap(),
            saved
        );
        let history = reopened.history().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, TurnStatus::Failed);
        assert_eq!(history[0].events.len(), 1);
        assert!(state.compact(&mut events).await.unwrap().is_some());
    }

    #[test]
    fn clearing_context_keeps_current_grants_but_reopening_rebuilds_them() {
        let base = std::env::temp_dir().join(format!("goldbot-clear-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(base.join("work")).unwrap();
        fs::create_dir(base.join("extra")).unwrap();
        let cwd = workspace(&base.join("work")).unwrap();
        let manager = SessionManager::new(base.clone());
        let session = manager
            .create(cwd.clone(), SessionSettings::defaults())
            .unwrap();
        let profile = HostProfile::hosted("images", "text");
        let mut state = AgentState::for_session(session, Default::default(), profile).unwrap();
        state.additional_directories =
            AdditionalDirectories::new(&cwd, &[base.join("extra")]).unwrap();
        state.system_prompt_append = "open-specific-instruction".into();
        state.project.set_enabled(true).unwrap();
        let (_, discovery) = std::sync::mpsc::channel();
        state.mcp_discovery_rx = Some(discovery);
        state
            .session
            .begin_edit(vec![HistoryEvent::user("问题")])
            .unwrap();
        state.messages.push(Message::user("问题"));
        state.pending_question = Some(Question {
            text: "选项".into(),
            options: vec!["继续".into()],
            allow_custom: false,
            recommended: false,
        });
        assert!(matches!(state.clear_context(), Err(SessionError::Busy)));
        state
            .finish_turn(&mut VecDeque::new(), TurnStatus::WaitingForAnswer)
            .unwrap();
        state.clear_context().unwrap();
        assert_eq!(state.messages.len(), 1);
        assert!(state.use_memory() && state.pending_question.is_none());
        assert!(state.mcp_discovery_rx.is_some());
        assert!(
            state.messages[0]
                .content
                .contains("open-specific-instruction")
        );
        assert_eq!(state.additional_directories.paths().len(), 1);

        let reopened = manager.open(&cwd, state.session.id()).unwrap();
        state.replace_session(reopened).unwrap();
        assert!(state.additional_directories.paths().is_empty());
        assert!(
            !state.messages[0]
                .content
                .contains("open-specific-instruction")
        );
        assert!(state.use_memory() && state.pending_question.is_none());
        assert!(state.mcp_discovery_rx.is_none());
        assert_eq!(state.session.history().unwrap().len(), 2);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn undo_conflict_is_recorded_as_failed_and_keeps_the_question_and_undo_stack() {
        let base = std::env::temp_dir().join(format!("goldbot-undo-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let manager = SessionManager::new(base.clone());
        let cwd = workspace(&base).unwrap();
        let session = manager
            .create(cwd.clone(), SessionSettings::defaults())
            .unwrap();
        let mut state =
            AgentState::for_session(session, Default::default(), HostProfile::default()).unwrap();
        let mut events = VecDeque::new();
        let file = cwd.join("edited.txt");
        state
            .file_edits
            .apply(&file, Edit::Write("created"))
            .unwrap();
        state.pending_question = Some(Question {
            text: "选项".into(),
            options: vec!["继续".into()],
            allow_custom: false,
            recommended: false,
        });
        state.task = "待答任务".into();
        fs::write(&file, "external edit").unwrap();
        let error = state.undo(&mut events).unwrap_err().to_string();
        assert!(error.contains("edited.txt") && error.contains("已变化"));
        assert!(!error.contains("external edit"));
        assert_eq!(fs::read_to_string(&file).unwrap(), "external edit");
        assert_eq!(state.undo_preview().unwrap().len(), 1);
        assert!(state.pending_question.is_some());
        assert_eq!(
            state.session.context().unwrap().question,
            state.pending_question
        );

        fs::write(&file, "created").unwrap();
        state.undo(&mut events).unwrap();
        assert!(!file.exists());
        let reopened = manager.open(&cwd, state.session.id()).unwrap();
        assert_eq!(reopened.context().unwrap().task, "待答任务");
        let turns = reopened.history().unwrap();
        assert_eq!(turns[0].status, TurnStatus::Failed);
        assert!(matches!(&turns[0].events[1], HistoryEvent::Assistant { text } if text == &error));
        assert_eq!(turns[1].status, TurnStatus::Completed);
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn queued_input_waits_for_approval_and_a_late_approval_cannot_bypass_plan() {
        let base = std::env::temp_dir().join(format!("goldbot-queue-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let session = SessionManager::new(base.clone())
            .create(workspace(&base).unwrap(), SessionSettings::defaults())
            .unwrap();
        let mut state =
            AgentState::for_session(session, Default::default(), HostProfile::default()).unwrap();
        let mut events = VecDeque::new();
        state.turn_cancel = state
            .session
            .begin_edit(vec![HistoryEvent::user("检查")])
            .unwrap();
        state.running = true;
        state.pending_confirm = Some("echo test".into());
        state
            .enqueue_message(&mut events, "补充说明".into())
            .unwrap();
        state.process_pending_operations(&mut events).await;
        assert_eq!(state.message_queue.len(), 1);
        state
            .session
            .change(|settings| {
                settings.mode = AssistMode::Plan;
                Ok(())
            })
            .unwrap();
        resolve_command(&mut state, &mut events, CommandReply::Run);
        assert!(!state.shell_task_running && state.needs_agent_executor);
        assert!(
            matches!(events.back(), Some(AgentEvent::ToolResult(result)) if result.exit_code == -1)
        );
        state.needs_agent_executor = false;
        state.process_pending_operations(&mut events).await;
        assert_eq!(state.message_queue, ["补充说明"]);
        assert!(
            !state
                .messages
                .iter()
                .any(|message| message.content.contains("补充说明"))
        );
        state
            .finish_turn(&mut events, TurnStatus::Cancelled)
            .unwrap();
        assert!(state.message_queue.is_empty());
        fs::remove_dir_all(base).unwrap();
    }
}
