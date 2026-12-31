use crossterm::style::Stylize;
use goldbot_core::{
    AgentEvent, CoreEvent, HistoryEvent, IMAGE_LABEL, QuestionReply, SessionError,
    SessionResult as Result, TurnInput, command,
};

use crate::ui::events::handle_core_event;
use crate::ui::format::emit_live_event;
use crate::ui::screen::Screen;
use crate::{App, PasteChunk};

use super::{
    modes::{begin_confirm_note_mode, begin_question_answer},
    pickers::{
        attach_files_to_task, cancel_at_file_mode, cancel_command_mode, dispatch_builtin_command,
        exact_template,
    },
};

pub(crate) async fn submit_question_answer(app: &mut App, screen: &mut Screen, answer: String) {
    if let Some(req) = &app.pending_live_question {
        if let Err(error) = app
            .handle
            .respond_question(req.id, QuestionReply::Answer(answer.clone()))
        {
            app.report_session_error(screen, &error);
            return;
        }
        show_answer(app, screen, answer);
        return;
    }
    if let Err(error) = app.handle.submit_text(answer.clone()).await {
        app.report_session_error(screen, &error);
        return;
    }
    show_answer(app, screen, answer);
}

fn show_answer(app: &mut App, screen: &mut Screen, answer: String) {
    app.pending_live_question = None;
    app.answering_question = false;
    screen.confirm_selected = None;
    screen.question_labels.clear();
    screen.input_focused = true;
    let ev = AgentEvent::Thinking {
        text: format!("用户回答：{answer}"),
    };
    app.task_events.push(ev.clone());
    emit_live_event(screen, &ev);
    screen.status.clear();
    if let Some(req) = app.deferred_approval.take() {
        handle_core_event(app, screen, CoreEvent::ApprovalRequested(req));
    } else {
        screen.refresh();
    }
}

pub(super) async fn submit_user_input(app: &mut App, screen: &mut Screen) {
    if let Err(e) = try_submit_user_input(app, screen).await {
        let message = format!("无法提交任务，{e}").red();
        screen.emit(&[format!("  {message}")]);
    }
}

pub(super) fn interrupt_llm_chat_loop(app: &mut App, screen: &mut Screen) {
    let compacting = app.is_compacting();
    app.handle.cancel_turn();
    screen.clear_preview();
    screen.input_focused = true;
    if compacting {
        screen.status = "Cancelling compaction...".dark_yellow().to_string();
        screen.emit(&["  Interrupt requested. Cancelling compaction...".to_string()]);
    } else {
        app.interjection_mode = true;
        screen.status = "LLM loop interrupted. Type a message and press Enter to interject."
            .dark_yellow()
            .to_string();
        screen.emit(&[String::from(
            "  LLM loop interrupted. Type a message and press Enter to interject.",
        )]);
    }
    screen.refresh();
}

/// 先按真实附件位置切分，再展开各段粘贴文本。正文里的同名标记没有特殊含义。
fn input_events(app: &App, screen: &Screen) -> Vec<HistoryEvent> {
    let mut events = Vec::new();
    let mut start = 0;
    for (offset, image) in &screen.input_images {
        let text = expand_input_text(app, &screen.input[start..*offset]);
        let text = if start == 0 { text.trim_start() } else { &text };
        if !text.is_empty() {
            events.push(HistoryEvent::user(text));
        }
        events.push(HistoryEvent::Image {
            image: image.clone(),
            extra: Default::default(),
        });
        start = offset + IMAGE_LABEL.len();
    }
    let tail = expand_input_text(app, &screen.input[start..]);
    let tail = if start == 0 {
        tail.trim()
    } else {
        tail.trim_end()
    };
    if !tail.is_empty() || (start > 0 && !app.at_file.chunks.is_empty()) {
        events.push(HistoryEvent::user(attach_files_to_task(
            &app.at_file.chunks,
            tail,
        )));
    }
    events
}

