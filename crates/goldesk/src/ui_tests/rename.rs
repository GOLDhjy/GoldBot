use super::*;
use crate::timeline::Line;

fn open_from_sidebar(row: &SharedString, w: &mut Window, cx: &mut App) {
    w.right_click(row.clone(), cx);
    w.click("rename", cx);
    assert!(w.find("rename-dialog").visible());
}

fn wait_for_title(host: &Fixture, id: &str, title: &str, cx: &mut TestAppContext) {
    host.until(cx, |d| {
        !d.workspace.loading
            && !d.workspace.refreshing
            && d.chats.get(id).is_none_or(|chat| !chat.busy())
            && d.ui.project_popup.is_none()
            && d.workspace
                .sessions
                .iter()
                .any(|s| s.id == id && s.title.as_deref() == Some(title))
    });
}

#[gpui_kit::test]
fn renaming_closed_history_keeps_the_active_draft_and_survives_reopen(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已保存的答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let draft = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    host.window(cx, |w, cx| {
        w.input("未发送的草稿", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    let id = host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        w.input("原始问题", cx);
        w.click("send", cx);
        id
    });
    wait_for_title(&host, &id, "原始问题", cx);
    host.window(cx, |w, cx| {
        w.click("thread-settings", cx);
        w.click("close-thread", cx);
    });
    host.until(cx, |d| {
        !d.workspace.loading && !d.workspace.refreshing && !d.chats.contains_key(&id)
    });

    let row = SharedString::from(format!("thread-{id}"));
    host.window(cx, |w, cx| {
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&draft));
        open_from_sidebar(&row, w, cx);
        // 不点击输入框或手动全选，直接验证焦点和选区落在目标会话的原标题上。
        let copy = if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        };
        w.press(copy, cx);
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().unwrap(),
            "原始问题"
        );
        w.input("  历史  新标题  ", cx);
        w.press("enter", cx);
    });
    wait_for_title(&host, &id, "历史 新标题", cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(w.try_find("rename-dialog").is_none());
        assert!(!desk.chats.contains_key(&id));
        assert_eq!(desk.active.as_ref(), Some(&draft));
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "未发送的草稿"
        );
        w.click(row, cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.id(), id);
        assert_eq!(chat.handle.snapshot().title.as_deref(), Some("历史 新标题"));
        assert!(matches!(chat.history.lines.last(),
            Some(Line::Assistant(text)) if text == "已保存的答复"));
        w.click("thread-settings", cx);
        w.click("rename", cx);
        assert!(w.find("rename-dialog").visible());
        w.input("从顶栏修改", cx);
        w.click("save-title", cx);
    });
    wait_for_title(&host, &id, "从顶栏修改", cx);
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.snapshot().title.as_deref(), Some("从顶栏修改"));
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn empty_chat_can_be_named_and_is_no_longer_reused_for_new_chats(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let row = SharedString::from(format!("thread-{id}"));
    host.window(cx, |w, cx| {
        open_from_sidebar(&row, w, cx);
        w.input("不保存", cx);
        w.press("escape", cx);
        assert!(w.try_find("rename-dialog").is_none());
        open_from_sidebar(&row, w, cx);
        w.input("   ", cx);
        w.press("enter", cx);
        assert!(w.find("rename-dialog").visible());
        w.click("cancel-rename", cx);
        assert!(w.try_find("rename-dialog").is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.handle.snapshot().title.is_none());
        open_from_sidebar(&row, w, cx);
        w.input("留给后续的空会话", cx);
        w.click("save-title", cx);
    });
    wait_for_title(&host, &id, "留给后续的空会话", cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.lines.is_empty() && chat.input.read(cx).value().is_empty());
        assert_eq!(
            chat.handle.snapshot().title.as_deref(),
            Some("留给后续的空会话")
        );
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_ne!(desk.active.as_ref(), Some(&id));
        assert!(w.find(row).visible());
        assert!(desk.chat().unwrap().handle.snapshot().title.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn naming_one_of_two_drafts_preserves_its_first_message_and_title(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"收到"})]);
    let host = Fixture::open(cx, Some(&model));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let row = SharedString::from(format!("thread-{id}"));
    host.window(cx, |w, cx| {
        w.input("暂存的第一条消息", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        open_from_sidebar(&row, w, cx);
        w.input("周报", cx);
        w.press("enter", cx);
    });
    wait_for_title(&host, &id, "周报", cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_ne!(desk.active.as_ref(), Some(&id));
        assert!(desk.chat().unwrap().handle.snapshot().title.is_none());
        w.click(row, cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "暂存的第一条消息");
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && matches!(chat.history.lines.last(), Some(Line::Assistant(_)))
    });
    wait_for_title(&host, &id, "周报", cx);
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}
