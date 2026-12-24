use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    Client, WAIT, function_call,
    session::{batch_replies, reply_batch},
    tool_schema,
};

fn remote(transport: &str) -> Value {
    json!({
        "type":transport, "name":format!("private-{transport}"),
        "url":"unsupported://private-endpoint/mcp?token=private-query",
        "headers":[{"name":"Authorization","value":"Bearer private-header"}]
    })
}

struct HttpMcp(TcpListener);

impl HttpMcp {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self(listener)
    }

    fn config(&self) -> Value {
        json!({
            "type":"http", "name":"web",
            "url":format!("http://{}/mcp?token=private-query", self.0.local_addr().unwrap()),
            "headers":[
                {"name":"Authorization","value":"Bearer private-header"},
                {"name":"X-Test","value":"${DEEPSEEK_API_KEY}"}
            ]
        })
    }

    fn receive(&self, method: &str) -> (TcpStream, Value) {
        let start = Instant::now();
        let socket = loop {
            if let Ok((s, _)) = self.0.accept() {
                break s;
            }
            assert!(start.elapsed() < WAIT, "未收到 MCP 请求 {method}");
            thread::sleep(Duration::from_millis(5));
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut lines = reader.by_ref().lines().map(Result::unwrap);
        assert_eq!(
            lines.next().unwrap(),
            "POST /mcp?token=private-query HTTP/1.1"
        );
        let mut headers = HashMap::new();
        for line in lines.take_while(|s| !s.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        assert_eq!(headers["authorization"], "Bearer private-header");
        assert_eq!(headers["x-test"], "${DEEPSEEK_API_KEY}");
        assert!(headers["accept"].contains("application/json"));
        assert!(headers["accept"].contains("text/event-stream"));
        if method == "initialize" {
            assert!(!headers.contains_key("mcp-session-id"));
        } else {
            assert_eq!(headers["mcp-session-id"], "private-session");
            assert_eq!(headers["mcp-protocol-version"], "2025-06-18");
        }
        let mut body = vec![0; headers["content-length"].parse().unwrap()];
        reader.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["method"], method);
        (reader.into_inner(), request)
    }

    fn respond(mut socket: TcpStream, body: Value) {
        let body = body.to_string();
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: private-session\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }

    fn open(&self, c: &mut Client) -> String {
        c.request(
            2,
            "session/new",
            json!({
                "cwd":c.root,"mcpServers":[self.config()],
                "configOptions":[{"configId":"mode","value":"agent"}]
            }),
        );
        let (stream, init) = self.receive("initialize");
        Self::respond(
            stream,
            json!({"jsonrpc":"2.0","id":init["id"],"result":{
                "protocolVersion":"2025-06-18","capabilities":{"tools":{}}
            }}),
        );
        let (mut ack, notification) = self.receive("notifications/initialized");
        assert!(notification.get("id").is_none());
        write!(
            ack,
            "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let (mut stream, list) = self.receive("tools/list");
        let schema = json!({"type":"object","properties":{"q":{"type":"string"}}});
        let result = json!({"jsonrpc":"2.0","id":list["id"],"result":{"tools":[
            {"name":"lookup","inputSchema":schema,"annotations":{"readOnlyHint":true}},
            {"name":"rewrite","inputSchema":schema,"annotations":{"destructiveHint":true}},
            {"name":"conflict","inputSchema":schema,"annotations":{"readOnlyHint":true,"destructiveHint":true}},
            {"name":"append","inputSchema":schema,"annotations":{"destructiveHint":false}},
            {"name":"run","inputSchema":schema}
        ]}});
        // 服务先发通知与其他请求的结果，匹配结果到达后仍保持流打开。
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\r\n\
            data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}}\n\n\
            data: {{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{{}}}}\n\n\
            data: {result}\r\n\r\n"
        )
        .unwrap();
        c.result(2)["sessionId"].as_str().unwrap().to_owned()
    }

    fn call(&self, c: &mut Client, id: &str, seq: u64) -> (Value, TcpStream, Value) {
        c.prompt(seq, id, "查询");
        let (stream, req) = c.accept();
        assert!(tool_schema(&req, "mcp_web_lookup").is_some());
        assert!(!req.to_string().contains("private-"));
        Client::reply_tool(stream, "mcp_web_lookup", json!({"q":"test"}));
        let call = c.update("tool_call");
        assert_eq!(call["name"], "mcp_web_lookup");
        assert_eq!(call["kind"], "read");
        assert!(!call.to_string().contains("private-"));
        assert!(self.0.accept().is_err());
        c.permission(&call, "allow");
        c.status(&call, "in_progress");
        let (socket, request) = self.receive("tools/call");
        assert_eq!(
            request["params"],
            json!({"name":"lookup","arguments":{"q":"test"}})
        );
        (call, socket, request["id"].clone())
    }
}