async fn try_submit_user_input(app: &mut App, screen: &mut Screen) -> Result<()> {
    let events = input_events(app, screen);
    if events.is_empty() {
        return Ok(());
    }
    if let [HistoryEvent::User { text }] = events.as_slice()
        && !app.answering_question
        && text.trim().eq_ignore_ascii_case("/mcp trust")
    {
        app.interjection_mode = false;
        screen.status.clear();
        cancel_at_file_mode(app, screen);
        clear_input_buffer(app, screen);
        if let Some(req) = app.pending_mcp_consent.take() {
            let names = req.servers.join(", ");
            match app.handle.respond_mcp_consent(req.id, true, true).await {
                Ok(()) => screen.emit(&[format!("  已信任并开始后台加载项目 MCP（{names}）。")]),
                Err(error) => screen.emit(&[format!("  信任项目 MCP 失败，{error}")]),
            }
        } else {
            screen.emit(&["  当前没有待信任的项目 MCP 配置。".to_string()]);
        }
        screen.refresh();
        return Ok(());
    }
    let answer = app.answering_question.then(|| {
        events
            .iter()
            .filter_map(HistoryEvent::user_text)
            .collect::<String>()
    });
    if let Some(answer_text) = &answer
        && let Some(req) = &app.pending_live_question
    {
        app.handle
            .respond_question(req.id, QuestionReply::Answer(answer_text.clone()))?;
        cancel_at_file_mode(app, screen);
        clear_input_buffer(app, screen);
        app.pending_confirm_note = false;
        show_answer(app, screen, answer_text.clone());
        return Ok(());
    }
    // 粘贴整条命令会绕过选择器。空闲时只接管独立的 /compact，待答文本仍按原样提交。
    if let [HistoryEvent::User { text }] = events.as_slice()
        && let Some(builtin) = command::match_builtin(text)
        && (app.interjection_mode
            || (builtin == command::BuiltinCommand::Compact
                && !app.is_running()
                && !app.answering_question
                && !app.has_pending_question()))
    {
        app.interjection_mode = false;
        screen.status.clear();
        cancel_at_file_mode(app, screen);
        clear_input_buffer(app, screen);
        dispatch_builtin_command(app, screen, builtin).await;
        screen.refresh();
        return Ok(());
    }
    if app.interjection_mode {
        let [HistoryEvent::User { text }] = events.as_slice() else {
            return Err(SessionError::Invalid("插话只接收文字"));
        };
        let input = TurnInput::new(vec![HistoryEvent::user(text.clone())])?;
        if app.handle.snapshot().running {
            app.handle.interject_input(input).await?;
        } else {
            app.handle.submit_turn(input).await?;
        }
        app.interjection_mode = false;
    } else {
        let input = if screen.input_images.is_empty() {
            TurnInput::new(events)?
        } else {
            tokio::task::spawn_blocking(move || TurnInput::new(events))
                .await
                .map_err(|_| SessionError::Storage)??
        };
        app.handle.submit_turn(input).await?;
    }

    // 校验和会话提交成功后再清空，失败时允许用户继续编辑原草稿。
    cancel_at_file_mode(app, screen);
    clear_input_buffer(app, screen);
    app.pending_confirm_note = false;
    if let Some(answer) = answer {
        show_answer(app, screen, answer);
    } else {
        screen.refresh();
    }
    Ok(())
}

pub(crate) fn handle_paste(app: &mut App, screen: &mut Screen, pasted: &str) {
    if pasted.is_empty() {
        return;
    }

    if screen.confirm_selected.is_some() {
        if app
            .pending_live_question
            .as_ref()
            .is_some_and(|req| req.question.allow_custom || req.question.options.is_empty())
        {
            begin_question_answer(app, screen);
        } else {
            begin_confirm_note_mode(app, screen, None);
            if !app.pending_confirm_note {
                return;
            }
        }
    }

    if !screen.input_focused {
        screen.input_focused = true;
    }

    // 粘贴后继续编辑正文，不能让回车按粘贴前的筛选结果覆盖输入。
    if let Some(query) = app.cmd_picker.query.as_deref() {
        if screen.input_cursor == screen.input.len()
            && screen.input.strip_prefix('/') == Some(query)
            && !pasted.starts_with(char::is_whitespace)
            && exact_template(app)
        {
            screen.insert_char_at_cursor(' ');
        }
        cancel_command_mode(app, screen);
    }

    append_paste_input(app, screen, pasted);
    screen.refresh();
}

