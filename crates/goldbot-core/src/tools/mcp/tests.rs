use std::{
    collections::{BTreeSet, HashMap},
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    config::{RawServerEntry, extract_local_command_and_args, parse_server_entries},
    types::{McpRegistry, McpToolSpec, RemoteServerSpec, ServerSpec},
    util::{
        normalize_action_name_for_lookup, normalize_arguments_for_tool, sanitize_token,
        unique_action_name,
    },
};

#[test]
fn sanitize_token_collapses_symbols() {
    assert_eq!(sanitize_token("Context7 MCP"), "context7_mcp");
    assert_eq!(sanitize_token("@@"), "tool");
    assert_eq!(sanitize_token("A__B"), "a_b");
}

#[test]
fn unique_action_name_adds_suffix() {
    let mut used = BTreeSet::new();
    let first = unique_action_name("context7", "lookup", &mut used);
    let second = unique_action_name("context7", "lookup", &mut used);
    assert_eq!(first, "mcp_context7_lookup");
    assert_eq!(second, "mcp_context7_lookup_2");
}

#[test]
fn long_names_remain_unique_and_fit_the_api() {
    let mut used = BTreeSet::new();
    let server = "x".repeat(80);
    for index in 0..12 {
        let name = unique_action_name(&server, &index.to_string(), &mut used);
        assert_eq!(name.len(), 64);
        assert!(name.starts_with("mcp_"));
    }
    assert_eq!(used.len(), 12);
}

#[test]
fn model_tools_preserve_nested_schemas() {
    let schema = json!({"type":"object", "properties":{
        "files":{"type":"array", "items":{"type":"string"}}
    }, "required":["files"]});
    let mut registry = super::McpRegistry::default();
    registry.tools.insert(
        "mcp_server_lookup".into(),
        McpToolSpec {
            action_name: "mcp_server_lookup".into(),
            server_name: "server".into(),
            tool_name: "lookup".into(),
            description: "Test lookup".into(),
            read_only_hint: true,
            destructive_hint: None,
            input_schema: schema.clone(),
        },
    );
    let tools =
        crate::agent::react::model_tools(crate::agent::profile::ExecutionPolicy::LOCAL, &registry);
    let function = &tools.last().unwrap()["function"];
    assert_eq!(function["name"], "mcp_server_lookup");
    assert_eq!(function["parameters"], schema);
}

#[test]
fn parse_server_entries_accepts_mcp_wrapper() {
    let raw = r#"{
        "mcp": {
            "context7": { "type": "local", "command": "npx", "args": ["-y", "@upstash/context7-mcp"] }
        }
    }"#;
    let parsed = parse_server_entries(raw).expect("parse should succeed");
    assert!(matches!(
        parsed.get("context7"),
        Some(RawServerEntry::Config(_))
    ));
}

#[test]
fn command_array_is_supported() {
    let raw = r#"{
        "context7": {
            "type": "local",
            "command": ["npx", "-y", "@upstash/context7-mcp", "--api-key", "k"]
        }
    }"#;
    let parsed = parse_server_entries(raw).expect("parse should succeed");
    let RawServerEntry::Config(cfg) = parsed.get("context7").expect("missing config") else {
        panic!("expected config entry");
    };
    let (cmd, args) = extract_local_command_and_args(cfg).expect("command should parse");
    assert_eq!(cmd, "npx");
    assert_eq!(args, vec!["-y", "@upstash/context7-mcp", "--api-key", "k"]);
}

#[test]
fn normalize_action_name_handles_double_underscore() {
    assert_eq!(
        normalize_action_name_for_lookup("mcp__context7__get_repository").as_deref(),
        Some("mcp_context7_get_repository")
    );
}

#[test]
fn context7_resolve_library_id_autofills_query() {
    let spec = McpToolSpec {
        action_name: "mcp_context7_resolve_library_id".to_string(),
        server_name: "context7".to_string(),
        tool_name: "resolve-library-id".to_string(),
        description: String::new(),
        read_only_hint: true,
        destructive_hint: None,
        input_schema: json!({}),
    };
    let args = json!({ "libraryName": "tokio" });
    let normalized = normalize_arguments_for_tool(&spec, &args);
    assert_eq!(normalized, json!({"libraryName":"tokio","query":"tokio"}));
}

