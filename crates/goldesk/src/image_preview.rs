//! 发送框和历史消息共用原图，预览只保留当前点击的图片及此前的焦点。
use std::sync::Arc;

use gpui_kit::{component::tooltip::Tooltip, *};

use crate::{Goldesk, style::*};

pub(crate) struct ImagePreview {
    source: ImageSource,
    previous_focus: Option<FocusHandle>,
}

pub(crate) fn open(
    desk: &mut Goldesk,
    source: ImageSource,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    desk.ui.menu = None;
    desk.ui.image_preview = Some(ImagePreview {
        source,
        previous_focus: w.focused(cx),
    });
    w.focus(&desk.ui.focus, cx);
    cx.notify();
}

pub(crate) fn thumbnail(
    id: impl Into<ElementId>,
    image: Arc<Image>,
    cx: &mut Context<Goldesk>,
) -> Stateful<Img> {
    img(image.clone())
        .id(id)
        .object_fit(ObjectFit::Contain)
        .cursor_pointer()
        .tooltip(|w, cx| Tooltip::new("查看大图").build(w, cx))
        .on_mouse_down(MouseButton::Left, |_, w, cx| {
            w.prevent_default();
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |desk, _, w, cx| {
            open(desk, ImageSource::Image(image.clone()), w, cx);
            cx.stop_propagation();
        }))
}

pub(crate) fn close(desk: &mut Goldesk, w: &mut Window, cx: &mut Context<Goldesk>) {
    if let Some(preview) = desk.ui.image_preview.take() {
        if let Some(focus) = preview.previous_focus {
            w.focus(&focus, cx);
        }
        desk.sync_activity(w, cx);
        cx.notify();
    }
}

pub(crate) fn render_overlay(
    desk: &Goldesk,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Option<Deferred> {
    let preview = desk.ui.image_preview.as_ref()?;
    let dismiss = || {
        cx.listener(|desk, _, w, cx| {
            cx.stop_propagation();
            close(desk, w, cx);
        })
    };
    let layer = div()
        .id("image-overlay")
        .absolute()
        .inset_0()
        .occlude()
        .bg(black().opacity(0.82))
        .p(px(48.))
        .on_click(dismiss())
        .child(
            img(preview.source.clone())
                .id("preview-image")
                .size_full()
                .object_fit(ObjectFit::Contain)
                .with_fallback(|| {
                    row()
                        .size_full()
                        .justify_center()
                        .text_color(white())
                        .child("无法显示这张图片")
                        .into_any_element()
                })
                .test_support(),
        )
        .child(
            button("close-image-preview", "x", "关闭预览  Esc", p)
                .absolute()
                .top_3()
                .right_3()
                .rounded_full()
                .bg(p.field)
                .on_click(dismiss())
                .test_support(),
        )
        .test_support();
    // 工作树历史弹窗也会渲染消息，预览应盖在其上且不替换它。
    Some(deferred(layer).with_priority(6))
}
