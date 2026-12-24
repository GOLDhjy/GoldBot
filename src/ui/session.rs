//! 终端会话选择与回放。会话切换总是新建运行时，不能复用上一轮的审批和撤销记录。

use chrono::{DateTime, Local};

use super::{
    format::{format_event, safe_text},
    screen::Screen,
};
use crate::{
    App,
    agent::{executor::sync_context_budget, sub_agent::AgentView},
    session::{ActivityState, HistoryEvent, Result, Session, SessionInfo, SessionManager},
    types::{AgentEvent, SessionSettings, ToolResult},
};

fn label(info: &SessionInfo) -> String {
    let time = DateTime::parse_from_rfc3339(&info.updated_at)
        .map(|date| {
            date.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    let title = safe_text(info.title.as_deref().unwrap_or("空会话"));
    format!(
        "{time}  {}",
        title.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

pub(crate) fn list(manager: &SessionManager, cwd: &std::path::Path) {
    for info in manager.list(Some(cwd)) {
        println!("{}  {}", info.id, label(&info));
    }
}

pub(crate) fn picker(app: &mut App, screen: &mut Screen) {
    if let Err(error) = app.ensure_idle() {
        app.report_session_error(screen, &error);
        return;
    }
    let sessions = app.session.manager.list(Some(&app.workspace));
    if sessions.is_empty() {
        screen.emit(&["  （暂无历史会话）".into()]);
        return;
    }
    screen.question_labels = sessions
        .iter()
        .map(|info| {
            let marker = if info.id == app.session.id() {
                "  ← 当前"
            } else {
                ""
            };
            format!("{}  {}{marker}", label(info), &info.id[..8])
        })
        .collect();
    screen.emit(&["  历史会话（↑↓ 选择，Enter 恢复，Esc 退出）".into()]);
    screen.confirm_selected = Some(0);
    screen.input_focused = false;
    app.pending_session_list = Some(sessions.into_iter().map(|s| s.id).collect());
    screen.refresh();
}

pub(crate) fn open(app: &mut App, id: &str) -> Result<()> {
    app.ensure_idle()?;
    let session = app.session.manager.open(&app.workspace, id)?;
    install(app, session)
}

fn install(app: &mut App, session: Session) -> Result<()> {
    app.replace_session(session)?;
    reset_input(app);
    Ok(())
}

pub(crate) fn new_session(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.ensure_idle()?;
    let session = app
        .session
        .manager
        .create(app.workspace.clone(), SessionSettings::defaults())?;
    install(app, session)?;
    reset_screen(app, screen);
    screen.emit(&[format!("  新会话 {}", app.session.id())]);
    Ok(())
}

pub(crate) fn clear(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.clear_context()?;
    reset_input(app);
    reset_screen(app, screen);
    screen.emit(&["  已清空模型上下文，保留会话历史和配置。".into()]);
    Ok(())
}

fn reset_input(app: &mut App) {
    app.answering_question = false;
    app.interjection_mode = false;
    app.pending_confirm_note = false;
    app.paste_counter = 0;
    app.paste_chunks.clear();
    app.pending_api_key_name = None;
    app.at_file = Default::default();
    app.cmd_picker = Default::default();
    app.model_picker = Default::default();
    app.pending_session_list = None;
    app.pending_session_delete = false;
}

pub(crate) fn confirm_delete(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.ensure_idle()?;
    screen.emit(&[format!(
        "  从会话列表中删除 {} 并开始新会话？",
        app.session.id()
    )]);
    app.pending_session_delete = true;
    screen.question_labels = vec!["取消".into(), "确认删除".into()];
    screen.confirm_selected = Some(0);
    screen.input_focused = false;
    screen.refresh();
    Ok(())
}

pub(crate) fn delete(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.ensure_idle()?;
    let session = app
        .session
        .manager
        .draft(app.workspace.clone(), SessionSettings::defaults())?;
    app.session.delete()?;
    install(app, session)?;
    reset_screen(app, screen);
    screen.emit(&["  已从会话列表移除，开始新会话。".into()]);
    Ok(())
}

fn reset_screen(app: &App, screen: &mut Screen) {
    screen.pending_undo = false;
    screen.question_labels.clear();
    screen.confirm_selected = None;
    screen.input_focused = true;
    screen.todo_items.clear();
    screen.clear_agents();
    screen.message_queue_labels.clear();
    screen.at_file_labels.clear();
    screen.command_labels.clear();
    screen.model_picker_labels.clear();
    screen.status.clear();
    screen.clear_input();
    screen.assist_mode = app.assist_mode;
    screen.is_running = false;
    sync_context_budget(app, screen);
    screen.clear_screen();
}

pub(crate) fn replay(app: &App, screen: &mut Screen) -> Result<()> {
    reset_screen(app, screen);
    screen.emit(&[format!(
        "  已恢复会话 {}  {}",
        app.session.id(),
        app.backend.model_name()
    )]);
    let history = app.session.history()?;
    let agents = history
        .last()
        .map(|turn| AgentView::from_history(&turn.events));
    for turn in history {
        for event in turn.events {
            if let Some(display) = display(event) {
                screen.emit(&format_event(&display));
            }
        }
        if let Some(reason) = turn.status.interruption() {
            screen.emit(&[format!("  [{reason}]")]);
        }
    }
    if let Some(agents) = agents {
        screen.set_agents(agents);
    }
    if let Some((_, options)) = &app.pending_question {
        screen.question_labels = question_labels(options);
        screen.confirm_selected = Some(0);
        screen.input_focused = false;
    }
    if let Err(error) = app.session.settings().check_ready() {
        screen.emit(&[format!("  {error}")]);
    }
    // 答复恢复的待答问题时会直接续推，折叠当前任务不能擦除已回放的历史。
    screen.reset_task_lines();
    screen.refresh();
    Ok(())
}

pub(crate) fn question_labels(options: &[String]) -> Vec<String> {
    if options.is_empty() {
        return vec!["自定义输入".into()];
    }
    options
        .iter()
        .map(|option| {
            if option == "<user_input>" {
                "自定义输入".into()
            } else {
                safe_text(option)
            }
        })
        .collect()
}

fn display(event: HistoryEvent) -> Option<AgentEvent> {
    if let Some(text) = event.user_text() {
        return Some(AgentEvent::UserTask { text });
    }
    match event {
        HistoryEvent::Assistant { text } => Some(AgentEvent::Final {
            summary: safe_text(&text),
        }),
        HistoryEvent::Tool { title, extra, .. } => Some(AgentEvent::ToolCall {
            name: extra
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .into(),
            label: safe_text(&title),
            command: String::new(),
            multiline: false,
        }),
        HistoryEvent::ToolUpdate { fields, .. } => {
            let output = HistoryEvent::tool_text(&fields);
            let failed = fields.get("status").and_then(|v| v.as_str()) == Some("failed");
            (!output.is_empty() || failed).then(|| {
                let raw = fields.get("rawOutput");
                let exit_code = raw
                    .and_then(|v| v["exitCode"].as_i64())
                    .and_then(|n| i32::try_from(n).ok())
                    .unwrap_or(if failed { -1 } else { 0 });
                AgentEvent::ToolResult(ToolResult {
                    exit_code,
                    output: safe_text(&output),
                    timing: raw.and_then(|v| serde_json::from_value(v.clone()).ok()),
                })
            })
        }
        // 回放只显示终态，避免把已经结束的任务显示为正在运行。
        HistoryEvent::Worker { title, state, .. } => {
            let status = match state {
                ActivityState::Running => return None,
                ActivityState::Completed => "已完成",
                ActivityState::Failed => "失败",
                ActivityState::Cancelled => "已取消",
            };
            Some(AgentEvent::PhaseSummary {
                text: format!("子任务 {} {status}", safe_text(&title)),
            })
        }
        HistoryEvent::Compaction { state, dropped, .. } => {
            let text = match state {
                ActivityState::Running => return None,
                ActivityState::Completed => format!("上下文已压缩，合并了 {dropped} 条消息"),
                ActivityState::Failed => "上下文压缩失败".into(),
                ActivityState::Cancelled => "上下文压缩已取消".into(),
            };
            Some(AgentEvent::PhaseSummary { text })
        }
        HistoryEvent::Plan { entries } => Some(AgentEvent::PhaseSummary {
            text: entries
                .iter()
                .filter_map(|entry| entry["content"].as_str())
                .map(safe_text)
                .collect::<Vec<_>>()
                .join("\n"),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use crossterm::event::{KeyCode, KeyModifiers};
    use uuid::Uuid;

    use super::*;
    use crate::{
        agent::provider::{LlmBackend, Message},
        session::{SessionContext, SessionError, TurnStatus, WorkerEvent, workspace},
        types::AssistMode,
        ui::input::handle_key,
    };

    struct Terminal {
        app: App,
        screen: Screen,
        base: PathBuf,
    }

    impl Terminal {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!("goldbot-terminal-{}", Uuid::new_v4()));
            fs::create_dir_all(&base).unwrap();
            let cwd = workspace(&base).unwrap();
            let manager = SessionManager::new(base.clone());
            let mut backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
            assert!(backend.set_thought_level("max"));
            let settings = SessionSettings {
                mode: AssistMode::Off,
                backend,
            };
            let session = manager.create(cwd, settings).unwrap();
            let app = App::for_session(session, crate::terminal_profile(false), Default::default())
                .unwrap();
            Self {
                app,
                screen: Screen::new_headless().unwrap(),
                base,
            }
        }

        fn key(&mut self, code: KeyCode) {
            handle_key(&mut self.app, &mut self.screen, code, KeyModifiers::NONE);
        }

        fn command(&mut self, text: &str) {
            for c in text.chars() {
                self.key(KeyCode::Char(c));
            }
            self.key(KeyCode::Enter);
        }

        fn reload(&self) -> Session {
            self.app
                .session
                .manager
                .open(&self.app.workspace, self.app.session.id())
                .unwrap()
        }

        fn seed(&mut self, prompt: &str) {
            let app = &mut self.app;
            app.session
                .begin_edit(vec![HistoryEvent::user(prompt)])
                .unwrap();
            app.messages.push(Message::user(prompt));
            app.messages.push(Message::assistant("已完成"));
            app.session
                .record(HistoryEvent::assistant("已完成"))
                .unwrap();
            app.finish_turn(
                &mut std::collections::VecDeque::new(),
                TurnStatus::Completed,
            )
            .unwrap();
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn session_picker_restores_only_the_last_worker_panel_without_starting_jobs() {
        let mut t = Terminal::new();
        let worker = |state| HistoryEvent::Worker {
            id: "child".into(),
            title: "检查草稿".into(),
            state,
        };
        let detail = |detail| HistoryEvent::WorkerDetail {
            id: "child".into(),
            detail,
        };
        t.app
            .session
            .begin_edit(vec![
                HistoryEvent::user("检查"),
                worker(ActivityState::Running),
                detail(WorkerEvent::Usage {
                    used: 1,
                    size: 8000,
                }),
                detail(WorkerEvent::ToolStarted {
                    call_id: "read".into(),
                    name: "read".into(),
                    target: Some("draft.txt".into()),
                }),
                detail(WorkerEvent::ToolFinished {
                    call_id: "read".into(),
                    exit_code: 0,
                    summary: "工具成功".into(),
                }),
                detail(WorkerEvent::Usage {
                    used: 32,
                    size: 8000,
                }),
                detail(WorkerEvent::Message {
                    text: "子代理答复".into(),
                }),
                worker(ActivityState::Completed),
            ])
            .unwrap();
        t.app.messages.push(Message::user("检查"));
        t.app
            .finish_turn(
                &mut std::collections::VecDeque::new(),
                TurnStatus::Completed,
            )
            .unwrap();
        t.command("/session");
        t.key(KeyCode::Enter);
        assert!(!t.app.subagents.busy() && !t.app.running);
        assert_eq!(t.app.messages.len(), 2);
        assert_eq!(t.app.messages[1].content, "检查");
        assert!(
            t.screen
                .agents
                .handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL)
        );
        let panel = t.screen.agents.lines(120, 12).join("\n");
        for label in ["检查草稿", "已完成", "读取文件 draft.txt", "上下文 32/8000"] {
            assert!(panel.contains(label), "{panel}");
        }
        assert!(!panel.contains("子代理答复"));
        t.seed("单独处理");
        replay(&t.app, &mut t.screen).unwrap();
        assert!(t.screen.agents.lines(120, 12).is_empty());
    }

    #[test]
    fn replay_shows_worker_and_compaction_outcomes_without_live_progress() {
        let worker = |state| HistoryEvent::Worker {
            id: "worker".into(),
            title: "检查\x1b文件".into(),
            state,
        };
        assert!(display(worker(ActivityState::Running)).is_none());
        assert!(matches!(
            display(worker(ActivityState::Cancelled)),
            Some(AgentEvent::PhaseSummary { text }) if text == "子任务 检查文件 已取消"
        ));
        let compacted = HistoryEvent::Compaction {
            id: "summary".into(),
            state: ActivityState::Completed,
            dropped: 12,
        };
        assert!(matches!(
            display(compacted), Some(AgentEvent::PhaseSummary { text }) if text.contains("12 条")
        ));
    }

    #[tokio::test]
    async fn terminal_cancel_and_quit_both_save_one_interrupted_command() {
        use crate::agent::{executor::ShellExecResult, runtime::AgentRuntime};
        use crate::tools::shell::CommandResult;

        for quit in [false, true] {
            let mut t = Terminal::new();
            let mut runtime = AgentRuntime::new();
            t.app.turn_cancel = t
                .app
                .session
                .begin_edit(vec![HistoryEvent::named_tool("shell", "检查".into())])
                .unwrap();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            t.app.shell_task_running = true;
            t.app.shell_exec_rx = Some(rx);
            tx.send(ShellExecResult::Command {
                result: Ok(CommandResult {
                    exit_code: -1,
                    duration_ms: 31,
                    timed_out: false,
                    output: "中止前的预览".into(),
                    changed_paths: vec![],
                }),
            })
            .unwrap();
            if quit {
                runtime.shutdown(&mut t.app, &mut t.screen).await;
            } else {
                runtime.interrupt(&mut t.app, &mut t.screen);
                runtime.poll(&mut t.app, &mut t.screen);
            }
            let history = t.reload().history().unwrap();
            let events = &history[0].events;
            assert_eq!(events.len(), 2);
            let HistoryEvent::ToolUpdate { fields, .. } = &events[1] else {
                panic!()
            };
            assert_eq!(fields["rawOutput"]["interrupted"], true);
            assert_eq!(fields["rawOutput"]["durationMs"], 31);
            assert!(fields["rawOutput"]["exitCode"].is_null());
            assert!(!HistoryEvent::tool_text(fields).contains("预览"));
        }
    }

    #[test]
    fn replay_recovers_shell_metadata_and_accepts_legacy_results() {
        let mut update = HistoryEvent::result("id".into(), false, "failed");
        let Some(AgentEvent::ToolResult(legacy)) = display(update.clone()) else {
            panic!()
        };
        assert_eq!(legacy.exit_code, -1);
        assert!(legacy.timing.is_none());
        let HistoryEvent::ToolUpdate { fields, .. } = &mut update else {
            panic!()
        };
        fields.insert(
            "rawOutput".into(),
            serde_json::json!({
                "exitCode":37, "durationMs":48, "timedOut":false
            }),
        );
        let Some(AgentEvent::ToolResult(command)) = display(update) else {
            panic!()
        };
        assert_eq!(command.exit_code, 37);
        assert_eq!(command.timing.unwrap().duration_ms, 48);
    }

    #[test]
    fn interjection_keeps_command_like_text_in_the_current_turn() {
        let mut t = Terminal::new();
        t.app.turn_cancel = t
            .app
            .session
            .begin_edit(vec![HistoryEvent::user("检查")])
            .unwrap();
        t.app.interjection_mode = true;
        let prompt = "GE exit";
        t.command(prompt);
        assert!(t.app.running && t.app.needs_agent_executor && !t.app.interjection_mode);
        assert!(t.app.messages.last().unwrap().content.ends_with(prompt));
        t.app
            .finish_turn(
                &mut std::collections::VecDeque::new(),
                TurnStatus::Completed,
            )
            .unwrap();
        let history = t.reload().history().unwrap();
        assert_eq!(history[0].events[1].user_text().as_deref(), Some(prompt));
    }

    #[test]
    fn template_completion_and_manual_arguments_keep_the_input_editable() {
        for select in [KeyCode::Tab, KeyCode::Enter, KeyCode::Char(' ')] {
            let mut t = Terminal::new();
            for c in "/commit".chars() {
                t.key(KeyCode::Char(c));
            }
            assert_eq!(t.app.cmd_picker.candidates[0], "commit");
            t.key(select);
            assert!(t.app.cmd_picker.query.is_none());
            assert!(t.app.show_thinking);
            assert!(!t.app.running);
            assert_eq!(t.screen.input, "/commit ");
            t.key(KeyCode::Char('测'));
            assert_eq!(t.screen.input, "/commit 测");
            assert_eq!(t.screen.input_cursor, t.screen.input.len());
        }
    }

    #[test]
    fn session_switch_refreshes_workspace_skill_commands() {
        let mut t = Terminal::new();
        let id = t.app.session.id().to_owned();
        let name = format!("test-{}", Uuid::new_v4());
        let directory = t.base.join(".codex/skills").join(&name);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("SKILL.md");
        fs::write(&file, format!("---\nname: {name}\n---\n演示技能")).unwrap();
        t.command("/new");
        assert!(t.app.user_commands.iter().any(|cmd| cmd.name == name));
        fs::remove_file(file).unwrap();
        open(&mut t.app, &id).unwrap();
        assert!(!t.app.user_commands.iter().any(|cmd| cmd.name == name));
    }

    #[test]
    fn keyboard_settings_follow_the_committed_session_and_conflicts_leave_the_ui_alone() {
        let mut t = Terminal::new();
        t.key(KeyCode::Tab);
        assert!(!t.app.show_thinking);
        assert_eq!(t.app.backend, t.reload().settings().backend);
        t.command("/clear");
        t.command("/thinking");
        assert!(t.app.show_thinking);
        assert_eq!(t.app.backend.thought_level(), Some("max"));
        assert_eq!(t.app.backend, t.reload().settings().backend);
        let concurrent = t.reload();
        concurrent
            .change(|s| s.set("thought_level", "low"))
            .unwrap();
        t.key(KeyCode::Tab);
        assert!(t.app.show_thinking);
        assert_eq!(t.app.backend.thought_level(), Some("max"));
        assert_eq!(t.reload().settings().backend.thought_level(), Some("low"));
        open(&mut t.app, concurrent.id()).unwrap();
        assert_eq!(t.app.backend.thought_level(), Some("low"));
    }

    #[test]
    fn thinking_toggle_respects_a_model_change_without_an_off_level() {
        let mut t = Terminal::new();
        t.app
            .session
            .change(|settings| {
                settings.select_model(LlmBackend::from_label("GLM", "glm-5.4").unwrap());
                settings.set("thought_level", "low")
            })
            .unwrap();
        t.command("/thinking");
        assert!(!t.app.show_thinking);
        assert_eq!(t.app.backend.thought_level(), Some("low"));
        assert_eq!(t.app.backend, t.reload().settings().backend);
        t.key(KeyCode::Tab);
        assert!(t.app.show_thinking);
        assert_eq!(t.app.backend.thought_level(), Some("low"));
    }

    #[test]
    fn keyboard_new_picker_clear_and_delete_have_distinct_effects() {
        let mut t = Terminal::new();
        t.seed("旧任务");
        let original = t.app.session.id().to_owned();
        t.key(KeyCode::Tab);
        assert_eq!(t.reload().settings().backend.thought_level(), Some("off"));
        t.command("/new");
        assert_ne!(t.app.session.id(), original);
        assert_eq!(t.app.assist_mode, AssistMode::Yolo);
        assert_eq!(t.app.messages.len(), 1);
        assert_eq!(t.app.session.manager.list(None).len(), 2);
        t.command("/Session");
        let index = t
            .app
            .pending_session_list
            .as_ref()
            .unwrap()
            .iter()
            .position(|s| *s == original)
            .unwrap();
        for _ in 0..index {
            t.key(KeyCode::Down);
        }
        t.key(KeyCode::Enter);
        assert_eq!(t.app.session.id(), original);
        assert_eq!(t.app.messages[1].content, "旧任务");
        assert_eq!(t.app.backend.thought_level(), Some("off"));
        assert_eq!(t.app.assist_mode, AssistMode::Off);
        t.command("/clear");
        assert_eq!(t.app.assist_mode, AssistMode::Off);
        assert_eq!(t.app.session.id(), original);
        assert_eq!(t.app.messages.len(), 1);
        let after = t.reload();
        assert!(after.context().unwrap().messages.is_empty());
        assert_eq!(after.history().unwrap().len(), 2);
        assert_eq!(after.settings().backend.thought_level(), Some("off"));
        t.seed("新任务");
        let next = t.reload().context().unwrap();
        assert_eq!(next.messages.len(), 2);
        assert_eq!(next.messages[0].content, "新任务");
        for cancel in [KeyCode::Enter, KeyCode::Esc] {
            t.command("/delete-session");
            assert!(t.app.pending_session_delete);
            t.key(cancel);
            assert_eq!(t.app.session.id(), original);
        }
        t.command("/delete-session");
        t.key(KeyCode::Down);
        t.key(KeyCode::Enter);
        assert_ne!(t.app.session.id(), original);
        assert_eq!(t.app.assist_mode, AssistMode::Yolo);
        assert!(matches!(after.check_idle(), Err(SessionError::NotFound)));
        assert_eq!(t.app.session.manager.list(None).len(), 1);
    }

    #[test]
    fn embedded_user_input_is_safe_in_replay_and_collapsed_views() {
        let mut t = Terminal::new();
        let event: HistoryEvent = serde_json::from_value(serde_json::json!({
            "event":"embedded_resource",
            "resource":{"uri":"untitled:data", "text":"a\u{1b}[2Jb\n\tc\u{7}"}
        }))
        .unwrap();
        t.app.task = event.user_text().unwrap();
        let replay = format_event(&display(event).unwrap());
        for lines in [
            replay,
            crate::ui::format::collapsed_lines(&t.app),
            crate::ui::format::expanded_lines(&t.app),
        ] {
            let text = lines.join("\n");
            assert!(!text.contains("\u{1b}[2J") && !text.contains('\u{7}'));
            assert!(text.contains("a[2Jb") && text.contains("\tc"));
        }
        assert!(t.app.task.contains("\u{1b}[2J"));
    }

    #[test]
    fn picking_a_waiting_session_rebuilds_options_without_prior_approvals() {
        let mut t = Terminal::new();
        let id = t.app.session.id().to_owned();
        t.app
            .session
            .begin_edit(vec![HistoryEvent::user("请选择")])
            .unwrap();
        let question = (
            "选项".to_owned(),
            vec!["第一项".into(), "<user_input>".into()],
        );
        let context = SessionContext::capture(
            &[Message::user("请选择")],
            Some(question.clone()),
            "原始任务",
        );
        t.app
            .session
            .finish(TurnStatus::WaitingForAnswer, context)
            .unwrap();
        t.app.pending_confirm = Some("old approval".into());
        t.app.explicit_yes = false;
        open(&mut t.app, &id).unwrap();
        replay(&t.app, &mut t.screen).unwrap();
        assert_eq!(t.app.pending_question, Some(question));
        assert_eq!(t.app.task, "原始任务");
        assert!(t.app.pending_confirm.is_none());
        assert_eq!(t.screen.question_labels, ["第一项", "自定义输入"]);
        t.key(KeyCode::Esc);
        assert!(t.screen.confirm_selected.is_none() && t.app.pending_question.is_some());
        t.command("/clear");
        assert!(
            t.app.pending_question.is_none() && t.reload().context().unwrap().question.is_none()
        );
    }

    #[tokio::test]
    async fn manual_compaction_preserves_visible_history_and_recent_context_after_reload() {
        let mut t = Terminal::new();
        for i in 0..16 {
            t.seed(&format!("任务-{i}"));
        }
        t.command("/compact");
        assert!(t.app.pending_manual_compact);
        t.app.llm_calling = true;
        assert!(matches!(
            t.app.compact(&mut t.screen).await,
            Err(SessionError::Busy)
        ));
        assert!(t.app.pending_manual_compact);
        t.app.llm_calling = false;
        let (summary, dropped) = t.app.compact(&mut t.screen).await.unwrap().unwrap();
        assert!(!t.app.pending_manual_compact);
        assert!(dropped > 0 && !summary.is_empty());
        let loaded = t.reload();
        let messages = loaded.context().unwrap().messages;
        assert_eq!(messages.len(), 1 + 32 - dropped);
        assert_eq!(
            messages[0].content,
            format!("[Context compacted]\n{summary}")
        );
        assert_eq!(messages[messages.len() - 2].content, "任务-15");
        assert_eq!(messages.last().unwrap().content, "已完成");
        let turns = loaded.history().unwrap();
        assert_eq!(turns.len(), 16);
        assert_eq!(turns[0].events[0].user_text().unwrap(), "任务-0");
        assert_eq!(turns[15].events[0].user_text().unwrap(), "任务-15");
        let events = &turns[15].events;
        assert!(matches!(
            &events[events.len()-2..],
            [
                HistoryEvent::Compaction { state: crate::session::ActivityState::Running, id: first, .. },
                HistoryEvent::Compaction { state: crate::session::ActivityState::Completed, id: last, dropped: count },
            ] if first == last && *count == dropped
        ));
    }
}