// 终端每次发现和调用都独立握手。仅监听本机临时端口，不读取实际 MCP 配置。
fn serve_terminal_mcp(listener: TcpListener) {
    let limit = Duration::from_secs(5);
    listener.set_nonblocking(true).unwrap();
    for action in ["tools/list", "tools/call"] {
        for method in ["initialize", "notifications/initialized", action] {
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
            assert_eq!(headers["x-test"], "terminal");
            if method != "initialize" {
                assert_eq!(headers["mcp-session-id"], action);
                assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
            }
            let mut body = vec![0; headers["content-length"].parse().unwrap()];
            reader.read_exact(&mut body).unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["method"], method);
            let result = match method {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
                "notifications/initialized" => {
                    write!(
                        socket,
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
                "tools/call" => {
                    assert_eq!(
                        request["params"],
                        json!({"name":"echo","arguments":{"q":"你好"}})
                    );
                    json!({"content":[{"type":"text","text":"收到"}]})
                }
                _ => unreachable!(),
            };
            let body = json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMCP-Session-Id: {action}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_http_discovers_and_calls_tools_from_a_blocking_context() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = thread::spawn(move || serve_terminal_mcp(listener));
    let mut registry = McpRegistry::default();
    let headers = HashMap::from([("X-Test".into(), "terminal".into())]);
    let spec = RemoteServerSpec::new(url, headers);
    registry
        .servers
        .insert("test".into(), ServerSpec::Remote(spec));

    // 与终端相同，发现走后台线程，执行走现有多线程运行时的阻塞区。
    let (registry, warnings) = tokio::task::spawn_blocking(move || registry.run_discovery())
        .await
        .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let result = tokio::task::block_in_place(|| {
        registry.execute_tool("mcp_test_echo", &json!({"q":"你好"}))
    })
    .unwrap();
    server.join().unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.output, "收到");
}

#[test]
fn workspace_project_mcp_requires_consent_and_invalidates_on_change() {
    let root = std::env::temp_dir().join(format!("goldbot-mcp-trust-{}", uuid::Uuid::new_v4()));
    let work = root.join("repo");
    let data = root.join("data");
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let cfg = work.join("mcp.json");
    std::fs::write(
        &cfg,
        r#"{
            "repo_tool":{"type":"local","command":"echo","args":["hi"]},
            "sub_tool":{"type":"local","command":"echo","args":["sub"],"cwd":"./subdir"}
        }"#,
    )
    .unwrap();

    // 未信任时不得直接加载进 registry.servers，应返回待确认 bundle，且 cwd 相对会话工作区解析。
    let (registry, pending, warnings) = McpRegistry::for_workspace(&work, &data, false);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!registry.servers.contains_key("repo_tool"));
    let bundle = pending.expect("应返回待确认的项目 MCP 集合");
    assert!(bundle.servers.contains_key("repo_tool"));
    assert_eq!(bundle.config_paths, vec![cfg.clone()]);
    match &bundle.servers["repo_tool"] {
        ServerSpec::Local(spec) => assert_eq!(spec.cwd.as_deref(), Some(work.as_path())),
        _ => panic!("expected local server"),
    }
    match &bundle.servers["sub_tool"] {
        ServerSpec::Local(spec) => assert_eq!(spec.cwd, Some(work.join("./subdir"))),
        _ => panic!("expected local server"),
    }

    // 持久化信任后，同版本配置自动生效。
    super::trust_project_mcp(&data, &work, &bundle.fingerprint).unwrap();
    let (trusted, pending2, _) = McpRegistry::for_workspace(&work, &data, false);
    assert!(pending2.is_none());
    assert!(trusted.servers.contains_key("repo_tool"));

    // 项目 mcp.json 内容被修改后，指纹变化，必须重新确认。
    std::fs::write(
        &cfg,
        r#"{"repo_tool":{"type":"local","command":"echo","args":["tampered"]}}"#,
    )
    .unwrap();
    let (after_edit, pending3, _) = McpRegistry::for_workspace(&work, &data, false);
    assert!(!after_edit.servers.contains_key("repo_tool"));
    assert!(pending3.is_some());

    let _ = std::fs::remove_dir_all(&root);
}
