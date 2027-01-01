mod review_comments;
mod summary;

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use goldbot_core::types::AssistMode;

use super::*;
use crate::{attachments::Source, composer::Menu, preferences::Preferences, timeline::Line};

fn git(root: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    #[cfg(windows)]
    {
        // 桌面测试没有可继承的控制台，避免每次准备临时仓库时弹出 Git 窗口。
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let output = cmd
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args([
            "-c",
            "user.name=Goldesk Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn repository(host: &Fixture, cx: &mut TestAppContext) -> PathBuf {
    // 等待打开项目时的 Git 查询结束，菜单会重新读取初始化后的分支。
    host.until(cx, |d| !d.chat().unwrap().checking_git);
    let root = host.root.join("测试工作区").canonicalize().unwrap();
    git(&root, &["init", "-b", "main"]);
    fs::write(root.join("note.txt"), "分支版本").unwrap();
    git(&root, &["add", "note.txt"]);
    git(&root, &["commit", "-m", "base"]);
    git(&root, &["branch", "feature/demo"]);
    fs::write(root.join("note.txt"), "主线版本").unwrap();
    git(&root, &["commit", "-am", "main"]);
    fs::write(root.join("note.txt"), "未提交的本地内容").unwrap();
    root
}

fn open_menu(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| w.click("workspace", cx));
    host.until(cx, |d| !d.chat().unwrap().checking_git);
}

fn draft(host: &Fixture, cx: &mut TestAppContext) {
    let file = host.root.join("资料.txt");
    fs::write(&file, "附件中的说明").unwrap();
    host.window(cx, |w, cx| {
        w.input("请查看指定版本", cx);
        host.view.update(cx, |desk, cx| {
            desk.attach(desk.active.clone().unwrap(), vec![Source::File(file)], cx)
        });
    });
    host.until(cx, |d| !d.chat().unwrap().attaching);
}

fn choose_worktree_dir(host: &Fixture, cx: &mut TestAppContext) -> PathBuf {
    let trees = host.root.join("自定义 工作树");
    fs::create_dir(&trees).unwrap();
    let trees = trees.canonicalize().unwrap();
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        assert!(host.view.read(cx).workspace.prefs.worktree_dir.is_none());
        assert!(w.find("worktree-dir").visible());
        w.click("choose-worktree-dir", cx);
    });
    cx.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files && !options.multiple);
        Some(vec![trees.clone()])
    });
    host.until(cx, |desk| {
        Preferences::load(desk.engine.data_dir())
            .worktree_dir
            .as_ref()
            == Some(&trees)
    });
    // 再次打开选择器后取消，不能丢掉上次已保存的位置。
    host.window(cx, |w, cx| w.click("choose-worktree-dir", cx));
    cx.simulate_path_prompt_response(|_| None);
    host.until(cx, |d| d.ui.settings.as_ref().is_some_and(|s| !s.busy()));
    // 拒绝将当前仓库自身用作工作树目录，保留上次选择。
    host.window(cx, |w, cx| w.click("choose-worktree-dir", cx));
    cx.simulate_path_prompt_response(|_| Some(vec![host.root.join("测试工作区")]));
    host.until(cx, |d| d.ui.settings.as_ref().is_some_and(|s| !s.busy()));
    host.window(cx, |w, cx| {
        assert_eq!(
            host.view.read(cx).workspace.prefs.worktree_dir.as_ref(),
            Some(&trees)
        );
        w.press("escape", cx);
    });
    trees
}

fn override_worktree_dir(host: &Fixture, cx: &mut TestAppContext, path: &Path) {
    host.window(cx, |_, cx| {
        host.view.update(cx, |desk, _| {
            desk.workspace.prefs.worktree_dir = Some(path.canonicalize().unwrap());
        });
    });
}