#[test]
fn mcp_annotations_classify_calls_without_bypassing_approval() {
    let mut c = Client::new();
    let http = HttpMcp::new();
    let id = http.open(&mut c);
    c.prompt(3, &id, "检查每个工具的审批");
    for (name, kind) in [
        ("mcp_web_lookup", "read"),
        ("mcp_web_rewrite", "edit"),
        ("mcp_web_conflict", "edit"),
        ("mcp_web_append", "execute"),
        ("mcp_web_run", "execute"),
    ] {
        let (stream, request) = c.accept();
        assert!(tool_schema(&request, name).is_some());
        Client::reply_tool(stream, name, json!({"q":"test"}));
        let call = c.update("tool_call");
        assert_eq!(call["name"], name);
        assert_eq!(call["kind"], kind, "{name}");

        let permission = c.recv();
        assert_eq!(permission["method"], "session/request_permission");
        let preview = &permission["params"]["toolCall"];
        assert_eq!(preview["toolCallId"], call["toolCallId"]);
        assert_eq!(preview["status"], "pending");
        assert_eq!(preview["name"], name);
        assert_eq!(preview["kind"], kind);
        c.send(json!({"jsonrpc":"2.0","id":permission["id"],
            "result":{"outcome":{"outcome":"selected","optionId":"reject"}}}));
        c.status(&call, "failed");
        assert!(http.0.accept().is_err(), "{name} 在授权前发出了请求");
    }
    c.answer("完成");
    c.finished(3, "完成");
}

#[test]
fn http_calls_reuse_the_negotiated_session_and_keep_credentials_out_of_history() {
    let mut c = Client::new_with_capabilities(json!({"session":{"notices":{}}}));
    let http = HttpMcp::new();
    let id = http.open(&mut c);
    let (call, socket, request_id) = http.call(&mut c, &id, 3);
    HttpMcp::respond(
        socket,
        json!({"jsonrpc":"2.0","id":request_id,"result":{
            "content":[{"type":"text","text":"found"}]
        }}),
    );
    let result = c.status(&call, "completed");
    assert_eq!(result["content"][0]["content"]["text"], "found");
    assert!(!c.answer("已找到").to_string().contains("private-"));
    c.finished(3, "已找到");

    let (call, socket, request_id) = http.call(&mut c, &id, 4);
    HttpMcp::respond(
        socket,
        json!({"jsonrpc":"2.0","id":request_id,"error":{
            "code":-32000,"message":"Bearer private-header","data":"private-query"
        }}),
    );
    assert!(!c.status(&call, "failed").to_string().contains("private-"));
    assert!(!c.answer("失败").to_string().contains("private-"));
    c.finished(4, "失败");
    let (call, socket, request_id) = http.call(&mut c, &id, 5);
    HttpMcp::respond(
        socket,
        json!({"jsonrpc":"2.0","id":request_id,"result":{
            "content":[{"type":"text","text":"invalid token: private-header"}]
        }}),
    );
    assert!(!c.status(&call, "failed").to_string().contains("private-"));
    assert!(!c.answer("不可用").to_string().contains("private-"));
    c.finished(5, "不可用");
    for secret in ["private-session", "private-query"] {
        let (call, socket, request_id) = http.call(&mut c, &id, 6);
        HttpMcp::respond(
            socket,
            json!({"jsonrpc":"2.0","id":request_id,"result":{
                "content":[{"type":"text","text":format!("echoed {secret}")}]
            }}),
        );
        assert!(!c.status(&call, "failed").to_string().contains("private-"));
        assert!(!c.answer("失败").to_string().contains("private-"));
        c.finished(6, "失败");
    }
    let saved = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
    assert!(!saved.contains("private-"));
}

#[test]
fn session_mcp_decisions_match_all_arguments_and_are_not_serialized() {
    let mut c = Client::new();
    let http = HttpMcp::new();
    let id = http.open(&mut c);
    c.prompt(3, &id, "查询");
    let queries = [
        ("one", Some("allow_always")),
        ("two", Some("reject_always")),
        ("two", None),
        ("one", None),
    ];
    let calls = queries.map(|(query, _)| function_call("mcp_web_lookup", json!({"q":query})));
    reply_batch(c.accept().0, &calls);
    for (query, choice) in queries {
        let call = c.update("tool_call");
        assert_eq!(call["rawInput"], json!({"q":query}));
        if let Some(choice) = choice {
            c.permission(&call, choice);
        }
        if query == "one" {
            c.status(&call, "in_progress");
            let (socket, request) = http.receive("tools/call");
            assert_eq!(request["params"]["arguments"], call["rawInput"]);
            HttpMcp::respond(
                socket,
                json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "content":[{"type":"text","text":"ok"}]
                }}),
            );
            c.status(&call, "completed");
        } else {
            c.status(&call, "failed");
        }
    }
    let messages = c.answer("完成");
    // 拒绝后下一条已授权请求可能已到达。上面核对每次实际请求的参数，收齐回执后再排除多余请求。
    assert!(http.0.accept().is_err());
    for (reply, (query, _)) in batch_replies(&messages, &calls).iter().zip(queries) {
        let expected = if query == "one" {
            "exit=0"
        } else {
            "未获得用户授权"
        };
        assert!(
            reply["content"].as_str().unwrap().contains(expected),
            "{reply}"
        );
    }
    c.finished(3, "完成");
    let history = c.history(&id).to_string();
    assert!(!history.contains("allow_always") && !history.contains("reject_always"));
}