fn append_paste_input(app: &mut App, screen: &mut Screen, pasted: &str) {
    let multiline = pasted.contains('\n') || pasted.contains('\r');
    let long_text = pasted.chars().count() > 120;

    if multiline || long_text {
        app.paste_counter += 1;
        let placeholder = build_paste_placeholder(app.paste_counter, pasted);
        if !screen.input.is_empty()
            && screen.input_cursor > 0
            && !screen.input[..screen.input_cursor].ends_with(char::is_whitespace)
        {
            screen.insert_char_at_cursor(' ');
        }
        screen.insert_at_cursor(&placeholder);
        app.paste_chunks.push(PasteChunk {
            placeholder,
            content: pasted.to_string(),
        });
        return;
    }

    for ch in pasted.chars() {
        if ch != '\r' && ch != '\n' {
            screen.insert_char_at_cursor(ch);
        }
    }
}

fn build_paste_placeholder(index: usize, pasted: &str) -> String {
    let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
    let line_count = if normalized.is_empty() {
        0
    } else {
        normalized.split('\n').count()
    };
    if line_count > 1 {
        format!(
            "[Pasted text #{} +{} lines]",
            index,
            line_count.saturating_sub(1)
        )
    } else {
        format!(
            "[Pasted text #{} +{} chars]",
            index,
            normalized.chars().count()
        )
    }
}

pub(super) fn expand_input_text(app: &App, input: &str) -> String {
    let mut expanded = input.to_string();
    for chunk in &app.paste_chunks {
        expanded = expanded.replace(&chunk.placeholder, &chunk.content);
    }
    expanded
}

pub(super) fn clear_input_buffer(app: &mut App, screen: &mut Screen) {
    cancel_command_mode(app, screen);
    screen.clear_input();
    app.paste_chunks.clear();
    app.at_file.chunks.clear();
}

pub(super) fn pop_input_at_cursor(app: &mut App, screen: &mut Screen) {
    if screen.input.is_empty() || screen.input_cursor == 0 {
        return;
    }

    let before = &screen.input[..screen.input_cursor];

    for (idx, chunk) in app.paste_chunks.iter().enumerate().rev() {
        if before.ends_with(&chunk.placeholder) {
            let ph_len = chunk.placeholder.len();
            remove_placeholder(screen, ph_len);
            app.paste_chunks.remove(idx);
            return;
        }
    }

    for (idx, chunk) in app.at_file.chunks.iter().enumerate().rev() {
        if before.ends_with(&chunk.placeholder) {
            let ph_len = chunk.placeholder.len();
            remove_placeholder(screen, ph_len);
            app.at_file.chunks.remove(idx);
            return;
        }
    }

    screen.delete_char_before_cursor();
}