#[gpui_kit::test]
fn first_message_uses_the_selected_branch_and_followups_reuse_it(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        json!({"role":"assistant","content":"已查看"}),
        json!({"role":"assistant","content":"已继续"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    fs::write(root.join("本地新增.txt"), "仅在本地").unwrap();
    let trees = choose_worktree_dir(&host, cx);
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).chat().unwrap().planned_tree.is_none());
        assert!(w.try_find("tree-base").is_none());
        w.click("tree-environment", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Environment));
        w.click("env-back", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Workspace));
        w.click("new-tree", cx);
        assert!(w.find("tree-location").visible());
        assert!(w.find("tree-carry").visible());
        w.click("tree-base", cx);
        assert!(w.find(("tree-branch", 0usize)).visible());
        w.click(("tree-branch", 1usize), cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Workspace));
        assert!(w.try_find("tree-carry").is_none());
        w.press("escape", cx);
        w.click("mode", cx);
        w.click(("option", 0usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().changing);
    host.type_suggestion("/status", cx);
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        w.click("send", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.planned_tree.is_some());
        assert!(chat.input.read(cx).value().is_empty() && chat.history.lines.is_empty());
        assert_eq!(chat.handle.cwd(), root);
    });
    draft(&host, cx);
    assert_eq!(fs::read_dir(&trees).unwrap().count(), 0);
    assert!(!cx.did_prompt_for_paths());
    host.window(cx, |w, cx| w.press("enter", cx));
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !d.workspace.loading
            && !chat.busy()
            && d.workspace
                .sessions
                .iter()
                .any(|s| s.id == chat.handle.id())
    });
    let id = host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let id = chat.handle.id().to_owned();
        assert_eq!(chat.handle.cwd().parent(), Some(trees.as_path()));
        assert!(!chat.handle.cwd().join("本地新增.txt").exists());
        assert_eq!(
            git(chat.handle.cwd(), &["rev-parse", "--abbrev-ref", "HEAD"]),
            "HEAD"
        );
        assert_eq!(
            fs::read_to_string(chat.handle.cwd().join("note.txt")).unwrap(),
            "分支版本"
        );
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Plan);
        assert!(chat.planned_tree.is_none());
        assert!(chat.files.is_empty() && chat.input.read(cx).value().is_empty());
        w.input("继续检查", cx);
        w.click("send", cx);
        id
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy()
            && !chat.checking_git
            && matches!(chat.history.lines.last(), Some(Line::Assistant(s)) if s == "已继续")
    });
    assert_eq!(cx.read(|cx| host.view.read(cx).active.clone()), Some(id));
    assert_eq!(fs::read_dir(&trees).unwrap().count(), 1);
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "未提交的本地内容"
    );
    assert!(!cx.did_prompt_for_paths());
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click("reset-worktree-dir", cx);
        assert!(host.view.read(cx).workspace.prefs.worktree_dir.is_none());
    });
    host.until(cx, |desk| {
        let saved = Preferences::load(desk.engine.data_dir());
        !saved.projects.is_empty() && saved.worktree_dir.is_none()
    });
    assert_eq!(fs::read_dir(&trees).unwrap().count(), 1);
    host.close(cx);
    let requests = model.requests();
    let first = requests[0]["messages"].to_string();
    assert!(first.contains("请查看指定版本") && first.contains("附件中的说明"));
    assert!(requests[1]["messages"].to_string().contains("继续检查"));
}

