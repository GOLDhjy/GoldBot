//! 使用真实临时仓库与 GPUI 事件，模型只监听本机回环地址。
use gpui_kit::{Focusable, Modifiers, MouseButton, VisualTestContext};

use super::*;

const FILE: &str = "示例 [1] #.txt";

fn prepare(host: &Fixture, cx: &mut TestAppContext) -> PathBuf {
    host.until(cx, |d| !d.chat().unwrap().checking_git);
    let root = host.root.join("测试工作区").canonicalize().unwrap();
    git(&root, &["init", "-b", "main"]);
    git(&root, &["config", "core.autocrlf", "false"]);
    let write = |name| {
        fs::write(
            root.join(FILE),
            format!("{name}首行\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n{name}末行\n"),
        )
        .unwrap();
    };
    write("原始");
    git(&root, &["add", "--", FILE]);
    git(&root, &["commit", "-m", "base"]);
    write("索引");
    git(&root, &["add", "--", FILE]);
    write("本地");
    fs::write(root.join("另一份.md"), "~~~\n说明\n~~~\n").unwrap();
    root
}

fn change(root: &Path, file: &str, staged: bool) -> usize {
    goldbot_core::git::status(root)
        .unwrap()
        .changes
        .iter()
        .position(|c| c.path == file && c.staged == staged)
        .unwrap()
}

fn click(host: &Fixture, cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId>) {
    host.window(cx, |w, cx| w.click(id, cx));
    cx.run_until_parked();
    host.window(cx, |w, cx| w.render_frame(cx));
}

fn open(host: &Fixture, cx: &mut TestAppContext) {
    click(host, cx, "review");
    click(host, cx, "tab-review");
}

fn tab_to(host: &Fixture, cx: &mut TestAppContext, id: impl Into<gpui_kit::ElementId>) {
    let id = id.into();
    for _ in 0..16 {
        let focused = host.window(cx, |w, cx| {
            w.press("tab", cx);
            w.find(id.clone()).focused() == Some(true)
        });
        if focused {
            host.window(cx, |w, cx| {
                w.render_frame(cx);
                assert!(
                    w.find(id.clone()).visible(),
                    "{id:?} {:?}",
                    w.find(id.clone()).bounds()
                );
            });
            return;
        }
    }
    panic!("Tab 无法聚焦 {id:?}");
}

#[gpui_kit::test]
fn review_staging_group_row_and_filtered_actions(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    let path = root.join(FILE);
    let working = fs::read(&path).unwrap();
    open(&host, cx);
    let i = change(&root, FILE, true);
    host.window(cx, |w, cx| {
        w.hover(("change", i), cx);
        w.render_frame(cx);
        assert!(w.find(("toggle-file", i)).visible());
    });
    click(&host, cx, ("toggle-file", i));
    assert!(!goldbot_core::git::status(&root).unwrap().can_commit());
    assert_eq!(fs::read(&path).unwrap(), working);
    click(&host, cx, "review-filter");
    host.window(cx, |w, cx| {
        w.input(".md", cx);
        w.render_frame(cx);
    });
    click(&host, cx, "stage-group");
    let status = goldbot_core::git::status(&root).unwrap();
    assert_eq!(status.changes.iter().filter(|c| c.staged).count(), 1);
    assert!(
        status
            .changes
            .iter()
            .any(|c| c.path == "另一份.md" && c.staged)
    );
    click(&host, cx, "unstage-group");
    assert!(!goldbot_core::git::status(&root).unwrap().can_commit());
    assert_eq!(fs::read(&path).unwrap(), working);
    host.close(cx);
}

#[gpui_kit::test]
fn review_staging_rechecks_files_and_refreshes_after_rejection(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    open(&host, cx);
    let index = git(&root, &["ls-files", "--stage"]);
    fs::write(root.join("另一份.md"), "外部修改").unwrap();
    click(&host, cx, "stage-group");
    assert_eq!(git(&root, &["ls-files", "--stage"]), index);
    click(&host, cx, "stage-group");
    assert!(
        goldbot_core::git::status(&root)
            .unwrap()
            .changes
            .iter()
            .all(|c| c.staged)
    );
    assert_eq!(git(&root, &["show", ":另一份.md"]), "外部修改");
    host.close(cx);
}