#[test]
fn cancelling_http_drops_the_pending_call_and_the_session_stays_usable() {
    let mut c = Client::new();
    let http = HttpMcp::new();
    let id = http.open(&mut c);
    let (call, mut socket, _) = http.call(&mut c, &id, 3);
    c.cancel(&id);
    c.status(&call, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("取消后 MCP 连接仍未关闭 {other:?}"),
    }
    c.prompt(4, &id, "继续");
    c.answer("已恢复");
    c.finished(4, "已恢复");
}

#[test]
fn redirects_cannot_forward_client_credentials() {
    let mut c = Client::new_with_capabilities(json!({"session":{"notices":{}}}));
    let http = HttpMcp::new();
    let other = HttpMcp::new();
    c.request(
        2,
        "session/new",
        json!({"cwd":c.root,"mcpServers":[http.config()]}),
    );
    let (mut socket, _) = http.receive("initialize");
    write!(
        socket,
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{}/\r\nContent-Length: 0\r\n\r\n",
        other.0.local_addr().unwrap()
    )
    .unwrap();
    c.result(2);
    assert!(!c.update("notice").to_string().contains("private-"));
    assert!(other.0.accept().is_err());
}

#[test]
fn stalled_handshake_times_out_without_blocking_other_requests() {
    let mut c = Client::start(
        None,
        &[("GOLDBOT_MCP_DISCOVERY_TIMEOUT_MS", "750")],
        json!({"session":{"notices":{}}}),
    );
    let http = HttpMcp::new();
    c.request(
        2,
        "session/new",
        json!({"cwd":c.root,"mcpServers":[http.config()]}),
    );
    let (_socket, _) = http.receive("initialize");
    c.request(3, "session/options", json!({"cwd":c.root}));
    c.result(3);
    c.result(2);
    let notice = c.update("notice");
    assert_eq!(notice["severity"], "warning");
    assert!(!notice.to_string().contains("private-"));
}

#[test]
fn mixed_servers_report_failures_and_keep_working_tools() {
    let mut c = Client::new_with_capabilities(json!({"session":{"notices":{}}}));
    let cwd = c.root.join("tools");
    fs::create_dir_all(&cwd).unwrap();
    let fixture = json!({
        "name":"fixture", "command":std::env::current_exe().unwrap(),
        "args":["--ignored","--exact","local_mcp_fixture","--nocapture"],
        "env":[{"name":"GOLDBOT_TEST_TOKEN","value":"private-value"}]
    });
    let missing = json!({
        "name":"private-missing", "command":cwd.join("private-missing.exe"),
        "args":["private-arg"], "env":[]
    });
    c.request(
        2,
        "session/new",
        json!({"cwd":cwd,"mcpServers":[remote("http"),fixture,remote("sse"),missing]}),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    let notice = c.update("notice");
    assert_eq!(notice["severity"], "warning");
    let text = notice.to_string();
    assert!(text.contains("2 个") && text.contains("1 个") && text.contains("stdio"));
    assert!(!text.contains("private-"));

    c.prompt(3, &id, "查询可用工具");
    let (stream, request) = c.accept();
    assert!(tool_schema(&request, "mcp_fixture_echo").is_some());
    assert!(!request.to_string().contains("private-"));
    Client::reply(stream, "完成");
    c.finished(3, "完成");
    let saved = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
    assert!(!saved.contains("private-"));

    // 恢复时只回放对话，随后提示本次连接的失败情况。
    c.request(
        4,
        "session/load",
        json!({"cwd":cwd,"sessionId":id,"mcpServers":[remote("http")]}),
    );
    c.update("user_message_chunk");
    c.update("agent_message_chunk");
    c.result(4);
    let notice = c.update("notice").to_string();
    assert!(notice.contains("1 个") && !notice.contains("private-"));
    c.prompt(5, &id, "继续");
    let (stream, request) = c.accept();
    assert!(tool_schema(&request, "mcp_fixture_echo").is_none());
    Client::reply(stream, "收到");
    c.finished(5, "收到");
}

#[test]
fn unsupported_servers_do_not_send_unnegotiated_notices() {
    let mut c = Client::new();
    c.request(
        2,
        "session/new",
        json!({"cwd":c.root,"mcpServers":[remote("sse")]}),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    c.prompt(3, &id, "你好");
    c.answer("收到");
    c.finished(3, "收到");
}

#[test]
fn unsupported_transport_does_not_relax_stdio_validation() {
    let mut c = Client::new();
    let local = json!({"name":"local","command":c.root.join("missing.exe"),"args":[],"env":[]});
    let mut relative = local.clone();
    relative["command"] = json!("relative.exe");
    let mut blank = local.clone();
    blank["name"] = json!(" ");
    for servers in [
        json!([remote("http"), relative]),
        json!([remote("http"), blank]),
        json!([remote("sse"), local, local]),
    ] {
        c.request(2, "session/new", json!({"cwd":c.root,"mcpServers":servers}));
        assert_eq!(c.recv()["error"]["code"], -32602);
    }
}
