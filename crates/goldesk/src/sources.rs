//! 摘要只展示用户提供的附件。点击历史项回到对话原位，不把资源标识当作本地路径打开。
use std::sync::Arc;

use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Chat, Goldesk,
    attachments::Attachment,
    style::*,
    timeline::{Line, Timeline},
};

const PREVIEW: usize = 3;
const PAGE: usize = 12;

struct Source<'a> {
    label: &'a str,
    image: Option<Arc<Image>>,
    row: Option<usize>,
}

fn filename(name: &str) -> &str {
    let name = if name.contains("://") {
        name.split(['?', '#']).next().unwrap_or_default()
    } else {
        name
    };
    name.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("文本附件")
}

fn visible_sources<'a>(
    files: &'a [Attachment],
    log: &'a Timeline,
) -> impl Iterator<Item = Source<'a>> {
    let pending = files.iter().rev().map(|file| Source {
        label: &file.name,
        image: file.preview.clone(),
        row: None,
    });
    // 仅为已展开的行取缩略图，与对话区共用同一份缓存。
    let sent = log.source_rows.iter().rev().map(|(i, name)| Source {
        label: filename(name),
        image: match &log.lines[*i] {
            Line::Picture(picture) => picture.preview(),
            _ => None,
        },
        row: Some(*i),
    });
    pending.chain(sent).take(PREVIEW + log.extra_sources)
}

impl Goldesk {
    pub(crate) fn source_summary(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let total = chat.files.len() + chat.history.source_rows.len();
        let disabled = self.loading || chat.attaching || chat.history.submitting;
        let mut block = col().w_full().flex_shrink_0().text_color(p.muted).child(
            row().pl_2().child("来源").child(div().flex_1()).child(
                button("add-source", "plus", "添加附件", p)
                    .when(disabled, |el| el.opacity(0.4).cursor_default())
                    .when(!disabled, |el| {
                        el.on_click(cx.listener(|this, _, _, cx| this.pick_files(cx)))
                    })
                    .test_support(),
            ),
        );
        if total == 0 {
            return block.child(div().px_2().py_1().child(if chat.attaching {
                "正在读取附件…"
            } else {
                "暂无附件"
            }));
        }
        for (i, source) in visible_sources(&chat.files, &chat.history).enumerate() {
            let row = source.row;
            let mut link = control(("source", i), p).w_full();
            link = if let Some(image) = source.image {
                link.child(
                    img(image)
                        .size(px(19.))
                        .rounded_md()
                        .object_fit(ObjectFit::Contain),
                )
            } else {
                link.child(icon("file-text", 17.))
            };
            block = block.child(
                link.child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(source.label.to_owned()),
                )
                .when(row.is_none(), |el| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.accent)
                            .child("待发送"),
                    )
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    let compact = this.work_width(w) < px(890.);
                    if let Some(chat) = this.active.as_ref().and_then(|id| this.chats.get_mut(id)) {
                        if compact {
                            chat.show_review = false;
                        }
                        if let Some(index) = row {
                            chat.scroll.scroll_to_reveal_item(index);
                        } else {
                            chat.input.update(cx, |s, cx| s.focus(w, cx));
                        }
                        cx.notify();
                    }
                }))
                .test_support(),
            );
        }
        if total > PREVIEW {
            let left = total.saturating_sub(PREVIEW + chat.history.extra_sources);
            let (glyph, label) = match left {
                0 => ("chevron-up", "收起"),
                1..=PAGE => ("link", "查看全部"),
                _ => ("chevron-down", "查看更多"),
            };
            block = block.child(
                control("more-sources", p)
                    .child(icon(glyph, 16.))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(chat) =
                            this.active.as_ref().and_then(|id| this.chats.get_mut(id))
                        {
                            chat.history.extra_sources = if left == 0 {
                                0
                            } else {
                                chat.history.extra_sources + PAGE
                            };
                            cx.notify();
                        }
                    }))
                    .test_support(),
            );
        }
        block
    }
}

#[cfg(test)]
mod tests {
    use goldbot_core::{
        CoreEvent, EmbeddedText, HistoryEvent, HistoryItem, ImageInput, TurnHistory, TurnStatus,
    };

    use super::{Arc, Attachment, Line, PAGE, PREVIEW, Timeline, visible_sources};

    #[test]
    fn sources_prioritize_drafts_and_reuse_replayed_picture_handles() {
        let mut log = Timeline::replay(vec![TurnHistory {
            status: TurnStatus::Completed,
            items: vec![
                HistoryItem::UserText {
                    text: "附件 · 不是附件.txt".into(),
                },
                HistoryItem::UserResource {
                    name: "说明.md".into(),
                    uri: "file:///说明.md".into(),
                },
                HistoryItem::UserImage {
                    image: ImageInput::from_rgba(1, 1, &[0, 1, 2, 255]).unwrap(),
                },
            ],
        }]);
        log.apply(CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserEmbeddedResource {
                resource: EmbeddedText::new("file:///src/main.rs?key=sensitive", "正文", None),
            }],
        });
        let files = [Attachment {
            name: "草稿.txt".into(),
            event: HistoryEvent::embedded_resource(EmbeddedText::new("草稿.txt", "待发送", None)),
            preview: None,
        }];
        let first = visible_sources(&files, &log).collect::<Vec<_>>();
        assert_eq!(first.len(), PREVIEW);
        assert_eq!(first[0].row, None);
        assert_eq!(first[1].label, "main.rs");
        assert_eq!(first[2].row, Some(2));
        let Line::Picture(picture) = &log.lines[2] else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(
            first[2].image.as_ref().unwrap(),
            &picture.preview().unwrap()
        ));
        log.extra_sources = PAGE;
        let all = visible_sources(&files, &log).collect::<Vec<_>>();
        assert_eq!(all.len(), 4);
        assert_eq!(all[3].label, "说明.md");
    }
}
