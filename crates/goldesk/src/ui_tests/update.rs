use super::*;
use crate::{
    preferences::Preferences,
    update::{Progress, Release, Status},
};

#[gpui_kit::test]
fn update_is_bottom_left_and_checks_all_chats(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.until(cx, |desk| !desk.updating_automation());
    host.window(cx, |w, cx| {
        assert!(w.try_find("download-update").is_none());
        w.input("未发送的草稿", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            assert!(desk.chat().unwrap().input.read(cx).value().is_empty());
            desk.update = Status::Available(Release::test_sample(), None);
            cx.notify();
        });
        w.render_frame(cx);
        let area = w.find("download-update").bounds();
        assert!(area.left() < px(40.) && area.bottom() > px(780.));
        w.click("download-update", cx);
        let desk = host.view.read(cx);
        assert!(desk.update.description().contains("草稿"));
        assert!(
            desk.chats
                .values()
                .any(|chat| chat.input.read(cx).value() == "未发送的草稿")
        );
        w.click("theme", cx);
        w.click("toggle", cx);
    });
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let area = w.find("download-update").bounds();
        assert!(area.left() < px(40.) && area.bottom() > px(460.) && area.bottom() <= px(500.));
        assert!(w.find("send").bounds().bottom() <= area.top());
        host.view.update(cx, |desk, cx| {
            desk.update = Status::Installing(Release::test_sample(), Progress::Downloading(50));
            crate::update::check(desk, cx);
            cx.notify();
        });
        w.render_frame(cx);
        w.click("download-update", cx);
        assert!(host.view.read(cx).update.description().contains("50%"));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn update_settings_persist_and_manual_check_does_not_require_auto(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click("auto-update", cx);
        assert!(host.view.read(cx).workspace.prefs.disable_update_checks);
        // 单测程序没有正式安装目录，检查会在本地拒绝，不能发起 GitHub 请求。
        w.click("check-update", cx);
    });
    host.until(cx, |desk| matches!(desk.update, Status::Failed(_)));
    host.window(cx, |w, cx| {
        assert!(w.try_find("download-update").is_none());
        w.press("escape", cx);
    });
    host.until(cx, |_| {
        Preferences::load(&host.root.join("data")).disable_update_checks
    });
    host.close(cx);
}
