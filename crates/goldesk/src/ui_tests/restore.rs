//! 使用同一隔离目录、全新引擎和窗口，验证真实桌面入口的写入与取回。
use super::*;
use goldbot_core::McpPolicy;

impl Fixture {
    fn flush(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        let done = self.window(cx, |_, cx| {
            self.view.update(cx, |desk, cx| desk.flush_pages(cx))
        });
        done.recv_blocking().unwrap();
    }

    fn restart(self, cx: &mut TestAppContext, launch: Launch) -> Self {
        self.flush(cx);
        let engine = cx.read(|cx| self.view.read(cx).engine.clone());
        self.window(cx, |w, _| w.remove_window());
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(engine.shutdown());
        drop(self.view);
        cx.run_until_parked();
        Self::launch(cx, self.root, None, McpPolicy::Disabled, launch)
    }

    fn draft(&self, cx: &TestAppContext) -> String {
        cx.read(|cx| {
            self.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .to_string()
        })
    }
}

#[gpui_kit::test]
fn distinct_new_drafts_restore_without_sending_and_clear_immediately(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.input("甲的未发送文字", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| w.input("乙的未发送文字", cx));
    let host = host.restart(cx, Launch::default());
    assert_eq!(host.draft(cx), "乙的未发送文字");
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(desk.workspace.sessions.is_empty());
        assert_eq!(desk.restore.drafts.len(), 1);
        let key = desk.restore.drafts[0].clone();
        assert!(
            desk.chat()
                .unwrap()
                .handle
                .snapshot()
                .queued_messages
                .is_empty()
        );
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        host.view
            .update(cx, |desk, cx| desk.resume_chat(key, w, cx));
    });
    host.ready(cx);
    assert_eq!(host.draft(cx), "甲的未发送文字");
    let host = host.restart(cx, Launch::default());
    assert_eq!(host.draft(cx), "甲的未发送文字");
    cx.read(|cx| assert!(host.view.read(cx).restore.drafts.is_empty()));
    host.close(cx);
}

#[gpui_kit::test]
fn accepted_text_does_not_return_and_explicit_launch_wins(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已提交"})]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| w.input("只发一次", cx));
    host.flush(cx);
    let id = host.window(cx, |w, cx| {
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.len() == 1
    });
    let host = host.restart(cx, Launch::default());
    assert_eq!(host.draft(cx), "");
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&id));
        assert!(desk.restore.drafts.is_empty());
        assert!(desk.chat().unwrap().scroll.is_following_tail());
        assert!(desk.chat().unwrap().files.is_empty());
        w.input("未发送的本地稿", cx);
    });
    let other = host.root.join("另一个项目");
    fs::create_dir(&other).unwrap();
    let host = host.restart(
        cx,
        Launch {
            project: Some(other.clone()),
            session: None,
        },
    );
    assert_eq!(host.draft(cx), "");
    host.window(cx, |w, cx| {
        assert_eq!(
            host.view.read(cx).chat().unwrap().handle.cwd(),
            other.canonicalize().unwrap()
        );
        host.view.update(cx, |desk, cx| {
            desk.open(host.root.join("测试工作区"), Some(id), w, cx)
        });
    });
    host.ready(cx);
    assert_eq!(host.draft(cx), "未发送的本地稿");
    host.close(cx);
}

#[gpui_kit::test]
fn settings_clear_cancels_pending_saves_and_disable_keeps_input_local(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| w.input("只在这里编辑", cx));
    host.flush(cx);
    host.window(cx, |w, cx| {
        w.input("草稿更新", cx);
        w.click("settings", cx);
        w.scroll(
            ("mode", 1usize),
            ScrollDelta::Pixels(point(px(0.), px(-540.))),
            cx,
        );
        w.click("clear-restore", cx);
    });
    host.flush(cx);
    let dir = host.root.join("data/goldesk-restore");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    assert_eq!(host.draft(cx), "只在这里编辑草稿更新");
    host.window(cx, |w, cx| {
        w.click("toggle-restore", cx);
        assert!(host.view.read(cx).workspace.prefs.disable_restore);
        w.press("escape", cx);
        w.input("关闭后的文字", cx);
    });
    host.flush(cx);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    let project = host.root.join("测试工作区");
    let host = host.restart(
        cx,
        Launch {
            project: Some(project),
            session: None,
        },
    );
    assert_eq!(host.draft(cx), "");
    cx.read(|cx| assert!(host.view.read(cx).workspace.prefs.disable_restore));
    host.close(cx);
}

#[gpui_kit::test]
fn reading_position_and_tail_survive_separate_restarts(cx: &mut TestAppContext) {
    let answer = (0..80)
        .map(|i| format!("第 {i} 节\n\n"))
        .collect::<String>();
    let model = TestModel::new(vec![json!({"role":"assistant","content":answer})]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("长回复", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.len() == 1
    });
    let before = host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let messages = SharedString::from(format!("messages-{}", chat.handle.id()));
        let scroll = chat.scroll.clone();
        w.scroll(messages, ScrollDelta::Pixels(point(px(0.), px(530.))), cx);
        assert!(!scroll.is_following_tail());
        scroll.logical_scroll_top()
    });
    let host = host.restart(cx, Launch::default());
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.scroll.is_following_tail());
        assert_eq!(chat.scroll.logical_scroll_top(), before);
        w.click("to-end", cx);
    });
    let host = host.restart(cx, Launch::default());
    cx.read(|cx| {
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .scroll
                .is_following_tail()
        )
    });
    host.close(cx);
}

#[gpui_kit::test]
fn queue_and_approval_are_never_replayed(cx: &mut TestAppContext) {
    let (host, _model, handle) = project_and_tools::awaiting_write(cx, None);
    host.window(cx, |w, cx| w.input("原稿将加入队列", cx));
    host.flush(cx);
    host.window(cx, |w, cx| w.press("alt-enter", cx));
    assert_eq!(handle.snapshot().queued_messages, ["原稿将加入队列"]);
    host.flush(cx);
    assert_eq!(
        fs::read_dir(host.root.join("data/goldesk-restore"))
            .unwrap()
            .count(),
        2
    );
    host.window(cx, |w, cx| w.click("stop", cx));
    host.until(cx, |d| !d.chat().unwrap().busy());
    let host = host.restart(cx, Launch::default());
    assert_eq!(host.draft(cx), "");
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.busy());
        assert!(chat.history.approvals.is_empty());
        assert!(chat.handle.snapshot().queued_messages.is_empty());
        assert!(!chat.handle.cwd().join("pending.txt").exists());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn missing_saved_session_never_transfers_its_draft(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已保存"})]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("临时会话", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.len() == 1
    });
    let handle = host.window(cx, |w, cx| {
        w.input("只属于原会话", cx);
        host.view.read(cx).chat().unwrap().handle.clone()
    });
    host.flush(cx);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.delete())
        .unwrap();
    let host = host.restart(cx, Launch::default());
    assert_eq!(host.draft(cx), "");
    cx.read(|cx| assert_ne!(host.view.read(cx).active.as_deref(), Some(handle.id())));
    host.close(cx);
}
