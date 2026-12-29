use super::*;
use crate::{
    overlay::{Overlay, ThreadOverlay},
    timeline::Line,
};

#[gpui_kit::test]
fn delete_session_requires_confirmation_and_rechecks_drafts(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"待删除的答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    host.type_suggestion("/delete-session", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.overlay.is_none());
        assert_eq!(desk.active.as_ref(), Some(&id));
        assert!(desk.chat().unwrap().input.read(cx).value().is_empty());
        w.input("保存这条会话", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    host.window(cx, |w, cx| {
        w.click("thread-settings", cx);
        w.click("pin-thread", cx);
    });
    host.type_suggestion("/delete-session", cx);
    let cwd = host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert!(w.find("delete-session-dialog").visible());
        w.press("escape", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.overlay.is_none() && desk.workspace.prefs.pinned.contains(&id));
        let chat = desk.chat().unwrap();
        let cwd = chat.handle.cwd().to_owned();
        let input = chat.input.clone();
        w.input("/delete-session", cx);
        w.click("send", cx);
        // 模拟在弹窗显示后返回的草稿，确认时必须重新检查。
        input.update(cx, |s, cx| s.set_value("保留这条草稿", w, cx));
        w.click("confirm-operation", cx);
        assert_eq!(input.read(cx).value().as_str(), "保留这条草稿");
        assert!(host.view.read(cx).ui.overlay.is_none());
        assert!(!host.view.read(cx).workspace.loading);
        input.update(cx, |s, cx| s.set_value("", w, cx));
        cwd
    });
    host.type_suggestion("/delete-session", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        w.click("confirm-operation", cx);
    });
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert!(desk.ui.overlay.is_none() && desk.workspace.sessions.is_empty());
        assert!(!desk.chats.contains_key(&id) && !desk.workspace.prefs.pinned.contains(&id));
        let chat = desk.chat().unwrap();
        assert_ne!(chat.handle.id(), id);
        assert_eq!(chat.handle.cwd(), cwd);
        assert!(chat.history.lines.is_empty());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn delete_session_keeps_a_newer_version_from_another_window(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    host.window(cx, |w, cx| {
        w.input("旧版本", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    host.type_suggestion("/delete-session", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert!(w.find("delete-session-dialog").visible());
    });
    let other = CoreEngine::start(CoreConfig::with_data_dir(host.root.join("data"))).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            other
                .rename_session(id.clone(), "新版本".into())
                .await
                .unwrap();
            other.shutdown().await;
        });
    host.window(cx, |w, cx| w.click("confirm-operation", cx));
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert!(desk.chat().unwrap().stale);
        assert_eq!(desk.active.as_ref(), Some(&id));
        assert!(
            desk.workspace
                .sessions
                .iter()
                .any(|s| s.id == id && s.title.as_deref() == Some("新版本"))
        );
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn archive_from_another_window_hides_saved_rows_and_protects_local_edits(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let row = SharedString::from(format!("thread-{id}"));
    host.window(cx, |w, cx| {
        w.input("其他窗口归档", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    let other = CoreEngine::start(CoreConfig::with_data_dir(host.root.join("data"))).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            other.archive_session(id.clone()).await.unwrap();
            other.shutdown().await;
        });
    host.window(cx, |w, cx| w.click("refresh", cx));
    host.until(cx, |d| !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).chat().unwrap().stale);
        assert!(w.try_find(row.clone()).is_none());
        w.input("本窗口的新草稿", cx);
        assert!(w.find(row).visible());
        w.click("archived-sessions", cx);
    });
    host.until(cx, |d| {
        matches!(
            d.ui.overlay,
            Some(Overlay::Thread(ThreadOverlay::Archived(Some(_))))
        )
    });
    host.window(cx, |w, cx| w.click(("restore-session", 0usize), cx));
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).chat().unwrap().stale);
        w.click("thread-settings", cx);
        w.click("reload-history", cx);
        w.click("confirm-operation", cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.stale);
        assert_eq!(chat.handle.id(), id);
        assert_eq!(chat.input.read(cx).value().as_str(), "本窗口的新草稿");
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn sidebar_archive_keeps_the_active_draft_and_restores_history(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已保存的答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let row = SharedString::from(format!("thread-{id}"));
    let pin = SharedString::from(format!("pin-{id}"));
    let archive = SharedString::from(format!("archive-{id}"));
    host.window(cx, |w, cx| {
        w.input("归档后再继续", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    host.window(cx, |w, cx| w.click("new", cx));
    host.ready(cx);
    let draft = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.input("保持当前的输入", cx);
        w.hover(SharedString::from(format!("thread-{draft}")), cx);
        assert!(
            w.try_find(SharedString::from(format!("archive-{draft}")))
                .is_none()
        );
        w.hover(row.clone(), cx);
        let buttons = (
            w.find(pin.clone()).bounds(),
            w.find(archive.clone()).bounds(),
        );
        assert!(buttons.0.right() <= buttons.1.left());
        assert!(buttons.1.right() <= w.find(row.clone()).bounds().right());
        w.click(pin.clone(), cx);
        assert!(host.view.read(cx).workspace.prefs.pinned.contains(&id));
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&draft));
        w.click(pin.clone(), cx);
        assert!(!host.view.read(cx).workspace.prefs.pinned.contains(&id));
        w.click(pin, cx);
        w.click(archive.clone(), cx);
        assert!(w.find("archive-dialog").visible());
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&draft));
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.overlay.is_none());
        assert!(host.view.read(cx).chats.contains_key(&id));
        w.hover(row.clone(), cx);
        w.click(archive.clone(), cx);
        w.click("confirm-operation", cx);
    });
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&draft));
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "保持当前的输入"
        );
        assert!(!desk.workspace.prefs.pinned.contains(&id));
        assert!(!desk.chats.contains_key(&id) && !desk.workspace.back.contains(&id));
        assert!(w.try_find(row.clone()).is_none());
        w.click("archived-sessions", cx);
    });
    host.until(cx, |d| matches!(&d.ui.overlay, Some(Overlay::Thread(ThreadOverlay::Archived(Some(items)))) if items.len() == 1 && items[0].id == id));
    host.window(cx, |w, cx| w.click(("restore-session", 0usize), cx));
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    host.window(cx, |w, cx| {
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&draft));
        assert!(!host.view.read(cx).chats.contains_key(&id));
        w.click(row.clone(), cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&id));
        assert!(matches!(desk.chat().unwrap().history.lines.last(),
            Some(Line::Assistant(text)) if text == "已保存的答复"));
        w.click("thread-settings", cx);
        w.click("close-thread", cx);
    });
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    // 已关闭的会话同样可以直接从侧栏归档，不应打开新句柄或切走草稿。
    host.window(cx, |w, cx| {
        assert!(!host.view.read(cx).chats.contains_key(&id));
        w.hover(row, cx);
        w.click(archive, cx);
        w.click("confirm-operation", cx);
    });
    host.until(cx, |d| !d.workspace.loading && !d.workspace.refreshing);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert!(desk.workspace.sessions.is_empty() && desk.chats.len() == 1);
        assert_eq!(desk.active.as_ref(), Some(&draft));
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "保持当前的输入"
        );
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}
