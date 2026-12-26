use std::path::{Path, PathBuf};

use super::*;

fn directory(host: &Fixture, name: &str) -> PathBuf {
    let path = host.root.join(name);
    fs::create_dir(&path).unwrap();
    path.canonicalize().unwrap()
}

fn choose(host: &Fixture, cx: &mut TestAppContext, paths: &[&Path]) {
    host.window(cx, |w, cx| w.click("add-source-folder", cx));
    cx.simulate_path_prompt_response(|options| {
        assert!(options.multiple && options.directories && !options.files);
        (!paths.is_empty()).then(|| paths.iter().map(|p| p.to_path_buf()).collect())
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| w.render_frame(cx));
}

#[gpui_kit::test]
fn create_one_project_from_multiple_picks_and_reopen_its_history(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = directory(&host, "主仓库");
    let extra = directory(&host, "共享 资源");
    let assets = directory(&host, "美术");
    let file = extra.join("场景.txt");
    fs::write(&file, "来自附加目录的内容").unwrap();
    let model = TestModel::new(vec![
        tool("read", json!({"path":file})),
        json!({"role":"assistant","content":"读取完成"}),
    ]);
    cx.read(|cx| model.configure(&host.view.read(cx).engine));
    host.window(cx, |w, cx| {
        w.input("别的项目的草稿", cx);
        w.click("add-project", cx);
        assert!(w.find("project-name").visible());
        w.input("  游戏开发  ", cx);
    });
    assert!(!cx.did_prompt_for_paths());
    choose(&host, cx, &[&extra, &root, &extra]);
    choose(&host, cx, &[]);
    choose(&host, cx, &[&root, &assets]);
    host.window(cx, |w, cx| {
        assert!(w.find(("source-folder", 2usize)).visible());
        assert!(w.try_find(("source-folder", 3usize)).is_none());
        w.click(("promote-source", 1usize), cx);
        w.click("confirm-project", cx);
    });
    host.ready(cx);
    let id = host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(desk.ui.project_popup.is_none(), "{:?}", desk.ui.notice);
        assert_eq!(desk.visible_projects().len(), 2);
        assert_eq!(desk.workspace.prefs.project_name(&root), "游戏开发");
        let chat = desk.chat().unwrap();
        assert_eq!(chat.handle.cwd(), root);
        assert_eq!(
            chat.handle.snapshot().additional_directories,
            [extra.clone(), assets.clone()]
        );
        let id = chat.handle.id().to_owned();
        w.input("查看 @场景", cx);
        id
    });
    host.until(cx, |d| d.ui.suggestions.has_choices());
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.read(cx).value().contains("共享 资源/场景.txt"));
        w.click("send", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && d.workspace.sessions.iter().any(|s| s.id == id)
    });
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| desk.reload_chat(w, cx));
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.id(), id);
        assert_eq!(
            chat.handle.snapshot().additional_directories,
            [extra.clone(), assets.clone()]
        );
        w.click("new", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_ne!(chat.handle.id(), id);
        assert_eq!(
            chat.handle.snapshot().additional_directories,
            [extra, assets]
        );
        w.click(("project-options", 0usize), cx);
        w.click("edit-project", cx);
        w.click(("remove-source", 2usize), cx);
        w.click(("remove-source", 1usize), cx);
        w.click("confirm-project", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(!desk.chats.contains_key(&id));
        assert!(
            desk.chat()
                .unwrap()
                .handle
                .snapshot()
                .additional_directories
                .is_empty()
        );
        assert_eq!(desk.chats.len(), 2);
        host.view
            .update(cx, |desk, cx| desk.open(root, Some(id.clone()), w, cx));
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.handle.id(), id);
        assert!(chat.handle.snapshot().additional_directories.is_empty());
        assert!(!chat.history.lines.is_empty());
        w.click("back", cx);
        w.click("back", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "别的项目的草稿");
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("来自附加目录的内容")
    );
}

#[gpui_kit::test]
fn editing_an_existing_project_reuses_its_draft_and_isolates_other_roots(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let root = host.root.join("测试工作区");
    let tools = directory(&host, "本项目专用工具");
    let other = directory(&host, "其他项目");
    host.window(cx, |w, cx| {
        w.click(("project-options", 0usize), cx);
        w.click("edit-project", cx);
    });
    choose(&host, cx, &[&tools]);
    host.window(cx, |w, cx| w.click("confirm-project", cx));
    host.ready(cx);
    let id = host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chats.len(), 1);
        let chat = desk.chat().unwrap();
        assert_eq!(chat.handle.snapshot().additional_directories, [tools]);
        let id = chat.handle.id().to_owned();
        w.press("ctrl-o", cx);
        id
    });
    choose(&host, cx, &[&root]);
    host.window(cx, |w, cx| {
        assert!(w.find(("source-folder", 1usize)).visible());
        w.click("confirm-project", cx);
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert_eq!(desk.chats.len(), 1);
        assert_eq!(desk.active.as_deref(), Some(id.as_str()));
        w.press("ctrl-o", cx);
    });
    choose(&host, cx, &[&root, &other]);
    host.window(cx, |w, cx| {
        assert!(w.find(("source-folder", 2usize)).visible());
        w.click(("remove-source", 0usize), cx);
        assert!(w.try_find(("source-folder", 1usize)).is_none());
        w.press("enter", cx);
    });
    host.ready(cx);
    cx.read(|cx| {
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_eq!(chat.handle.cwd(), other);
        assert!(chat.handle.snapshot().additional_directories.is_empty());
        assert_eq!(desk.workspace.prefs.project_name(&other), "其他项目");
        assert_eq!(desk.visible_projects().len(), 2);
    });
    host.close(cx);
}

#[gpui_kit::test]
fn cancel_or_invalid_folder_keeps_the_current_project_and_draft(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let extra = directory(&host, "工具");
    let folders: Vec<_> = (0..7)
        .map(|i| directory(&host, &format!("目录{i}")))
        .collect();
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.input("保留未发内容", cx);
        w.press("ctrl-o", cx);
        assert!(w.find("project-dialog").visible());
        w.input("取消创建", cx);
    });
    choose(
        &host,
        cx,
        &folders.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
    );
    host.window(cx, |w, cx| {
        assert!(w.find("confirm-project").bounds().bottom() <= px(500.));
        assert!(w.find("project-name").bounds().top() >= px(0.));
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.project_popup.is_none());
        w.click(("project-options", 0usize), cx);
        w.click("edit-project", cx);
    });
    choose(&host, cx, &[&extra]);
    host.window(cx, |w, cx| {
        assert!(w.try_find(("remove-source", 0usize)).is_none());
        w.click("confirm-project", cx);
        assert!(w.find("project-error").visible());
        w.click("cancel-project", cx);
        w.click("add-project", cx);
    });
    choose(&host, cx, &[&folders[0], &extra]);
    fs::remove_dir(&extra).unwrap();
    host.window(cx, |w, cx| w.click("confirm-project", cx));
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert!(w.find("project-error").visible());
        w.click("close-project-dialog", cx);
        let desk = host.view.read(cx);
        assert_eq!(desk.visible_projects().len(), 1);
        assert!(desk.workspace.prefs.project_settings.is_empty());
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "保留未发内容"
        );
    });
    host.close(cx);
}
