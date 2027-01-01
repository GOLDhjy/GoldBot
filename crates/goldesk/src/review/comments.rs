//! 加号只在预览与活动会话之间传递本地事件。引用作为一次可撤销的输入插入。

use std::{cell::Cell, sync::Arc};

use goldbot_core::git::{Change, DiffHunk, LineSpan, Preview};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use super::patch::{self, PatchRow};
use super::{COMPACT_WIDTH, Detail, Review, fenced};
use crate::{Goldesk, splitter, style::*, summary::Tab};

const PAGE_LINES: usize = 600;
const MAX_QUOTE_BYTES: usize = 4096;
const MAX_QUOTE_LINES: usize = 80;

fn span_label(span: LineSpan) -> String {
    match span.count {
        0 => format!("{}（0 行）", span.start),
        1 => span.start.to_string(),
        _ => format!("{}–{}", span.start, span.end().unwrap_or(span.start)),
    }
}

fn quote(hunk: &DiffHunk, file: &Change, text: &str) -> String {
    let source = if file.staged {
        "已暂存"
    } else {
        "工作区（未暂存）"
    };
    let path = serde_json::Value::from(file.path.as_str());
    let chunk = hunk.slice(text);
    let limit = chunk
        .split_inclusive('\n')
        .take(MAX_QUOTE_LINES)
        .map(str::len)
        .sum::<usize>();
    let end = chunk.floor_char_boundary(limit.min(MAX_QUOTE_BYTES));
    let note = if end < chunk.len() {
        "（片段已截断）\n"
    } else {
        ""
    };
    let patch = fenced("review.diff", chunk[..end].trim_end_matches('\n'));
    format!(
        "Git · {source} · {path} · 旧 {} → 新 {}\n{patch}{note}评论：",
        span_label(hunk.old),
        span_label(hunk.new),
    )
}

pub(super) struct Diff {
    pub(super) preview: Arc<Preview>,
    hunks: Vec<DiffHunk>,
    limit: usize,
}

