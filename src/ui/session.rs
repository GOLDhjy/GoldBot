//! 终端会话选择与回放。会话切换总是新建运行时，不能复用上一轮的审批和撤销记录。

use chrono::{DateTime, Local};

use super::{format::format_event, screen::Screen};
use crate::{
    App,
    agent::executor::sync_context_budget,
    session::{HistoryEvent, Result, Session, SessionError, SessionInfo, SessionManager},
    types::{Event, Mode, SessionSettings},
};

fn safe_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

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
    if let Err(error) = ready(app) {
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

fn ready(app: &App) -> Result<()> {
    if app.mode != Mode::Normal
        || app.session.is_active()
        || app.running
        || app.llm_calling
        || app.subagents.busy()
        || app.shell_task_running
        || app.interrupt_llm_loop_requested
    {
        return Err(SessionError::Busy);
    }
    Ok(())
}

pub(crate) fn open(app: &mut App, id: &str) -> Result<()> {
    ready(app)?;
    let session = app.session.manager.open(&app.workspace, id)?;
    install(app, session)
}

fn install(app: &mut App, session: Session) -> Result<()> {
    let mut next = App::for_session(session, app.skills.clone(), app.mcp_registry.clone(), false)?;
    if !next.session.same_handle(&app.session) {
        app.session.close()?;
    }
    next.http_client = app.http_client.clone();
    next.headless = app.headless;
    next.use_memory = app.use_memory;
    next.explicit_yes = app.explicit_yes;
    next.user_commands = std::mem::take(&mut app.user_commands);
    next.at_file_index = std::mem::take(&mut app.at_file_index);
    next.at_file_index_rx = app.at_file_index_rx.take();
    if next.backend.backend_label() != app.backend.backend_label() {
        next.refresh_model_tools();
    } else {
        next.mcp_discovery_rx = app.mcp_discovery_rx.take();
    }
    *app = next;
    Ok(())
}

pub(crate) fn new_session(app: &mut App, screen: &mut Screen) -> Result<()> {
    ready(app)?;
    let mut settings = SessionSettings::defaults();
    settings.mode = app.assist_mode;
    let session = app
        .session
        .manager
        .create(app.workspace.clone(), settings)?;
    install(app, session)?;
    reset_screen(app, screen);
    screen.emit(&[format!("  新会话 {}", app.session.id())]);
    Ok(())
}

pub(crate) fn clear(app: &mut App, screen: &mut Screen) -> Result<()> {
    ready(app)?;
    app.session.clear_context()?;
    install(app, app.session.clone())?;
    reset_screen(app, screen);
    screen.emit(&["  已清空模型上下文，保留会话历史和配置。".into()]);
    Ok(())
}

pub(crate) fn confirm_delete(app: &mut App, screen: &mut Screen) -> Result<()> {
    ready(app)?;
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
    ready(app)?;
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
    screen.input.clear();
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
    for turn in app.session.history()? {
        for event in turn.events {
            if let Some(display) = display(event) {
                screen.emit(&format_event(&display));
            }
        }
        if let Some(reason) = turn.status.interruption() {
            screen.emit(&[format!("  [{reason}]")]);
        }
    }
    if let Some((_, options)) = &app.pending_question {
        screen.question_labels = question_labels(options);
        screen.confirm_selected = Some(0);
        screen.input_focused = false;
    }
    if let Err(error) = app.session.settings().check_ready() {
        screen.emit(&[format!("  {error}")]);
    }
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

fn display(event: HistoryEvent) -> Option<Event> {
    if let Some(text) = event.user_text() {
        return Some(Event::UserTask {
            text: safe_text(&text),
        });
    }
    match event {
        HistoryEvent::Assistant { text } => Some(Event::Final {
            summary: safe_text(&text),
        }),
        HistoryEvent::Tool { title, .. } => Some(Event::ToolCall {
            label: safe_text(&title),
            command: String::new(),
            multiline: false,
        }),
        HistoryEvent::ToolUpdate { fields, .. } => {
            let output = HistoryEvent::tool_text(&fields);
            let failed = fields.get("status").and_then(|v| v.as_str()) == Some("failed");
            (!output.is_empty() || failed).then(|| Event::ToolResult {
                exit_code: if failed { -1 } else { 0 },
                output: safe_text(&output),
            })
        }
        HistoryEvent::Plan { entries } => Some(Event::PhaseSummary {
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
        agent::{
            executor::perform_manual_compact,
            provider::{LlmBackend, Message},
        },
        session::{SessionContext, TurnStatus, workspace},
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
            let app = App::for_session(session, vec![], Default::default(), false).unwrap();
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
            app.record_terminal(HistoryEvent::assistant("已完成"));
            app.finish_turn(TurnStatus::Completed).unwrap();
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn keyboard_settings_follow_the_committed_session_and_conflicts_leave_the_ui_alone() {
        let mut t = Terminal::new();
        t.key(KeyCode::Tab);
        assert!(!t.app.show_thinking);
        assert_eq!(t.app.backend, t.reload().settings().backend);
        t.key(KeyCode::Tab);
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
    fn keyboard_new_picker_clear_and_delete_have_distinct_effects() {
        let mut t = Terminal::new();
        t.seed("旧任务");
        let original = t.app.session.id().to_owned();
        t.key(KeyCode::Tab);
        assert_eq!(t.reload().settings().backend.thought_level(), Some("off"));
        t.command("/new");
        assert_ne!(t.app.session.id(), original);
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
        t.command("/clear");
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
        assert!(matches!(after.check_idle(), Err(SessionError::NotFound)));
        assert_eq!(t.app.session.manager.list(None).len(), 1);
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
        let (summary, dropped) = perform_manual_compact(&mut t.app, &mut t.screen).await;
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
    }
}