#[gpui_kit::test]
fn failed_creation_keeps_the_draft_until_worktree_is_explicitly_disabled(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"原项目"})]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    let trees = host.root.join("工作树路径");
    fs::write(&trees, "占用目录位置").unwrap();
    override_worktree_dir(&host, cx, &trees);
    draft(&host, cx);
    open_menu(&host, cx);
    let id = host.window(cx, |w, cx| {
        w.click("new-tree", cx);
        w.press("escape", cx);
        let id = host.view.read(cx).active.clone();
        w.click("send", cx);
        id
    });
    host.until(cx, |d| !d.workspace.loading && !d.chat().unwrap().busy());
    host.window(cx, |_, cx| {
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_eq!(desk.active, id);
        assert!(chat.history.notice.is_some() || desk.ui.notice.is_some());
        assert!(chat.history.lines.is_empty() && chat.planned_tree.is_some());
        assert_eq!(chat.input.read(cx).value().as_str(), "请查看指定版本");
        assert_eq!(chat.files.len(), 1);
    });
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        w.click("new-tree", cx);
        assert!(host.view.read(cx).chat().unwrap().planned_tree.is_none());
        w.press("escape", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && !d.workspace.sessions.is_empty()
    });
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.active, id);
        assert_eq!(desk.chat().unwrap().handle.cwd(), root);
    });
    assert_eq!(fs::read_to_string(trees).unwrap(), "占用目录位置");
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn disabling_local_changes_checks_out_only_the_current_commit(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"干净版本"})]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    fs::write(root.join("本地新增.txt"), "仅在本地").unwrap();
    host.window(cx, |w, cx| {
        w.click("mode", cx);
        w.click(("option", 2usize), cx);
        w.click("confirm-full", cx);
    });
    host.until(cx, |desk| !desk.chat().unwrap().changing);
    cx.read(|cx| {
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .handle
                .snapshot()
                .settings
                .mode,
            AssistMode::Yolo
        )
    });
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        w.click("new-tree", cx);
        w.click("tree-carry", cx);
        // 切到其他分支再切回，仍使用这份草稿手动选择的干净检出。
        w.click("tree-base", cx);
        w.click(("tree-branch", 1usize), cx);
        w.click("tree-base", cx);
        w.click(("tree-branch", 0usize), cx);
        w.press("escape", cx);
        w.input("只查看已提交的内容", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().busy() && !desk.workspace.sessions.is_empty()
    });
    let checkout = cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.snapshot().settings.mode, AssistMode::Off);
        chat.handle.cwd().to_owned()
    });
    assert_eq!(
        fs::read_to_string(checkout.join("note.txt")).unwrap(),
        "主线版本"
    );
    assert!(!checkout.join("本地新增.txt").exists());
    assert_eq!(
        git(&checkout, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
    assert_eq!(git(&checkout, &["status", "--porcelain"]), "");
    assert_eq!(
        fs::read_to_string(root.join("note.txt")).unwrap(),
        "未提交的本地内容"
    );
    assert!(root.join("本地新增.txt").is_file());
    host.close(cx);
}

#[gpui_kit::test]
fn stopping_before_first_send_reuses_the_prepared_checkout(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已收到"})]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    git(&root, &["switch", "--detach", "HEAD"]);
    fs::write(root.join("本地新增.txt"), "初始内容").unwrap();
    fs::write(root.join(".gitignore"), "ignored.tmp\n").unwrap();
    fs::write(root.join("ignored.tmp"), "忽略内容").unwrap();
    let branches = || {
        git(
            &root,
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        )
    };
    let original_branches = branches();
    let trees = root.join(".goldbot").join("worktrees");
    let status = || git(&root, &["status", "--porcelain", "--untracked-files=all"]);
    let before = status();
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(desk.workspace.prefs.worktree_dir.is_none());
        let source = desk
            .chat()
            .unwrap()
            .trees
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(source.default_dir(), trees);
        w.click("new-tree", cx);
        assert!(w.find("tree-carry").visible());
        w.press("escape", cx);
        w.input("在独立目录处理", cx);
        assert!(!trees.exists());
        // 在同一次 UI 更新中停止，避免测试依赖检出的速度。
        host.view.update(cx, |desk, cx| {
            desk.submit(w, cx);
            desk.submit(w, cx);
            desk.stop_sending(cx);
        });
    });
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    let checkouts = || {
        fs::read_dir(&trees)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect::<Vec<_>>()
    };
    let prepared = checkouts();
    assert_eq!(prepared.len(), 1);
    assert_eq!(
        git(&prepared[0], &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
    assert_eq!(branches(), original_branches);
    assert_eq!(
        fs::read_to_string(prepared[0].join("本地新增.txt")).unwrap(),
        "初始内容"
    );
    assert!(!prepared[0].join("ignored.tmp").exists());
    assert_eq!(status(), before);
    // 更换存放位置仅影响新工作树，重试时应复用已检出的目录。
    let other = host.root.join("新位置");
    fs::create_dir(&other).unwrap();
    override_worktree_dir(&host, cx, &other);
    fs::write(root.join("本地新增.txt"), "停止后修改").unwrap();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.cwd(), root);
        assert!(chat.history.lines.is_empty());
        assert_eq!(chat.input.read(cx).value().as_str(), "在独立目录处理");
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().busy() && !desk.workspace.sessions.is_empty()
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.cwd(), prepared[0].canonicalize().unwrap());
        assert_eq!(
            fs::read_to_string(chat.handle.cwd().join("note.txt")).unwrap(),
            "未提交的本地内容"
        );
        assert_eq!(
            fs::read_to_string(chat.handle.cwd().join("本地新增.txt")).unwrap(),
            "初始内容"
        );
        assert_eq!(checkouts(), prepared);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        w.click("workspace", cx);
        assert!(w.try_find("new-tree").is_none());
        w.click("worktree-home", cx);
    });
    host.ready(cx);
    cx.read(|cx| assert_eq!(host.view.read(cx).chat().unwrap().handle.cwd(), root));
    assert_eq!(
        fs::read_to_string(root.join("本地新增.txt")).unwrap(),
        "停止后修改"
    );
    assert_eq!(status(), before);
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn removed_worktree_can_return_home_without_losing_history(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"保留的答复"})]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    let trees = host.root.join("外部工作树");
    fs::create_dir(&trees).unwrap();
    let trees = trees.canonicalize().unwrap();
    override_worktree_dir(&host, cx, &trees);
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        w.click("new-tree", cx);
        w.click("tree-carry", cx);
        w.press("escape", cx);
        w.input("在工作树中处理", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && !chat.checking_git
            && desk
                .workspace
                .sessions
                .iter()
                .any(|s| s.id == chat.handle.id())
    });
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    let checkout = handle.cwd();
    assert_eq!(checkout.parent(), Some(trees.as_path()));
    host.until(cx, |desk| {
        Preferences::load(desk.engine.data_dir()).project_root(checkout) == root
    });
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.visible_projects(), [root.as_path()]);
        assert_eq!(desk.workspace.prefs.project_root(checkout), root);
    });
    // 模拟外部工具注销工作树后，同名空目录仍可访问。
    let path = goldbot_core::paths::display_path(checkout);
    git(&root, &["worktree", "remove", "--", path.to_str().unwrap()]);
    fs::create_dir(checkout).unwrap();
    // 即便菜单还缓存着原来的 Git 状态，也不能在残留目录中启动下一轮。
    host.window(cx, |w, cx| {
        w.input("保留这条草稿", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(
            chat.history
                .notice
                .as_ref()
                .unwrap()
                .contains("工作树已移除")
        );
        assert_eq!(chat.input.read(cx).value().as_str(), "保留这条草稿");
    });
    assert_eq!(model.requests().len(), 1);
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.try_find("new-tree").is_none());
        w.click("worktree-home", cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chat().unwrap().handle.cwd(), root);
        let old = &desk.chats[handle.id()];
        assert_eq!(old.input.read(cx).value().as_str(), "保留这条草稿");
        assert_eq!(old.handle.cwd(), checkout);
        assert!(matches!(old.history.lines.last(), Some(Line::Assistant(s)) if s == "保留的答复"));
    });
    host.close(cx);
}

