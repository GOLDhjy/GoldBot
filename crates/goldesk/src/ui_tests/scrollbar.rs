use super::*;
use gpui_kit::{Bounds, ListState, MouseButton, Pixels, VisualTestContext};

fn message(i: usize) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::UserText {
        text: format!("第 {i} 条测试消息"),
    })
}

// 直接检查实际绘制的滑块，列表的偏移量无法反映抓取时滑块是否跳动。
fn thumb(w: &Window, scroll: &ListState) -> Option<Bounds<Pixels>> {
    let viewport = scroll.viewport_bounds();
    w.painted_quads().into_iter().find_map(|q| {
        let b = q.bounds.map(|v| px(v.0 / w.scale_factor()));
        (b.left() >= viewport.right() - px(16.)
            && b.right() <= viewport.right()
            && b.top() >= viewport.top()
            && b.bottom() <= viewport.bottom()
            && b.size.height >= px(30.)
            && q.background
                .as_solid()
                .is_some_and(|bg| bg.a > 0. && bg.a < 1.))
        .then_some(b)
    })
}

#[gpui_kit::test]
fn first_frame_scrollbar_reaches_long_history_and_preserves_the_reading_position(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    let (id, scroll) = host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(&id, (0..10_000).map(message).collect(), cx)
        });
        w.render_frame(cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        // 未经滚轮预热，首帧已计入远处尚未布局的消息。
        assert!(scroll.max_offset_for_scrollbar().y > px(300_000.));
        assert_eq!(scroll.is_scrolled_to_end(), Some(true));
        let bounds = scroll.viewport_bounds();
        assert!(bounds.bottom() < w.find("send").bounds().top());
        let first = thumb(w, &scroll).unwrap();
        assert!(first.size.height < px(45.));
        // 在细滑块左侧的透明命中区抓取，拖到轨道正中。
        let x = bounds.right() - px(13.);
        w.drag(point(x, first.center().y), point(x, bounds.center().y), cx);
        assert!((4800..5200).contains(&scroll.logical_scroll_top().item_ix));
        assert!(!scroll.is_following_tail());
        assert!(w.find("to-end").bounds().right() < x);
        (id, scroll)
    });

    let reading = scroll.logical_scroll_top();
    cx.simulate_window_resize(host.handle.into(), size(px(1050.), px(680.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert_eq!(scroll.logical_scroll_top(), reading);
        assert!(scroll.max_offset_for_scrollbar().y > px(300_000.));
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let second = host.view.read(cx).active.clone().unwrap();
        assert_ne!(second, id);
        host.view
            .update(cx, |desk, cx| desk.receive(&second, vec![message(1)], cx));
        w.render_frame(cx);
        let short = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(short.max_offset_for_scrollbar().y, px(0.));
        assert!(thumb(w, &short).is_none());
        let bounds = short.viewport_bounds();
        let x = bounds.right() - px(6.);
        w.drag(
            point(x, bounds.bottom() - px(20.)),
            point(x, bounds.top()),
            cx,
        );
        assert!(short.is_following_tail());
        assert!(w.try_find("to-end").is_none());

        w.click("back", cx);
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&id));
        assert_eq!(scroll.logical_scroll_top(), reading);
        let bounds = scroll.viewport_bounds();
        let x = bounds.right() - px(6.);
        w.drag(point(x, bounds.center().y), point(x, bounds.top()), cx);
        assert_eq!(scroll.logical_scroll_top(), Default::default());
        assert!(w.find(("copy-user", 0usize)).visible());
        w.drag(
            point(x, bounds.top() + px(20.)),
            point(x, bounds.bottom()),
            cx,
        );
        assert!(scroll.is_following_tail());
        assert_eq!(scroll.is_scrolled_to_end(), Some(true));
        assert!(w.find(("copy-user", 9999usize)).visible());
        assert!(w.try_find("to-end").is_none());

        let messages = SharedString::from(format!("messages-{id}"));
        let wheel = |y| ScrollDelta::Pixels(point(px(0.), px(y)));
        w.scroll(messages.clone(), wheel(450.), cx);
        assert!(!scroll.is_following_tail());
        w.scroll(messages, wheel(-900.), cx);
        assert!(scroll.is_following_tail());
        assert!(w.try_find("to-end").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn scrollbar_drag_keeps_its_range_during_streaming_and_rejoins_the_tail(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let mut window = VisualTestContext::from_window(host.handle.into(), cx);
    let append = |w: &mut Window, cx: &mut App| {
        host.view.update(cx, |desk, cx| {
            let id = desk.active.clone().unwrap();
            desk.receive(
                &id,
                vec![CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                    text: "追加输出\n\n".repeat(50),
                })],
                cx,
            );
        });
        w.render_frame(cx);
    };
    window.update(append);
    let scroll = cx.read(|cx| host.view.read(cx).chat().unwrap().scroll.clone());
    let bounds = scroll.viewport_bounds();
    let normal = window.update(|w, cx| {
        cx.set_reduce_motion(true);
        thumb(w, &scroll).unwrap()
    });
    let bottom = normal.center();
    let x = bottom.x;
    let middle = point(x, bounds.center().y);
    let initial = scroll.max_offset_for_scrollbar().y;
    assert!(initial > bounds.size.height);
    window.simulate_mouse_move(bottom, None, Default::default());
    window.update(|w, cx| {
        w.render_frame(cx);
        assert!(thumb(w, &scroll).unwrap().size.width > normal.size.width);
    });
    window.simulate_mouse_down(bottom, MouseButton::Left, Default::default());
    window.simulate_mouse_move(middle, MouseButton::Left, Default::default());
    let grabbed = window.update(|w, cx| {
        w.render_frame(cx);
        thumb(w, &scroll).unwrap()
    });
    assert!((grabbed.center().y - middle.y).abs() <= px(1.));
    let reading = scroll.logical_scroll_top();
    assert!(!scroll.is_following_tail());
    window.update(append);
    assert_eq!(window.update(|w, _| thumb(w, &scroll)), Some(grabbed));
    assert_eq!(scroll.logical_scroll_top(), reading);
    let before = scroll.scroll_px_offset_for_scrollbar().y;
    window.simulate_mouse_move(
        point(x, middle.y + px(1.)),
        MouseButton::Left,
        Default::default(),
    );
    window.update(|w, cx| w.render_frame(cx));
    let distance = before - scroll.scroll_px_offset_for_scrollbar().y;
    assert!(distance > px(0.) && distance < px(50.), "{distance:?}");
    window.simulate_mouse_move(bottom, MouseButton::Left, Default::default());
    window.simulate_mouse_up(bottom, MouseButton::Left, Default::default());
    window.update(|w, cx| w.render_frame(cx));
    assert!(scroll.is_following_tail());
    assert!(scroll.max_offset_for_scrollbar().y > initial);
    assert!(window.update(|w, _| thumb(w, &scroll).unwrap().size.height) < normal.size.height);
    window.update(append);
    assert_eq!(scroll.is_scrolled_to_end(), Some(true));
    host.close(cx);
}

