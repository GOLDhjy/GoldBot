//! 通过真实会话、回环模型和窗口按钮验证项目记忆。所有数据位于 Fixture 独立目录。
#[cfg(windows)]
mod native;

use super::*;
use crate::settings::Page;

fn ready(host: &Fixture, cx: &mut TestAppContext) {
    host.until(cx, |desk| {
        desk.ui.settings.as_ref().is_some_and(|s| !s.busy())
    });
}

fn store(host: &Fixture, cx: &TestAppContext) -> goldbot_core::ProjectConfiguration {
    cx.read(|cx| {
        let desk = host.view.read(cx);
        desk.engine
            .project_configuration(desk.chat().unwrap().handle.cwd())
            .unwrap()
    })
}

fn open_settings(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.show_settings(Page::Memory, w, cx))
    });
    ready(host, cx);
}

fn enable_memory(host: &Fixture, cx: &mut TestAppContext) {
    open_settings(host, cx);
    assert!(!store(host, cx).memory_enabled());
    host.window(cx, |w, _| assert!(w.try_find("add-memory").is_none()));
    click(host, cx, "use-memory");
    ready(host, cx);
    assert!(store(host, cx).memory_enabled());
    click(host, cx, "back-settings");
}

fn click(host: &Fixture, cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId>) {
    host.window(cx, |w, cx| w.click(id, cx));
}

fn edit_memory(host: &Fixture, cx: &mut TestAppContext, previous: &str, text: &str) {
    host.window(cx, |w, cx| {
        w.press("secondary-a", cx);
        let settings = host.view.read(cx).ui.settings.as_ref().unwrap();
        let input = settings.memory_input(cx);
        assert_eq!(input.value().as_ref(), previous);
        assert_eq!(input.selected_range(), 0..previous.len());
        w.input(text, cx);
        let settings = host.view.read(cx).ui.settings.as_ref().unwrap();
        assert_eq!(settings.memory_input(cx).value().as_ref(), text);
        w.click("add-memory", cx);
    });
}

