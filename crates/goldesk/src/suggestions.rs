//! 输入框内的项目文件和命令补全。只在用户确认后插入路径，文件正文由附件或核心读取。
mod add;
mod files;

use std::ops::Range;

use goldbot_core::tools::command::match_builtin;
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{
    Goldesk,
    composer::{
        Menu,
        commands::{command_rows, presentation},
    },
    style::*,
};
use add::Add;
pub use files::{FILE_LIMIT, project_files};

#[derive(Default)]
pub struct Suggestions {
    token: String,
    range: Range<usize>,
    scroll: ScrollHandle,
    selected: usize,
    rows: Vec<(String, String)>,
    file_updates: Option<async_channel::Sender<files::Update>>,
    _scan: Option<Task<()>>,
    searching: bool,
}

// 中文输入法可能产生全角符号，替换时保留原始 UTF-8 字节范围。
fn token(draft: &str, cursor: usize) -> Option<(Range<usize>, String)> {
    let before = draft.get(..cursor)?;
    if cursor == draft.len()
        && before.starts_with(['/', '$'])
        && !before.contains(char::is_whitespace)
    {
        return Some((0..cursor, before.to_owned()));
    }
    let (start, marker) = before.rmatch_indices(['@', '＠']).next()?;
    if before[..start].ends_with(|c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-' | '/' | '\\' | '@' | '＠')
    }) {
        return None;
    }
    let query = &before[start + marker.len()..];
    let query = if let Some(quoted) = query.strip_prefix('"') {
        if quoted.contains(['"', '\n', '\r']) {
            return None;
        }
        quoted
    } else {
        if query.contains(char::is_whitespace) {
            return None;
        }
        query
    };
    Some((start..cursor, format!("@{query}")))
}

impl Suggestions {
    pub fn adding(&self) -> bool {
        self.token == "@" && self.file_updates.is_none()
    }

    fn count(&self) -> usize {
        if self.adding() {
            Add::ALL.len()
        } else {
            self.rows.len()
        }
    }

    pub fn skills(&self) -> bool {
        self.token.starts_with('$')
    }

    pub fn has_choices(&self) -> bool {
        self.count() > 0
    }
}

impl Goldesk {
    pub fn suggest(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        let input = chat.input.read(cx);
        let draft = input.value();
        let Some((range, word)) = token(&draft, input.cursor())
            .filter(|_| input.selected_range().is_empty() && !input.is_composing())
            .filter(|(_, word)| chat.history.started.is_none() || !word.starts_with(['/', '$']))
        else {
            if matches!(self.menu, Some(Menu::Files | Menu::Commands)) {
                self.menu = None;
                self.suggestions = Suggestions::default();
            }
            return;
        };
        if word.starts_with(['/', '$']) {
            let mut snapshot = chat.handle.snapshot();
            // 核心只展开没有附件、没有待答问题的单条文本。
            if chat.attaching || !chat.files.is_empty() || snapshot.pending_question.is_some() {
                snapshot.commands.clear();
            }
            let rows = command_rows(snapshot, &word);
            self.menu = (!rows.is_empty()).then_some(Menu::Commands);
            self.suggestions = Suggestions {
                token: word,
                range,
                rows,
                ..Default::default()
            };
            return;
        }
        if word == "@"
            && (self.menu != Some(Menu::Files)
                || self.suggestions.token != "@"
                || self.suggestions.file_updates.is_none())
        {
            self.menu = Some(Menu::Files);
            self.suggestions = Suggestions {
                token: word,
                range,
                ..Default::default()
            };
            return;
        }
        self.search_paths(range, word, cx);
    }

