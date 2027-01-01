//! 聊天列表与滑块共用 ListState，只在鼠标拖动期间固定滑块的几何位置。
use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    base::{Scrollbar, ScrollbarHandle, ScrollbarMode},
    *,
};

use crate::style::{Palette, button, col};

pub(super) fn render(
    list: ListState,
    p: Palette,
    observe: impl Fn(&ListState, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    // GPUI 会在首帧和改宽时清除高度提示。等列表预绘完成，再读本帧的视口和行高。
    container_query(move |_, window, cx| {
        observe(&list, window, cx);
        if list.max_offset_for_scrollbar().y <= px(0.) {
            return Empty.into_any_element();
        }
        if list.is_scrolled_to_end().is_none() {
            estimate_missing_heights(&list);
        }

        // 状态隶属于 messages-{id}，离开当前会话即释放。
        let drag = window.use_state(cx, |_, _| Rc::new(Cell::new(None)));
        let handle = MessageScroll {
            list: list.clone(),
            drag: drag.read(cx).clone(),
        };
        // 滚轮到底和折叠后，跟随状态在列表预绘时才更新，回底按钮也要读本帧的状态。
        let view = window.current_view();
        let mut overlay = col()
            .relative()
            .size_full()
            .items_center()
            .child(bar(&handle, p));
        if !list.is_following_tail() {
            overlay = overlay.child(
                div().absolute().bottom_2().child(
                    button("to-end", "arrow-down", "跳到最新消息", p)
                        .rounded_full()
                        .shadow_sm()
                        .bg(p.field)
                        .border_1()
                        .border_color(p.line)
                        .on_click(move |_, _, cx| {
                            list.set_follow_mode(FollowMode::Tail);
                            cx.notify(view);
                        })
                        .test_support(),
                ),
            );
        }
        overlay.into_any_element()
    })
    .absolute()
}

fn bar(handle: &MessageScroll, p: Palette) -> Scrollbar {
    // 透明轨道留在消息的水平内边距中，点击范围宽于实际绘制的滑块。
    Scrollbar::vertical(handle)
        .mode(ScrollbarMode::Always)
        .styles(|styles| {
            styles
                .track(|s| {
                    s.width(px(16.))
                        .bg(transparent_black())
                        .border_color(transparent_black())
                })
                .thumb(|s| {
                    s.width(px(5.))
                        .inset(px(3.))
                        .radius(px(5.))
                        .min_length(px(40.))
                        .bg(p.text.opacity(0.36))
                })
                .thumb_hover(|s| s.width(px(9.)).bg(p.text.opacity(0.56)))
                .thumb_active(|s| s.width(px(9.)).bg(p.text.opacity(0.68)))
        })
}

// 只取视口附近的样本，排除末尾进度行，并限制超长单条回复对估值的影响。
fn estimate_missing_heights(list: &ListState) {
    let first = list.logical_scroll_top().item_ix;
    let mut total = px(0.);
    let mut count = 0;
    for i in (first..list.item_count().saturating_sub(1)).take(12) {
        let Some(bounds) = list.bounds_for_item(i) else {
            break;
        };
        total += bounds.size.height.clamp(px(32.), px(160.));
        count += 1;
    }
    if count > 0 {
        // 已测量行沿用原高度，屏外行进入视口后再由列表更新为真实高度。
        list.clone().with_uniform_item_height(total / count as f32);
    }
}

#[derive(Clone, Copy)]
struct Drag {
    range: Pixels,
    offset: Pixels,
}

#[derive(Clone)]
struct MessageScroll {
    list: ListState,
    drag: Rc<Cell<Option<Drag>>>,
}

// 原生 ListState 的拖动只锁定总高度。上方的估高被实测值替换时，像素偏移也会改变。
// 将手势固定在按下时的轨道上，按比例映射到实时列表，避免滑块离开鼠标或提前触底。
impl ScrollbarHandle for MessageScroll {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        self.list.viewport_bounds()
    }

    fn content_size(&self) -> Size<Pixels> {
        let Some(drag) = self.drag.get() else {
            return self.list.content_size();
        };
        let viewport = self.viewport_bounds().size;
        size(viewport.width, viewport.height + drag.range)
    }

    fn offset(&self) -> Point<Pixels> {
        self.drag
            .get()
            .map_or_else(|| self.list.offset(), |d| point(px(0.), d.offset))
    }

    fn set_offset(&self, mut offset: Point<Pixels>) {
        if let Some(drag) = self.drag.get() {
            // 鼠标松开时组件会重发最后一次位置，期间的重排不应改变阅读锚点。
            if (drag.offset - offset.y).abs() < px(0.01) {
                return;
            }
            self.drag.set(Some(Drag {
                offset: offset.y,
                ..drag
            }));
            // 从当前位置向目标端点按剩余行程插值。流式输出增高后，微移鼠标仍只滚动一小段。
            let current = self.list.offset().y;
            offset.y = if offset.y > drag.offset {
                current * (offset.y / drag.offset)
            } else {
                let end = -self.list.max_offset_for_scrollbar().y;
                let fraction = (drag.offset - offset.y) / (drag.range + drag.offset);
                current + (end - current) * fraction
            };
        }
        self.list.set_offset_from_scrollbar(offset);
    }

    fn start_drag(&self) {
        self.drag.set(Some(Drag {
            range: self.list.max_offset_for_scrollbar().y,
            offset: self.list.scroll_px_offset_for_scrollbar().y,
        }));
    }

    fn end_drag(&self) {
        self.drag.set(None);
    }
}