fn remove_placeholder(screen: &mut Screen, len: usize) {
    let mut start = screen.input_cursor - len;
    if screen.input[..start].ends_with(' ') {
        start -= 1;
    }
    screen.replace_input(start..screen.input_cursor, "");
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};
    use goldbot_core::{
        ApprovalId, ApprovalKind, ApprovalRequest, HistoryItem, ImageInput, Question, QuestionId,
        QuestionRequest, TurnStatus,
    };
    use uuid::Uuid;

    use super::*;
    use crate::ui::input::{clipboard::attach_image, handle_key};

    async fn type_text(app: &mut App, screen: &mut Screen, text: &str) {
        for c in text.chars() {
            handle_key(app, screen, KeyCode::Char(c), KeyModifiers::NONE).await;
        }
    }

    #[tokio::test]
    async fn image_markers_follow_cursor_edits_and_literal_text_is_never_an_attachment() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let first = ImageInput::from_rgba(1, 1, &[200, 0, 0, 255]).unwrap();
        let second = ImageInput::from_rgba(1, 1, &[0, 0, 200, 255]).unwrap();
        attach_image(&mut screen, second.clone()).unwrap();
        screen.cursor_left();
        assert_eq!(screen.input_cursor, 0);
        type_text(&mut app, &mut screen, "文字[图片]").await;
        attach_image(&mut screen, first.clone()).unwrap();
        handle_paste(&mut app, &mut screen, "段落\n[图片]");
        screen.cursor_right();
        assert_eq!(screen.input_cursor, screen.input.len());
        type_text(&mut app, &mut screen, "对比").await;
        let turn = TurnInput::new(input_events(&app, &screen)).unwrap();
        let (events, message) = turn.into_parts();
        assert_eq!(message.content, "文字[图片][图片] 段落\n[图片][图片]对比");
        assert_eq!(message.image_count(), 2);
        message.validate_images().unwrap();
        assert_eq!(events.len(), 5);
        for (i, expected) in [(1, first), (3, second)] {
            let HistoryEvent::Image { image, .. } = &events[i] else {
                panic!()
            };
            assert_eq!(
                serde_json::to_value(image).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }

        screen.cursor_left();
        screen.cursor_left();
        screen.cursor_left();
        pop_input_at_cursor(&mut app, &mut screen);
        pop_input_at_cursor(&mut app, &mut screen);
        assert_eq!(screen.input, "文字[图片][图片]对比");
        assert_eq!(screen.input_images[0].0, "文字[图片]".len());
        screen.cursor_right();
        pop_input_at_cursor(&mut app, &mut screen);
        assert!(screen.input_images.is_empty());
        assert_eq!(screen.input, "文字[图片]对比");
    }

    #[tokio::test]
    async fn image_only_turn_keeps_the_draft_on_submission_failure() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        attach_image(&mut screen, ImageInput::from_rgba(1, 1, &[255; 4]).unwrap()).unwrap();
        let (events, message) = TurnInput::new(input_events(&app, &screen))
            .unwrap()
            .into_parts();
        assert!(matches!(events.as_slice(), [HistoryEvent::Image { .. }]));
        assert_eq!(message.image_count(), 1);
        app.handle.close().await.unwrap();
        assert!(try_submit_user_input(&mut app, &mut screen).await.is_err());
        assert_eq!(screen.input, IMAGE_LABEL);
        assert_eq!(screen.input_images.len(), 1);
        clear_input_buffer(&mut app, &mut screen);
        assert!(screen.input_images.is_empty() && screen.input.is_empty());
    }

    #[tokio::test]
    async fn queued_and_interjected_text_does_not_open_or_leave_a_command_picker() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        app.snapshot.running = true;
        type_text(&mut app, &mut screen, "/commit queued").await;
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());

        app.snapshot.running = false;
        app.interjection_mode = true;
        clear_input_buffer(&mut app, &mut screen);
        type_text(&mut app, &mut screen, "/commit follow-up").await;
        assert_eq!(screen.input, "/commit follow-up");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());

        clear_input_buffer(&mut app, &mut screen);
        app.interjection_mode = false;
        type_text(&mut app, &mut screen, "/commit").await;
        assert_eq!(app.cmd_picker.candidates[0], "commit");
        clear_input_buffer(&mut app, &mut screen);
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
    }

    #[tokio::test]
    async fn interjection_mode_exits_on_esc_and_dispatches_builtin_commands() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();

        // Esc 退出插话态
        app.interjection_mode = true;
        handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(!app.interjection_mode);

        // 插话态直接输入 /help 等内置命令会退出插话态并执行命令而不发给模型
        app.interjection_mode = true;
        type_text(&mut app, &mut screen, "/help").await;
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(!app.interjection_mode);
        assert!(!app.is_running());
    }

    #[tokio::test]
    async fn pasted_compact_keeps_answers_arguments_and_attachments_literal() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        // 已关闭的句柄拒绝普通提交并保留草稿，可避免实际请求模型。
        app.handle.close().await.unwrap();
        for (text, answering) in [("/compact 例子", false), ("/compact", true)] {
            app.answering_question = answering;
            handle_paste(&mut app, &mut screen, text);
            assert!(try_submit_user_input(&mut app, &mut screen).await.is_err());
            assert_eq!(screen.input, text);
            assert!(app.pending_compact.is_none());
            clear_input_buffer(&mut app, &mut screen);
        }
        app.answering_question = false;
        handle_paste(&mut app, &mut screen, "/compact");
        attach_image(&mut screen, ImageInput::from_rgba(1, 1, &[255; 4]).unwrap()).unwrap();
        assert!(try_submit_user_input(&mut app, &mut screen).await.is_err());
        assert_eq!(screen.input_images.len(), 1);
        assert!(app.pending_compact.is_none());
    }

    fn live_question(app: &mut App, screen: &mut Screen) -> QuestionId {
        let id = QuestionId(Uuid::new_v4());
        app.snapshot.running = true;
        let request = QuestionRequest {
            id,
            question: Question {
                text: "选择方案".into(),
                options: vec!["甲".into()],
                allow_custom: true,
                recommended: false,
            },
        };
        handle_core_event(app, screen, CoreEvent::QuestionRequested(request));
        id
    }

    fn worker_approval(app: &mut App, screen: &mut Screen) -> ApprovalId {
        let id = ApprovalId(Uuid::new_v4());
        let event = HistoryEvent::named_tool("shell", "子任务".into());
        let HistoryItem::ToolCall(tool_call) = HistoryItem::from_event(&event) else {
            unreachable!()
        };
        let request = ApprovalRequest {
            id,
            kind: ApprovalKind::ShellCommand {
                command: "example".into(),
                cwd: None,
                once_only: false,
            },
            tool_call,
            worker_id: Some(Uuid::new_v4()),
        };
        handle_core_event(app, screen, CoreEvent::ApprovalRequested(request));
        id
    }

    #[tokio::test]
    async fn live_question_keeps_focus_until_the_answer_reveals_worker_approval() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let question = live_question(&mut app, &mut screen);
        handle_key(&mut app, &mut screen, KeyCode::Down, KeyModifiers::NONE).await;
        let approval = worker_approval(&mut app, &mut screen);
        assert_eq!(screen.confirm_selected, Some(1));
        assert_eq!(screen.question_labels, ["甲", "自定义输入"]);
        assert!(app.pending_approval.is_none());

        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.answering_question && !app.pending_confirm_note);
        handle_paste(&mut app, &mut screen, "/compact");
        // 合成请求尚未在核心登记，失败的答复不能激活审批或丢弃草稿。
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert_eq!(screen.input, "/compact");
        assert_eq!(app.pending_live_question.as_ref().unwrap().id, question);
        assert_eq!(app.deferred_approval.as_ref().unwrap().id, approval);
        assert!(app.pending_approval.is_none());

        // 模拟核心已接收回答。审批必须重新选择，旧问题的取消事件不能关掉审批。
        app.snapshot.pending_question = app
            .pending_live_question
            .as_ref()
            .map(|r| r.question.clone());
        clear_input_buffer(&mut app, &mut screen);
        show_answer(&mut app, &mut screen, "/compact".into());
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::QuestionCancelled { id: question },
        );
        assert!(!app.answering_question && app.pending_live_question.is_none());
        assert!(app.deferred_approval.is_none());
        assert_eq!(app.pending_approval.as_ref().unwrap().id, approval);
        assert_eq!(screen.confirm_selected, Some(0));
        assert!(screen.question_labels.is_empty());
        assert!(matches!(
            app.task_events.last(),
            Some(AgentEvent::NeedsConfirmation { .. })
        ));
        // 补答轮次的快照可能仍指向上个问题，不能截获对当前审批的选择。
        handle_key(&mut app, &mut screen, KeyCode::Down, KeyModifiers::NONE).await;
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.pending_approval.is_none() && !app.answering_question);
    }

    #[tokio::test]
    async fn cancelling_worker_approval_preserves_the_question_and_its_draft() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let question = live_question(&mut app, &mut screen);
        let first = worker_approval(&mut app, &mut screen);
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::ApprovalCancelled { id: first },
        );
        assert_eq!(screen.confirm_selected, Some(0));
        assert_eq!(screen.question_labels, ["甲", "自定义输入"]);
        assert!(app.deferred_approval.is_none());

        handle_paste(&mut app, &mut screen, "自定义回答");
        let second = worker_approval(&mut app, &mut screen);
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::ApprovalCancelled { id: first },
        );
        assert_eq!(app.deferred_approval.as_ref().unwrap().id, second);
        assert!(app.answering_question && screen.input_focused);
        assert!(screen.confirm_selected.is_none() && !app.pending_confirm_note);
        assert_eq!(screen.input, "自定义回答");

        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::QuestionCancelled { id: question },
        );
        assert!(!app.answering_question && app.pending_approval.is_none());
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::TurnFinished {
                status: TurnStatus::Cancelled,
                final_reply: None,
                duration_ms: None,
            },
        );
        assert!(app.deferred_approval.is_none() && screen.confirm_selected.is_none());
    }

    #[tokio::test]
    async fn deferring_a_question_does_not_present_or_answer_worker_approval() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        live_question(&mut app, &mut screen);
        let id = worker_approval(&mut app, &mut screen);
        handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(app.pending_live_question.is_none() && app.pending_approval.is_none());
        assert!(screen.confirm_selected.is_none() && screen.input_focused);
        handle_core_event(&mut app, &mut screen, CoreEvent::ApprovalCancelled { id });
        assert!(app.deferred_approval.is_none());
        assert!(
            !app.task_events
                .iter()
                .any(|e| matches!(e, AgentEvent::NeedsConfirmation { .. }))
        );
    }

    #[tokio::test]
    async fn question_input_is_literal_and_dismissing_options_keeps_only_local_commands() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        app.snapshot.pending_question = Some(goldbot_core::Question {
            text: "问题".into(),
            options: Vec::new(),
            allow_custom: true,
            recommended: false,
        });
        screen.confirm_selected = Some(0);
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.answering_question);
        type_text(&mut app, &mut screen, "/commit").await;
        assert_eq!(screen.input, "/commit");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());

        clear_input_buffer(&mut app, &mut screen);
        app.answering_question = false;
        screen.confirm_selected = Some(0);
        handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE).await;
        type_text(&mut app, &mut screen, "/").await;
        let options = &app.cmd_picker.candidates;
        assert!(options.iter().any(|name| name == "model"));
        assert!(options.iter().any(|name| name == "Session"));
        assert!(options.iter().all(|name| command::is_builtin(name)));
        type_text(&mut app, &mut screen, "help").await;
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.has_pending_question() && !app.is_running());
        assert!(app.cmd_picker.query.is_none() && screen.input.is_empty());
        type_text(&mut app, &mut screen, "/commit 答案").await;
        assert_eq!(screen.input, "/commit 答案");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
    }

    #[tokio::test]
    async fn pasting_into_a_command_preserves_arguments_and_dismisses_the_picker() {
        let mut app = App::new().await;
        // 用户目录可能还装有恰好名为 com 的命令，测试只保留本例所需的模板。
        app.snapshot
            .commands
            .retain(|cmd| cmd.name.eq_ignore_ascii_case("commit"));
        let mut screen = Screen::new_headless().unwrap();
        for (typed, pasted, expected) in [
            ("/commit", "--type=docs", "/commit --type=docs"),
            ("/commit", " --type=docs", "/commit --type=docs"),
            ("/commit", "说明\n详情", "/commit 说明\n详情"),
            ("/com", "mit --style=full", "/commit --style=full"),
            ("/clear", "er", "/clearer"),
        ] {
            clear_input_buffer(&mut app, &mut screen);
            type_text(&mut app, &mut screen, typed).await;
            assert!(app.cmd_picker.query.is_some());
            handle_paste(&mut app, &mut screen, pasted);
            assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
            assert_eq!(expand_input_text(&app, &screen.input), expected);
            assert_eq!(screen.input_cursor, screen.input.len());
        }
    }
}