#[gpui_kit::test]
fn review_staging_ctrl_shift_and_all(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    fs::write(root.join("third.txt"), "third").unwrap();
    open(&host, cx);
    let status = goldbot_core::git::status(&root).unwrap();
    let rows = status
        .changes
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.staged)
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 3);
    let mut win = VisualTestContext::from_window(host.handle.into(), cx);
    for (row, shift) in [(rows[0], false), (rows[2], true), (rows[1], false)] {
        let point = win.update(|w, _| w.find(("change", row)).bounds().center());
        let modifiers = Modifiers {
            control: !shift,
            shift,
            ..Default::default()
        };
        win.simulate_mouse_down(point, MouseButton::Left, modifiers);
        win.simulate_mouse_up(point, MouseButton::Left, modifiers);
        win.update(|w, cx| w.render_frame(cx));
    }
    click(&host, cx, "stage-group");
    let now = goldbot_core::git::status(&root).unwrap();
    let unstaged = now.changes.iter().filter(|c| !c.staged).collect::<Vec<_>>();
    assert_eq!(unstaged, [&status.changes[rows[1]]]);
    click(&host, cx, "stage-group");
    assert!(
        goldbot_core::git::status(&root)
            .unwrap()
            .changes
            .iter()
            .all(|c| c.staged)
    );
    click(&host, cx, "unstage-group");
    assert!(!goldbot_core::git::status(&root).unwrap().can_commit());
    assert_eq!(fs::read(root.join("third.txt")).unwrap(), b"third");
    host.close(cx);
}

#[gpui_kit::test]
fn review_comments_reach_the_model_only_on_send(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已收到评论"})]);
    let host = Fixture::open(cx, Some(&model));
    let root = prepare(&host, cx);
    let image = paste_bitmap(&host, cx);
    let before = git(&root, &["status", "--porcelain"]);
    let id = host.window(cx, |w, cx| {
        w.input("请检查", cx);
        w.press("shift-left", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    open(&host, cx);
    click(&host, cx, ("change", change(&root, FILE, false)));
    let status = goldbot_core::git::status(&root).unwrap();
    let original = status
        .preview(&status.changes[change(&root, FILE, false)])
        .unwrap()
        .diff;
    host.window(cx, |w, cx| {
        w.click("copy-file", cx);
        assert!(original.starts_with("diff --git ") && original.contains("@@ -10,4 +10,4 @@"));
        assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), original);
        let second = ("comment-hunk", 1usize);
        assert!(w.find(("comment-hunk", 0usize)).visible());
        w.hover(second, cx);
        w.click(second, cx);
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.show_review && chat.input.focus_handle(cx).is_focused(w));
        let draft = chat.input.read(cx).value();
        let heading =
            format!("请检查\n\nGit · 工作区（未暂存） · \"{FILE}\" · 旧 10–13 → 新 10–13");
        assert!(
            draft.starts_with(&format!("{heading}\n~~~diff\n@@ -10,4 +10,4 @@")),
            "{draft}"
        );
        assert!(draft.ends_with("\n 10\n 11\n 12\n-索引末行\n+本地末行\n~~~\n评论："));
        assert!(!draft.contains("首行"));
        w.input("再看末行", cx);
    });
    click(&host, cx, ("change", change(&root, FILE, true)));
    click(&host, cx, ("comment-hunk", 0usize));
    host.window(cx, |w, cx| {
        w.input("首行需要修改吗", cx);
        w.press("backspace", cx);
        w.input("。", cx);
    });
    click(&host, cx, ("change", change(&root, "另一份.md", false)));
    click(&host, cx, ("comment-hunk", 0usize));
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().contains("另一份.md"));
        w.press(
            if cfg!(target_os = "macos") {
                "cmd-z"
            } else {
                "ctrl-z"
            },
            cx,
        );
        let chat = host.view.read(cx).chat().unwrap();
        let draft = chat.input.read(cx).value();
        assert!(!draft.contains("另一份.md"));
        let heading = format!("评论：再看末行\n\nGit · 已暂存 · \"{FILE}\" · 旧 1–4 → 新 1–4");
        let body =
            "~~~diff\n@@ -1,4 +1,4 @@\n-原始首行\n+索引首行\n 2\n 3\n 4\n~~~\n评论：首行需要修改。";
        assert!(draft.ends_with(&format!("{heading}\n{body}")), "{draft}");
        assert_eq!(chat.files.len(), 1);
        w.click("new", cx);
    });
    host.ready(cx);
    let expected = host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().is_empty() && chat.files.is_empty());
        w.input("其他对话", cx);
        host.view
            .update(cx, |desk, cx| desk.select(id.clone(), true, w, cx));
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.busy() && chat.history.lines.is_empty());
        assert_eq!(chat.files.len(), 1);
        let draft = chat.input.read(cx).value();
        assert!(draft.contains("再看末行") && draft.ends_with("首行需要修改。"));
        assert!(!model.server.is_finished());
        assert_eq!(git(&root, &["status", "--porcelain"]), before);
        w.click("send", cx);
        draft
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && !chat.history.source_rows.is_empty()
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let message = requests[0]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["role"], "user");
    assert_eq!(message["content"][0]["image_url"]["url"], image);
    assert_eq!(message["content"][1]["text"], expected.as_str());
}

