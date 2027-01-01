use super::*;
use crate::{preferences::Preferences, style::SIDEBAR_WIDTH};

#[gpui_kit::test]
fn review_divider_drags_with_bounds_and_remembers_the_width(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.click("review", cx);
        let splitter = w.find("review-splitter").bounds();
        assert_eq!(splitter.size.width, px(6.));
        assert_eq!(w.find("review-pane").bounds().size.width, px(380.));
        // 两个方向都拖到超过限制，松手时鼠标已离开分隔条。
        let start = splitter.center();
        w.drag(start, point(start.x + px(200.), start.y), cx);
        assert_eq!(w.find("review-pane").bounds().size.width, px(340.));
        let start = w.find("review-splitter").bounds().center();
        w.drag(start, point(px(400.), start.y), cx);
        assert_eq!(
            w.find("review-splitter").bounds().left(),
            px(SIDEBAR_WIDTH + 500.)
        );
        assert!(host.view.read(cx).ui.review_drag.is_none());
        let start = w.find("review-splitter").bounds().center();
        w.drag(start, point(start.x + px(40.), start.y), cx);
        assert_eq!(w.find("review-pane").bounds().size.width, px(454.));
        assert!(host.view.read(cx).ui.review_drag.is_none());
    });
    host.until(cx, |desk| {
        Preferences::load(desk.engine.data_dir()).review_width == Some(454)
    });
    for (width, expected) in [(1150., Some(384.)), (900., None), (1260., Some(454.))] {
        cx.simulate_window_resize(host.handle.into(), size(px(width), px(820.)));
        host.window(cx, |w, cx| {
            w.render_frame(cx);
            assert_eq!(w.try_find("review-splitter").is_some(), expected.is_some());
            if let Some(pane) = expected {
                assert_eq!(w.find("review-pane").bounds().size.width, px(pane));
            }
            assert_eq!(host.view.read(cx).workspace.prefs.review_width, Some(454));
        });
    }
    host.close(cx);
}

#[gpui_kit::test]
fn terminal_divider_resizes_the_pane_and_remembers_its_height(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| desk.toggle_terminal(w, cx));
        w.render_frame(cx);
        assert_eq!(w.find("terminal-splitter").bounds().size.height, px(6.));
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(278.));

        // 向上拖过最大高度：终端可占据窗口大部分，只保留标题栏、工具栏和输入区。
        let start = w.find("terminal-splitter").bounds().center();
        w.drag(start, point(start.x, start.y - px(400.)), cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(572.));
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .terminal
                .as_ref()
                .unwrap()
                .read(cx)
                .rows(),
            28
        );
        assert!(w.find("send").bounds().bottom() <= w.find("terminal-splitter").bounds().top());

        // 向下拖过最小高度。
        let start = w.find("terminal-splitter").bounds().center();
        w.drag(start, point(start.x, start.y + px(600.)), cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(152.));
        let start = w.find("terminal-splitter").bounds().center();
        w.drag(start, point(start.x, start.y - px(390.)), cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(542.));
        assert!(host.view.read(cx).ui.terminal_drag.is_none());
        assert_eq!(
            host.view.read(cx).workspace.prefs.terminal_height,
            Some(542)
        );
    });
    host.until(cx, |desk| {
        Preferences::load(desk.engine.data_dir()).terminal_height == Some(542)
    });

    // 小窗口只限制显示尺寸，不覆盖用户保存的高度；放大窗口后恢复。
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(252.));
        assert_eq!(
            host.view.read(cx).workspace.prefs.terminal_height,
            Some(542)
        );
    });
    cx.simulate_window_resize(host.handle.into(), size(px(1260.), px(820.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(542.));
        host.view.update(cx, |desk, cx| desk.toggle_terminal(w, cx));
        w.render_frame(cx);
        assert!(w.try_find("terminal-splitter").is_none());
        host.view.update(cx, |desk, cx| desk.toggle_terminal(w, cx));
        w.render_frame(cx);
        assert_eq!(w.find("terminal-pane").bounds().size.height, px(542.));
        host.view.update(cx, |desk, cx| {
            desk.active_chat_mut().unwrap().stop_terminal(w, cx);
        });
    });
    host.close(cx);
}
