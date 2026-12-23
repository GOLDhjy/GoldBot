use crossterm::{
    event::{self, Event as CEvent, KeyCode, KeyEventKind, KeyModifiers},
    style::Stylize,
};
use std::time::Duration;

use crate::App;
use crate::types::Mode;
use crate::ui::format::toggle_collapse;
use crate::ui::ge::is_ge_mode;
use crate::ui::screen::Screen;

mod modes;
mod paste;
mod pickers;
mod submit;

use self::modes::{handle_confirm_mode, handle_idle_mode, handle_note_mode, handle_running_mode};
use self::paste::{coalesce_pasted_keys, log_raw_events};
use self::pickers::{enter_at_file_mode, enter_command_mode};
use self::submit::{interrupt_llm_chat_loop, should_interrupt_llm_chat_loop};

pub(crate) use self::pickers::apply_at_file_filter;
pub(crate) use self::submit::handle_paste;

pub(crate) fn handle_key(
    app: &mut App,
    screen: &mut Screen,
    key: KeyCode,
    modifiers: KeyModifiers,
) -> bool {
    if key == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return true;
    }
    if key == KeyCode::Char('v') && modifiers.contains(KeyModifiers::CONTROL) {
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if let Ok(text) = cb.get_text() {
                if !text.is_empty() {
                    handle_paste(app, screen, &text);
                }
            }
        }
        return false;
    }
    if key == KeyCode::Esc && modifiers.is_empty() && should_interrupt_llm_chat_loop(app) {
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
        && !is_ge_mode(app.mode)
        && !(screen.input.contains('\n') && matches!(key, KeyCode::Up | KeyCode::Down))
        && screen.agents.handle_key(key, modifiers)
    {
        screen.refresh();
        return false;
    }
    if is_ge_mode(app.mode) && screen.input.trim().is_empty() {
        let expand_prompt_hotkey = matches!(key, KeyCode::Char('p') | KeyCode::Char('P'))
            && modifiers.contains(KeyModifiers::CONTROL);
        let expand_result_hotkey = matches!(key, KeyCode::Char('r') | KeyCode::Char('R'))
            && modifiers.contains(KeyModifiers::CONTROL);
        if expand_prompt_hotkey || expand_result_hotkey {
            let cmd = if expand_prompt_hotkey {
                crate::consensus::subagent::GeAgentCommand::ExpandLastPrompt
            } else {
                crate::consensus::subagent::GeAgentCommand::ExpandLastResult
            };
            if let Some(agent) = app.ge_agent.as_ref() {
                if !agent.send(cmd) {
                    app.ge_agent = None;
                    app.mode = Mode::Normal;
                    screen.emit(&["  GE channel disconnected.".to_string()]);
                }
            } else {
                app.mode = Mode::Normal;
                screen.emit(&["  GE is already disabled.".to_string()]);
            }
            return false;
        }
    }
    if is_ge_mode(app.mode)
        && modifiers.is_empty()
        && screen.input.trim().is_empty()
        && matches!(key, KeyCode::Char('q') | KeyCode::Char('Q'))
    {
        if let Some(agent) = app.ge_agent.as_ref() {
            if agent.hard_exit() {
                screen.emit(&[
                    "  GE hard exit requested (q). Stopping current executor...".to_string()
                ]);
            } else {
                app.ge_agent = None;
                app.mode = Mode::Normal;
                screen.emit(&["  GE channel disconnected.".to_string()]);
            }
        } else {
            app.mode = Mode::Normal;
            screen.emit(&["  GE is already disabled.".to_string()]);
        }
        return false;
    }
    if key == KeyCode::Char('d')
        && modifiers.contains(KeyModifiers::CONTROL)
        && !app.running
        && app.final_summary.is_some()
        && screen.confirm_selected.is_none()
        && !app.pending_confirm_note
    {
        toggle_collapse(app, screen);
        return false;
    }
    if key == KeyCode::Tab
        && modifiers.is_empty()
        && screen.confirm_selected.is_none()
        && !app.pending_confirm_note
    {
        if let Err(error) = pickers::toggle_thinking(app, screen) {
            app.report_session_error(screen, &error);
            return false;
        }
        let label = if app.show_thinking {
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
        app.change_mode(screen, app.assist_mode.cycle());
        screen.refresh();
        return false;
    }

    if screen.confirm_selected.is_some() {
        handle_confirm_mode(app, screen, key, modifiers);
    } else if app.pending_confirm_note {
        handle_note_mode(app, screen, key, modifiers);
    } else if !app.running {
        handle_idle_mode(app, screen, key, modifiers);
    } else {
        handle_running_mode(app, screen, key, modifiers);
    }

    false
}

pub(super) fn insert_char_with_trigger(app: &mut App, screen: &mut Screen, c: char) {
    screen.insert_char_at_cursor(c);
    if c == '@' {
        enter_at_file_mode(app, screen);
    } else if c == '/' && screen.input == "/" {
        enter_command_mode(app, screen);
    }
}

pub(crate) async fn handle_terminal_events(
    app: &mut App,
    screen: &mut Screen,
) -> anyhow::Result<()> {
    if !event::poll(Duration::from_millis(50))? {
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
                if handle_key(app, screen, k.code, k.modifiers) {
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
