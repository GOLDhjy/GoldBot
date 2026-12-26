use super::*;

fn open_checkout(host: &Fixture, cx: &mut TestAppContext) -> (PathBuf, PathBuf) {
    let root = repository(host, cx);
    fs::write(root.join("note.txt"), "主线版本").unwrap();
    let tree = goldbot_core::git::worktrees(&root)
        .unwrap()
        .create_managed(None, None)
        .unwrap();
    fs::write(tree.join("note.txt"), "工作树的更改").unwrap();
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.open_worktree(&tree, &root, w, cx));
    });
    host.until(cx, |d| {
        !d.workspace.loading && !d.chat().unwrap().checking_git
    });
    host.window(cx, |w, cx| w.click("review", cx));
    host.until(cx, |d| d.chat().unwrap().summary.ready());
    (root, tree)
}

#[gpui_kit::test]
fn detached_branch_form_requires_confirmation_and_keeps_the_worktree(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let (root, tree) = open_checkout(&host, cx);
    let branch = || git(&tree, &["branch", "--show-current"]);
    host.window(cx, |w, cx| {
        w.click("git-actions", cx);
        w.click("git-create-branch", cx);
        assert!(w.find("git-branch-name").visible());
        w.input("unused", cx);
        w.click("git-cancel", cx);
        assert!(branch().is_empty());
        w.click("git-actions", cx);
        w.click("git-create-branch", cx);
        w.input("feature/keep-work", cx);
        assert!(branch().is_empty());
        w.click("git-confirm", cx);
    });
    host.until(cx, |d| d.chat().unwrap().summary.ready());
    assert_eq!(branch(), "feature/keep-work");
    assert_eq!(git(&root, &["branch", "--show-current"]), "main");
    assert_eq!(
        fs::read_to_string(tree.join("note.txt")).unwrap(),
        "工作树的更改"
    );
    host.window(cx, |w, cx| {
        w.click("git-actions", cx);
        assert!(w.try_find("git-create-branch").is_none());
        assert!(w.find("git-handoff").visible());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn handoff_previews_files_and_checks_destination_again_before_writing(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let (root, tree) = open_checkout(&host, cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone());
    let note = || fs::read_to_string(root.join("note.txt")).unwrap();
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    let preview = |cx: &mut TestAppContext| {
        host.window(cx, |w, cx| {
            w.render_frame(cx);
            w.click("git-actions", cx);
            w.click("git-handoff", cx);
        });
        host.until(cx, |d| d.chat().unwrap().summary.ready());
        host.window(cx, |w, _| {
            assert!(w.find("git-handoff-destination").visible());
            assert!(w.find(("handoff-path", 0usize)).visible());
            assert!(w.find("git-confirm").bounds().bottom() <= px(500.));
        });
    };
    preview(cx);
    assert_eq!(note(), "主线版本");
    host.window(cx, |w, cx| w.click("git-cancel", cx));
    assert_eq!(note(), "主线版本");
    preview(cx);
    let mark_busy = |cx: &mut App, busy| {
        host.view.update(cx, |desk, _| {
            desk.chats
                .values_mut()
                .find(|c| c.handle.cwd() == root)
                .unwrap()
                .changing = busy;
        });
    };
    host.window(cx, |w, cx| {
        mark_busy(cx, true);
        w.click("git-confirm", cx);
        assert!(!host.view.read(cx).chat().unwrap().summary.writing);
        assert!(w.find("git-notice").visible());
        mark_busy(cx, false);
    });
    assert_eq!(note(), "主线版本");
    preview(cx);
    host.window(cx, |w, cx| w.click("git-confirm", cx));
    host.until(cx, |d| {
        d.chat().unwrap().summary.ready() && d.chats.values().all(|c| !c.checking_git)
    });
    assert_eq!(note(), "工作树的更改");
    assert_eq!(git(&root, &["branch", "--show-current"]), "main");
    assert!(git(&root, &["diff", "--cached", "--name-only"]).is_empty());
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active, id);
        assert_eq!(desk.chat().unwrap().handle.cwd(), tree);
        assert!(!desk.git_writing(&root) && !desk.git_writing(&tree));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn handoff_marks_deletions_and_rejects_a_stale_preview(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let (root, tree) = open_checkout(&host, cx);
    fs::remove_file(tree.join("note.txt")).unwrap();
    fs::write(tree.join("z.txt"), "新文件").unwrap();
    host.window(cx, |w, cx| {
        w.click("git-actions", cx);
        w.click("git-handoff", cx);
    });
    host.until(cx, |d| d.chat().unwrap().summary.ready());
    host.window(cx, |w, cx| {
        assert!(w.find(("handoff-deletion", 0usize)).visible());
        assert!(w.find(("handoff-addition", 1usize)).visible());
        fs::write(root.join("note.txt"), "预览后改动").unwrap();
        w.click("git-confirm", cx);
    });
    host.until(cx, |d| {
        d.chat().unwrap().summary.ready() && d.chats.values().all(|c| !c.checking_git)
    });
    host.window(cx, |w, _| assert!(w.find("git-notice").visible()));
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "预览后改动"
    );
    assert!(!root.join("z.txt").exists());
    host.close(cx);
}