    fn search_paths(&mut self, range: Range<usize>, word: String, cx: &mut Context<Self>) {
        if self.menu != Some(Menu::Files) || self.suggestions.file_updates.is_none() {
            let Some(chat) = self.chat() else { return };
            let cwd = chat.handle.cwd().to_owned();
            let extra = chat.handle.snapshot().additional_directories;
            let (send, changes) = async_channel::unbounded();
            let worker = send.clone();
            let walk = cx.background_spawn(async move { files::scan(&cwd, &extra, worker) });
            let scan = cx.spawn(async move |this, cx| {
                let _walk = walk;
                let mut index = files::Index::default();
                while let Ok(first) = changes.recv().await {
                    let mut updates = vec![first];
                    while let Ok(update) = changes.try_recv() {
                        updates.push(update);
                    }
                    index = cx
                        .background_spawn(async move {
                            index.update(updates);
                            index
                        })
                        .await;
                    let _ = this.update(cx, |desk, cx| {
                        let choices = &mut desk.suggestions;
                        if desk.menu != Some(Menu::Files) || choices.token != index.token {
                            return;
                        }
                        let rows = index.rows();
                        let searching = !index.done;
                        if choices.rows == rows && choices.searching == searching {
                            return;
                        }
                        if choices.selected > 0 {
                            choices.selected = choices
                                .rows
                                .get(choices.selected)
                                .and_then(|selected| rows.iter().position(|row| row == selected))
                                .unwrap_or_default();
                            choices.scroll.scroll_to_item(choices.selected);
                        }
                        choices.rows = rows;
                        choices.searching = searching;
                        cx.notify();
                    });
                }
            });
            self.suggestions = Suggestions {
                file_updates: Some(send),
                _scan: Some(scan),
                ..Default::default()
            };
            self.menu = Some(Menu::Files);
        }
        self.suggestions.token = word;
        self.suggestions.range = range;
        self.suggestions.scroll.scroll_to_item(0);
        self.suggestions.selected = 0;
        let choices = &mut self.suggestions;
        choices.rows.clear();
        choices.searching = true;
        if let Some(send) = &choices.file_updates {
            let _ = send.try_send(files::Update::Query(choices.token.clone()));
        }
    }

    pub fn accept_suggestion(
        &mut self,
        index: Option<usize>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.choose_suggestion(index, true, w, cx);
    }

