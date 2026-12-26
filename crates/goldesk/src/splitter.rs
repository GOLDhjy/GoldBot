//! 审查区与会话之间的分隔条。窗口变窄时只约束显示宽度，保留用户上次拖动的值。
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Goldesk,
    preferences::Preferences,
    style::{Palette, SIDEBAR_WIDTH},
};

const DIVIDER: Pixels = px(6.);
const MIN_BODY: Pixels = px(500.);
const MIN_REVIEW: Pixels = px(340.);

struct ResizeReview;

fn constrained(width: Pixels, available: Pixels) -> Pixels {
    width.min(available - MIN_BODY - DIVIDER).max(MIN_REVIEW)
}

pub(crate) fn review_width(prefs: &Preferences, available: Pixels) -> Pixels {
    constrained(px(prefs.review_width.unwrap_or(380) as f32), available)
}

pub(crate) fn work_width(prefs: &Preferences, window: &Window) -> Pixels {
    let sidebar = if prefs.hide_sidebar {
        0.
    } else {
        SIDEBAR_WIDTH
    };
    window.viewport_size().width - px(sidebar)
}

fn resize_review(desk: &mut Goldesk, x: Pixels, window: &Window, cx: &mut Context<Goldesk>) {
    let Some(anchor) = desk.ui.review_drag else {
        return;
    };
    let available = work_width(&desk.workspace.prefs, window);
    let width = constrained((anchor - x).round(), available);
    if width != review_width(&desk.workspace.prefs, available) {
        desk.workspace.prefs.review_width = Some(f32::from(width) as u32);
        cx.notify();
    }
}

fn end_resize(
    desk: &mut Goldesk,
    event: &MouseUpEvent,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if desk.ui.review_drag.is_none() {
        return;
    }
    if cx.has_active_drag() {
        resize_review(desk, event.position.x, window, cx);
    }
    desk.ui.review_drag = None;
    desk.save_preferences();
    cx.notify();
}

pub(crate) fn render_review_splitter(
    desk: &Goldesk,
    cx: &mut Context<Goldesk>,
) -> impl IntoElement + use<> {
    let p = Palette::get(cx);
    let active = desk.ui.review_drag.is_some();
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
                let available = work_width(&desk.workspace.prefs, window);
                let width = review_width(&desk.workspace.prefs, available);
                desk.ui.review_drag = Some(event.position.x + width);
                cx.notify();
            }),
        )
        .on_drag(ResizeReview, |_, _, _, cx| cx.new(|_| Empty))
        .on_drag_move(
            cx.listener(|desk, event: &DragMoveEvent<ResizeReview>, window, cx| {
                resize_review(desk, event.event.position.x, window, cx);
            }),
        )
        .on_mouse_up(MouseButton::Left, cx.listener(end_resize))
        .on_mouse_up_out(MouseButton::Left, cx.listener(end_resize))
        .test_support()
}
