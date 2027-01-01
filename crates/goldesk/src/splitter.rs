//! 审查区与会话、终端与对话区之间的分隔条。窗口缩小时约束显示尺寸，保留用户上次拖动的值。
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Goldesk,
    preferences::Preferences,
    style::{Palette, SIDEBAR_WIDTH},
};

const DIVIDER: Pixels = px(6.);
const MIN_BODY: Pixels = px(500.);
const MIN_REVIEW: Pixels = px(340.);
const MIN_TERMINAL: Pixels = px(152.);
const TERMINAL_FRAME: Pixels = px(62.);
const TERMINAL_ROW: Pixels = px(18.);
// 标题栏 36 + 会话工具栏 48，输入区至少还需要 164。
const CHROME_HEIGHT: Pixels = px(84.);
const MIN_CHAT: Pixels = px(248.);

struct ResizeReview;
struct ResizeTerminal;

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

fn default_terminal_height(window: &Window) -> Pixels {
    let rows = ((f32::from(window.viewport_size().height) - 400.) / 24.).clamp(5., 12.);
    TERMINAL_FRAME + px(f32::from(TERMINAL_ROW) * rows)
}

fn constrained_terminal(height: Pixels, window: &Window) -> Pixels {
    // 只为标题栏、会话工具栏和输入区保留空间，终端可以拖到占据窗口大部分高度。
    let max = (window.viewport_size().height - MIN_CHAT).max(MIN_TERMINAL);
    height.max(MIN_TERMINAL).min(max)
}

pub(crate) fn terminal_height(prefs: &Preferences, window: &Window) -> Pixels {
    let requested = prefs.terminal_height.map_or_else(
        || default_terminal_height(window),
        |height| px(height as f32),
    );
    constrained_terminal(requested, window)
}

pub(crate) fn terminal_rows(height: Pixels) -> u16 {
    ((f32::from(height) - f32::from(TERMINAL_FRAME)) / f32::from(TERMINAL_ROW))
        .floor()
        .max(5.) as u16
}

pub(crate) fn terminal_composer_limit(prefs: &Preferences, window: &Window) -> Pixels {
    // 扣除顶部固定区域后，剩余空间全部留给输入区，避免终端拉高后挤掉发送按钮。
    window.viewport_size().height - terminal_height(prefs, window) - CHROME_HEIGHT
}

fn resize_terminal(desk: &mut Goldesk, y: Pixels, window: &Window, cx: &mut Context<Goldesk>) {
    let Some(anchor) = desk.ui.terminal_drag else {
        return;
    };
    let height = constrained_terminal((anchor - y).round(), window);
    if height != terminal_height(&desk.workspace.prefs, window) {
        desk.workspace.prefs.terminal_height = Some(f32::from(height) as u32);
        cx.notify();
    }
}

fn end_terminal_resize(
    desk: &mut Goldesk,
    event: &MouseUpEvent,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if desk.ui.terminal_drag.is_none() {
        return;
    }
    if cx.has_active_drag() {
        resize_terminal(desk, event.position.y, window, cx);
    }
    desk.ui.terminal_drag = None;
    desk.save_preferences();
    cx.notify();
}

pub(crate) fn render_terminal_splitter(
    desk: &Goldesk,
    cx: &mut Context<Goldesk>,
) -> impl IntoElement + use<> {
    let p = Palette::get(cx);
    let active = desk.ui.terminal_drag.is_some();
    div()
        .id("terminal-splitter")
        .group("terminal-splitter")
        .flex()
        .justify_center()
        .w_full()
        .h(DIVIDER)
        .flex_shrink_0()
        .cursor_row_resize()
        .hover(move |el| el.bg(p.accent.opacity(0.18)))
        .when(active, |el| el.bg(p.accent.opacity(0.18)))
        .child(
            div()
                .w_full()
                .h(px(1.))
                .bg(if active { p.accent } else { p.line })
                .group_hover("terminal-splitter", move |el| el.bg(p.accent)),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|desk, event: &MouseDownEvent, window, cx| {
                window.prevent_default();
                let height = terminal_height(&desk.workspace.prefs, window);
                // 终端底边固定，鼠标向上移动时增加高度。
                desk.ui.terminal_drag = Some(event.position.y + height);
                cx.notify();
            }),
        )
        .on_drag(ResizeTerminal, |_, _, _, cx| cx.new(|_| Empty))
        .on_drag_move(
            cx.listener(|desk, event: &DragMoveEvent<ResizeTerminal>, window, cx| {
                resize_terminal(desk, event.event.position.y, window, cx);
            }),
        )
        .on_mouse_up(MouseButton::Left, cx.listener(end_terminal_resize))
        .on_mouse_up_out(MouseButton::Left, cx.listener(end_terminal_resize))
        .test_support()
}