    fn choose_suggestion(
        &mut self,
        index: Option<usize>,
        execute: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.menu, Some(Menu::Files | Menu::Commands)) {
            return;
        }
        let Some(chat) = self.chat() else { return };
        let input = chat.input.clone();
        let state = input.read(cx);
        let draft = state.value();
        let choices = &self.suggestions;
        if state.is_composing()
            || !state.selected_range().is_empty()
            || token(&draft, state.cursor())
                .is_none_or(|(range, word)| range != choices.range || word != choices.token)
        {
            self.menu = None;
            self.suggestions = Suggestions::default();
            cx.notify();
            return;
        }
        let index = index.unwrap_or(choices.selected);
        if choices.adding() {
            if let Some(action) = Add::ALL.get(index) {
                self.choose_add(*action, w, cx);
            }
            return;
        }
        let Some((_, insert)) = choices.rows.get(index) else {
            return;
        };
        if execute && let Some(action) = match_builtin(insert) {
            self.run_builtin(action, w, cx);
            return;
        }
        let insert = insert.clone();
        let mut range = choices.range.clone();
        if draft[range.end..].starts_with(' ') {
            range.end += 1;
        }
        self.menu = None;
        self.suggestions = Suggestions::default();
        input.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace(insert, w, cx);
            state.focus(w, cx);
        });
        cx.notify();
    }

    pub fn composer_field(&self, cx: &mut Context<Self>) -> Div {
        use gpui_kit::base::input::{Enter, Escape, IndentInline, MoveDown, MoveUp};
        let field = div()
            .px_1()
            .text_size(px(self.prefs.font()))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, w, cx| {
                let key = &event.keystroke;
                let m = key.modifiers;
                if key.key == "u" && (m.control || m.platform) && !m.alt && !m.shift {
                    this.file_shortcut(w, cx);
                    w.prevent_default();
                    cx.stop_propagation();
                }
            }));
        if self.menu.is_some_and(Menu::picker) {
            return field
                .capture_action(cx.listener(|this, _: &MoveUp, w, cx| this.picker_key("up", w, cx)))
                .capture_action(
                    cx.listener(|this, _: &MoveDown, w, cx| this.picker_key("down", w, cx)),
                )
                .capture_action(
                    cx.listener(|this, _: &Escape, w, cx| this.picker_key("escape", w, cx)),
                )
                .capture_action(cx.listener(|this, ev: &Enter, w, cx| {
                    if !ev.shift {
                        this.picker_key("enter", w, cx)
                    }
                }));
        }
        if !matches!(self.menu, Some(Menu::Files | Menu::Commands)) {
            return field;
        }
        field
            .capture_action(cx.listener(|this, _: &MoveUp, w, cx| this.suggestion_key("up", w, cx)))
            .capture_action(
                cx.listener(|this, _: &MoveDown, w, cx| this.suggestion_key("down", w, cx)),
            )
            .capture_action(
                cx.listener(|this, _: &Escape, w, cx| this.suggestion_key("escape", w, cx)),
            )
            .capture_action(
                cx.listener(|this, _: &IndentInline, w, cx| this.suggestion_key("tab", w, cx)),
            )
            .capture_action(cx.listener(|this, ev: &Enter, w, cx| {
                if !ev.secondary && !ev.shift {
                    this.suggestion_key("enter", w, cx)
                }
            }))
    }

    fn suggestion_key(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.menu, Some(Menu::Files | Menu::Commands)) {
            return;
        }
        if self
            .chat()
            .is_none_or(|chat| chat.input.read(cx).is_composing())
        {
            return;
        }
        let choices = &mut self.suggestions;
        let n = choices.count();
        match key {
            "escape" => {
                self.menu = None;
                self.suggestions = Suggestions::default();
            }
            "up" | "down" if n > 0 => {
                let offset = if key == "up" { n - 1 } else { 1 };
                choices.selected = (choices.selected + offset) % n;
                choices.scroll.scroll_to_item(choices.selected);
            }
            "tab" | "enter" if n > 0 => self.choose_suggestion(None, key == "enter", w, cx),
            _ => return,
        }
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub fn suggestion_list(
        &self,
        mut items: Stateful<Div>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let c = &self.suggestions;
        if c.adding() {
            return self.add_list(items, p, cx);
        }
        if !c.has_choices() {
            return items.child(div().p_2().text_color(p.muted).child(if c.searching {
                "正在查找项目文件和文件夹…"
            } else {
                "没有匹配的文件或文件夹"
            }));
        }
        items = items.track_scroll(&c.scroll);
        for (index, (name, insert)) in c.rows.iter().enumerate() {
            let target = insert.clone();
            let action = match_builtin(insert);
            let (glyph, title, detail) = if self.menu == Some(Menu::Files) {
                let path = name.trim_end_matches('/');
                let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
                (
                    if name.ends_with('/') {
                        "folder"
                    } else {
                        "file-text"
                    },
                    file,
                    dir,
                )
            } else if let Some(action) = action {
                let (glyph, title) = presentation(action);
                (
                    glyph,
                    title,
                    name.strip_prefix(title).unwrap_or(name).trim_start(),
                )
            } else {
                (
                    if c.skills() { "blocks" } else { "command" },
                    insert.trim(),
                    name.as_str(),
                )
            };
            items = items.child(
                control(("suggestion", index), p)
                    .w_full()
                    .h(px(31.))
                    .when(c.selected == index, |el| el.bg(p.selected))
                    .child(icon(glyph, 15.).text_color(p.muted))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(title.to_owned()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_color(p.muted)
                            .child(detail.to_owned()),
                    )
                    .when(action.is_some(), |el| {
                        el.child(
                            div()
                                .text_color(p.muted)
                                .text_xs()
                                .child(insert.trim().to_owned()),
                        )
                    })
                    .when(self.menu == Some(Menu::Files), |el| {
                        let path = name.clone();
                        el.tooltip(move |w, cx| Tooltip::new(path.clone()).build(w, cx))
                    })
                    .when(c.selected == index, |el| {
                        el.child(
                            div()
                                .text_color(p.muted)
                                .text_xs()
                                .child(if action.is_some() { "Enter" } else { "Tab" }),
                        )
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        // 扫描仍在更新排序，按用户看到的路径选择，不能套用旧行号。
                        if let Some(current) = this
                            .suggestions
                            .rows
                            .iter()
                            .position(|(_, value)| *value == target)
                        {
                            this.accept_suggestion(Some(current), w, cx)
                        }
                    }))
                    .test_support(),
            );
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::token;

    #[test]
    fn mentions_do_not_capture_email_or_paths() {
        let end = |s: &str| token(s, s.len()).map(|(_, word)| word);
        for s in [
            "name@example.org",
            "测试 /project",
            "src/@scope",
            "查看 @a ",
            "查看 $abc",
            "@\"a b\" ",
        ] {
            assert_eq!(end(s), None, "{s}");
        }
        for (s, word) in [
            ("比较 @src/文", "@src/文"),
            ("查看@文件", "@文件"),
            ("查看：＠文件", "@文件"),
            ("@\"带 空格", "@带 空格"),
            ("/model", "/model"),
            ("$skill", "$skill"),
        ] {
            assert_eq!(end(s).as_deref(), Some(word), "{s}");
        }
        assert_eq!(
            token("看＠图 说明", "看＠图".len()),
            Some(("看".len().."看＠图".len(), "@图".into()))
        );
        assert_eq!(token("/clear 请保留这段", 6), None);
    }
}