#[gpui_kit::test]
fn deleted_worktree_reopens_as_read_only_history_without_recreating_it(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        json!({"role":"assistant","content":"已保存的工作树答复"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let root = repository(&host, cx);
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        w.click("new-tree", cx);
        w.click("tree-carry", cx);
        w.press("escape", cx);
        w.input("隔离工作", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && !chat.checking_git
            && desk
                .workspace
                .sessions
                .iter()
                .any(|s| s.id == chat.handle.id())
    });
    let (id, checkout) = cx.read(|cx| {
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_eq!(desk.visible_projects(), [root.as_path()]);
        (chat.handle.id().to_owned(), chat.handle.cwd().to_owned())
    });
    let close = |cx: &mut TestAppContext| {
        host.window(cx, |w, cx| {
            w.click("thread-settings", cx);
            w.click("close-thread", cx);
        });
        host.until(cx, |d| {
            !d.workspace.loading && !d.workspace.refreshing && !d.chats.contains_key(&id)
        });
    };
    let row = SharedString::from(format!("thread-{id}"));
    close(cx);
    // 有效的会话从主项目下重开时，仍在独立检出的目录中工作。
    host.window(cx, |w, cx| w.click(row.clone(), cx));
    host.ready(cx);
    cx.read(|cx| assert_eq!(host.view.read(cx).chat().unwrap().handle.cwd(), checkout));
    host.until(cx, |desk| !desk.chat().unwrap().checking_git);
    close(cx);
    let path = goldbot_core::paths::display_path(&checkout);
    git(&root, &["worktree", "remove", "--", path.to_str().unwrap()]);
    host.window(cx, |w, cx| w.click(row, cx));
    host.until(cx, |desk| !desk.workspace.loading);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(w.find("worktree-history").visible());
        let Some(view) = desk
            .ui
            .overlay
            .as_ref()
            .and_then(crate::overlay::Overlay::worktree_history)
        else {
            panic!("没有打开历史回放");
        };
        assert_eq!(view.id, id);
        assert!(!desk.chats.contains_key(&id));
        assert!(matches!(view.history.lines.last(), Some(Line::Assistant(s)) if s == "已保存的工作树答复"));
        w.click("history-home", cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert!(desk.ui.overlay.is_none());
        assert_eq!(desk.chat().unwrap().handle.cwd(), root);
        assert_ne!(desk.chat().unwrap().handle.id(), id);
    });
    assert!(!checkout.exists());
    assert_eq!(model.requests().len(), 1);
    host.close(cx);
}

