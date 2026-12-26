//! 审查区与会话之间的分隔条。窗口变窄时只约束显示宽度，保留用户上次拖动的值。
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Goldesk,
    style::{Palette, SIDEBAR_WIDTH},
};

const DIVIDER: Pixels = px(6.);
const MIN_BODY: Pixels = px(500.);
const MIN_REVIEW: Pixels = px(340.);

struct ResizeReview;

fn constrained(width: Pixels, available: Pixels) -> Pixels {
    width.min(available - MIN_BODY - DIVIDER).max(MIN_REVIEW)
}

impl Goldesk {
    pub(crate) fn review_width(&self, available: Pixels) -> Pixels {
        constrained(px(self.prefs.review_width.unwrap_or(380) as f32), available)
    }

    pub(crate) fn work_width(&self, window: &Window) -> Pixels {
        let sidebar = if self.prefs.hide_sidebar {
            0.
        } else {
            SIDEBAR_WIDTH
        };
        window.viewport_size().width - px(sidebar)
    }

    fn resize_review(&mut self, x: Pixels, window: &Window, cx: &mut Context<Self>) {
        let Some(anchor) = self.review_drag else {
            return;
        };
        let available = self.work_width(window);
        let width = constrained((anchor - x).round(), available);
        if width != self.review_width(available) {
            self.prefs.review_width = Some(f32::from(width) as u32);
            cx.notify();
        }
    }

    fn end_resize(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.review_drag.is_none() {
            return;
        }
        if cx.has_active_drag() {
            self.resize_review(event.position.x, window, cx);
        }
        self.review_drag = None;
        self.save_preferences();
        cx.notify();
    }

    pub(crate) fn review_splitter(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = Palette::get(cx);
        let active = self.review_drag.is_some();
        div()
            .id("review-splitter")
            .group("review-splitter")
            .flex()
            .justify_center()
            .w(DIVIDER)
            .h_full()
            .flex_shrink_0()
            .cursor_col_resize()
            .hover(move |el| el.bg(p.accent.opacity(0.18)))
            .when(active, |el| el.bg(p.accent.opacity(0.18)))
            .child(
                div()
                    .w(px(1.))
                    .h_full()
                    .bg(if active { p.accent } else { p.line })
                    .group_hover("review-splitter", move |el| el.bg(p.accent)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|desk, event: &MouseDownEvent, window, cx| {
                    window.prevent_default();
                    // 按下时记录实际宽度，保证点在分隔条边缘时也不会跳动。
                    let width = desk.review_width(desk.work_width(window));
                    desk.review_drag = Some(event.position.x + width);
                    cx.notify();
                }),
            )
            .on_drag(ResizeReview, |_, _, _, cx| cx.new(|_| Empty))
            .on_drag_move(
                cx.listener(|desk, event: &DragMoveEvent<ResizeReview>, window, cx| {
                    desk.resize_review(event.event.position.x, window, cx);
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(Self::end_resize))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_resize))
            .test_support()
    }
}
