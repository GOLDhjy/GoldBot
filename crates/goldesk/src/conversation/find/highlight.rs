//! 只在虚拟列表实际绘制的行上构造高亮。每次导航只揭示一次，允许读者随后滚走。
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

use gpui_kit::{
    base::SelectableText,
    component::text::{RangeHighlight, RenderedText, TextView, TextViewState},
    *,
};

use super::{Find, Hit};
use crate::{Goldesk, style::Palette};

#[derive(Default, Clone)]
pub(super) struct Reveal {
    pending: Rc<Cell<bool>>,
    scroll: ScrollHandle,
}

impl Reveal {
    pub(super) fn new() -> Self {
        Self {
            pending: Rc::new(Cell::new(true)),
            scroll: ScrollHandle::new(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Marks<'a> {
    hits: &'a [Hit],
    current: Option<Hit>,
    length: usize,
    reveal: Option<&'a Reveal>,
}

impl Find {
    pub(crate) fn marks(&self, line: usize) -> Marks<'_> {
        let first = self.hits.partition_point(|hit| hit.line < line);
        let end = self.hits.partition_point(|hit| hit.line <= line);
        Marks {
            hits: &self.hits[first..end],
            current: self
                .hits
                .get(self.current)
                .copied()
                .filter(|hit| hit.line == line),
            length: self.query.len(),
            reveal: Some(&self.reveal),
        }
    }
}

impl<'a> Marks<'a> {
    pub(crate) fn step(self, index: usize) -> Self {
        let first = self.hits.partition_point(|hit| hit.step < Some(index));
        let end = self.hits.partition_point(|hit| hit.step <= Some(index));
        Self {
            hits: &self.hits[first..end],
            current: self.current.filter(|hit| hit.step == Some(index)),
            ..self
        }
    }

    pub(crate) fn scroll(self) -> Option<&'a ScrollHandle> {
        self.current.and(self.reveal).map(|reveal| &reveal.scroll)
    }

    pub(crate) fn is_empty(self) -> bool {
        self.hits.is_empty()
    }

    fn ranges(self, p: Palette) -> impl Iterator<Item = RangeHighlight> {
        self.hits.iter().map(move |hit| {
            let range = hit.start..hit.start + self.length;
            if Some(*hit) == self.current {
                RangeHighlight::new(range, p.accent).with_foreground(p.bg)
            } else {
                RangeHighlight::new(range, p.warn.opacity(0.28)).with_foreground(p.text)
            }
        })
    }

    pub(crate) fn plain(self, text: &str, offset: usize, p: Palette) -> AnyElement {
        let end = offset + text.len();
        let Some(first) = self.hits.first() else {
            return text.to_owned().into_any_element();
        };
        let mut content = SelectableText::new(
            SharedString::from(format!("find-{}-{:?}-{offset}", first.line, first.step)),
            text.to_owned(),
        )
        .in_paint_order()
        .highlights(self.ranges(p).filter_map(|mark| {
            let r = mark.range();
            (r.start >= offset && r.end <= end).then(|| {
                (
                    r.start - offset..r.end - offset,
                    HighlightStyle {
                        background_color: Some(mark.background()),
                        color: mark.foreground(),
                        ..Default::default()
                    },
                )
            })
        }));
        if let Some(hit) = self.current
            && (offset..end).contains(&hit.start)
            && let Some(reveal) = self.reveal.filter(|r| r.pending.get())
        {
            let start = hit.start - offset;
            let pending = reveal.pending.clone();
            let scroll = hit.step.and(self.scroll()).cloned();
            content = content.reveal_range(start..start + self.length).on_reveal(
                move |mut line, w, _| {
                    if !pending.replace(false) {
                        return;
                    }
                    // 工具输出另有内部滚动区，先将命中移入其中，再交给外层虚拟列表。
                    if let Some(scroll) = &scroll {
                        let bounds = scroll.bounds();
                        let before = scroll.offset().y;
                        let delta = (bounds.bottom() - line.bottom()).min(px(0.))
                            + (bounds.top() - line.top()).max(px(0.));
                        let after = (before + delta).clamp(-scroll.max_offset().y, px(0.));
                        scroll.set_offset(point(px(0.), after));
                        line.origin.y += after - before;
                        w.request_animation_frame();
                    }
                    w.request_autoscroll(line);
                },
            );
        }
        content.into_any_element()
    }

    pub(crate) fn markdown(
        self,
        id: SharedString,
        text: String,
        p: Palette,
        desk: WeakEntity<Goldesk>,
    ) -> AnyElement {
        if self.is_empty() {
            return crate::conversation::markdown_view(TextView::markdown(id, text), p, Some(desk))
                .into_any_element();
        }
        let reveal = self
            .current
            .zip(self.reveal)
            .map(|(hit, r)| (hit.start..hit.start + self.length, r.pending.clone()));
        HighlightedMarkdown {
            id,
            text,
            p,
            desk,
            highlights: self.ranges(p).collect(),
            reveal,
        }
        .into_any_element()
    }
}

#[derive(IntoElement)]
struct HighlightedMarkdown {
    id: SharedString,
    text: String,
    p: Palette,
    desk: WeakEntity<Goldesk>,
    highlights: Vec<RangeHighlight>,
    reveal: Option<(Range<usize>, Rc<Cell<bool>>)>,
}

impl RenderOnce for HighlightedMarkdown {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = w.use_keyed_state(self.id.clone(), cx, |_, cx| {
            TextViewState::markdown(&self.text, cx)
        });
        let last = w.use_keyed_state((self.id, 0usize), cx, |_, _| {
            RefCell::new(None::<(RenderedText, Vec<RangeHighlight>)>)
        });
        state.update(cx, |s, cx| {
            s.set_text(&self.text, cx);
            let text = s.rendered_text();
            // 长消息异步解析。等本版正文就绪，避免按旧版字节坐标着色。
            if text.source() != self.text {
                return;
            }
            let next = (text, self.highlights);
            if last.read(cx).borrow().as_ref() != Some(&next) {
                let _ = s.set_range_highlights(next.1.iter().cloned(), cx);
                *last.read(cx).borrow_mut() = Some(next);
            }
            if let Some((range, pending)) = self.reveal
                && pending.replace(false)
            {
                let _ = s.reveal_range(range, cx);
            }
        });
        crate::conversation::markdown_view(TextView::new(&state), self.p, Some(self.desk))
    }
}