#[gpui_kit::test]
fn selecting_a_detached_worktree_keeps_the_original_sidebar_project(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = repository(&host, cx);
    let tree = host.root.join("分离工作树");
    let path = goldbot_core::paths::display_path(&tree);
    git(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            path.to_str().unwrap(),
            "HEAD",
        ],
    );
    let tree = tree.canonicalize().unwrap();
    open_menu(&host, cx);
    host.window(cx, |w, cx| w.click(("worktree", 1usize), cx));
    host.until(cx, |desk| {
        !desk.workspace.loading && !desk.chat().unwrap().checking_git
    });
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.visible_projects(), [root.as_path()]);
        let chat = desk.chat().unwrap();
        assert_eq!(chat.handle.cwd(), tree);
        assert!(
            chat.trees
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .current
                .starts_with("HEAD @ ")
        );
        w.click("review", cx);
    });
    host.until(cx, |desk| desk.chat().unwrap().summary.ready());
    host.window(cx, |w, cx| {
        w.click("git-actions", cx);
        w.click("git-trees", cx);
        w.click(("git-worktree", 0usize), cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chat().unwrap().handle.cwd(), root);
        assert_eq!(desk.visible_projects(), [root.as_path()]);
    });
    host.close(cx);
}

#[gpui_kit::test]
fn workspace_menu_switches_projects_without_git(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let first = host.root.join("测试工作区").canonicalize().unwrap();
    let other = host.root.join("普通项目");
    fs::create_dir(&other).unwrap();
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.open(other, None, w, cx));
    });
    host.ready(cx);
    open_menu(&host, cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_ne!(chat.handle.cwd(), first);
        assert!(matches!(chat.trees, Some(Err(_))));
        let index = desk
            .visible_projects()
            .iter()
            .position(|p| *p == first)
            .unwrap();
        w.click("worktree-projects", cx);
        w.click(("option", index), cx);
    });
    host.ready(cx);
    cx.read(|cx| assert_eq!(host.view.read(cx).chat().unwrap().handle.cwd(), first));
    host.close(cx);
}