impl Diff {
    pub(super) fn new(preview: Preview) -> Self {
        Self {
            hunks: preview.hunks(),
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

pub(super) fn comment_on_diff(
    desk: &mut Goldesk,
    review: &Entity<Review>,
    comment: &Comment,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let panel = review.read(cx);
    let Some(Detail::Diff(diff)) = &panel.detail else {
        return;
    };
    let compact = splitter::work_width(&desk.workspace.prefs, w) < COMPACT_WIDTH;
    let Some(chat) = desk.chat() else { return };
    // 不能用路径或行号判断预览身份，刷新后同一文件可能已有另一份差异。
    if desk.workspace.loading
        || panel.busy
        || panel.confirm.is_some()
        || !Arc::ptr_eq(&diff.preview, &comment.preview)
        || chat.review.as_ref() != Some(review)
        || !chat.show_review
        || chat.summary.tab != Tab::Review
        || desk.git_writing(chat.handle.cwd())
    {
        return;
    }
    if chat.input.read(cx).is_composing() {
        desk.ui.notice = Some("请先完成输入法选字，再引用变更。".into());
        cx.notify();
        return;
    }
    let quote = quote(
        &diff.hunks[comment.index],
        &diff.preview.file,
        &diff.preview.diff,
    );
    desk.ui.dismiss_menu();
    let Some(chat) = desk.active_chat_mut() else {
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
        desk.sync_activity(w, cx);
    }
    cx.notify();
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
        if diff.hunks.is_empty() {
            return body.child(
                div()
                    .p_3()
                    .text_color(p.muted)
                    .child(patch::empty_message(diff.preview.file.kind, text)),
            );
        }
        let mut body = body
            .font_family(mono())
            .text_size(px(12.))
            .line_height(px(19.));
        let digits = diff
            .hunks
            .iter()
            .flat_map(|h| [h.old.end(), h.new.end()])
            .flatten()
            .max()
            .unwrap_or(1)
            .to_string()
            .len()
            .max(2);
        for (i, line) in patch::rows(&diff.hunks, text).enumerate() {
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
            match line {
                PatchRow::Divider(index) => {
                    let mut divider = row()
                        .group("diff-hunk")
                        .h(px(22.))
                        .flex_shrink_0()
                        .px_1()
                        .gap_1();
                    if !self.busy && self.confirm.is_none() {
                        divider = divider.child(self.comment_button(diff, index, i, p, w, cx));
                    }
                    body = body.child(divider.child(div().h(px(1.)).flex_1().bg(p.line)));
                }
                PatchRow::Code { old, new, text } => {
                    let color = match text.as_bytes().first() {
                        Some(b'+') => Some(p.good),
                        Some(b'-') => Some(p.bad),
                        _ => None,
                    };
                    let number = |n: Option<usize>| n.map(|n| n.to_string()).unwrap_or_default();
                    let gutter = format!("{:>digits$} {:>digits$}", number(old), number(new));
                    let code = if text.is_empty() { " " } else { text };
                    body = body.child(
                        row()
                            .items_start()
                            .flex_shrink_0()
                            .px_2()
                            .gap_2()
                            .text_color(p.muted)
                            .when_some(color, |el, c| el.bg(c.opacity(0.10)).text_color(c))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .text_color(p.muted)
                                    .child(gutter),
                            )
                            .child(div().flex_1().min_w_0().child(code.to_owned())),
                    );
                }
            }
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
        line: usize,
        p: Palette,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let focus = self.line_focus(line, w, cx);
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

#[cfg(test)]
mod tests {
    use goldbot_core::git::{Change, DiffHunk};

    use super::{MAX_QUOTE_BYTES, quote};

    fn file() -> Change {
        Change {
            path: "目录/说明 \"草稿\"\t.md".into(),
            staged: false,
            kind: 'M',
        }
    }

    #[test]
    fn quote_formats_source_escaped_path_spans_and_no_newline() {
        let mut file = file();
        let diff = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n@@ -8,2 +9 @@\n 同一行\n-末行\n\\ No newline at end of file\n";
        let hunks = DiffHunk::parse_all(&file, diff);
        assert_eq!(hunks.len(), 2);
        assert_eq!(
            quote(&hunks[0], &file, diff),
            "Git · 工作区（未暂存） · \"目录/说明 \\\"草稿\\\"\\t.md\" · 旧 1 → 新 1–2\n~~~diff\n@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n~~~\n评论："
        );
        file.staged = true;
        let second = quote(&hunks[1], &file, diff);
        assert!(second.starts_with("Git · 已暂存"));
        assert!(second.contains("旧 8–9 → 新 9"));
        assert!(second.contains("-末行\n\\ No newline at end of file"));
        assert!(!second.contains("新行"));
    }

    #[test]
    fn quote_handles_zero_length_ranges_and_embedded_fences() {
        let mut file = file();
        file.kind = '?';
        file.path = "新建\n@@ -1 +1 @@\n-a\n+b\n伪标题".into();
        let text = format!(
            "--- /dev/null\n+++ {}\n@@ -0,0 +1,2 @@\n+~~~\n+```\n",
            file.path
        );
        let hunks = DiffHunk::parse_all(&file, &text);
        assert_eq!(hunks.len(), 1);
        let rendered = quote(&hunks[0], &file, &text);
        assert!(rendered.contains("旧 0（0 行） → 新 1–2"));
        assert!(rendered.contains("\n~~~~diff\n"));
        assert!(rendered.ends_with("\n~~~~\n评论："));

        let deleted = "@@ -9 +8,0 @@\n-旧行\n";
        file.kind = 'D';
        assert!(
            quote(&DiffHunk::parse_all(&file, deleted)[0], &file, deleted)
                .contains("旧 9 → 新 8（0 行）")
        );
    }

    #[test]
    fn quote_truncation_keeps_utf8_and_closes_the_fence() {
        for diff in [
            format!("@@ -0,0 +1 @@\n+{}尾部\n", "码".repeat(MAX_QUOTE_BYTES)),
            format!("@@ -0,0 +1,81 @@\n{}+尾部\n", "+行\n".repeat(80)),
        ] {
            let rendered = quote(&DiffHunk::parse_all(&file(), &diff)[0], &file(), &diff);
            assert!(rendered.contains("片段已截断"));
            assert!(!rendered.contains("尾部"));
            assert!(rendered.ends_with("\n~~~\n（片段已截断）\n评论："));
        }
    }
}
