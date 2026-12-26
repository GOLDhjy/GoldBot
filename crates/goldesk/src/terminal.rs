use std::path::PathBuf;

use gpui_kit::*;
use vt100::{Color, Screen};

use crate::{
    Goldesk,
    pty::{Event, Shell},
    style::*,
};

fn color(value: Color) -> Option<Hsla> {
    let rgb24 = match value {
        Color::Default => return None,
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        Color::Idx(i @ 0..=15) => [
            0x1d1f21, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xabb2bf,
            0x767676, 0xff8d99, 0xb4e393, 0xffdf99, 0x8ac7ff, 0xdf9aff, 0x94dae2, 0xffffff,
        ][i as usize],
        Color::Idx(i @ 16..=231) => {
            let v = i - 16;
            let scale = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
            u32::from_be_bytes([0, scale(v / 36), scale((v / 6) % 6), scale(v % 6)])
        }
        Color::Idx(i) => (8 + (i as u32 - 232) * 10) * 0x10101,
    };
    Some(rgb(rgb24).into())
}

fn display(screen: &Screen, focused: bool) -> StyledText {
    let (rows, cols) = screen.size();
    let show_cursor = screen.scrollback() == 0 && !screen.hide_cursor();
    let mut content = String::new();
    let mut ranges: Vec<(std::ops::Range<usize>, HighlightStyle)> = vec![];
    for row in 0..rows {
        if row != 0 {
            content.push('\n');
        }
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let start = content.len();
            if cell.contents().is_empty() {
                content.push(' ')
            } else {
                content.push_str(cell.contents())
            }
            let mut fg = color(cell.fgcolor());
            let mut bg = color(cell.bgcolor());
            if cell.inverse() {
                (fg, bg) = (
                    Some(bg.unwrap_or(rgb(0x181818).into())),
                    Some(fg.unwrap_or(rgb(0xd0d0d0).into())),
                );
            }
            if show_cursor && screen.cursor_position() == (row, col) {
                fg = Some(rgb(0x181818).into());
                bg = Some(rgb(if focused { 0xf0f0f0 } else { 0x858585 }).into());
            }
            let hl = HighlightStyle {
                color: fg,
                background_color: bg,
                font_weight: cell.bold().then_some(FontWeight::BOLD),
                ..Default::default()
            };
            if hl != HighlightStyle::default() {
                if let Some((range, previous)) = ranges.last_mut()
                    && *previous == hl
                    && range.end == start
                {
                    range.end = content.len();
                } else {
                    ranges.push((start..content.len(), hl));
                }
            }
        }
    }
    StyledText::new(content).with_highlights(ranges)
}

fn encode(key: &Keystroke, application: bool) -> Option<Vec<u8>> {
    let mods = key.modifiers;
    if mods.platform {
        return None;
    }
    if mods.control && key.key.len() == 1 {
        let b = key.key.as_bytes()[0].to_ascii_uppercase();
        if (b'@'..=b'_').contains(&b) {
            return Some(vec![b & 31]);
        }
    }
    let text = match key.key.as_str() {
        "enter" | "return" => "\r",
        "space" => " ",
        "backspace" => "\x7f",
        "escape" => "\x1b",
        "tab" if mods.shift => "\x1b[Z",
        "tab" => "\t",
        "delete" => "\x1b[3~",
        "up" if application => "\x1bOA",
        "down" if application => "\x1bOB",
        "right" if application => "\x1bOC",
        "left" if application => "\x1bOD",
        "up" => "\x1b[A",
        "down" => "\x1b[B",
        "right" => "\x1b[C",
        "left" => "\x1b[D",
        "home" => "\x1b[H",
        "end" => "\x1b[F",
        "pageup" => "\x1b[5~",
        "pagedown" => "\x1b[6~",
        _ => key
            .key_char
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| (key.key.chars().count() == 1).then_some(key.key.as_str()))?,
    };
    let mut bytes = vec![];
    if mods.alt {
        bytes.push(0x1b);
    }
    bytes.extend_from_slice(text.as_bytes());
    Some(bytes)
}

pub struct Terminal {
    shell: Shell,
    focus: FocusHandle,
    size: (u16, u16),
    notice: Option<String>,
    finished: bool,
}

impl Terminal {
    pub fn running(&self) -> bool {
        !self.finished
    }