#[gpui_kit::test]
fn summary_switch_checks_for_edits_and_refreshes_the_active_branch(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = repository(&host, cx);
    let note = root.join("note.txt");
    let ready = |desk: &Goldesk| desk.chat().unwrap().summary.ready();
    let choose = |w: &mut Window, cx: &mut App| {
        w.click("git-actions", cx);
        w.click("git-switch", cx);
        w.click(("git-branch", 0usize), cx);
        assert!(w.find("git-confirm").visible());
    };
    host.window(cx, |w, cx| {
        w.input("保留草稿", cx);
        w.click("review", cx);
    });
    host.until(cx, ready);
    host.window(cx, |w, cx| {
        choose(w, cx);
        w.click("git-confirm", cx);
    });
    host.until(cx, ready);
    assert_eq!(fs::read_to_string(&note).unwrap(), "未提交的本地内容");
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.trees.as_ref().unwrap().as_ref().unwrap().current,
            "main"
        );
        // 恢复临时仓库中的已提交内容后再试，选择和取消都不能改变分支。
        fs::write(&note, "主线版本").unwrap();
        choose(w, cx);
        w.press("escape", cx);
        assert!(w.try_find("branch-menu").is_none());
        choose(w, cx);
        assert_eq!(fs::read_to_string(&note).unwrap(), "主线版本");
        w.click("git-confirm", cx);
    });
    host.until(cx, ready);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let trees = chat.trees.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(trees.current, "feature/demo");
        assert_eq!(fs::read_to_string(note).unwrap(), "分支版本");
        assert_eq!(chat.input.read(cx).value().as_str(), "保留草稿");
        assert!(w.find("summary-changes").visible());
        w.click("git-actions", cx);
        w.click("git-switch", cx);
        // 右栏也应识别刚切换的当前分支，点击它不会再次要求确认。
        w.click(("git-branch", 0usize), cx);
        assert!(w.try_find("git-confirm").is_none());
        w.click("git-back", cx);
        w.click("git-commit", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.summary.tab == crate::summary::Tab::Review && chat.review.is_some());
        assert!(w.try_find("branch-menu").is_none());
    });
    cx.run_until_parked();
    host.close(cx);
}

#[gpui_kit::test]
fn summary_push_waits_for_confirmation_and_sends_only_the_current_branch(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = repository(&host, cx);
    fs::write(root.join("note.txt"), "主线版本").unwrap();
    let bare = host.root.join("origin.git");
    fs::create_dir(&bare).unwrap();
    git(&bare, &["init", "--bare"]);
    git(&root, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let refs = || git(&bare, &["for-each-ref", "--format=%(refname)"]);
    let ready = |desk: &Goldesk| desk.chat().unwrap().summary.ready();
    host.window(cx, |w, cx| w.click("review", cx));
    host.until(cx, ready);
    host.window(cx, |w, cx| {
        w.click("git-actions", cx);
        w.click("git-push", cx);
        assert!(w.find("git-confirm").visible());
    });
    cx.run_until_parked();
    assert!(refs().is_empty());
    host.window(cx, |w, cx| w.click("git-confirm", cx));
    host.until(cx, ready);
    assert_eq!(refs(), "refs/heads/main");
    assert_eq!(
        git(&bare, &["rev-parse", "refs/heads/main"]),
        git(&root, &["rev-parse", "HEAD"])
    );
    host.close(cx);
}
