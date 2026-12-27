use crossterm::{event::KeyCode, event::KeyModifiers, style::Stylize};
use goldbot_core::{ApprovalDecision, QuestionReply};

use crate::App;
use crate::ui::screen::Screen;
use crate::ui::session;

use super::insert_char_with_trigger;
use super::pickers::{
    attach_files_to_task, cancel_at_file_mode, cancel_command_mode, cancel_model_picker,
    enter_model_picker_backend_stage, enter_model_picker_model_stage, exact_template,
    select_at_file, select_command, select_model_item, submit_api_key_input,
    update_at_file_candidates, update_command_candidates,
};
use super::submit::{
    clear_input_buffer, expand_input_text, pop_input_at_cursor, submit_question_answer,
    submit_user_input,
};

pub(super) async fn handle_confirm_mode(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    let sel = screen.confirm_selected.unwrap();

    if app.pending_session_delete || app.is_create_mcp_approval() {
        match key {
            KeyCode::Up => screen.confirm_selected = Some(0),
            KeyCode::Down => screen.confirm_selected = Some(1),
            KeyCode::Enter | KeyCode::Esc => {
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                let approved = key == KeyCode::Enter && sel == 1;
                if let Some(req) = app.pending_approval.take() {
                    let decision = if approved {
                        ApprovalDecision::AllowOnce
                    } else {
                        ApprovalDecision::RejectOnce
                    };
                    if let Err(error) = app.handle.respond_approval(req.id, decision) {
                        app.report_session_error(screen, &error);
                    }
                } else {
                    app.pending_session_delete = false;
                    if approved && let Err(error) = session::delete(app, screen).await {
                        app.report_session_error(screen, &error);
                    }
                }
            }
            _ => return,
        }
        screen.refresh();
        return;
    }

    if screen.pending_undo {
        match key {
            KeyCode::Up => screen.confirm_selected = Some(0),
            KeyCode::Down => screen.confirm_selected = Some(1),
            KeyCode::Enter | KeyCode::Esc => {
                screen.pending_undo = false;
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                if key == KeyCode::Enter && sel == 1 {
                    let notice = app
                        .handle
                        .undo()
                        .await
                        .unwrap_or_else(|error| format!("{error:#}"));
                    app.sync_snapshot();
                    screen.followup_suggestion = None;
                    screen.emit(&[format!("  /undo  {notice}")]);
                } else {
                    screen.emit(&["  已取消撤销。".to_string()]);
                }
            }
            _ => return,
        }
        screen.refresh();
        return;
    }

    if app.pending_session_list.is_some() {
        let count = screen.question_labels.len();
        match key {
            KeyCode::Up => {
                screen.confirm_selected = Some(sel.saturating_sub(1));
                screen.refresh();
            }
            KeyCode::Down => {
                screen.confirm_selected = Some((sel + 1).min(count.saturating_sub(1)));
                screen.refresh();
            }
            KeyCode::Enter => {
                let sessions = app.pending_session_list.take().unwrap();
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;

                if let Some(id) = sessions.get(sel) {
                    let res = match session::open(app, id).await {
                        Ok(()) => session::replay(app, screen).await,
                        Err(e) => Err(e),
                    };
                    if let Err(e) = res {
                        screen.emit(&[format!("  ✗ 无法读取会话：{e}")]);
                    }
                }
                screen.refresh();
            }
            KeyCode::Esc => {
                app.pending_session_list = None;
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                screen.refresh();
            }
            _ => {}
        }
        return;
    }

    if app.has_pending_question() {
        let opt_count = screen.question_labels.len();
        match key {
            KeyCode::Esc => {
                if let Some(req) = app.pending_live_question.take() {
                    let _ = app
                        .handle
                        .respond_question(req.id, QuestionReply::AwaitText);
                }
                // 只收起选项，保留待答问题，允许先切换模型或会话。
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                screen.status = "问题待回答，可输入答案或使用 / 命令。".to_owned();
                screen.refresh();
            }
            KeyCode::Up => {
                screen.confirm_selected = Some(sel.saturating_sub(1));
                screen.refresh();
            }
            KeyCode::Down => {
                screen.confirm_selected = Some((sel + 1).min(opt_count.saturating_sub(1)));
                screen.refresh();
            }
            KeyCode::Enter => {
                let raw_opt = if let Some(req) = &app.pending_live_question {
                    let mut opts = req.question.options.clone();
                    if req.question.allow_custom && !opts.iter().any(|o| o == "<user_input>") {
                        opts.push("<user_input>".into());
                    }
                    opts.get(sel)
                        .cloned()
                        .unwrap_or_else(|| "<user_input>".into())
                } else {
                    app.snapshot
                        .pending_question
                        .as_ref()
                        .and_then(|(_, options)| options.get(sel).cloned())
                        .unwrap_or_else(|| "<user_input>".into())
                };
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                if raw_opt == "<user_input>" {
                    app.answering_question = true;
                    screen.status = "✍ 请输入你的答案后按 Enter".dark_yellow().to_string();
                    screen.refresh();
                } else {
                    submit_question_answer(app, screen, raw_opt).await;
                }
            }
            KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                app.answering_question = true;
                screen.insert_char_at_cursor(c);
                screen.status = "✍ 请输入你的答案后按 Enter".dark_yellow().to_string();
                screen.refresh();
            }
            _ => {}
        }
    } else {
        match key {
            KeyCode::Up => {
                screen.confirm_selected = Some(sel.saturating_sub(1));
                screen.refresh();
            }
            KeyCode::Down => {
                screen.confirm_selected = Some((sel + 1).min(3));
                screen.refresh();
            }
            KeyCode::Enter => match sel {
                0 | 1 => {
                    screen.confirm_selected = None;
                    screen.input_focused = true;
                    app.pending_confirm_note = false;
                    let decision = if sel == 0 {
                        ApprovalDecision::AllowOnce
                    } else {
                        ApprovalDecision::RejectOnce
                    };
                    if let Some(req) = app.pending_approval.take()
                        && let Err(error) = app.handle.respond_approval(req.id, decision)
                    {
                        app.report_session_error(screen, &error);
                    }
                    screen.refresh();
                }
                2 => {
                    screen.confirm_selected = None;
                    app.pending_confirm_note = false;
                    app.pending_approval = None;
                    app.handle.cancel_turn();
                    screen.input_focused = true;
                    screen.emit(&["  任务已取消。".into()]);
                    screen.refresh();
                }
                _ => begin_confirm_note_mode(app, screen, None),
            },
            KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                begin_confirm_note_mode(app, screen, Some(c));
            }
            _ => {}
        }
    }
}

