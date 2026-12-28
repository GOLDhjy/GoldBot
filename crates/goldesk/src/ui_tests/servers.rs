use super::*;

fn settled(desk: &Goldesk) -> bool {
    desk.ui.settings.as_ref().is_some_and(|s| !s.busy())
}

fn open_servers(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 3usize), cx);
    });
    host.until(cx, settled);
}

fn config(host: &Fixture) -> Value {
    let path = host.root.join("测试工作区/mcp_servers.json");
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn add_server(w: &mut Window, cx: &mut App) {
    w.click("plugin-add", cx);
    w.click("new-server", cx);
}

#[gpui_kit::test]
fn settings_and_sidebar_share_one_plugins_page(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    for from_settings in [true, false] {
        host.window(cx, |w, cx| {
            if from_settings {
                w.click("settings", cx);
                assert!(w.find(("setting", 4usize)).visible());
                assert!(w.find(("setting", 5usize)).visible());
                assert!(w.try_find(("setting", 6usize)).is_none());
                w.click(("setting", 3usize), cx);
            } else {
                w.click("plugins-link", cx);
            }
        });
        host.until(cx, settled);
        host.window(cx, |w, cx| {
            assert!(w.find("mcp-search").visible());
            w.click("tab-skills", cx);
            assert!(w.find("skill-search").visible());
            assert!(w.try_find("mcp-search").is_none());
            w.click("tab-mcp", cx);
            assert!(w.find("mcp-search").visible());
            w.press("escape", cx);
            assert!(host.view.read(cx).ui.settings.is_none());
        });
    }
    host.close(cx);
}

#[gpui_kit::test]
fn server_editor_keeps_transport_drafts_and_saves_only_the_active_fields(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    cx.simulate_window_resize(host.handle.into(), size(px(1260.), px(1250.)));
    fs::create_dir(host.root.join("测试工作区/scripts")).unwrap();
    open_servers(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.try_find("server-name").is_none());
        add_server(w, cx);
        let name = w.find("server-name").bounds();
        let saved = w.find("add-server").bounds();
        assert_eq!(name.size.width, px(768.));
        assert!(saved.right() == name.right() && saved.bottom() <= px(1250.));
        w.input("local_demo", cx);
        w.click("server-command", cx);
        w.input("demo", cx);
        w.click(("server-arg", 0usize), cx);
        w.input("unused", cx);
        w.click("add-arg", cx);
        w.click(("server-arg", 1usize), cx);
        w.input("one argument", cx);
        w.click(("remove-arg", 0usize), cx);
        w.click(("server-env-key", 0usize), cx);
        w.input("LANGUAGE", cx);
        w.click(("server-env-value", 0usize), cx);
        w.input("zh", cx);
        w.click("add-env", cx);
        w.input("UNUSED", cx);
        w.click(("remove-env", 1usize), cx);
        w.click(("server-env-var", 0usize), cx);
        w.input("PATH", cx);
        w.click("server-cwd", cx);
        w.input("scripts", cx);
        w.click("remote-server", cx);
        assert!(w.try_find("server-command").is_none());
        assert!(w.try_find("server-cwd").is_none());
        w.click("server-url", cx);
        w.input("https://unused.invalid/mcp", cx);
        w.click("local-server", cx);
        assert!(w.try_find("server-url").is_none());
        w.click("add-server", cx);
    });
    host.until(cx, settled);
    let local = json!({
        "type": "local", "command": "demo", "args": ["one argument"], "enabled": true,
        "env": {"LANGUAGE": "zh"}, "env_vars": ["PATH"], "cwd": "scripts"
    });
    assert_eq!(config(&host)["mcpServers"]["local_demo"], local);

    host.window(cx, |w, cx| {
        add_server(w, cx);
        w.input("remote_demo", cx);
        w.click("remote-server", cx);
        w.click("server-url", cx);
        w.input("https://example.invalid/mcp", cx);
        w.click("local-server", cx);
        w.click("server-command", cx);
        w.input("unused", cx);
        w.click("remote-server", cx);
        w.click("add-server", cx);
    });
    host.until(cx, settled);
    assert_eq!(
        config(&host)["mcpServers"],
        json!({
            "local_demo": local,
            "remote_demo": {"type": "remote", "url": "https://example.invalid/mcp", "enabled": true}
        })
    );
    host.close(cx);
}

#[gpui_kit::test]
fn server_settings_preserve_other_entries_and_confirm_removal(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let file = host.root.join("测试工作区/mcp_servers.json");
    let sibling = json!({"type":"local", "command":"other"});
    let mut original = json!({"command":"demo", "env":{"TEST_SETTING":"preserve"}});
    let initial = json!({"version":2, "mcpServers":{"alpha":original, "zulu":sibling}});
    fs::write(&file, initial.to_string()).unwrap();
    open_servers(&host, cx);
    host.window(cx, |w, cx| w.click(("enable-server", 0usize), cx));
    host.until(cx, settled);
    original["enabled"] = json!(false);
    assert_eq!(config(&host)["mcpServers"]["alpha"], original);
    host.window(cx, |w, cx| {
        w.click(("manage-server", 0usize), cx);
        w.click("server-name", cx);
        w.press(MOVE_TO_END, cx);
        w.input("-renamed", cx);
    });
    host.until(cx, settled);
    host.window(cx, |w, cx| w.click("rename-server", cx));
    host.until(cx, settled);
    let renamed = json!({"version":2, "mcpServers":{"alpha-renamed":original, "zulu":sibling}});
    assert_eq!(config(&host), renamed);
    host.window(cx, |w, cx| {
        w.click(("manage-server", 0usize), cx);
        w.click("delete-server", cx);
        assert!(w.find("confirm-setting").visible());
        w.press("escape", cx);
        assert!(w.try_find("confirm-setting").is_none());
        assert_eq!(config(&host), renamed);
        w.click("delete-server", cx);
        w.click("confirm-setting", cx);
    });
    host.until(cx, settled);
    assert_eq!(
        config(&host),
        json!({"version":2, "mcpServers":{"zulu":sibling}})
    );

    // 确认期间外部更新了同名配置，旧页面不能删除新版本。
    let updated = r#"{"mcpServers":{"zulu":{"command":"changed"}}}"#;
    host.window(cx, |w, cx| {
        w.click(("manage-server", 0usize), cx);
        w.click("delete-server", cx);
        fs::write(&file, updated).unwrap();
        w.click("confirm-setting", cx);
    });
    host.until(cx, settled);
    assert_eq!(fs::read_to_string(&file).unwrap(), updated);
    host.close(cx);
}

#[gpui_kit::test]
fn compact_server_editor_returns_to_list_without_writing(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| w.input("保留对话草稿", cx));
    open_servers(&host, cx);
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        add_server(w, cx);
        w.input("incomplete", cx);
        for id in ["back-servers", "add-server"] {
            let bounds = w.find(id).bounds();
            assert!(
                bounds.left() >= px(0.)
                    && bounds.top() >= px(0.)
                    && bounds.right() <= px(620.)
                    && bounds.bottom() <= px(500.),
                "{id} {bounds:?}"
            );
        }
        w.press("escape", cx);
        assert!(w.try_find("server-name").is_none());
        add_server(w, cx);
        w.click("back-servers", cx);
        assert!(w.try_find("server-name").is_none());
        w.press("escape", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.settings.is_none());
        assert_eq!(
            desk.chat().unwrap().input.read(cx).value().as_str(),
            "保留对话草稿"
        );
    });
    assert!(!host.root.join("测试工作区/mcp_servers.json").exists());
    host.close(cx);
}
