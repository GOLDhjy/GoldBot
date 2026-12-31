//! 终端会话选择与回放。所有会话读写与切换均通过 `CoreEngine / SessionHandle` 完成。

use chrono::{DateTime, Local};
use goldbot_core::{
    ActivityState, AgentEvent, HistoryItem, PageRequest, Question, SessionFilter, SessionInfo,
    SessionResult as Result, TodoStatus, ToolResult, ToolStatus, TurnHistory,
};

use super::{
    events::sync_context_usage,
    format::{format_event, safe_text},
    screen::Screen,
};
use crate::App;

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

pub(crate) fn print_list(sessions: &[SessionInfo]) {
    for info in sessions {
        println!("{}  {}", info.id, label(info));
    }
}

pub(crate) async fn picker(app: &mut App, screen: &mut Screen) {
    if let Err(error) = app.ensure_idle() {
        app.report_session_error(screen, &error);
        return;
    }
    let page = match app
        .engine
        .list_sessions(
            SessionFilter {
                cwd: Some(app.snapshot.cwd.clone()),
            },
            PageRequest::default(),
        )
        .await
    {
        Ok(page) => page,
        Err(error) => {
            app.report_session_error(screen, &error);
            return;
        }
    };
    let sessions = page.sessions;
    if sessions.is_empty() {
        screen.emit(&["  （暂无历史会话）".into()]);
        return;
    }
    let current_id = app.handle.id().to_owned();
    screen.question_labels = sessions
        .iter()
        .map(|info| {
            let marker = if info.id == current_id {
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

pub(crate) async fn open(app: &mut App, id: &str) -> Result<()> {
    app.ensure_idle()?;
    let req = app.open_request();
    let same = id == app.handle.id();
    let old = app.handle.clone();
    if same {
        old.close().await?;
    }
    let opened = app.engine.open_session(id.to_owned(), req).await?;
    if !same {
        let _ = old.close().await;
    }
    app.replace_opened(opened);
    reset_input(app);
    Ok(())
}

pub(crate) async fn new_session(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.ensure_idle()?;
    let mut req = app.open_request();
    req.policy.eager_persist = true;
    let opened = app.engine.create_session(req).await?;
    let old = app.handle.clone();
    app.replace_opened(opened);
    let _ = old.close().await;
    reset_input(app);
    reset_screen(app, screen);
    screen.emit(&[format!("  新会话 {}", app.handle.id())]);
    Ok(())
}

pub(crate) async fn clear(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.handle.clear_context().await?;
    app.sync_snapshot();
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
        app.handle.id()
    )]);
    app.pending_session_delete = true;
    screen.question_labels = vec!["取消".into(), "确认删除".into()];
    screen.confirm_selected = Some(0);
    screen.input_focused = false;
    screen.refresh();
    Ok(())
}

pub(crate) async fn delete(app: &mut App, screen: &mut Screen) -> Result<()> {
    app.ensure_idle()?;
    let old = app.handle.clone();
    old.delete().await?;
    let opened = app.engine.create_session(app.open_request()).await?;
    app.replace_opened(opened);
    reset_input(app);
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
    screen.followup_suggestion = None;
    screen.clear_input();
    screen.assist_mode = app.snapshot.settings.mode;
    screen.is_running = false;
    sync_context_usage(&app.snapshot, screen);
    screen.clear_screen();
}

pub(crate) async fn replay(app: &App, screen: &mut Screen) -> Result<()> {
    reset_screen(app, screen);
    screen.emit(&[format!(
        "  已恢复会话 {}  {}",
        app.handle.id(),
        app.snapshot.settings.backend.model_name()
    )]);
    let history = app.handle.history().await?;
    let agents = history.last().map(TurnHistory::agent_views);
    for turn in history {
        for item in turn.items {
            if let Some(display) = display(item) {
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
    if let Some(question) = &app.snapshot.pending_question {
        screen.question_labels = question_labels(question);
        screen.confirm_selected = Some(0);
        screen.input_focused = false;
    }
    if let Err(error) = app.snapshot.settings.check_ready() {
        screen.emit(&[format!("  {error}")]);
    }
    // 答复恢复的待答问题时会直接续推，折叠当前任务不能擦除已回放的历史。
    screen.reset_task_lines();
    screen.refresh();
    Ok(())
}

pub(crate) fn question_labels(question: &Question) -> Vec<String> {
    let mut labels: Vec<String> = question
        .options
        .iter()
        .enumerate()
        .map(|(i, option)| {
            if question.is_recommended(i) {
                format!("{}（推荐）", safe_text(option))
            } else {
                safe_text(option)
            }
        })
        .collect();
    if question.allow_custom || labels.is_empty() {
        labels.push("自定义输入".into());
    }
    labels
}

fn display(item: HistoryItem) -> Option<AgentEvent> {
    if let Some(text) = item.user_text() {
        return Some(AgentEvent::UserTask { text });
    }
    match item {
        HistoryItem::AssistantText { text } => Some(AgentEvent::Final {
            summary: safe_text(&text),
        }),
        HistoryItem::ToolCall(call) => Some(AgentEvent::ToolCall {
            name: call.name.unwrap_or_default(),
            label: safe_text(&call.title),
            command: String::new(),
            multiline: false,
        }),
        HistoryItem::ToolUpdate(update) => {
            let output = update.plain_output();
            let failed = update.status == Some(ToolStatus::Failed);
            (!output.is_empty() || failed).then(|| {
                let exit_code = update.exit_code.unwrap_or(if failed { -1 } else { 0 });
                AgentEvent::ToolResult(ToolResult {
                    exit_code,
                    output: safe_text(&output),
                    timing: update.timing,
                })
            })
        }
        // 回放只显示终态，避免把已经结束的任务显示为正在运行。
        HistoryItem::Worker { title, state, .. } => {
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
        HistoryItem::Compaction { state, dropped, .. } => {
            let text = match state {
                ActivityState::Running => return None,
                ActivityState::Completed => format!("上下文已压缩，合并了 {dropped} 条消息"),
                ActivityState::Failed => "上下文压缩失败".into(),
                ActivityState::Cancelled => "上下文压缩已取消".into(),
            };
            Some(AgentEvent::PhaseSummary { text })
        }
        HistoryItem::Todo { items } => (!items.is_empty()).then(|| AgentEvent::PhaseSummary {
            text: items
                .into_iter()
                .map(|item| {
                    let mark = match item.status {
                        TodoStatus::Done => "✓",
                        TodoStatus::Running => "•",
                        TodoStatus::Pending => "○",
                    };
                    format!("{mark} {}", safe_text(&item.label))
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }),
        HistoryItem::ContextCleared => Some(AgentEvent::PhaseSummary {
            text: "会话上下文已清空".into(),
        }),
        HistoryItem::UserText { .. }
        | HistoryItem::UserImage { .. }
        | HistoryItem::UserResource { .. }
        | HistoryItem::UserEmbeddedResource { .. }
        | HistoryItem::WorkerDetail { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use crossterm::event::{KeyCode, KeyModifiers};
    use goldbot_core::{
        AssistMode, CommandTiming, CoreConfig, CoreEngine, FileDiff, HistoryEvent, LlmBackend,
        OpenSessionRequest, SessionError, SessionSettings, ToolCallRecord, ToolOrigin,
        ToolOutputPart, ToolUpdateRecord, workspace,
    };
    use uuid::Uuid;

    use super::*;
    use crate::ui::input::handle_key;

    struct Terminal {
        app: App,
        screen: Screen,
        base: PathBuf,
    }

    impl Terminal {
        // 锁在引擎构造期间跨越 await；测试运行在单线程运行时，等待期间不会死锁。
        #[allow(clippy::await_holding_lock)]
        async fn new() -> Self {
            let base = std::env::temp_dir().join(format!("goldbot-terminal-{}", Uuid::new_v4()));
            fs::create_dir_all(&base).unwrap();
            let _guard = crate::ENGINE_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cwd = workspace(&base).unwrap();
            let engine = CoreEngine::with_runtime(
                CoreConfig::with_data_dir(base.clone()),
                tokio::runtime::Handle::current(),
            )
            .unwrap()
            .without_user_mcp();
            let mut backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
            assert!(backend.set_thought_level("max"));
            let settings = SessionSettings {
                mode: AssistMode::Off,
                backend,
            };
            let mut req =
                OpenSessionRequest::terminal(cwd, false, false).with_initial_settings(settings);
            req.policy.eager_persist = true;
            let opened = engine.create_session(req).await.unwrap();
            let app = App::from_opened(engine, opened, false, false);
            Self {
                app,
                screen: Screen::new_headless().unwrap(),
                base,
            }
        }

        async fn key(&mut self, code: KeyCode) {
            handle_key(&mut self.app, &mut self.screen, code, KeyModifiers::NONE).await;
            self.app.drain_events(&mut self.screen);
        }

        async fn command(&mut self, text: &str) {
            for c in text.chars() {
                self.key(KeyCode::Char(c)).await;
            }
            self.key(KeyCode::Enter).await;
        }

        async fn inspect_settings(&self, id: &str) -> SessionSettings {
            self.app
                .engine
                .inspect_session_settings(self.app.snapshot.cwd.clone(), id.to_owned())
                .await
                .unwrap()
        }

        async fn session_count(&self) -> usize {
            self.app
                .engine
                .list_sessions(SessionFilter::default(), PageRequest::default())
                .await
                .unwrap()
                .total
        }
    }

    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn replay_shows_worker_and_compaction_outcomes_without_live_progress() {
        let worker = |state| HistoryItem::Worker {
            id: "worker".into(),
            report: None,
            title: "检查\x1b文件".into(),
            state,
        };
        assert!(display(worker(ActivityState::Running)).is_none());
        assert!(matches!(
            display(worker(ActivityState::Cancelled)),
            Some(AgentEvent::PhaseSummary { text }) if text == "子任务 检查文件 已取消"
        ));
        let compacted = HistoryItem::Compaction {
            id: "summary".into(),
            state: ActivityState::Completed,
            dropped: 12,
            details: None,
        };
        assert!(matches!(
            display(compacted), Some(AgentEvent::PhaseSummary { text }) if text.contains("12 条")
        ));
    }

    #[test]
    fn replay_recovers_shell_metadata_and_accepts_legacy_results() {
        let legacy_event = HistoryEvent::result("id".into(), false, "failed");
        let Some(AgentEvent::ToolResult(legacy)) = display(HistoryItem::from_event(&legacy_event))
        else {
            panic!()
        };
        assert_eq!(legacy.exit_code, -1);
        assert_eq!(legacy.output, "failed");
        assert!(legacy.timing.is_none());

        let mut with_timing = legacy_event;
        let HistoryEvent::ToolUpdate { fields, .. } = &mut with_timing else {
            panic!()
        };
        fields.insert(
            "rawOutput".into(),
            serde_json::json!({
                "exitCode":37, "durationMs":48, "timedOut":false
            }),
        );
        let Some(AgentEvent::ToolResult(command)) = display(HistoryItem::from_event(&with_timing))
        else {
            panic!()
        };
        assert_eq!(command.exit_code, 37);
        assert_eq!(command.timing.unwrap().duration_ms, 48);
    }

    #[test]
    fn replay_typed_tool_calls_and_updates_cover_success_failure_diffs_and_empty_status() {
        let call = HistoryItem::ToolCall(ToolCallRecord {
            id: "c-1".into(),
            name: Some("shell".into()),
            title: "cargo \x1b[31mtest".into(),
            status: ToolStatus::InProgress,
            category: None,
            origin: ToolOrigin::Builtin,
            input: None,
            locations: vec![],
            outputs: vec![],
        });
        assert!(matches!(
            display(call),
            Some(AgentEvent::ToolCall { name, label, .. }) if name == "shell" && label == "cargo [31mtest"
        ));

        // 仅状态推进且无输出时不产生空工具回执行。
        let in_progress = HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: "c-1".into(),
            status: Some(ToolStatus::InProgress),
            outputs: vec![],
            exit_code: None,
            timing: None,
            raw_output: None,
        });
        assert!(display(in_progress).is_none());

        // 成功回执保留文本与 diff 摘要并默认 exit_code=0。
        let succeeded = HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: "c-2".into(),
            status: Some(ToolStatus::Completed),
            outputs: vec![
                ToolOutputPart::Text("updated".into()),
                ToolOutputPart::Diff(FileDiff {
                    path: PathBuf::from("src/main.rs"),
                    old_text: Some("fn a() {}".into()),
                    new_text: "fn b() {}".into(),
                }),
            ],
            exit_code: None,
            timing: Some(CommandTiming {
                duration_ms: 12,
                timed_out: false,
                interrupted: false,
            }),
            raw_output: None,
        });
        let Some(AgentEvent::ToolResult(ok)) = display(succeeded) else {
            panic!("expected succeeded ToolResult");
        };
        assert_eq!(ok.exit_code, 0);
        assert_eq!(ok.output, "updated\nsrc/main.rs:\nfn b() {}");
        assert_eq!(ok.timing.unwrap().duration_ms, 12);

        // 失败且无正文、无显式退出码时仍显示失败回执并回退 exit_code=-1。
        let empty_failed = HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: "c-3".into(),
            status: Some(ToolStatus::Failed),
            outputs: vec![],
            exit_code: None,
            timing: None,
            raw_output: None,
        });
        let Some(AgentEvent::ToolResult(fail)) = display(empty_failed) else {
            panic!("expected failed ToolResult");
        };
        assert_eq!(fail.exit_code, -1);
        assert!(fail.output.is_empty());

        // 旧历史 JSON 中无 name 字段的 Tool 事件经 HistoryItem::from_event 正常回放。
        let legacy_tool: HistoryEvent = serde_json::from_value(serde_json::json!({
            "event": "tool",
            "toolCallId": "legacy-1",
            "title": "旧工具调用"
        }))
        .unwrap();
        assert!(matches!(
            display(HistoryItem::from_event(&legacy_tool)),
            Some(AgentEvent::ToolCall { name, label, .. }) if name.is_empty() && label == "旧工具调用"
        ));
    }

    #[tokio::test]
    async fn template_completion_and_manual_arguments_keep_the_input_editable() {
        for select in [KeyCode::Tab, KeyCode::Enter, KeyCode::Char(' ')] {
            let mut t = Terminal::new().await;
            for c in "/commit".chars() {
                t.key(KeyCode::Char(c)).await;
            }
            assert_eq!(t.app.cmd_picker.candidates[0], "commit");
            t.key(select).await;
            assert!(t.app.cmd_picker.query.is_none());
            assert!(t.app.snapshot.show_thinking);
            assert!(!t.app.is_running());
            assert_eq!(t.screen.input, "/commit ");
            t.key(KeyCode::Char('测')).await;
            assert_eq!(t.screen.input, "/commit 测");
            assert_eq!(t.screen.input_cursor, t.screen.input.len());
        }
    }

    #[tokio::test]
    async fn session_switch_refreshes_workspace_skill_commands() {
        let mut t = Terminal::new().await;
        let id = t.app.handle.id().to_owned();
        let name = format!("test-{}", Uuid::new_v4());
        let directory = t.base.join(".codex/skills").join(&name);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join("SKILL.md");
        fs::write(&file, format!("---\nname: {name}\n---\n演示技能")).unwrap();
        t.command("/new").await;
        assert!(t.app.snapshot.commands.iter().any(|cmd| cmd.name == name));
        fs::remove_file(file).unwrap();
        open(&mut t.app, &id).await.unwrap();
        assert!(!t.app.snapshot.commands.iter().any(|cmd| cmd.name == name));
    }

    #[tokio::test]
    async fn keyboard_settings_follow_the_committed_session_and_reopen_restores_them() {
        let mut t = Terminal::new().await;
        let id = t.app.handle.id().to_owned();
        t.command("/thinking").await;
        assert!(!t.app.snapshot.show_thinking);
        assert_eq!(
            t.app.snapshot.settings.backend,
            t.inspect_settings(&id).await.backend
        );
        t.command("/clear").await;
        t.command("/thinking").await;
        assert!(t.app.snapshot.show_thinking);
        assert_eq!(t.app.snapshot.settings.backend.thought_level(), Some("max"));
        assert_eq!(
            t.app.snapshot.settings.backend,
            t.inspect_settings(&id).await.backend
        );
        t.app.handle.set_thought_level("low").await.unwrap();
        t.app.sync_snapshot();
        open(&mut t.app, &id).await.unwrap();
        assert_eq!(t.app.snapshot.settings.backend.thought_level(), Some("low"));
    }

    #[tokio::test]
    async fn thinking_toggle_respects_a_model_change_without_an_off_level() {
        let mut t = Terminal::new().await;
        let id = t.app.handle.id().to_owned();
        let glm_id = t
            .app
            .engine
            .catalog()
            .models
            .into_iter()
            .find(|m| m.provider == "GLM" && m.model == "glm-5.4")
            .unwrap()
            .id;
        t.app
            .handle
            .select_catalog_model(glm_id, Some("low".into()))
            .await
            .unwrap();
        t.app.sync_snapshot();
        t.command("/thinking").await;
        assert!(!t.app.snapshot.show_thinking);
        assert_eq!(t.app.snapshot.settings.backend.thought_level(), Some("low"));
        assert_eq!(
            t.app.snapshot.settings.backend,
            t.inspect_settings(&id).await.backend
        );
        t.command("/thinking").await;
        assert!(t.app.snapshot.show_thinking);
        assert_eq!(t.app.snapshot.settings.backend.thought_level(), Some("low"));
    }

    #[tokio::test]
    async fn keyboard_new_picker_clear_and_delete_have_distinct_effects() {
        let mut t = Terminal::new().await;
        let original = t.app.handle.id().to_owned();
        t.command("/thinking").await;
        assert_eq!(
            t.inspect_settings(&original).await.backend.thought_level(),
            Some("off")
        );
        t.command("/new").await;
        assert_ne!(t.app.handle.id(), original);
        assert_eq!(t.app.snapshot.settings.mode, AssistMode::Yolo);
        assert_eq!(t.session_count().await, 2);

        t.command("/Session").await;
        let index = t
            .app
            .pending_session_list
            .as_ref()
            .unwrap()
            .iter()
            .position(|s| *s == original)
            .unwrap();
        for _ in 0..index {
            t.key(KeyCode::Down).await;
        }
        t.key(KeyCode::Enter).await;
        assert_eq!(t.app.handle.id(), original);
        assert_eq!(t.app.snapshot.settings.backend.thought_level(), Some("off"));
        assert_eq!(t.app.snapshot.settings.mode, AssistMode::Off);

        t.command("/clear").await;
        assert_eq!(t.app.snapshot.settings.mode, AssistMode::Off);
        assert_eq!(t.app.handle.id(), original);
        assert_eq!(
            t.inspect_settings(&original).await.backend.thought_level(),
            Some("off")
        );

        for cancel in [KeyCode::Enter, KeyCode::Esc] {
            t.command("/delete-session").await;
            assert!(t.app.pending_session_delete);
            t.key(cancel).await;
            assert_eq!(t.app.handle.id(), original);
        }
        t.command("/delete-session").await;
        t.key(KeyCode::Down).await;
        t.key(KeyCode::Enter).await;
        assert_ne!(t.app.handle.id(), original);
        assert_eq!(t.app.snapshot.settings.mode, AssistMode::Yolo);
        assert!(matches!(
            t.app
                .engine
                .inspect_session(t.app.snapshot.cwd.clone(), original)
                .await,
            Err(SessionError::NotFound)
        ));
        assert_eq!(t.session_count().await, 1);
    }

    #[tokio::test]
    async fn embedded_user_input_is_safe_in_replay_and_collapsed_views() {
        let mut t = Terminal::new().await;
        let event: HistoryEvent = serde_json::from_value(serde_json::json!({
            "event":"embedded_resource",
            "resource":{"uri":"untitled:data", "text":"a\u{1b}[2Jb\n\tc\u{7}"}
        }))
        .unwrap();
        let item = HistoryItem::from_event(&event);
        t.app.task = item.user_text().unwrap();
        let replay = format_event(&display(item).unwrap());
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
    fn question_labels_mark_only_the_first_option_when_recommended() {
        let recommended = Question {
            text: "选择".into(),
            options: vec!["方案 A".into(), "方案 B".into()],
            allow_custom: true,
            recommended: true,
        };
        assert_eq!(
            question_labels(&recommended),
            ["方案 A（推荐）", "方案 B", "自定义输入"]
        );
        let plain = Question {
            recommended: false,
            ..recommended
        };
        assert_eq!(question_labels(&plain), ["方案 A", "方案 B", "自定义输入"]);
        let fixed = Question {
            allow_custom: false,
            recommended: true,
            ..plain
        };
        assert_eq!(question_labels(&fixed), ["方案 A（推荐）", "方案 B"]);
    }

    #[tokio::test]
    async fn replay_restores_pending_question_recommended_and_custom_option() {
        let mut t = Terminal::new().await;
        t.app.snapshot.pending_question = Some(Question {
            text: "导出格式？".into(),
            options: vec!["Markdown".into(), "纯文本".into()],
            allow_custom: true,
            recommended: true,
        });
        replay(&t.app, &mut t.screen).await.unwrap();
        assert_eq!(
            t.screen.question_labels,
            ["Markdown（推荐）", "纯文本", "自定义输入"]
        );
        assert_eq!(t.screen.confirm_selected, Some(0));
        assert!(!t.screen.input_focused);
    }

    #[tokio::test]
    async fn followup_suggestion_accepts_on_tab_and_does_not_toggle_thinking() {
        let mut t = Terminal::new().await;
        let initial_thinking = t.app.snapshot.show_thinking;

        // 没有建议时按 Tab：既不填入文本，也不再切换思考模式。
        assert_eq!(t.screen.visible_followup_suggestion(), None);
        t.key(KeyCode::Tab).await;
        assert!(t.screen.input.is_empty());
        assert_eq!(t.app.snapshot.show_thinking, initial_thinking);

        // 收到追问建议后：空输入框展示灰色建议与 [Tab] 提示。
        crate::ui::events::handle_core_event(
            &mut t.app,
            &mut t.screen,
            goldbot_core::CoreEvent::FollowUpSuggestion(Some("帮我运行全量测试".into())),
        );
        assert_eq!(
            t.screen.visible_followup_suggestion(),
            Some("帮我运行全量测试")
        );
        let rendered = crate::ui::screen::strip_ansi(&Screen::format_followup_placeholder(
            "帮我运行全量测试",
            40,
        ));
        assert_eq!(rendered, "帮我运行全量测试 [Tab]");

        // 输入文字后建议消失，按 Tab 不覆盖已有输入；删光后建议恢复。
        t.key(KeyCode::Char('查')).await;
        assert_eq!(t.screen.visible_followup_suggestion(), None);
        t.key(KeyCode::Tab).await;
        assert_eq!(t.screen.input, "查");
        t.key(KeyCode::Backspace).await;
        assert!(t.screen.input.is_empty());
        assert_eq!(
            t.screen.visible_followup_suggestion(),
            Some("帮我运行全量测试")
        );

        // 空输入框按 Tab 填入建议且光标位于末尾。
        t.key(KeyCode::Tab).await;
        assert_eq!(t.screen.input, "帮我运行全量测试");
        assert_eq!(t.screen.input_cursor, "帮我运行全量测试".len());
        assert_eq!(t.screen.visible_followup_suggestion(), None);
        assert_eq!(t.app.snapshot.show_thinking, initial_thinking);

        // /clear 清空后移除建议，恢复默认空状态。
        t.screen.clear_input();
        assert_eq!(
            t.screen.visible_followup_suggestion(),
            Some("帮我运行全量测试")
        );
        t.command("/clear").await;
        assert_eq!(t.screen.followup_suggestion, None);
        assert_eq!(t.screen.visible_followup_suggestion(), None);
    }
}
