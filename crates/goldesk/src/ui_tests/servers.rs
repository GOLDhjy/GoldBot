use super::*;
use std::collections::HashMap;

use crate::composer::Menu;

fn serve_mcp(listener: TcpListener) -> usize {
    listener.set_nonblocking(true).unwrap();
    let limit = Duration::from_secs(5);
    for method in ["initialize", "notifications/initialized", "tools/list"] {
        let start = Instant::now();
        let mut socket = loop {
            if let Ok((socket, _)) = listener.accept() {
                break socket;
            }
            assert!(start.elapsed() < limit, "未收到 {method}");
            thread::sleep(Duration::from_millis(5));
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(limit)).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut lines = reader.by_ref().lines().map(Result::unwrap);
        assert_eq!(lines.next().unwrap(), "POST /mcp HTTP/1.1");
        let mut headers = HashMap::new();
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let mut body = vec![0; headers["content-length"].parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["method"], method);
        if method == "notifications/initialized" {
            write!(
                socket,
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            continue;
        }
        let result = if method == "initialize" {
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})
        } else {
            json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]})
        };
        let body = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMCP-Session-Id: discovery\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
    3
}

fn status_id(state: &str, name: &str) -> SharedString {
    SharedString::from(format!("mcp-status-state-{state}-{name}"))
}

fn settled(desk: &Goldesk) -> bool {
    desk.ui.settings.as_ref().is_some_and(|s| !s.busy())
}

fn open_servers(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 4usize), cx);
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
fn mcp_command_reads_session_snapshot_without_warning_or_changes(cx: &mut TestAppContext) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let online_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let offline = TcpListener::bind("127.0.0.1:0").unwrap();
    let offline_url = format!("http://{}/mcp", offline.local_addr().unwrap());
    drop(offline);
    let server = thread::spawn(move || serve_mcp(listener));
    let config = json!({"mcpServers":{
        "online":{"type":"remote","url":online_url,"enabled":true},
        "offline":{"type":"remote","url":offline_url,"enabled":true},
        "disabled":{"type":"remote","url":"http://127.0.0.1:9/mcp","enabled":true}
    }});
    let host = Fixture::open_configured(cx, None, goldbot_core::McpPolicy::Local, move |root| {
        fs::create_dir(root.join("测试工作区/.git")).unwrap();
        fs::write(root.join("测试工作区/mcp_servers.json"), config.to_string()).unwrap();
        fs::write(
            root.join("data/goldesk.json"),
            json!({"disabled_mcp_servers":["disabled"]}).to_string(),
        )
        .unwrap();
    });
    host.until(cx, |desk| {
        desk.chat()
            .is_some_and(|chat| chat.history.consent.is_some())
    });
    host.type_suggestion("/mcp", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Mcp));
        assert!(w.find("mcp-status").visible());
        for name in ["online", "offline", "disabled"] {
            assert!(w.find(status_id("pending", name)).visible());
        }
        assert!(host.view.read(cx).ui.settings.is_none());
        w.press("escape", cx);
        w.click("once-mcp", cx);
        assert!(host.view.read(cx).chat().unwrap().history.consent.is_none());
        assert!(host.view.read(cx).chat().unwrap().changing);
    });
    host.until(cx, |desk| {
        let status = &desk.chat().unwrap().handle.snapshot().mcp_status;
        status.ok.len() == 1 && status.failed.len() == 1 && status.disabled.len() == 1
    });
    let expected = cx.read(|cx| {
        host.view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .mcp_status
    });
    assert_eq!(expected.ok, [("online".to_owned(), 1)]);
    assert_eq!(expected.failed, ["offline"]);
    assert!(expected.disabled.contains("disabled"));
    assert!(expected.startup_ms.contains_key("online"));
    assert!(expected.startup_ms.contains_key("offline"));
    assert_eq!(expected.tools["online"], ["echo"]);
    let path = host.root.join("测试工作区/mcp_servers.json");
    let original_config = fs::read(&path).unwrap();

    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("mcp-warning").is_none());
    });
    host.type_suggestion("/mcp", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert!(w.find(status_id("available", "online")).visible());
        assert!(w.find(status_id("failed", "offline")).visible());
        assert!(w.find(status_id("disabled", "disabled")).visible());
        assert!(w.try_find("mcp-status-empty").is_none());
        let desk = host.view.read(cx);
        let chat = desk.chat().unwrap();
        assert_eq!(chat.handle.snapshot().mcp_status, expected);
        assert!(chat.history.lines.is_empty() && !chat.busy());
        assert!(chat.input.read(cx).value().is_empty());
        w.press("escape", cx);
    });
    assert_eq!(fs::read(&path).unwrap(), original_config);

    open_servers(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.find("mcp-search").visible());
        w.click("mcp-failures", cx);
        assert!(w.find(("session-server", 0usize)).visible());
        assert!(w.try_find(("session-server", 1usize)).is_none());
        w.click(("session-server", 0usize), cx);
        assert!(w.find("mcp-detail").visible());
    });
    assert_eq!(fs::read(&path).unwrap(), original_config);
    host.close(cx);
    assert_eq!(server.join().unwrap(), 3);
}

#[gpui_kit::test]
fn mcp_command_empty_state_never_submits_to_the_model(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![]);
    let host = Fixture::open(cx, Some(&model));
    host.type_suggestion("/mcp", cx);
    host.window(cx, |w, cx| {
        w.press("enter", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Mcp));
        assert!(w.find("mcp-status-empty").visible());
        assert!(w.try_find("mcp-warning").is_none());
        assert!(host.view.read(cx).ui.settings.is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.lines.is_empty() && !chat.busy());
        assert!(chat.input.read(cx).value().is_empty());
        w.press("enter", cx);
        assert_eq!(host.view.read(cx).ui.menu, None);
    });
    host.type_suggestion("/mcp", cx);
    host.window(cx, |w, cx| {
        w.press("escape", cx);
        w.click("send", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Mcp));
        assert!(w.find("mcp-status-empty").visible());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.lines.is_empty() && !chat.busy());
        w.press("escape", cx);
    });
    host.close(cx);
    assert!(model.requests().is_empty());
}

#[gpui_kit::test]
fn settings_and_sidebar_share_one_plugins_page(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    for from_settings in [true, false] {
        host.window(cx, |w, cx| {
            if from_settings {
                w.click("settings", cx);
                assert!(w.find(("setting", 5usize)).visible());
                assert!(w.find(("setting", 6usize)).visible());
                assert!(w.try_find(("setting", 7usize)).is_none());
                w.click(("setting", 4usize), cx);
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