pub(super) fn handle_note_mode(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    match key {
        KeyCode::Enter => {
            let note = expand_input_text(app, &screen.input).trim().to_string();
            if note.is_empty() {
                exit_confirm_note_mode(app, screen, true);
                return;
            }

            if let Some(req) = app.pending_approval.take()
                && let Err(error) = app
                    .handle
                    .respond_approval(req.id, ApprovalDecision::Revise(note))
            {
                app.report_session_error(screen, &error);
            }
            app.pending_confirm_note = false;
            screen.status.clear();
            clear_input_buffer(app, screen);
            screen.input_focused = true;
            screen.refresh();
        }
        KeyCode::Esc if modifiers.is_empty() => exit_confirm_note_mode(app, screen, true),
        KeyCode::Left => {
            screen.cursor_left();
            screen.refresh();
        }
        KeyCode::Right => {
            screen.cursor_right();
            screen.refresh();
        }
        KeyCode::Home => {
            screen.cursor_home();
            screen.refresh();
        }
        KeyCode::End => {
            screen.cursor_end();
            screen.refresh();
        }
        KeyCode::Backspace => {
            pop_input_at_cursor(app, screen);
            screen.refresh();
        }
        KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
            screen.insert_char_at_cursor(c);
            screen.refresh();
        }
        _ => {}
    }
}

