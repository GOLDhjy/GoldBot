//! 加号只在预览与活动会话之间传递本地事件。引用作为一次可撤销的输入插入。
mod hunk;

use std::{cell::Cell, sync::Arc};

use goldbot_core::git::Preview;
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use super::{COMPACT_WIDTH, Detail, Review};
use crate::{Goldesk, splitter, style::*, summary::Tab};

const PAGE_LINES: usize = 600;

pub(super) struct Diff {
    pub(super) preview: Arc<Preview>,
    hunks: Vec<hunk::Hunk>,
    limit: usize,
}

impl Diff {
    pub(super) fn new(preview: Preview) -> Self {
        Self {
            hunks: hunk::parse(&preview.file, &preview.diff),
            preview: Arc::new(preview),
            limit: PAGE_LINES,
        }
    }
}

pub(super) struct Comment {
    preview: Arc<Preview>,
    index: usize,
}

impl EventEmitter<Comment> for Review {}

impl Goldesk {
    pub(super) fn comment_on_diff(
        &mut self,
        review: &Entity<Review>,
        comment: &Comment,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = review.read(cx);
        let Some(Detail::Diff(diff)) = &panel.detail else {
            return;
        };
        let compact = splitter::work_width(&self.workspace.prefs, w) < COMPACT_WIDTH;
        let Some(chat) = self.chat() else { return };
        // 不能用路径或行号判断预览身份，刷新后同一文件可能已有另一份差异。
        if self.workspace.loading
            || panel.busy
            || panel.confirm.is_some()
            || !Arc::ptr_eq(&diff.preview, &comment.preview)
            || chat.review.as_ref() != Some(review)
            || !chat.show_review
            || chat.summary.tab != Tab::Review
            || self.git_writing(chat.handle.cwd())
        {
            return;
        }
        if chat.input.read(cx).is_composing() {
            self.ui.notice = Some("请先完成输入法选字，再引用变更。".into());
            cx.notify();
            return;
        }
        let quote = diff.hunks[comment.index].quote(&diff.preview.file, &diff.preview.diff);
        self.ui.dismiss_menu();
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        chat.recall = None;
        if compact {
            chat.show_review = false;
        }
        chat.input.update(cx, |input, cx| {
            let end = input.value().len();
            let text = if end == 0 {
                quote
            } else {
                format!("\n\n{quote}")
            };
            input.set_selected_range(end..end, cx);
            input.insert(text, w, cx);
            input.focus(w, cx);
        });
        if compact {
            self.sync_activity(w, cx);
        }
        cx.notify();
    }
}

impl Review {
    pub(super) fn diff_body(
        &self,
        body: Stateful<Div>,
        diff: &Diff,
        p: Palette,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let text = &diff.preview.diff;
        if text.is_empty() {
            return body.child(div().p_3().child("没有可显示的文本差异"));
        }
        let mut body = body
            .font_family(mono())
            .text_size(px(12.))
            .line_height(px(19.));
        let mut hunks = diff.hunks.iter().enumerate().peekable();
        for (i, line) in text.lines().enumerate() {
            if i == diff.limit {
                let focus = self.line_focus(i, w, cx);
                body = body.child(
                    control("more-diff", p)
                        .child("显示更多差异")
                        .focus(move |el| el.bg(p.selected))
                        .on_click(cx.listener(|panel, _, _, cx| {
                            if let Some(Detail::Diff(d)) = &mut panel.detail {
                                d.limit += PAGE_LINES;
                                cx.notify();
                            }
                        }))
                        .test_support()
                        .track_focus(&focus),
                );
                break;
            }
            let color = match line.as_bytes().first() {
                Some(b'+') => p.good,
                Some(b'-') => p.bad,
                Some(b'@') => p.accent,
                _ => p.muted,
            };
            let text = if line.is_empty() {
                " ".into()
            } else {
                line.chars().take(1200).collect::<String>()
            };
            let mut item = row()
                .flex_shrink_0()
                .px_3()
                .when(color != p.muted, |el| el.bg(color.opacity(0.10)))
                .text_color(color);
            if let Some((index, _)) = hunks.next_if(|(_, h)| h.line == i)
                && !self.busy
                && self.confirm.is_none()
            {
                item = item
                    .group("diff-hunk")
                    .pl_1()
                    .gap_1()
                    .py(px(2.))
                    .child(self.comment_button(diff, index, p, w, cx));
            }
            body = body.child(item.child(div().min_w_0().flex_1().child(text)));
        }
        body
    }

    // 切到屏幕外的块时滚动到对应行，避免按回车引用了看不到的代码。
    fn line_focus(&self, line: usize, w: &mut Window, cx: &mut Context<Self>) -> FocusHandle {
        let focus = w.use_keyed_state(("comment-focus", line), cx, |_, cx| {
            (cx.focus_handle().tab_stop(true), Cell::new(false))
        });
        let (handle, was_focused) = focus.read(cx);
        let focused = handle.is_focused(w);
        if !was_focused.replace(focused) && focused {
            self.scroll.scroll_to_item(line);
        }
        handle.clone()
    }

    fn comment_button(
        &self,
        diff: &Diff,
        index: usize,
        p: Palette,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let focus = self.line_focus(diff.hunks[index].line, w, cx);
        let preview = diff.preview.clone();
        hit(("comment-hunk", index))
            .size(px(22.))
            .px_0()
            .justify_center()
            .rounded(px(5.))
            .child(icon("plus", 16.))
            .tooltip(|w, cx| Tooltip::new("引用此处变更并评论").build(w, cx))
            .role(Role::Button)
            .aria_label(format!("引用第 {} 处变更并评论", index + 1))
            .text_color(p.accent)
            .group_hover("diff-hunk", move |el| el.bg(p.accent).text_color(p.bg))
            .focus(move |el| el.bg(p.accent).text_color(p.bg))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(Comment {
                    preview: preview.clone(),
                    index,
                });
            }))
            .test_support()
            .track_focus(&focus)
    }
}