#[gpui_kit::test]
fn measuring_taller_rows_above_the_viewport_keeps_the_thumb_under_the_mouse(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    let mut window = VisualTestContext::from_window(host.handle.into(), cx);
    let (scroll, start) = window.update(|w, cx| {
        // 首屏只有短消息，向上拖动时预绘区会遇到未测量的长行。
        let batch = (0..80)
            .map(|i| {
                if i < 60 && i % 2 == 0 {
                    CoreEvent::HistoryAppended(HistoryItem::UserText {
                        text: "长消息\n".repeat(20),
                    })
                } else {
                    message(i)
                }
            })
            .collect();
        let id = host.view.read(cx).active.clone().unwrap();
        host.view
            .update(cx, |desk, cx| desk.receive(&id, batch, cx));
        w.render_frame(cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        let start = thumb(w, &scroll).unwrap().center();
        (scroll, start)
    });
    window.simulate_mouse_move(start, None, Default::default());
    window.simulate_mouse_down(start, MouseButton::Left, Default::default());
    let middle = point(start.x, scroll.viewport_bounds().center().y);
    window.simulate_mouse_move(middle, MouseButton::Left, Default::default());
    window.update(|w, cx| {
        w.render_frame(cx);
        assert!((thumb(w, &scroll).unwrap().center().y - middle.y).abs() <= px(1.));
    });
    let reading = scroll.logical_scroll_top();
    window.simulate_mouse_up(middle, MouseButton::Left, Default::default());
    window.update(|w, cx| w.render_frame(cx));
    assert_eq!(scroll.logical_scroll_top(), reading);
    host.close(cx);
}