fn handle_api_key_input_mode(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    match key {
        KeyCode::Enter => {
            let raw = expand_input_text(app, &screen.input);
            submit_api_key_input(app, screen, raw);
        }
        KeyCode::Esc if modifiers.is_empty() => {
            app.pending_api_key_name = None;
            clear_input_buffer(app, screen);
            screen.status.clear();
            screen.emit(&["  API key input canceled. Task is paused.".to_string()]);
            screen.refresh();
        }
        KeyCode::Left => {
            screen.cursor_left();
            screen.refresh();
        }
        KeyCode::Right => {
            screen.cursor_right();
            screen.refresh();
        }
        KeyCode::Home => {
            screen.cursor_home();
            screen.refresh();
        }
        KeyCode::End => {
            screen.cursor_end();
            screen.refresh();
        }
        KeyCode::Backspace => {
            pop_input_at_cursor(app, screen);
            screen.refresh();
        }
        KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
            screen.insert_char_at_cursor(c);
            screen.refresh();
        }
        _ => {}
    }
}

pub(super) async fn handle_idle_mode(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    if app.pending_api_key_name.is_some() {
        handle_api_key_input_mode(app, screen, key, modifiers);
        return;
    }

    if screen.input_focused {
        if app.at_file.query.is_some() {
            match key {
                KeyCode::Up => {
                    app.at_file.sel = app.at_file.sel.saturating_sub(1);
                    screen.at_file_sel = app.at_file.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Down => {
                    let max = app.at_file.candidates.len().saturating_sub(1);
                    app.at_file.sel = (app.at_file.sel + 1).min(max);
                    screen.at_file_sel = app.at_file.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    if app.at_file.candidates.is_empty() {
                        cancel_at_file_mode(app, screen);
                    } else {
                        select_at_file(app, screen);
                    }
                    screen.refresh();
                    return;
                }
                KeyCode::Esc if modifiers.is_empty() => {
                    cancel_at_file_mode(app, screen);
                    screen.refresh();
                    return;
                }
                KeyCode::Backspace => {
                    let query = app.at_file.query.as_mut().unwrap();
                    if query.is_empty() {
                        screen.delete_char_before_cursor();
                        cancel_at_file_mode(app, screen);
                    } else {
                        query.pop();
                        screen.delete_char_before_cursor();
                        let q = query.clone();
                        update_at_file_candidates(app, screen, &q);
                    }
                    screen.refresh();
                    return;
                }
                KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                    let query = app.at_file.query.as_mut().unwrap();
                    query.push(c);
                    screen.insert_char_at_cursor(c);
                    let q = query.clone();
                    update_at_file_candidates(app, screen, &q);
                    screen.refresh();
                    return;
                }
                _ => {}
            }
        }

        if !app.model_picker.labels.is_empty() {
            match key {
                KeyCode::Up => {
                    app.model_picker.sel = app.model_picker.sel.saturating_sub(1);
                    screen.model_picker_sel = app.model_picker.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Down => {
                    let max = app.model_picker.labels.len().saturating_sub(1);
                    app.model_picker.sel = (app.model_picker.sel + 1).min(max);
                    screen.model_picker_sel = app.model_picker.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    select_model_item(app, screen).await;
                    return;
                }
                KeyCode::Esc if modifiers.is_empty() => {
                    if app.model_picker.stage == crate::ModelPickerStage::Model {
                        enter_model_picker_backend_stage(app, screen);
                    } else if app.model_picker.stage == crate::ModelPickerStage::Effort {
                        app.model_picker.stage = crate::ModelPickerStage::Model;
                        let backend = app.model_picker.pending_backend.clone().unwrap_or_default();
                        enter_model_picker_model_stage(app, screen, &backend);
                    } else {
                        cancel_model_picker(app, screen);
                        clear_input_buffer(app, screen);
                    }
                    screen.refresh();
                    return;
                }
                _ => {
                    return;
                }
            }
        }

        if app.cmd_picker.query.is_some() {
            match key {
                KeyCode::Up => {
                    app.cmd_picker.sel = app.cmd_picker.sel.saturating_sub(1);
                    screen.command_sel = app.cmd_picker.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Down => {
                    let max = app.cmd_picker.candidates.len().saturating_sub(1);
                    app.cmd_picker.sel = (app.cmd_picker.sel + 1).min(max);
                    screen.command_sel = app.cmd_picker.sel;
                    screen.refresh();
                    return;
                }
                KeyCode::Enter | KeyCode::Tab => {
                    if app.cmd_picker.candidates.is_empty() {
                        clear_input_buffer(app, screen);
                    } else {
                        select_command(app, screen).await;
                    }
                    screen.refresh();
                    return;
                }
                KeyCode::Esc if modifiers.is_empty() => {
                    clear_input_buffer(app, screen);
                    screen.refresh();
                    return;
                }
                KeyCode::Backspace => {
                    let query = app.cmd_picker.query.as_mut().unwrap();
                    if query.is_empty() {
                        screen.delete_char_before_cursor();
                        cancel_command_mode(app, screen);
                    } else {
                        query.pop();
                        screen.delete_char_before_cursor();
                        let q = query.clone();
                        update_command_candidates(app, screen, &q);
                    }
                    screen.refresh();
                    return;
                }
                KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                    // 完整模板名后可直接输入参数，不把空格和参数当作菜单过滤词。
                    if c.is_whitespace() && exact_template(app) {
                        cancel_command_mode(app, screen);
                        screen.insert_char_at_cursor(c);
                        screen.refresh();
                        return;
                    }
                    let query = app.cmd_picker.query.as_mut().unwrap();
                    query.push(c);
                    screen.insert_char_at_cursor(c);
                    let q = query.clone();
                    update_command_candidates(app, screen, &q);
                    screen.refresh();
                    return;
                }
                _ => {}
            }
        }

        match key {
            KeyCode::Char('j') if modifiers.contains(KeyModifiers::CONTROL) => {
                screen.insert_char_at_cursor('\n');
                screen.refresh();
            }
            KeyCode::Enter
                if modifiers.contains(KeyModifiers::SHIFT)
                    || modifiers.contains(KeyModifiers::CONTROL) =>
            {
                screen.insert_char_at_cursor('\n');
                screen.refresh();
            }
            KeyCode::Enter => submit_user_input(app, screen).await,
            KeyCode::Esc if modifiers.is_empty() => {
                if app.is_compacting() {
                    app.handle.cancel_turn();
                } else if app.at_file.query.is_some() {
                    cancel_at_file_mode(app, screen);
                } else if app.interjection_mode {
                    app.interjection_mode = false;
                    screen.status.clear();
                    screen.emit(&["  已退出插话模式。".to_string()]);
                } else {
                    screen.input_focused = false;
                }
                screen.refresh();
            }
            KeyCode::Left if modifiers.contains(KeyModifiers::CONTROL) => {
                screen.cursor_word_left();
                screen.refresh();
            }
            KeyCode::Right if modifiers.contains(KeyModifiers::CONTROL) => {
                screen.cursor_word_right();
                screen.refresh();
            }
            KeyCode::Left => {
                screen.cursor_left();
                screen.refresh();
            }
            KeyCode::Right => {
                screen.cursor_right();
                screen.refresh();
            }
            KeyCode::Up if screen.input.contains('\n') => {
                screen.cursor_up();
                screen.refresh();
            }
            KeyCode::Down if screen.input.contains('\n') => {
                screen.cursor_down();
                screen.refresh();
            }
            KeyCode::Home => {
                screen.cursor_home();
                screen.refresh();
            }
            KeyCode::End => {
                screen.cursor_end();
                screen.refresh();
            }
            KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                insert_char_with_trigger(app, screen, c);
                screen.refresh();
            }
            KeyCode::Backspace => {
                pop_input_at_cursor(app, screen);
                screen.refresh();
            }
            _ => {}
        }
    } else {
        match key {
            KeyCode::Char('i') if modifiers.is_empty() => {
                screen.input_focused = true;
                screen.refresh();
            }
            KeyCode::Esc if modifiers.is_empty() => {
                app.quit = true;
            }
            KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
                screen.input_focused = true;
                insert_char_with_trigger(app, screen, c);
                screen.refresh();
            }
            KeyCode::Backspace => {
                screen.input_focused = true;
                screen.refresh();
            }
            _ => {}
        }
    }
}