    fn start(cwd: PathBuf, cx: &mut Context<Self>) -> Self {
        let shell = Shell::start(cwd);
        let events = shell.events.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this
                    .update(cx, |term, cx| {
                        if let Event::Finished(code) = event {
                            term.finished = true;
                            term.notice = Some(
                                code.map(|c| format!("终端已退出 · {c}"))
                                    .unwrap_or_else(|| "终端不可用，请检查系统 Shell".into()),
                            );
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.on_app_quit(|this, cx| {
            let thread = this.shell.stop();
            cx.background_spawn(async move {
                if let Some(handle) = thread {
                    let _ = handle.join();
                }
            })
        })
        .detach();
        Self {
            shell,
            focus: cx.focus_handle(),
            size: (12, 100),
            notice: None,
            finished: false,
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if (key.modifiers.control || key.modifiers.platform) && key.key == "`" {
            return;
        }
        cx.stop_propagation();
        if self.finished {
            return;
        }
        let mut parser = self.shell.display.lock().unwrap_or_else(|e| e.into_inner());
        parser.screen_mut().set_scrollback(0);
        let data = if (key.modifiers.platform || key.modifiers.control && key.modifiers.shift)
            && key.key == "v"
        {
            let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
                return;
            };
            if text.len() > 32 * 1024 || text.chars().any(char::is_control) {
                self.notice = Some("仅支持粘贴不含换行和控制字符的单行文本".into());
                cx.notify();
                return;
            }
            Some(text.into_bytes())
        } else {
            encode(key, parser.screen().application_cursor())
        };
        drop(parser);
        if let Some(input) = data {
            self.notice = (!self.shell.send(input)).then(|| "终端输入过快或已关闭".to_owned());
            cx.notify();
        }
    }
}

impl Render for Terminal {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let parser = self.shell.display.lock().unwrap_or_else(|e| e.into_inner());
        let content = display(parser.screen(), self.focus.is_focused(w));
        drop(parser);
        let mut area = col()
            .id("terminal-screen")
            .w_full()
            .flex_1()
            .bg(rgb(0x181818))
            .text_color(rgb(0xdddddd))
            .track_focus(&self.focus)
            .cursor_text()
            .px_3()
            .py_1()
            .overflow_hidden()
            .font_family(mono())
            .text_size(px(13.))
            .line_height(px(18.))
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    w.focus(&this.focus, cx);
                    cx.notify();
                }),
            )
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                let delta = f32::from(ev.delta.pixel_delta(px(18.)).y);
                let mut parser = this.shell.display.lock().unwrap_or_else(|e| e.into_inner());
                let screen = parser.screen_mut();
                let pos = screen
                    .scrollback()
                    .saturating_add_signed((delta / 9.).round() as isize);
                screen.set_scrollback(pos);
                cx.stop_propagation();
                cx.notify();
            }))
            .child(div().whitespace_nowrap().child(content));
        if let Some(note) = &self.notice {
            area = area.child(
                div()
                    .absolute()
                    .right_2()
                    .bottom_1()
                    .px_2()
                    .bg(rgb(0x383838))
                    .child(note.clone()),
            );
        }
        area
    }
}

impl Goldesk {
    pub fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        chat.show_terminal = !chat.show_terminal;
        if chat.show_terminal {
            if chat.terminal.as_ref().is_none_or(|t| !t.read(cx).running()) {
                let path = chat.handle.cwd().to_owned();
                chat.terminal = Some(cx.new(|cx| Terminal::start(path, cx)));
            }
            if let Some(term) = &chat.terminal {
                w.focus(&term.read(cx).focus.clone(), cx);
            }
        } else {
            chat.input.update(cx, |s, cx| s.focus(w, cx));
        }
        cx.notify();
    }

    pub fn terminal_area(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let term = self.chat().filter(|c| c.show_terminal)?.terminal.as_ref()?;
        let available =
            f32::from(w.viewport_size().width) - if self.prefs.hide_sidebar { 0. } else { 252. };
        let cols = ((available - 28.) / 8.1).clamp(32., 330.) as u16;
        let rows = ((f32::from(w.viewport_size().height) - 400.) / 24.).clamp(5., 12.) as u16;
        let terminal = term.read(cx);
        if terminal.size != (rows, cols) {
            term.update(cx, |terminal, _| {
                terminal.size = (rows, cols);
                terminal.shell.resize(rows, cols);
            });
        }
        let term_copy = term.clone();
        Some(
            col()
                .w_full()
                .flex_shrink_0()
                .h(px(18. * rows as f32 + 48.))
                .border_t_1()
                .border_color(p.line)
                .child(
                    row()
                        .px_3()
                        .h(px(36.))
                        .gap_2()
                        .text_size(px(13.))
                        .child(icon("square-terminal", 15.))
                        .child("终端")
                        .child(div().text_color(p.muted).child(if cfg!(windows) {
                            "PowerShell"
                        } else {
                            "Shell"
                        }))
                        .child(div().flex_1())
                        .child(button("copy-terminal", "copy", "复制当前屏幕", p).on_click(
                            move |_, _, cx| {
                                let text = term_copy
                                    .read(cx)
                                    .shell
                                    .display
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .screen()
                                    .contents();
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            },
                        ))
                        .child(
                            button("stop-terminal", "trash", "结束终端进程", p).on_click(
                                cx.listener(|this, _, w, cx| {
                                    if let Some(chat) =
                                        this.active.as_ref().and_then(|id| this.chats.get_mut(id))
                                    {
                                        if let Some(terminal) = chat.terminal.take() {
                                            terminal.update(cx, |t, _| {
                                                t.shell.stop();
                                            });
                                        }
                                        chat.show_terminal = false;
                                        chat.input.update(cx, |s, cx| s.focus(w, cx));
                                    }
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            button("hide-terminal", "chevron-down", "隐藏终端", p).on_click(
                                cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx)),
                            ),
                        ),
                )
                .child(term.clone()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::encode;
    use gpui_kit::Keystroke;
    #[test]
    fn shell_keys() {
        for (key, bytes) in [("ctrl-c", "\x03"), ("left", "\x1b[D"), ("enter", "\r")] {
            assert_eq!(
                encode(&Keystroke::parse(key).unwrap(), false).unwrap(),
                bytes.as_bytes()
            );
        }
    }
}
