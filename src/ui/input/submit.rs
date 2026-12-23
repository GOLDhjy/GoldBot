use crossterm::style::Stylize;

use crate::types::AgentEvent;
use crate::ui::format::emit_live_event;
use crate::ui::screen::Screen;
use crate::{App, PasteChunk, session};

use super::{
    modes::begin_confirm_note_mode,
    pickers::{cancel_command_mode, exact_template},
};

pub(crate) fn submit_question_answer(app: &mut App, screen: &mut Screen, answer: String) {
    if let Err(error) = app.submit_text(screen, answer.clone()) {
        app.report_session_error(screen, &error);
        return;
    }
    app.answering_question = false;
    let ev = AgentEvent::Thinking {
        text: format!("用户回答：{answer}"),
    };
    emit_live_event(screen, &ev);
    app.task_events.push(ev);
    screen.status.clear();
    screen.refresh();
}

pub(super) fn submit_user_input(app: &mut App, screen: &mut Screen, task: String) {
    if let Err(e) = try_submit_user_input(app, screen, task) {
        let message = format!("无法提交任务，{e}").red();
        screen.emit(&[format!("  {message}")]);
    }
}

pub(super) fn should_interrupt_llm_chat_loop(app: &App) -> bool {
    app.running
        && (app.llm_calling
            || app.needs_agent_executor
            || app.shell_task_running
            || app.subagents.busy())
        && app.pending_confirm.is_none()
        && app.pending_mcp.is_none()
        && app.pending_question.is_none()
        && !app.pending_confirm_note
}

pub(super) fn interrupt_llm_chat_loop(app: &mut App, screen: &mut Screen) {
    let canceling_shell = app.shell_task_running && !app.web_search_pending;
    app.turn_cancel.cancel();
    app.interrupt_llm_loop_requested = true;
    app.interjection_mode = true;
    app.running = false;
    app.needs_agent_executor = false;
    app.llm_calling = false;
    screen.clear_preview();
    screen.input_focused = true;
    screen.status = if canceling_shell {
        "Interrupt requested. Cancelling shell command..."
    } else {
        "LLM loop interrupted. Type a message and press Enter to interject."
    }
    .dark_yellow()
    .to_string();
    if canceling_shell {
        screen.emit(&[String::from(
            "  Interrupt requested. Cancelling shell command...",
        )]);
    } else {
        screen.emit(&[String::from(
            "  LLM loop interrupted. Type a message and press Enter to interject.",
        )]);
    }
    screen.refresh();
}

fn try_submit_user_input(app: &mut App, screen: &mut Screen, task: String) -> session::Result<()> {
    if app.interjection_mode {
        app.submit_interjection(screen, &task)?;
        app.interjection_mode = false;
        return Ok(());
    }

    app.submit_text(screen, task)?;
    app.answering_question = false;
    app.pending_confirm_note = false;
    Ok(())
}

pub(crate) fn handle_paste(app: &mut App, screen: &mut Screen, pasted: &str) {
    if pasted.is_empty() {
        return;
    }

    if screen.confirm_selected.is_some() {
        begin_confirm_note_mode(app, screen, None);
        if !app.pending_confirm_note {
            return;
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
    screen.input.clear();
    screen.input_cursor = 0;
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
            let start = screen.input_cursor - ph_len;
            screen.input.drain(start..screen.input_cursor);
            screen.input_cursor = start;
            app.paste_chunks.remove(idx);
            if screen.input_cursor > 0
                && screen.input.as_bytes().get(screen.input_cursor - 1) == Some(&b' ')
            {
                screen.input_cursor -= 1;
                screen.input.remove(screen.input_cursor);
            }
            return;
        }
    }

    for (idx, chunk) in app.at_file.chunks.iter().enumerate().rev() {
        if before.ends_with(&chunk.placeholder) {
            let ph_len = chunk.placeholder.len();
            let start = screen.input_cursor - ph_len;
            screen.input.drain(start..screen.input_cursor);
            screen.input_cursor = start;
            app.at_file.chunks.remove(idx);
            if screen.input_cursor > 0
                && screen.input.as_bytes().get(screen.input_cursor - 1) == Some(&b' ')
            {
                screen.input_cursor -= 1;
                screen.input.remove(screen.input_cursor);
            }
            return;
        }
    }

    screen.delete_char_before_cursor();
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};

    use super::*;
    use crate::ui::input::handle_key;

    fn type_text(app: &mut App, screen: &mut Screen, text: &str) {
        for c in text.chars() {
            handle_key(app, screen, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    #[test]
    fn queued_and_interjected_text_does_not_open_or_leave_a_command_picker() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        app.running = true;
        type_text(&mut app, &mut screen, "/commit queued");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            app.dequeue_message(&mut screen).as_deref(),
            Some("/commit queued")
        );
        assert!(app.cmd_picker.candidates.is_empty());

        app.running = false;
        app.interjection_mode = true;
        type_text(&mut app, &mut screen, "/commit follow-up");
        assert_eq!(screen.input, "/commit follow-up");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());

        clear_input_buffer(&mut app, &mut screen);
        app.interjection_mode = false;
        type_text(&mut app, &mut screen, "/commit");
        assert_eq!(app.cmd_picker.candidates[0], "commit");
        clear_input_buffer(&mut app, &mut screen);
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
    }

    #[test]
    fn question_input_is_literal_and_dismissing_options_keeps_only_local_commands() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        app.pending_question = Some(("问题".into(), Vec::new()));
        screen.confirm_selected = Some(0);
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.answering_question);
        type_text(&mut app, &mut screen, "/commit");
        assert_eq!(screen.input, "/commit");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());

        clear_input_buffer(&mut app, &mut screen);
        app.answering_question = false;
        screen.confirm_selected = Some(0);
        handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE);
        type_text(&mut app, &mut screen, "/");
        let options = &app.cmd_picker.candidates;
        assert!(options.iter().any(|name| name == "model"));
        assert!(options.iter().any(|name| name == "Session"));
        assert!(
            options
                .iter()
                .all(|name| crate::tools::command::is_builtin(name))
        );
        type_text(&mut app, &mut screen, "help");
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.pending_question.is_some() && !app.running);
        assert!(app.cmd_picker.query.is_none() && screen.input.is_empty());
        type_text(&mut app, &mut screen, "/commit 答案");
        assert_eq!(screen.input, "/commit 答案");
        assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
    }

    #[test]
    fn pasting_into_a_command_preserves_arguments_and_dismisses_the_picker() {
        let mut app = App::new();
        // 用户目录可能还装有恰好名为 com 的命令，测试只保留本例所需的模板。
        app.user_commands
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
            type_text(&mut app, &mut screen, typed);
            assert!(app.cmd_picker.query.is_some());
            handle_paste(&mut app, &mut screen, pasted);
            assert!(app.cmd_picker.query.is_none() && screen.command_labels.is_empty());
            assert_eq!(expand_input_text(&app, &screen.input), expected);
            assert_eq!(screen.input_cursor, screen.input.len());
        }
    }
}