pub(super) fn handle_running_mode(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) {
    match key {
        KeyCode::Enter
            if !modifiers.contains(KeyModifiers::SHIFT)
                && !modifiers.contains(KeyModifiers::CONTROL) =>
        {
            let raw = expand_input_text(app, &screen.input);
            let task = raw.trim().to_string();
            if !task.is_empty() {
                let final_task = attach_files_to_task(&app.at_file.chunks, &task);
                let preview: String = final_task.chars().take(40).collect();
                let queue_len = match app.handle.enqueue_followup(final_task) {
                    Ok(len) => len,
                    Err(error) => return app.report_session_error(screen, &error),
                };
                app.drain_events(screen);
                cancel_at_file_mode(app, screen);
                clear_input_buffer(app, screen);
                screen.status = format!("Queued ({queue_len}): {preview}")
                    .dark_yellow()
                    .to_string();
                screen.refresh();
            }
        }
        KeyCode::Enter
            if modifiers.contains(KeyModifiers::SHIFT)
                || modifiers.contains(KeyModifiers::CONTROL) =>
        {
            screen.insert_char_at_cursor('\n');
            screen.refresh();
        }
        KeyCode::Left => {
            screen.cursor_left();
            screen.refresh();
        }
        KeyCode::Right => {
            screen.cursor_right();
            screen.refresh();
        }
        KeyCode::Home => {
            screen.cursor_home();
            screen.refresh();
        }
        KeyCode::End => {
            screen.cursor_end();
            screen.refresh();
        }
        KeyCode::Char(c) if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT => {
            screen.input_focused = true;
            insert_char_with_trigger(app, screen, c);
            screen.refresh();
        }
        KeyCode::Backspace => {
            screen.input_focused = true;
            pop_input_at_cursor(app, screen);
            screen.refresh();
        }
        _ => {}
    }
}

pub(super) fn begin_confirm_note_mode(
    app: &mut App,
    screen: &mut Screen,
    first_char: Option<char>,
) {
    if app.pending_approval.is_none() || app.is_create_mcp_approval() {
        screen.refresh();
        return;
    }

    app.pending_confirm_note = true;
    screen.followup_suggestion = None;
    screen.confirm_selected = None;
    screen.input_focused = true;
    screen.status = "✍ 输入补充说明后按 Enter；Esc 返回确认菜单"
        .dark_yellow()
        .to_string();
    clear_input_buffer(app, screen);
    if let Some(c) = first_char {
        screen.insert_char_at_cursor(c);
    }
    screen.refresh();
}

pub(super) fn exit_confirm_note_mode(app: &mut App, screen: &mut Screen, back_to_menu: bool) {
    app.pending_confirm_note = false;
    clear_input_buffer(app, screen);
    screen.status.clear();
    if back_to_menu && app.pending_approval.is_some() {
        screen.confirm_selected = Some(0);
        screen.input_focused = false;
    } else {
        screen.confirm_selected = None;
        screen.input_focused = true;
    }
    screen.refresh();
}
