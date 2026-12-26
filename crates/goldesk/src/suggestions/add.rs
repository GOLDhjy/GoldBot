//! 单独输入 @ 时先显示可用入口，继续键入路径则直接搜索项目。
use gpui_kit::{prelude::FluentBuilder, *};

use super::token;
use crate::{Goldesk, settings::Page, style::*};

#[derive(Clone, Copy)]
pub(super) enum Add {
    Paths,
    Attachment,
    Servers,
    Skills,
}

impl Add {
    pub(super) const ALL: [Self; 4] = [Self::Paths, Self::Attachment, Self::Servers, Self::Skills];
}

impl Goldesk {
    pub(super) fn add_list(
        &self,
        mut items: Stateful<Div>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        for (index, action) in Add::ALL.into_iter().enumerate() {
            if matches!(action, Add::Servers) {
                items = items.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(p.muted)
                        .child("插件"),
                );
            }
            let (glyph, label, detail) = match action {
                Add::Paths => ("paperclip", "文件和文件夹", "继续输入名称搜索项目"),
                Add::Attachment => ("image", "图片或文本附件", "从本机选择文件"),
                Add::Servers => ("plug", "MCP 服务", "查看和管理连接"),
                Add::Skills => ("blocks", "技能", "浏览技能库"),
            };
            items =
                items.child(
                    control(("suggestion", index), p)
                        .w_full()
                        .when(self.suggestions.selected == index, |el| el.bg(p.selected))
                        .child(icon(glyph, 15.).text_color(p.muted))
                        .child(div().font_weight(FontWeight::MEDIUM).child(label))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(p.muted)
                                .child(detail),
                        )
                        .when(matches!(action, Add::Paths), |el| {
                            el.child(div().rounded_full().px_2().bg(p.hover).text_xs().child(
                                if cfg!(target_os = "macos") {
                                    "⌘U"
                                } else {
                                    "Ctrl+U"
                                },
                            ))
                        })
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.accept_suggestion(Some(index), w, cx)
                        }))
                        .test_support(),
                );
        }
        items
    }

    pub(super) fn choose_add(&mut self, action: Add, w: &mut Window, cx: &mut Context<Self>) {
        let range = self.suggestions.range.clone();
        if matches!(action, Add::Paths) {
            self.search_paths(range, "@".into(), cx);
            cx.notify();
            return;
        }
        let Some(chat) = self.chat() else { return };
        chat.input.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
            state.replace("", w, cx);
        });
        self.menu = None;
        self.suggestions = Default::default();
        match action {
            Add::Attachment => self.pick_files(cx),
            Add::Servers => self.show_settings(Page::Servers, w, cx),
            Add::Skills => self.show_settings(Page::Skills, w, cx),
            Add::Paths => unreachable!(),
        }
        cx.notify();
    }

    pub(super) fn file_shortcut(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        let input = chat.input.clone();
        let state = input.read(cx);
        if state.is_composing() || !state.selected_range().is_empty() {
            return;
        }
        let draft = state.value();
        if let Some((range, word)) = token(&draft, state.cursor())
            && word.starts_with('@')
        {
            self.search_paths(range, word, cx);
        } else {
            let pos = state.selected_range().start;
            let marker = if pos == 0 || draft[..pos].ends_with(char::is_whitespace) {
                "@"
            } else {
                " @"
            };
            input.update(cx, |state, cx| state.replace(marker, w, cx));
            let state = input.read(cx);
            if let Some((range, word)) = token(&state.value(), state.cursor())
                && word == "@"
            {
                self.search_paths(range, word, cx);
            }
        }
        cx.notify();
    }
}
