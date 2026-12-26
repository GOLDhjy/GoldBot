//! 桌面端的颜色与常用控件。尺寸以逻辑像素表示，跟随系统缩放。
use std::sync::{Arc, LazyLock};

use gpui_kit::{
    component::{Icon, Sizable, Theme, tooltip::Tooltip},
    *,
};

#[derive(Clone, Copy)]
pub struct Palette {
    pub bg: Hsla,
    pub rail: Hsla,
    pub field: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub line: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub user: Hsla,
    pub accent: Hsla,
    pub good: Hsla,
    pub bad: Hsla,
    pub warn: Hsla,
}

impl Palette {
    pub fn get(cx: &App) -> Self {
        let dark = Theme::global(cx).is_dark();
        let tone = |light, night| Hsla::from(rgb(if dark { night } else { light }));
        Self {
            bg: tone(0xffffff, 0x181818),
            rail: tone(0xf1f4f8, 0x151515),
            field: tone(0xffffff, 0x292929),
            user: tone(0xf2f2f2, 0x303030),
            text: tone(0x202020, 0xededed),
            muted: tone(0x737373, 0xa1a1a1),
            line: tone(0xe4e4e7, 0x404040),
            hover: tone(0xedeff2, 0x343434),
            selected: tone(0xe1e6ec, 0x383838),
            accent: tone(0x1668cc, 0x80baff),
            good: tone(0x168349, 0x61ce8c),
            bad: tone(0xbc3f35, 0xff8585),
            warn: tone(0xbb5b17, 0xf2ad66),
        }
    }
}

pub fn mono() -> &'static str {
    if cfg!(windows) {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "monospace"
    }
}

pub fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

pub fn col() -> Div {
    div().flex().flex_col().min_h_0().min_w_0()
}

pub fn icon(name: &'static str, size: f32) -> Icon {
    Icon::empty()
        .path(format!("icons/{name}.svg"))
        .with_size(px(size))
        .flex_shrink_0()
}

/// 侧栏、欢迎页和新对话共用内嵌的应用图标。
pub fn mark(size: f32) -> impl IntoElement {
    static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../assets/goldesk.png").to_vec(),
        ))
    });
    img(LOGO.clone()).size(px(size)).flex_shrink_0()
}

pub const SIDEBAR_WIDTH: f32 = 260.;

pub fn switch_track(enabled: bool, p: Palette) -> Div {
    let color = if enabled {
        Hsla::from(rgb(0x008aff))
    } else {
        p.muted.opacity(0.32)
    };
    let track = row()
        .w(px(32.))
        .h(px(20.))
        .px(px(2.))
        .rounded_full()
        .bg(color);
    let track = if enabled { track.justify_end() } else { track };
    track.child(
        div()
            .size(px(16.))
            .rounded_full()
            .bg(rgb(0xffffff))
            .shadow_sm(),
    )
}

pub fn control(id: impl Into<ElementId>, colors: Palette) -> Stateful<Div> {
    hit(id).hover(move |el| el.bg(colors.hover).text_color(colors.text))
}

pub fn hit(id: impl Into<ElementId>) -> Stateful<Div> {
    row()
        .id(id)
        .flex_shrink_0()
        .rounded(px(8.))
        .gap(px(7.))
        .h(px(30.))
        .px_2()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

pub fn button(
    id: impl Into<ElementId>,
    name: &'static str,
    title: &'static str,
    colors: Palette,
) -> Stateful<Div> {
    control(id, colors)
        .size(px(30.))
        .px_0()
        .justify_center()
        .child(icon(name, 16.))
        .tooltip(move |window, cx| Tooltip::new(title).build(window, cx))
}

pub fn primary(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    colors: Palette,
) -> Stateful<Div> {
    hit(id)
        .rounded_full()
        .bg(colors.text)
        .px_3()
        .text_color(colors.bg)
        .hover(move |el| el.bg(colors.text.opacity(0.84)).text_color(colors.bg))
        .child(title.into())
}
