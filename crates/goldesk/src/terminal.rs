use std::path::PathBuf;

use gpui_kit::*;
use vt100::{Color, Screen};

use crate::{
    Chat, Goldesk,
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
                    Some(bg.unwrap_or(rgb(0x1c1c1c).into())),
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

    #[cfg(test)]
    pub fn rows(&self) -> u16 {
        self.size.0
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
        let screen = parser.screen();
        let content = display(screen, self.focus.is_focused(w));
        let scrolled = (!self.finished && screen.scrollback() > 0).then_some(screen.scrollback());
        drop(parser);
        let mut area = col()
            .id("terminal-screen")
            .w_full()
            .flex_1()
            .bg(rgb(0x1c1c1c))
            .text_color(rgb(0xdddddd))
            .border_1()
            .border_color(rgb(0x303030))
            .rounded(px(8.))
            .track_focus(&self.focus)
            .cursor_text()
            .px_3()
            .pt_1()
            .pb_2()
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
        if let Some(lines) = scrolled {
            area = area.child(
                div()
                    .id("terminal-scrollback")
                    .absolute()
                    .top_2()
                    .right_2()
                    .px_2()
                    .py(px(2.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(0x404040))
                    .bg(rgb(0x2b2b2b))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(0xb4b4b4))
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(0x363636)).text_color(rgb(0xe6e6e6)))
                    .child(format!("已上滚 {lines} 行 · 点击回到底部"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, w, cx| {
                            cx.stop_propagation();
                            let mut parser =
                                this.shell.display.lock().unwrap_or_else(|e| e.into_inner());
                            parser.screen_mut().set_scrollback(0);
                            w.focus(&this.focus, cx);
                            cx.notify();
                        }),
                    ),
            );
        }
        if let Some(note) = &self.notice {
            area = area.child(
                div()
                    .absolute()
                    .right_2()
                    .bottom_2()
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(rgb(0x484848))
                    .bg(rgb(0x2f2f2f))
                    .text_size(px(12.))
                    .line_height(px(16.))
                    .text_color(rgb(0xe4e4e4))
                    .shadow_sm()
                    .child(note.clone()),
            );
        }
        area
    }
}

impl Chat {
    pub(crate) fn toggle_terminal(&mut self, w: &mut Window, cx: &mut App) {
        self.show_terminal = !self.show_terminal;
        if self.show_terminal {
            if self.terminal.as_ref().is_none_or(|t| !t.read(cx).running()) {
                let path = self.handle.cwd().to_owned();
                self.terminal = Some(cx.new(|cx| Terminal::start(path, cx)));
            }
            if let Some(term) = &self.terminal {
                w.focus(&term.read(cx).focus.clone(), cx);
            }
        } else {
            self.input.update(cx, |s, cx| s.focus(w, cx));
        }
    }

    pub(crate) fn stop_terminal(&mut self, w: &mut Window, cx: &mut App) {
        if let Some(terminal) = self.terminal.take() {
            terminal.update(cx, |t, _| {
                let _worker = t.shell.stop();
                // 测试会立即删除临时工作区，Windows 必须先释放子进程的当前目录。
                #[cfg(test)]
                if let Some(worker) = _worker {
                    worker.join().unwrap();
                }
            });
        }
        self.show_terminal = false;
        self.input.update(cx, |s, cx| s.focus(w, cx));
    }
}

pub(crate) fn render_pane(
    desk: &Goldesk,
    w: &Window,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Option<Div> {
    let term = desk.chat().filter(|c| c.show_terminal)?.terminal.as_ref()?;
    let available = f32::from(w.viewport_size().width)
        - if desk.workspace.prefs.hide_sidebar {
            0.
        } else {
            252.
        };
    let cols = ((available - 52.) / 8.1).clamp(32., 330.) as u16;
    let height = crate::splitter::terminal_height(&desk.workspace.prefs, w);
    let rows = crate::splitter::terminal_rows(height);
    let terminal = term.read(cx);
    let resized = terminal.size != (rows, cols);
    let running = terminal.running();
    if resized {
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
            .child(crate::splitter::render_terminal_splitter(desk, cx))
            .child(
                col()
                    .id("terminal-pane")
                    .test_support()
                    .w_full()
                    .flex_shrink_0()
                    .h(height)
                    .border_color(p.line)
                    .child(
                        row()
                            .px_3()
                            .h(px(36.))
                            .gap_2()
                            .text_size(px(13.))
                            .child(
                                row()
                                    .gap_1()
                                    .child(icon("square-terminal", 15.).text_color(p.muted))
                                    .child(div().font_weight(FontWeight::MEDIUM).child("终端")),
                            )
                            .child(
                                row()
                                    .gap_1()
                                    .child(div().size(px(6.)).rounded_full().bg(if running {
                                        p.good
                                    } else {
                                        p.muted
                                    }))
                                    .child(div().text_color(p.muted).child(if cfg!(windows) {
                                        "PowerShell"
                                    } else {
                                        "Shell"
                                    })),
                            )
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
                                        this.ui.terminal_drag = None;
                                        if let Some(chat) = this.active_chat_mut() {
                                            chat.stop_terminal(w, cx);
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
                    .child(col().px_3().pb_3().child(term.clone())),
            ),
    )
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
