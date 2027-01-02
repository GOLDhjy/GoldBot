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
        self.shutdown(cx);
        self.window(cx, |w, _| w.remove_window());
        drop(self.view);
        cx.run_until_parked();
        Self::launch(cx, self.root, None, McpPolicy::Disabled, launch, None)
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
fn close_persists_pending_draft_before_gpui_quits(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| w.input("退出前的草稿", cx));
    let data = host.root.join("data");
    cx.executor().set_block_on_ticks(0..=0);
    cx.on_quit(move || {
        let dir = data.join("goldesk-restore");
        let read = |path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
        let index = read(dir.join("index.json"));
        let revision = index["entries"][0]["revision"].as_str().unwrap();
        let record = read(dir.join(format!("{revision}.json")));
        assert_eq!(record["page"]["text"], "退出前的草稿");
        assert!(read(data.join("goldesk.json")).is_object());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn permissions_follow_local_consent_and_explicit_downgrades_after_restart(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode::{Off, Plan, Yolo};
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已提交"})]);
    let host = Fixture::first_launch(cx, Some(&model), McpPolicy::Disabled, |_| {}, true);
    let check = |host: &Fixture, cx: &mut TestAppContext, expected| {
        host.window(cx, |w, cx| {
            let mode = host
                .view
                .read(cx)
                .chat()
                .unwrap()
                .handle
                .snapshot()
                .settings
                .mode;
            assert_eq!(mode, expected);
            assert!(
                w.find("mode")
                    .label()
                    .unwrap()
                    .contains(crate::composer::mode_info(mode).1)
            );
        })
    };
    let select = |host: &Fixture, cx: &mut TestAppContext, index: usize| {
        host.window(cx, |w, cx| {
            w.click("mode", cx);
            w.click(("option", index), cx);
        });
        host.until(cx, |d| !d.chat().unwrap().changing);
    };
    check(&host, cx, Yolo);
    host.window(cx, |w, cx| {
        w.input("默认权限", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.len() == 1
    });
    let host = host.restart(cx, Launch::default());
    check(&host, cx, Yolo);
    // 共享历史只保存 agent。之后每次更改都不再发消息。
    select(&host, cx, 1);
    let host = host.restart(cx, Launch::default());
    check(&host, cx, Off);
    host.window(cx, |w, cx| w.click("new", cx));
    host.ready(cx);
    check(&host, cx, Yolo);
    select(&host, cx, 0);
    let host = host.restart(cx, Launch::default());
    check(&host, cx, Plan);
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn declined_default_can_be_changed_and_session_grants_revoked(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode::{Off, Yolo};
    let host = Fixture::start(cx).restart(cx, Launch::default());
    let settings = |host: &Fixture, cx: &mut TestAppContext| {
        host.window(cx, |w, cx| {
            w.click("settings", cx);
            w.scroll(
                ("mode", 1usize),
                ScrollDelta::Pixels(point(px(0.), px(-540.))),
                cx,
            );
        });
    };
    settings(&host, cx);
    host.window(cx, |w, cx| {
        w.click(("default-mode", 2usize), cx);
        w.click("confirm-full", cx);
    });
    host.until(cx, |d| !d.permissions.saving());
    host.window(cx, |w, cx| {
        assert_eq!(host.view.read(cx).permissions.policy.default, Yolo);
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .handle
                .snapshot()
                .settings
                .mode,
            Off
        );
        w.press("escape", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .handle
                .snapshot()
                .settings
                .mode,
            Yolo
        );
        w.click("mode", cx);
        w.click(("option", 2usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().changing);
    settings(&host, cx);
    host.window(cx, |w, cx| {
        w.click(("default-mode", 1usize), cx);
        w.press("escape", cx);
    });
    let host = host.restart(cx, Launch::default());
    assert_eq!(
        cx.read(|cx| host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .settings
            .mode),
        Yolo
    );
    settings(&host, cx);
    host.window(cx, |w, cx| {
        w.click("remember-modes", cx);
        w.click("remember-modes", cx);
        w.press("escape", cx);
    });
    let host = host.restart(cx, Launch::default());
    assert_eq!(
        cx.read(|cx| host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .settings
            .mode),
        Off
    );
    host.close(cx);
}

#[gpui_kit::test]
fn permission_save_failures_block_grants_but_allow_downgrades(cx: &mut TestAppContext) {
    use goldbot_core::types::AssistMode::Off;
    let host = Fixture::first_launch(cx, None, McpPolicy::Disabled, |_| {}, true);
    let path = host.root.join("data/goldesk-permissions.lock");
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    lock.lock().unwrap();
    for index in [1usize, 2] {
        host.window(cx, |w, cx| {
            w.click("mode", cx);
            w.click(("option", index), cx);
            if index == 2 {
                w.click("confirm-full", cx);
            }
        });
        host.until(cx, |d| !d.chat().unwrap().changing);
        cx.read(|cx| {
            let desk = host.view.read(cx);
            assert!(desk.permissions.error.is_some());
            assert_eq!(desk.chat().unwrap().handle.snapshot().settings.mode, Off);
        });
    }
    drop(lock);
    host.close(cx);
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