#[gpui_kit::test]
fn memory_selection_cancel_edit_status_and_checked_replacement(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        json!({"role":"assistant","content":"目录由 models.dev 同步。" }),
    ]);
    let host = Fixture::open(cx, Some(&model));
    enable_memory(&host, cx);
    let memory = store(&host, cx);
    host.window(cx, |w, cx| {
        w.input("请确认模型目录来源\n保留同步记录", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.memory_lines.len() == 2);
    host.window(cx, |w, cx| {
        w.input("未发送的草稿", cx);
        let bounds = w.find(("user-text", 0usize)).bounds();
        let y = bounds.bottom() - px(10.);
        w.drag(
            point(bounds.left() + px(1.), y),
            point(bounds.right() - px(1.), y),
            cx,
        );
        w.click(("save-memory", 0usize), cx);
    });
    ready(&host, cx);
    assert_eq!(
        cx.read(|cx| host
            .view
            .read(cx)
            .ui
            .settings
            .as_ref()
            .unwrap()
            .memory_input(cx)
            .value()),
        "保留同步记录"
    );
    click(&host, cx, "cancel-memory");
    assert!(memory.memory_entries().unwrap().is_empty());
    click(&host, cx, "back-settings");
    click(&host, cx, ("save-memory", 1usize));
    ready(&host, cx);
    edit_memory(
        &host,
        cx,
        "目录由 models.dev 同步。",
        "模型目录通过 models.dev 同步",
    );
    ready(&host, cx);
    let original = memory.memory_entries().unwrap().remove(0);
    assert_eq!(original.text, "模型目录通过 models.dev 同步。");
    assert_eq!(
        original.source.as_ref().unwrap().message,
        goldbot_core::MemoryMessage::Final
    );
    for (action, active, pinned) in [
        ("memory-pin", true, true),
        ("memory-active", false, true),
        ("memory-active", true, true),
        ("memory-pin", true, false),
    ] {
        click(&host, cx, (action, 0usize));
        ready(&host, cx);
        let entry = memory.memory_entries().unwrap().remove(0);
        assert_eq!(entry.source, original.source);
        assert_eq!((entry.active, entry.pinned), (active, pinned));
    }
    assert_eq!(
        memory.memory_entries().unwrap(),
        std::slice::from_ref(&original)
    );
    click(&host, cx, ("memory-replace", 0usize));
    edit_memory(&host, cx, &original.text, "模型目录由本地维护");
    click(&host, cx, "cancel-setting");
    assert_eq!(
        memory.memory_entries().unwrap(),
        std::slice::from_ref(&original)
    );
    click(&host, cx, "add-memory");
    click(&host, cx, "confirm-setting");
    ready(&host, cx);
    let entries = memory.memory_entries().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(!entries[0].active && entries[1].active);
    assert_eq!(entries[0].source, original.source);
    assert!(entries[1].source.is_none());
    assert_eq!(entries[1].text, "模型目录由本地维护。");
    click(&host, cx, "use-memory");
    ready(&host, cx);
    assert!(!memory.memory_enabled());
    host.window(cx, |w, _| {
        assert!(w.try_find(("memory-active", 0usize)).is_none())
    });
    click(&host, cx, "use-memory");
    ready(&host, cx);
    assert_eq!(memory.memory_entries().unwrap(), entries);
    click(&host, cx, ("delete-note", 1usize));
    click(&host, cx, "confirm-setting");
    ready(&host, cx);
    assert_eq!(memory.memory_entries().unwrap().len(), 1);
    click(&host, cx, "back-settings");
    cx.read(|cx| {
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .as_ref(),
            "未发送的草稿"
        )
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn missing_memory_source_never_opens_another_chat(cx: &mut TestAppContext) {
    use goldbot_core::{MemoryMessage, MemorySource};
    let model = TestModel::new(vec![json!({"role":"assistant","content":"保留规则"})]);
    let host = Fixture::open(cx, Some(&model));
    enable_memory(&host, cx);
    host.window(cx, |w, cx| {
        w.input("确认长期约定", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.memory_lines.len() == 2);
    let (engine, handle) = cx.read(|cx| {
        let desk = host.view.read(cx);
        (desk.engine.clone(), desk.chat().unwrap().handle.clone())
    });
    let config = engine.project_configuration(handle.cwd()).unwrap();
    config
        .save_memory_from(
            "持续维护",
            MemorySource::new(handle.id(), 0, MemoryMessage::Final, "保留规则"),
        )
        .unwrap();
    click(&host, cx, "new");
    host.ready(cx);
    let current = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(handle.close()).unwrap();
    rt.block_on(engine.delete_session(handle.id().to_owned()))
        .unwrap();
    open_settings(&host, cx);
    click(&host, cx, ("memory-source", 0usize));
    ready(&host, cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&current));
        assert!(desk.chat().unwrap().history.memory_highlight.is_none());
        assert!(desk.ui.settings.is_some());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn memory_returns_to_exact_renamed_source_while_other_chat_runs(cx: &mut TestAppContext) {
    let (tx, rx) = std::sync::mpsc::channel();
    let model = TestModel::start(
        vec![json!({"role":"assistant","content":"同一个答复"}); 3],
        Some((3, tx)),
    );
    let host = Fixture::open(cx, Some(&model));
    enable_memory(&host, cx);
    let original = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    for i in 1..=2 {
        host.window(cx, |w, cx| {
            w.input("同一个问题", cx);
            w.click("send", cx);
        });
        host.until(cx, |d| {
            d.chat().unwrap().history.memory_lines.len() == i * 2
        });
    }
    click(&host, cx, ("save-memory", 2usize));
    ready(&host, cx);
    click(&host, cx, "add-memory");
    ready(&host, cx);
    click(&host, cx, "back-settings");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(original.set_title("已改名的会话")).unwrap();
    click(&host, cx, "new");
    host.ready(cx);
    let other = host.window(cx, |w, cx| {
        w.input("另一项任务", cx);
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    // 受理后输入框才会清空，先等提交收尾再输入下一条草稿。
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        chat.handle.snapshot().running && !chat.history.submitting
    });
    let stream = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    host.window(cx, |w, cx| {
        assert!(w.try_find(("save-memory", 0usize)).is_none());
        w.input("另一个草稿", cx);
    });
    rt.block_on(original.close()).unwrap();
    host.window(cx, |_, cx| {
        host.view
            .update(cx, |desk, cx| desk.forget_chat(original.id(), cx))
    });
    open_settings(&host, cx);
    click(&host, cx, ("memory-source", 0usize));
    host.until(cx, |d| {
        !d.workspace.loading && d.active.as_deref() == Some(original.id())
    });
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chat().unwrap().history.memory_highlight, Some(2));
        assert_eq!(
            desk.chat().unwrap().handle.snapshot().title.as_deref(),
            Some("已改名的会话")
        );
        assert!(w.find("dismiss-memory-highlight").visible());
        assert!(desk.chats[&other].handle.snapshot().running);
        assert_eq!(
            desk.chats[&other].input.read(cx).value().as_ref(),
            "另一个草稿"
        );
    });
    TestModel::reply(stream, json!({"role":"assistant","content":"后台完成"}));
    host.until(cx, |d| !d.chats[&other].busy());
    host.close(cx);
    assert_eq!(model.requests().len(), 3);
}
