use crossterm::{
    event::{self, Event as CEvent, KeyCode, KeyEventKind, KeyModifiers},
    style::Stylize,
};
use std::time::Duration;

use crate::App;
use crate::ui::format::toggle_collapse;
use crate::ui::screen::Screen;

mod clipboard;
mod modes;
mod paste;
mod pickers;
mod submit;

use self::modes::{handle_confirm_mode, handle_idle_mode, handle_note_mode, handle_running_mode};
use self::paste::{coalesce_pasted_keys, log_raw_events};
use self::pickers::{enter_at_file_mode, enter_command_mode};
use self::submit::interrupt_llm_chat_loop;

pub(crate) use self::submit::handle_paste;

pub(crate) fn poll_background_tasks(app: &mut App, screen: &mut Screen) {
    pickers::poll_at_file_results(app, screen);
    pickers::poll_model_refresh(app, screen);
    pickers::poll_compaction(app, screen);
}

pub(crate) async fn handle_key(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) -> bool {
    if key == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return true;
    }
    let image_only = key == KeyCode::F(4) && modifiers.is_empty();
    if image_only || (key == KeyCode::Char('v') && modifiers.contains(KeyModifiers::CONTROL)) {
        clipboard::paste(app, screen, image_only);
        return false;
    }
    if key == KeyCode::Esc
        && modifiers.is_empty()
        && !app.pending_confirm_note
        && app.can_interrupt()
    {
        interrupt_llm_chat_loop(app, screen);
        return false;
    }
    // 确认菜单、选择器和多行编辑优先使用方向键。
    if screen.confirm_selected.is_none()
        && !app.pending_confirm_note
        && app.pending_api_key_name.is_none()
        && app.at_file.query.is_none()
        && app.cmd_picker.query.is_none()
        && app.model_picker.labels.is_empty()
        && !(screen.input.contains('\n') && matches!(key, KeyCode::Up | KeyCode::Down))
        && screen.agents.handle_key(key, modifiers)
    {
        screen.refresh();
        return false;
    }
    if key == KeyCode::Char('d')
        && modifiers.contains(KeyModifiers::CONTROL)
        && !app.is_running()
        && app.final_summary.is_some()
        && screen.confirm_selected.is_none()
        && !app.pending_confirm_note
    {
        toggle_collapse(app, screen);
        return false;
    }
    if key == KeyCode::Tab
        && modifiers.is_empty()
        && app.cmd_picker.query.is_none()
        && app.at_file.query.is_none()
        && app.model_picker.labels.is_empty()
        && screen.confirm_selected.is_none()
        && !app.pending_confirm_note
    {
        if let Err(error) = pickers::toggle_thinking(app, screen).await {
            app.report_session_error(screen, &error);
            return false;
        }
        let label = if app.snapshot.show_thinking {
            format!("{} {}", "Thinking:".grey(), "ON".green().bold())
        } else {
            format!("{} {}", "Thinking:".grey(), "OFF".yellow().bold())
        };
        if !app.llm_calling {
            screen.status = label;
            screen.refresh();
        }
        return false;
    }
    if key == KeyCode::BackTab
        && modifiers.contains(KeyModifiers::SHIFT)
        && screen.confirm_selected.is_none()
        && !app.pending_confirm_note
    {
        let next = app.snapshot.settings.mode.cycle();
        match app.handle.set_mode(next).await {
            Ok(_) => {
                app.sync_snapshot();
                screen.assist_mode = app.snapshot.settings.mode;
                screen.refresh();
            }
            Err(error) => app.report_session_error(screen, &error),
        }
        return false;
    }

    if screen.confirm_selected.is_some() {
        handle_confirm_mode(app, screen, key, modifiers).await;
    } else if app.pending_confirm_note {
        handle_note_mode(app, screen, key, modifiers);
    } else if !app.is_running() {
        handle_idle_mode(app, screen, key, modifiers).await;
    } else {
        handle_running_mode(app, screen, key, modifiers);
    }

    false
}

pub(super) fn insert_char_with_trigger(app: &mut App, screen: &mut Screen, c: char) {
    screen.insert_char_at_cursor(c);
    if c == '@' {
        enter_at_file_mode(app, screen);
    } else if c == '/'
        && screen.input == "/"
        && !app.is_running()
        && !app.interjection_mode
        && !app.answering_question
    {
        // 排队、插话和自定义回答直接保留原文，不进入命令选择器。
        enter_command_mode(app, screen);
    }
}

pub(crate) async fn handle_terminal_events(
    app: &mut App,
    screen: &mut Screen,
) -> anyhow::Result<()> {
    poll_background_tasks(app, screen);
    if !event::poll(Duration::from_millis(16))? {
        return Ok(());
    }

    let mut events = vec![event::read()?];
    while event::poll(Duration::ZERO)? {
        events.push(event::read()?);
    }

    log_raw_events(&events);
    // 终端不支持 bracketed paste 时（如 Windows 原生控制台路径），粘贴会以一连串按键到达，
    // 先拼回 Paste 事件再分发，避免换行被当成 Enter 逐行提交。
    for ev in coalesce_pasted_keys(events) {
        match ev {
            CEvent::Key(k) if k.kind == KeyEventKind::Press => {
                if handle_key(app, screen, k.code, k.modifiers).await {
                    app.quit = true;
                    break;
                }
            }
            CEvent::Paste(text) => handle_paste(app, screen, &text),
            _ => {}
        }
    }

    Ok(())
}