#[gpui_kit::test]
fn finding_during_approval_preserves_queue_and_review_draft_until_stop(cx: &mut TestAppContext) {
    let (host, model, handle) = super::super::project_and_tools::awaiting_write(cx, None);
    let root = prepare(&host, cx);
    host.window(cx, |w, cx| {
        w.input("排队检查", cx);
        w.press("alt-enter", cx);
        assert_eq!(handle.snapshot().queued_messages, ["排队检查"]);
        w.input("草稿", cx);
    });
    let image = paste_bitmap(&host, cx);
    open(&host, cx);
    click(&host, cx, ("change", change(&root, FILE, false)));
    click(&host, cx, ("comment-hunk", 0usize));
    let draft = host.window(cx, |w, cx| {
        w.input("保留这一行", cx);
        let draft = host.view.read(cx).chat().unwrap().input.read(cx).value();
        assert!(draft.starts_with("草稿\n\nGit · 工作区（未暂存）"));
        assert!(draft.contains("+本地首行") && draft.ends_with("评论：保留这一行"));
        w.press("secondary-f", cx);
        w.input("测试待审批写入", cx);
        draft
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let find = chat.find.as_ref().unwrap();
        assert!(find.input.focus_handle(cx).is_focused(w));
        assert_eq!(find.label(), "1 / 1");
        w.press("enter", cx);
        w.press("shift-enter", cx);
        w.press("alt-enter", cx);
        w.press("escape", cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.find.is_none() && chat.input.focus_handle(cx).is_focused(w));
        assert!(!chat.history.submitting && !chat.history.approvals.is_empty());
        assert!(chat.history.notice.is_none());
        assert!(handle.snapshot().running);
        assert_eq!(handle.snapshot().queued_messages, ["排队检查"]);
        assert_eq!(chat.input.read(cx).value(), draft);
        assert!(w.find("send").visible() && w.try_find("stop").is_none());
        w.press("escape", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.drafts.returned.len() == 1
    });
    host.window(cx, |w, cx| {
        assert!(handle.snapshot().queued_messages.is_empty());
        w.click(("take-back", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.drafts.returned[0].text, "排队检查");
        assert_eq!(chat.input.read(cx).value(), draft);
        assert_eq!(chat.files.len(), 1);
        let goldbot_core::HistoryEvent::Image { image: kept, .. } = &chat.files[0].event else {
            panic!("取回队列消息不应覆盖图片附件");
        };
        assert_eq!(
            format!("data:image/png;base64,{}", kept.base64_data()),
            image
        );
    });
    assert!(!root.join("pending.txt").exists());
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn review_comments_keyboard_returns_to_compact_chat(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    host.window(cx, |w, cx| w.input("原草稿", cx));
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(540.)));
    open(&host, cx);
    click(&host, cx, ("change", change(&root, FILE, false)));
    tab_to(&host, cx, ("comment-hunk", 0usize));
    host.window(cx, |w, cx| {
        assert!(w.try_find("send").is_none());
        w.press("enter", cx);
    });
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find("send").visible());
        assert!(w.try_find("review-pane").is_none());
        w.input("保留本地首行", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.focus_handle(cx).is_focused(w));
        let draft = chat.input.read(cx).value();
        assert!(draft.starts_with("原草稿\n\nGit · 工作区（未暂存）"));
        assert!(draft.ends_with("评论：保留本地首行"));
        assert!(chat.history.lines.is_empty() && !chat.busy());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn later_hunks_are_reachable_past_the_preview_limit(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    let file = root.join("long.txt");
    let middle = "上下文\n".repeat(12);
    fs::write(&file, format!("{}{}原文\n", "旧行\n".repeat(608), middle)).unwrap();
    git(&root, &["add", "long.txt"]);
    fs::write(&file, format!("{middle}最终行\n")).unwrap();
    open(&host, cx);
    click(&host, cx, ("change", change(&root, "long.txt", false)));
    let second = ("comment-hunk", 1usize);
    host.window(cx, |w, _| assert!(w.try_find(second).is_none()));
    tab_to(&host, cx, "more-diff");
    host.window(cx, |w, cx| w.press("enter", cx));
    tab_to(&host, cx, second);
    host.window(cx, |w, cx| w.press("space", cx));
    cx.read(|cx| {
        let draft = host.view.read(cx).chat().unwrap().input.read(cx).value();
        assert!(draft.contains("+最终行"));
        assert!(!draft.contains("-旧行"));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn review_comments_refresh_and_binary_clear_old_actions(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = prepare(&host, cx);
    fs::write(root.join("binary.bin"), [0, 1, 2]).unwrap();
    git(&root, &["add", "binary.bin"]);
    fs::write(root.join("empty.txt"), "").unwrap();
    fs::write(root.join("cannot-preview.bin"), [0, 1, 2]).unwrap();
    open(&host, cx);
    let first = ("comment-hunk", 0usize);
    click(&host, cx, ("change", change(&root, FILE, false)));
    host.window(cx, |w, _| assert!(w.find(first).visible()));
    click(&host, cx, ("change", change(&root, "binary.bin", true)));
    host.window(cx, |w, _| assert!(w.try_find(first).is_none()));
    click(&host, cx, ("change", change(&root, "empty.txt", false)));
    host.window(cx, |w, _| assert!(w.try_find(first).is_none()));
    click(&host, cx, ("change", change(&root, FILE, false)));
    click(
        &host,
        cx,
        ("change", change(&root, "cannot-preview.bin", false)),
    );
    host.window(cx, |w, _| assert!(w.try_find(first).is_none()));
    click(&host, cx, ("change", change(&root, FILE, false)));
    fs::write(root.join(FILE), "刷新后的内容\n").unwrap();
    host.window(cx, |w, cx| {
        // 同一次窗口更新内刷新，让上一个预览的事件在刷新开始后才被处理。
        w.click(first, cx);
        w.click("refresh-review", cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(first).is_none());
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .is_empty()
        );
    });
    click(&host, cx, ("change", change(&root, FILE, false)));
    click(&host, cx, first);
    host.window(cx, |_, cx| {
        let draft = host.view.read(cx).chat().unwrap().input.read(cx).value();
        assert!(draft.contains("+刷新后的内容"), "{draft}");
        assert!(!draft.contains("+本地首行"));
    });
    host.close(cx);
}
