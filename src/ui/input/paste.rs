//! 粘贴内容识别。
//!
//! Windows 下 crossterm 走原生控制台 API（`ReadConsoleInput`），永远不会产生 `Event::Paste`
//! （crossterm-rs/crossterm#737），粘贴内容会以一连串普通按键事件到达，换行变成 Enter，
//! 多行文本因此被逐行提交。这里把同一批次里“像粘贴”的按键串拼回文本，转成 `Paste` 事件，
//! 交给 `handle_paste` 走占位符逻辑。

use std::{
    fs::OpenOptions,
    io::Write,
    path::PathBuf,
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use crossterm::event::{Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// 同一批事件里可输入按键达到该数量即视为粘贴：手打不可能在一个事件周期内产生这么多按键。
const PASTE_BURST_MIN_KEYS: usize = 16;

/// 设置 `GOLDBOT_DEBUG_KEYS=<文件路径>` 时，把每批原始事件追加写入该文件，用于排查粘贴识别问题。
pub(super) fn log_raw_events(events: &[CEvent]) {
    static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let path = LOG_PATH.get_or_init(|| std::env::var_os("GOLDBOT_DEBUG_KEYS").map(PathBuf::from));
    let Some(path) = path else {
        return;
    };
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = writeln!(file, "--- batch at {ts}ms: {} events ---", events.len());
    for ev in events {
        let _ = writeln!(file, "{ev:?}");
    }
}

/// 把一批事件里疑似粘贴的按键串合并为 `Paste` 事件，其余事件原样保留。
pub(super) fn coalesce_pasted_keys(events: Vec<CEvent>) -> Vec<CEvent> {
    let mut out = Vec::with_capacity(events.len());
    let mut run: Vec<CEvent> = Vec::new();
    for ev in events {
        let in_run = matches!(&ev, CEvent::Key(k)
            if k.kind == KeyEventKind::Release || paste_char(k).is_some());
        if in_run {
            run.push(ev);
        } else {
            flush_run(&mut run, &mut out);
            out.push(ev);
        }
    }
    flush_run(&mut run, &mut out);
    out
}

fn flush_run(run: &mut Vec<CEvent>, out: &mut Vec<CEvent>) {
    match run_to_paste_text(run) {
        Some(text) => {
            out.push(CEvent::Paste(text));
            run.clear();
        }
        None => out.append(run),
    }
}

fn run_to_paste_text(run: &[CEvent]) -> Option<String> {
    let keys: Vec<KeyEvent> = run
        .iter()
        .filter_map(|ev| match ev {
            CEvent::Key(k) if k.kind != KeyEventKind::Release => Some(*k),
            _ => None,
        })
        .collect();
    if !looks_like_paste(&keys) {
        return None;
    }
    let mut text = String::new();
    for k in &keys {
        text.push(paste_char(k)?);
    }
    // 长命令和最后一次 Enter 可能在同一帧到达。仅放行完整内置命令，保留多行粘贴保护。
    if let Some(name) = text.strip_prefix('/').and_then(|s| s.strip_suffix('\r'))
        && goldbot_core::tools::command::is_builtin(name)
    {
        return None;
    }
    // 终端可能把一个 `\r\n` 拆成 CR、LF 两个按键送来，按 CRLF 规则归一化成一个换行。
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn looks_like_paste(keys: &[KeyEvent]) -> bool {
    if keys.len() >= PASTE_BURST_MIN_KEYS {
        return true;
    }
    // 换行后面还有别的按键：这个换行只能来自粘贴文本，而不是用户按下 Enter 提交。
    let mut after_newline = false;
    for k in keys {
        if paste_char(k).is_some_and(|c| c == '\r' || c == '\n') {
            after_newline = true;
        } else if after_newline {
            return true;
        }
    }
    false
}

/// 按键作为粘贴文本时对应的字符；不是可输入的文本按键则返回 None。
/// 终端对换行的编码不统一：CR 一般是普通 Enter，LF 可能是 Ctrl+J，也可能是带 Ctrl 修饰的
/// Enter（crossterm#962），这里分别映射成 '\r' 和 '\n'，最后再统一归一化。
fn paste_char(k: &KeyEvent) -> Option<char> {
    let m = k.modifiers;
    match k.code {
        // Ctrl/Alt 组合是功能键而不是文本，只接受无修饰或 Shift 的字符键。
        KeyCode::Char(c) if !c.is_control() && (m.is_empty() || m == KeyModifiers::SHIFT) => {
            Some(c)
        }
        KeyCode::Enter if m.is_empty() => Some('\r'),
        KeyCode::Enter if m == KeyModifiers::CONTROL => Some('\n'),
        KeyCode::Tab if m.is_empty() => Some('\t'),
        KeyCode::Char('j') if m == KeyModifiers::CONTROL => Some('\n'),
        KeyCode::Char('m') if m == KeyModifiers::CONTROL => Some('\r'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> CEvent {
        CEvent::Key(KeyEvent::new(code, modifiers))
    }

    fn ch(c: char) -> CEvent {
        press(KeyCode::Char(c), KeyModifiers::empty())
    }

    fn ctrl(c: char) -> CEvent {
        press(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn enter() -> CEvent {
        press(KeyCode::Enter, KeyModifiers::empty())
    }

    fn release(code: KeyCode) -> CEvent {
        CEvent::Key(KeyEvent::new_with_kind(
            code,
            KeyModifiers::empty(),
            KeyEventKind::Release,
        ))
    }

    fn only_paste(events: &[CEvent]) -> Option<&str> {
        match events {
            [CEvent::Paste(text)] => Some(text),
            _ => None,
        }
    }

    #[test]
    fn multi_line_burst_merges_into_single_paste() {
        let events = vec![ch('a'), enter(), ch('b'), enter(), ch('c')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb\nc"));
    }

    #[test]
    fn crlf_sent_as_enter_and_ctrl_j_becomes_one_newline() {
        let events = vec![
            ch('a'),
            enter(),
            ctrl('j'),
            ch('b'),
            enter(),
            ctrl('j'),
            ch('c'),
        ];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb\nc"));
    }

    #[test]
    fn lf_sent_as_ctrl_j_is_newline() {
        let events = vec![ch('a'), ctrl('j'), ch('b')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb"));
    }

    #[test]
    fn blank_lines_survive_crlf_normalization() {
        let events = vec![ch('a'), enter(), ctrl('j'), enter(), ctrl('j'), ch('b')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\n\nb"));
    }

    #[test]
    fn ctrl_m_counts_as_newline() {
        let events = vec![ch('a'), ctrl('m'), ch('b')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb"));
    }

    #[test]
    fn leading_newline_burst_is_paste() {
        let events = vec![enter(), ch('a'), ch('b')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("\nab"));
    }

    #[test]
    fn normal_typing_is_untouched() {
        let events = vec![ch('h'), ch('i'), enter()];
        let out = coalesce_pasted_keys(events);
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[2], CEvent::Key(k) if k.code == KeyCode::Enter));
    }

    #[test]
    fn fast_session_commands_keep_enter_but_multiline_input_stays_a_paste() {
        let mut keys: Vec<_> = "/delete-session".chars().map(ch).collect();
        keys.push(enter());
        let out = coalesce_pasted_keys(keys.clone());
        assert!(matches!(out.last(), Some(CEvent::Key(k)) if k.code == KeyCode::Enter));
        keys.extend([ch('x'), enter()]);
        assert_eq!(
            only_paste(&coalesce_pasted_keys(keys)),
            Some("/delete-session\nx\n")
        );
    }

    #[test]
    fn long_single_line_burst_is_paste() {
        let text = "0123456789abcdefgh";
        let events: Vec<CEvent> = text.chars().map(ch).collect();
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some(text));
    }

    #[test]
    fn release_events_do_not_break_paste_run() {
        let events = vec![
            ch('a'),
            release(KeyCode::Char('a')),
            enter(),
            release(KeyCode::Enter),
            ch('b'),
        ];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb"));
    }

    #[test]
    fn non_text_key_splits_run() {
        let events = vec![
            ch('a'),
            press(KeyCode::Esc, KeyModifiers::empty()),
            ch('b'),
            enter(),
            ch('c'),
        ];
        let out = coalesce_pasted_keys(events);
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], CEvent::Key(k) if k.code == KeyCode::Char('a')));
        assert!(matches!(&out[1], CEvent::Key(k) if k.code == KeyCode::Esc));
        assert!(matches!(&out[2], CEvent::Paste(text) if text == "b\nc"));
    }

    #[test]
    fn ctrl_enter_inside_burst_counts_as_newline() {
        let events = vec![
            ch('a'),
            press(KeyCode::Enter, KeyModifiers::CONTROL),
            ch('b'),
        ];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("a\nb"));
    }

    #[test]
    fn ctrl_shortcut_is_not_paste_text() {
        // Ctrl+V 读剪贴板等功能键不能被当成粘贴内容吞掉。
        let events = vec![ch('a'), ctrl('v'), ch('b'), enter(), ch('c')];
        let out = coalesce_pasted_keys(events);
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[1], CEvent::Key(k) if k.code == KeyCode::Char('v')));
        assert!(matches!(&out[2], CEvent::Paste(text) if text == "b\nc"));
    }

    #[test]
    fn lone_release_event_passes_through() {
        let events = vec![release(KeyCode::Char('a'))];
        let out = coalesce_pasted_keys(events);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], CEvent::Key(k) if k.kind == KeyEventKind::Release));
    }

    #[test]
    fn shift_and_tab_are_kept_as_text() {
        let events = vec![
            press(KeyCode::Char('A'), KeyModifiers::SHIFT),
            press(KeyCode::Tab, KeyModifiers::empty()),
            enter(),
            ch('b'),
        ];
        let out = coalesce_pasted_keys(events);
        assert_eq!(only_paste(&out), Some("A\t\nb"));
    }
}
