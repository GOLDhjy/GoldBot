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
