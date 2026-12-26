//! 发送框和历史消息共用原图，预览只保留当前点击的图片及此前的焦点。
use std::sync::Arc;

use gpui_kit::{component::tooltip::Tooltip, *};

use crate::{Goldesk, style::*};

pub(super) struct ImagePreview {
    image: Arc<Image>,
    previous_focus: Option<FocusHandle>,
}

impl Goldesk {
    pub(super) fn thumbnail(
        id: impl Into<ElementId>,
        image: Arc<Image>,
        cx: &mut Context<Self>,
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
                desk.menu = None;
                desk.image_preview = Some(ImagePreview {
                    image: image.clone(),
                    previous_focus: w.focused(cx),
                });
                w.focus(&desk.focus, cx);
                cx.stop_propagation();
                cx.notify();
            }))
    }

    pub(super) fn close_image_preview(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(preview) = self.image_preview.take() {
            if let Some(focus) = preview.previous_focus {
                w.focus(&focus, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn image_overlay(&self, p: Palette, cx: &mut Context<Self>) -> Option<Deferred> {
        let preview = self.image_preview.as_ref()?;
        let dismiss = || {
            cx.listener(|desk, _, w, cx| {
                cx.stop_propagation();
                desk.close_image_preview(w, cx);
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
                img(preview.image.clone())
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
}
