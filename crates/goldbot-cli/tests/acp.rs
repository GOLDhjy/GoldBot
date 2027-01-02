//! 通过真正的 stdio 子进程和本机模拟模型，验证协议、审批与工作区边界。

use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use uuid::Uuid;

#[path = "acp/activity.rs"]
mod activity;
#[path = "acp/commands.rs"]
mod commands;
#[path = "acp/config.rs"]
mod config;
#[path = "acp/content.rs"]
mod content;
#[path = "acp/elicitation.rs"]
mod elicitation;
#[path = "acp/events.rs"]
mod events;
#[path = "acp/filesystem.rs"]
mod filesystem;
#[path = "acp/lifecycle.rs"]
mod lifecycle;
#[path = "acp/mcp.rs"]
mod mcp;
#[path = "acp/parity.rs"]
mod parity;
#[path = "acp/permissions.rs"]
mod permissions;
#[path = "acp/session.rs"]
mod session;
#[path = "acp/streaming.rs"]
mod streaming;
#[path = "acp/terminal.rs"]
mod terminal;
#[path = "acp/usage.rs"]
mod usage;
#[path = "acp/workspaces.rs"]
mod workspaces;

const WAIT: Duration = Duration::from_secs(10);

fn function_call(name: &str, arguments: Value) -> Value {
    json!({
        "id": format!("call_{}", Uuid::new_v4()),
        "type": "function",
        "function": {"name":name, "arguments":arguments.to_string()}
    })
}

fn tool_schema<'a>(request: &'a Value, name: &str) -> Option<&'a Value> {
    request["tools"].as_array()?.iter().find_map(|tool| {
        (tool["type"] == "function" && tool["function"]["name"] == name)
            .then_some(&tool["function"]["parameters"])
    })
}

// 每次请求都检查历史，避免审批拒绝、取消、压缩或恢复会话后留下孤立的调用或结果。
fn assert_tool_pairs(messages: &[Value]) {
    let mut pending = HashSet::new();
    for message in messages {
        if message["role"] == "tool" {
            let id = message["tool_call_id"]
                .as_str()
                .expect("工具结果缺少调用 ID");
            assert!(pending.remove(id), "无法匹配工具结果 {id}");
            assert!(message["content"].is_string());
            continue;
        }
        assert!(pending.is_empty(), "未返回结果的调用 {pending:?}");
        if let Some(calls) = message["tool_calls"].as_array() {
            assert_eq!(message["role"], "assistant");
            for call in calls {
                let id = call["id"].as_str().unwrap();
                assert!(!id.is_empty() && pending.insert(id));
                assert_eq!(call["type"], "function");
                let args = call["function"]["arguments"].as_str().unwrap();
                assert!(serde_json::from_str::<Value>(args).unwrap().is_object());
            }
        }
    }
    assert!(pending.is_empty(), "未返回结果的调用 {pending:?}");
}

struct Client {
    image_capable: bool,
    root: PathBuf,
    child: Child,
    rx: Receiver<String>,
    model: TcpListener,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Client {
    fn new() -> Self {
        Self::with_memory(None)
    }

    fn with_memory(shared: Option<PathBuf>) -> Self {
        Self::configured(shared, &[])
    }

    fn configured(shared: Option<PathBuf>, overrides: &[(&str, &str)]) -> Self {
        Self::start(shared, overrides, json!({}))
    }

    fn new_with_capabilities(capabilities: Value) -> Self {
        Self::start(None, &[], capabilities)
    }

    fn start_uninitialized(shared: Option<PathBuf>, overrides: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!("goldbot-acp-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(root.join("home/.env"), "").unwrap();
        let model = TcpListener::bind("127.0.0.1:0").unwrap();
        model.set_nonblocking(true).unwrap();
        let url = format!("http://{}", model.local_addr().unwrap());
        let mut child = Command::new(env!("CARGO_BIN_EXE_GoldBot"))
            .arg("acp")
            .current_dir(&root)
            .env(
                "GOLDBOT_MEMORY_DIR",
                shared.unwrap_or_else(|| root.join("home")),
            )
            .env("GOLDBOT_WORKSPACE", root.join("ignore-this"))
            .env("GOLDBOT_TASK", "不能从环境中启动任务")
            .env("HOME", root.join("home"))
            .env("LLM_PROVIDER", "deepseek")
            .env("DEEPSEEK_API_KEY", "local-test")
            .env("DEEPSEEK_BASE_URL", &url)
            .env("DEEPSEEK_MODEL", "deepseek-flash")
            .env("DEEPSEEK_EFFORT", "high")
            .env("BIGMODEL_API_KEY", "local-glm")
            .env("BIGMODEL_CODING_BASE_URL", &url)
            .env("BIGMODEL_MODEL", "glm-5.4")
            .env("BIGMODEL_EFFORT", "low")
            .env("MINIMAX_API_KEY", "local-minimax")
            .env("MINIMAX_BASE_URL", &url)
            .env("MINIMAX_MODEL", "MiniMax-M2.5")
            .env("MIMO_API_KEY", "local-mimo")
            .env("MIMO_BASE_URL", &url)
            .env("MIMO_MODEL", "mimo-v2-pro")
            .env_remove("MIMO_EFFORT")
            .env_remove("MIMO_MODELS")
            .env("KIMI_API_KEY", "your_kimi_api_key_here")
            .env("KIMI_BASE_URL", &url)
            .env("KIMI_MODEL", "kimi-k2.5")
            .env_remove("GOLDBOT_MAX_PARALLEL_AGENTS")
            .env_remove("GOLDBOT_IMAGE_MODELS")
            .env_remove("GOLDBOT_ACP_LIST_PAGE_SIZE")
            .envs(overrides.iter().copied())
            .env_remove("HTTP_PROXY")
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("GOLDBOT_DEBUG_LOG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            image_capable: false,
            root,
            child,
            rx,
            model,
        }
    }

    fn start(shared: Option<PathBuf>, overrides: &[(&str, &str)], capabilities: Value) -> Self {
        let mut client = Self::start_uninitialized(shared, overrides);
        client.request(
            1,
            "initialize",
            json!({"protocolVersion":1, "clientCapabilities":capabilities}),
        );
        let hello = client.result(1);
        assert_eq!(hello["protocolVersion"], 1);
        assert_eq!(hello["agentInfo"]["name"], "goldbot");
        assert_eq!(hello["agentCapabilities"]["loadSession"], true);
        let caps = &hello["agentCapabilities"];
        assert_eq!(caps["promptCapabilities"]["embeddedContext"], true);
        client.image_capable = caps["promptCapabilities"]["image"] == true;
        assert_ne!(caps["promptCapabilities"]["audio"], true);
        assert_eq!(caps["mcpCapabilities"]["http"], true);
        assert_ne!(caps["mcpCapabilities"]["sse"], true);
        for key in ["resume", "title", "additionalDirectories", "systemPrompt"] {
            assert_eq!(caps["sessionCapabilities"][key], json!({}));
        }
        assert_eq!(
            hello["agentCapabilities"]["sessionCapabilities"]["delete"],
            json!({})
        );
        assert_eq!(
            hello["agentCapabilities"]["sessionCapabilities"]["options"],
            json!({})
        );
        client
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    }

    #[track_caller]
    fn recv(&self) -> Value {
        loop {
            let msg = self.recv_raw();
            if !matches!(
                msg["params"]["update"]["sessionUpdate"].as_str(),
                Some("available_commands_update" | "usage_update")
            ) {
                return msg;
            }
        }
    }

    #[track_caller]
    fn recv_raw(&self) -> Value {
        let line = self.rx.recv_timeout(WAIT).expect("ACP 无应答");
        let msg: Value = serde_json::from_str(&line).expect("stdout 混入协议外的内容");
        assert_eq!(msg["jsonrpc"], "2.0");
        msg
    }

    #[track_caller]
    fn result(&self, id: u64) -> Value {
        let response = self.recv();
        assert_eq!(response["id"], id, "{response}");
        assert!(response.get("result").is_some(), "{response}");
        response["result"].clone()
    }

    fn session(&mut self, folder: &str) -> String {
        self.session_with_mode(folder, None)
    }

    fn agent_session(&mut self, folder: &str) -> String {
        self.session_with_mode(folder, Some("agent"))
    }

    fn session_with_mode(&mut self, folder: &str, mode: Option<&str>) -> String {
        let cwd = self.root.join(folder);
        fs::create_dir_all(&cwd).unwrap();
        let mut params = json!({"cwd":cwd, "mcpServers":[]});
        if let Some(mode) = mode {
            params["configOptions"] = json!([{"configId":"mode","value":mode}]);
        }
        self.request(2, "session/new", params);
        self.result(2)["sessionId"].as_str().unwrap().to_owned()
    }

    fn prompt(&mut self, id: u64, session: &str, text: &str) {
        self.request(
            id,
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
        );
    }

    fn cancel(&mut self, session: &str) {
        self.send(
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
        );
    }

    #[track_caller]
    fn update(&self, kind: &str) -> Value {
        let msg = self.recv();
        assert_eq!(msg["method"], "session/update", "{msg}");
        let update = &msg["params"]["update"];
        assert_eq!(update["sessionUpdate"], kind, "{update}");
        update.clone()
    }

    #[track_caller]
    fn permission(&mut self, call: &Value, decision: &str) {
        let req = self.recv();
        assert_eq!(req["method"], "session/request_permission");
        assert_eq!(req["params"]["toolCall"]["toolCallId"], call["toolCallId"]);
        self.send(json!({"jsonrpc":"2.0","id":req["id"],
            "result":{"outcome":{"outcome":"selected","optionId":decision}}}));
    }

    #[track_caller]
    fn status(&self, call: &Value, expected: &str) -> Value {
        loop {
            let update = self.update("tool_call_update");
            assert_eq!(update["toolCallId"], call["toolCallId"]);
            if expected != "in_progress"
                && update["status"] == "in_progress"
                && update["content"].is_array()
            {
                continue;
            }
            assert_eq!(update["status"], expected, "{update}");
            return update;
        }
    }

    fn finished(&self, id: u64, text: &str) {
        assert_eq!(self.update("agent_message_chunk")["content"]["text"], text);
        assert_eq!(self.result(id)["stopReason"], "end_turn");
    }

    fn accept(&self) -> (TcpStream, Value) {
        let start = Instant::now();
        let stream = loop {
            if let Ok((stream, _)) = self.model.accept() {
                break stream;
            }
            assert!(
                start.elapsed() < WAIT,
                "未收到预期的模型请求 {:?}",
                self.rx.try_recv()
            );
            thread::sleep(Duration::from_millis(5));
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line.trim().is_empty() {
                break;
            }
            if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                length = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert_tool_pairs(request["messages"].as_array().unwrap());
        (reader.into_inner(), request)
    }

    fn answer(&self, text: &str) -> Value {
        let (stream, request) = self.accept();
        Self::reply(stream, text);
        request["messages"].clone()
    }

    fn tool(&self, name: &str, arguments: Value) -> Value {
        let (stream, request) = self.accept();
        Self::reply_tool(stream, name, arguments);
        request["messages"].clone()
    }

    fn reply(stream: TcpStream, text: &str) {
        Self::reply_message(stream, json!({"role":"assistant","content":text}));
    }

    fn reply_tool(stream: TcpStream, name: &str, arguments: Value) {
        Self::reply_message(
            stream,
            json!({
                "role":"assistant", "content":null, "tool_calls":[function_call(name, arguments)]
            }),
        );
    }

    fn reply_message(stream: TcpStream, message: Value) {
        let reason = if message.get("tool_calls").is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        Self::reply_json(
            stream,
            json!({
                "choices":[{"message":message,"finish_reason":reason}],
                "usage":{"total_tokens":42}
            }),
        );
    }

    fn reply_json(mut stream: TcpStream, value: Value) {
        let body = value.to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",body.len(),body).unwrap();
    }
}

#[test]
fn conversational_history_replays_only_visible_content() {
    let mut c = Client::new();
    let id = c.session("项目");
    let cwd = c.root.join("项目");
    c.request(3,"session/prompt",json!({"sessionId":id,"prompt":[
        {"type":"text","text":"看一下"},{"type":"resource_link","name":"说明","uri":"file:///notes.txt"}]}));
    let (stream, request) = c.accept();
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":"你好", "reasoning_content":"private-reasoning"
        }),
    );
    assert!(
        request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("file:///notes.txt")
    );
    c.finished(3, "你好");
    c.prompt(4, &id, "继续");
    let messages = c.answer("完成");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["content"], "你好");
    assert_eq!(messages[2]["reasoning_content"], "private-reasoning");
    c.finished(4, "完成");
    let snapshot = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
    assert!(!snapshot.contains("private-reasoning"));
    c.request(5, "session/list", json!({"cwd":cwd}));
    let list = c.result(5);
    assert_eq!(list["sessions"][0]["sessionId"], id);
    assert_eq!(list["sessions"][0]["title"], "看一下");
    assert_eq!(
        Path::new(list["sessions"][0]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        cwd.canonicalize().unwrap()
    );
    let load = json!({"cwd":cwd,"sessionId":id,"mcpServers":[]});
    for close in [false, true] {
        if close {
            c.request(6, "session/close", json!({"sessionId":id}));
            c.result(6);
        }
        c.request(7, "session/load", load.clone());
        c.update("user_message_chunk");
        assert_eq!(c.update("user_message_chunk")["content"]["name"], "说明");
        assert_eq!(c.update("agent_message_chunk")["content"]["text"], "你好");
        c.update("user_message_chunk");
        assert_eq!(c.update("agent_message_chunk")["content"]["text"], "完成");
        c.result(7);
    }
    c.prompt(8, &id, "恢复后");
    let restored = c.answer("收到");
    assert_eq!(restored[4]["content"], "完成");
    assert!(!restored.to_string().contains("private-reasoning"));
    c.finished(8, "收到");
}

#[test]
fn permissions_are_scoped_to_the_exact_file_version() {
    let mut c = Client::new();
    let id = c.agent_session("work");
    let file = c.root.join("work/a.txt");
    fs::write(&file, "original\n").unwrap();
    for (i, decision) in ["unrecognized", "allow", "allow"].into_iter().enumerate() {
        c.prompt(3, &id, "更新");
        c.tool("read", json!({"path":"a.txt"}));
        let read = c.update("tool_call");
        c.status(&read, "in_progress");
        c.status(&read, "completed");
        let old = if i == 2 { "external" } else { "original" };
        c.tool(
            "update",
            json!({"path":"a.txt","edits":[{"oldText":old,"newText":"new"}]}),
        );
        let call = c.update("tool_call");
        let diff = &call["content"][0];
        assert_eq!(diff["type"], "diff");
        assert_eq!(diff["newText"], "new\n");
        assert_eq!(diff["oldText"], fs::read_to_string(&file).unwrap());
        if i == 1 {
            fs::write(&file, "external\n").unwrap();
        }
        c.permission(&call, decision);
        if i > 0 {
            c.status(&call, "in_progress");
        }
        let update = c.status(&call, if i == 2 { "completed" } else { "failed" });
        if i == 2 {
            assert_eq!(update["content"][0], *diff);
        }
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            ["original\n", "external\n", "new\n"][i]
        );
        c.answer("已处理");
        c.finished(3, "已处理");
    }
}

#[test]
fn consecutive_updates_preview_each_new_version_after_one_read() {
    let mut c = Client::new();
    let id = c.agent_session("work");
    let file = c.root.join("work/a.txt");
    fs::write(&file, "a\nb\n").unwrap();
    c.prompt(3, &id, "连续修改");
    c.tool("read", json!({"path":"a.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    for (old, text, expected) in [("b", "B", "a\nB\n"), ("a", "A", "A\nB\n")] {
        c.tool(
            "update",
            json!({"path":"a.txt","edits":[{"oldText":old,"newText":text}]}),
        );
        let call = c.update("tool_call");
        let diff = &call["content"][0];
        assert_eq!(diff["oldText"], fs::read_to_string(&file).unwrap());
        assert_eq!(diff["newText"], expected);
        c.permission(&call, "allow");
        c.status(&call, "in_progress");
        c.status(&call, "completed");
        assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    }
    c.answer("完成");
    c.finished(3, "完成");
}

#[test]
fn cancellation_and_workspaces_are_isolated() {
    let mut c = Client::new();
    let a = c.session("a");
    let b = c.session("b");
    assert_ne!(a, b);
    c.prompt(3, &a, "wait");
    let (_pending, _) = c.accept();
    c.prompt(4, &a, "overlap");
    assert_eq!(c.recv()["error"]["code"], -32600);
    c.prompt(5, &b, "read");
    fs::write(c.root.join("b/b.txt"), "only-b").unwrap();
    c.tool("read", json!({"path":"b.txt"}));
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    assert!(c.status(&call, "completed").to_string().contains("only-b"));
    c.cancel(&a);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    c.answer("ok");
    c.finished(5, "ok");
    c.prompt(6, &a, "other project");
    c.tool("read", json!({"path":"../b/b.txt"}));
    let call = c.update("tool_call");
    assert!(!c.status(&call, "failed").to_string().contains("only-b"));
    c.answer("done");
    c.finished(6, "done");
}

#[test]
fn invalid_requests_do_not_poison_the_connection() {
    let mut c = Client::new();
    c.prompt(3, "unknown", "hello");
    let error = c.recv();
    assert_eq!(error["error"]["code"], -32002);
    assert_eq!(error["error"]["data"]["sessionId"], "unknown");
    c.request(4, "session/new", json!({"cwd":"relative","mcpServers":[]}));
    assert_eq!(c.recv()["error"]["code"], -32602);
    let id = c.session("x");
    c.request(5, "session/prompt", json!({"sessionId":id,"prompt":[]}));
    assert_eq!(c.recv()["error"]["code"], -32602);
    c.request(
        6,
        "session/load",
        json!({"sessionId":id,"cwd":c.root,"mcpServers":[]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32002);
    c.request(
        7,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"unknown"}),
    );
    assert_eq!(c.recv()["error"]["code"], -32602);
    c.prompt(8, &id, "continue");
    c.answer("OK");
    c.finished(8, "OK");
}

#[test]
fn plan_mode_rejects_model_escalation_and_continues_questions() {
    let mut c = Client::new();
    let id = c.session("plan");
    c.request(
        3,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"plan"}),
    );
    assert_eq!(c.update("current_mode_update")["currentModeId"], "plan");
    c.result(3);
    c.prompt(4, &id, "plan");
    let (stream, request) = c.accept();
    assert!(tool_schema(&request, "set_mode").is_none());
    let calls = [
        function_call(
            "todo",
            json!({"items":[{"label":"Check","status":"running"}]}),
        ),
        function_call("set_mode", json!({"mode":"yolo"})),
        function_call("write", json!({"path":"no.txt","content":"oops"})),
    ];
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":null, "tool_calls":calls
        }),
    );
    assert_eq!(c.update("plan")["entries"][0]["status"], "in_progress");
    let call = c.update("tool_call");
    c.status(&call, "failed");
    assert!(!c.root.join("plan/no.txt").exists());
    let followup = c.tool("question", json!({"text":"继续吗","options":["好","不"]}));
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(followup[index + 3]["tool_call_id"], call["id"]);
    }
    c.finished(4, "继续吗\n- 好\n- 不");
    c.prompt(5, &id, "好");
    let context = c.answer("计划");
    assert!(context.to_string().contains("[回答]: 好"));
    c.finished(5, "计划");
}

#[test]
fn cancel_during_permission_never_executes_the_command() {
    let mut c = Client::new();
    let id = c.agent_session("work");
    c.prompt(3, &id, "cancel");
    c.tool("shell", json!({"command":"echo unsafe > ignored"}));
    let call = c.update("tool_call");
    let req = c.recv();
    assert_eq!(req["method"], "session/request_permission");
    c.cancel(&id);
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    c.status(&call, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
    c.prompt(4, &id, "followup");
    c.answer("ok");
    c.finished(4, "ok");
    assert!(!c.root.join("work/ignored").exists());
}

#[test]
fn verification_gets_a_separate_permission_after_edit() {
    let mut c = Client::new();
    let id = c.agent_session("project");
    fs::create_dir_all(c.root.join("project/.goldbot")).unwrap();
    fs::write(
        c.root.join("project/.goldbot/verify.toml"),
        "commands = [\"echo verified\"]",
    )
    .unwrap();
    c.prompt(3, &id, "write");
    // 相同的命令来自模型或项目验证配置时，用户的授权范围不同。
    c.tool("shell", json!({"command":"echo verified"}));
    let shell = c.update("tool_call");
    c.permission(&shell, "allow_always");
    c.status(&shell, "in_progress");
    c.status(&shell, "completed");
    c.tool("write", json!({"path":"note.txt","content":"OK"}));
    let edit = c.update("tool_call");
    c.permission(&edit, "allow");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    assert_eq!(
        fs::read_to_string(c.root.join("project/note.txt")).unwrap(),
        "OK"
    );
    c.answer("完成");
    let check = c.update("tool_call");
    assert_ne!(edit["toolCallId"], check["toolCallId"]);
    assert_eq!(check["rawInput"]["command"], "echo verified");
    c.permission(&check, "reject");
    c.status(&check, "failed");
    let response = c.update("agent_message_chunk");
    assert!(
        response["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证未完成")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
}

#[test]
fn subprocess_mcp_is_scoped_and_exposes_no_launch_secrets() {
    let mut c = Client::new();
    let cwd = c.root.join("tools");
    fs::create_dir_all(&cwd).unwrap();
    c.request(
        2,
        "session/new",
        json!({"cwd":cwd,"configOptions":[{"configId":"mode","value":"agent"}],"mcpServers":[{
            "name":"fixture","command":std::env::current_exe().unwrap(),
            "args":["--ignored","--exact","local_mcp_fixture","--nocapture"],
            "env":[{"name":"GOLDBOT_TEST_TOKEN","value":"private-value"}]
        }]}),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    c.prompt(3, &id, "mcp");
    let (stream, request) = c.accept();
    let schema = tool_schema(&request, "mcp_fixture_echo").unwrap();
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["q"]["type"], "string");
    assert!(!request["messages"].to_string().contains("mcp_fixture_echo"));
    assert!(!request.to_string().contains("private-value"));
    Client::reply_tool(stream, "mcp_fixture_echo", json!({"q":"hello"}));
    let call = c.update("tool_call");
    assert_eq!(call["rawInput"]["q"], "hello");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    let result = c.status(&call, "completed");
    assert_eq!(result["content"][0]["content"]["text"], "hello");
    let followup = c.answer("done");
    assert!(!followup.to_string().contains("private-value"));
    c.finished(3, "done");
    let saved = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
    assert!(!saved.contains("private-value"));
    let other = c.session("other");
    c.prompt(4, &other, "new");
    let (stream, request) = c.accept();
    assert!(!request.to_string().contains("mcp_fixture_echo"));
    Client::reply(stream, "ok");
    c.finished(4, "ok");
}

/// 本测试二进制也可作为本地 MCP 服务，避免测试要求安装其他解释器。
#[test]
#[ignore = "仅由 MCP 集成测试以子进程启动"]
fn local_mcp_fixture() {
    if std::env::var("GOLDBOT_TEST_TOKEN").as_deref() != Ok("private-value") {
        return;
    }
    if std::env::var("GOLDBOT_TEST_DELAY").as_deref() == Ok("1") {
        fs::write("discovery-started", "yes").unwrap();
        thread::sleep(WAIT);
        fs::write("discovery-finished", "yes").unwrap();
    }
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: Value = serde_json::from_str(&line).unwrap();
        let result = match msg["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{
                "type":"object","properties":{"q":{"type":"string"}},"required":["q"]
            }}]}),
            "tools/call" => {
                json!({"content":[{"type":"text","text":msg["params"]["arguments"]["q"]}]})
            }
            _ => continue,
        };
        println!(
            "\n{}",
            json!({"jsonrpc":"2.0","id":msg["id"],"result":result})
        );
        std::io::stdout().flush().unwrap();
    }
}

#[test]
fn streams_clean_text_before_provider_eof_and_fills_in_buffered_tail() {
    let mut c = Client::new();
    // 会话会保存 cwd，模拟 macOS 的 /private/...，用专属标记检查推理内容。
    let id = c.session("private/stream");
    let first_reasoning = "acp-stream-reasoning-first";
    let second_reasoning = "acp-stream-reasoning-second";
    c.prompt(3, &id, "stream");
    let (mut stream, _) = c.accept();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    for delta in [
        json!({"role":"assistant","reasoning_content":first_reasoning}),
        json!({"content":"测试","reasoning_content":second_reasoning}),
    ] {
        let event = json!({"choices":[{"delta":delta}]});
        write!(stream, "data: {event}\n\n").unwrap();
    }
    stream.flush().unwrap();
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "测试");
    for chunk in [" hello <", "x> world"] {
        let event = json!({"choices":[{"delta":{"content":chunk}}]});
        write!(stream, "data: {event}\n\n").unwrap();
    }
    let done = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
    write!(stream, "data: {done}\n\ndata: [DONE]\n\n").unwrap();
    drop(stream);
    let mut answer = String::from("测试");
    loop {
        let msg = c.recv();
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        answer.push_str(msg["params"]["update"]["content"]["text"].as_str().unwrap());
    }
    assert_eq!(answer, "测试 hello <x> world");
    let history = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
    assert!(history.contains(&answer));
    assert!(!history.contains(first_reasoning));
    assert!(!history.contains(second_reasoning));
}

#[test]
fn approved_shell_uses_only_the_selected_workspace_and_can_be_cancelled() {
    let mut c = Client::new();
    let id = c.agent_session("shell");
    let cwd = c.root.join("shell");
    // Windows 上 PowerShell 冷启动可能超过一次 ACP 收包时限，单独等命令写出文件。
    let wait_for_file = |name: &str| {
        let path = cwd.join(name);
        let timeout = if cfg!(windows) {
            Duration::from_secs(30)
        } else {
            WAIT
        };
        let start = Instant::now();
        while !path.is_file() {
            assert!(start.elapsed() < timeout, "Shell 未写出 {name}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    c.prompt(3, &id, "run");
    c.tool("shell", json!({"command":"echo hello > result.txt"}));
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    wait_for_file("result.txt");
    c.status(&call, "completed");
    assert!(!c.root.join("result.txt").exists());
    c.answer("done");
    c.finished(3, "done");
    c.prompt(4, &id, "long");
    let command = if cfg!(windows) {
        "echo yes > started.txt; Start-Sleep -Seconds 60"
    } else {
        "echo yes > started.txt; sleep 60"
    };
    c.tool("shell", json!({"command":command}));
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    wait_for_file("started.txt");
    c.cancel(&id);
    c.status(&call, "failed");
    assert_eq!(c.result(4)["stopReason"], "cancelled");
    c.prompt(5, &id, "again");
    c.answer("yes");
    c.finished(5, "yes");
}

#[test]
fn delegated_tasks_cannot_bypass_plan_mode() {
    let mut c = Client::new();
    let id = c.session_with_mode("dag", Some("plan"));
    c.prompt(3, &id, "delegate");
    c.tool(
        "spawn_agent",
        json!({"description":"inspect","name":"explore","prompt":"inspect the project"}),
    );
    let spawn = c.update("tool_call");
    let (wait, worker, _) = c.wait_for_worker(&spawn);
    Client::reply_tool(worker, "write", json!({"path":"bad.txt","content":"bad"}));
    let messages = c.answer("done");
    assert!(messages.to_string().contains("计划模式"));
    assert!(!c.root.join("bad.txt").exists() && !c.root.join("dag/bad.txt").exists());
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    c.answer("ok");
    c.finished(3, "ok");
}

#[test]
fn client_context_does_not_inherit_parent_instructions_or_skills() {
    let mut c = Client::new();
    let project = c.root.join("child");
    fs::write(c.root.join("AGENTS.md"), "parent-secret").unwrap();
    for (root, name) in [(&c.root, "parent-skill"), (&project, "child-skill")] {
        let dir = root.join(".agents/skills").join(name);
        fs::create_dir_all(&dir).unwrap();
        let skill = format!("---\nname: {name}\ndescription: testing {name}\n---\nbody");
        fs::write(dir.join("SKILL.md"), skill).unwrap();
    }
    let id = c.session("child");
    c.prompt(3, &id, "read");
    let (stream, first) = c.accept();
    let context = first["messages"][0]["content"].as_str().unwrap();
    Client::reply(stream, "ready");
    assert!(context.contains("child-skill"));
    assert!(tool_schema(&first, "set_mode").is_none());
    assert!(tool_schema(&first, "create_mcp").is_none());
    assert!(!context.contains("parent-skill"));
    assert!(!context.contains("parent-secret"));
    c.finished(3, "ready");
    fs::write(project.join("AGENTS.md"), "child-policy").unwrap();
    c.prompt(4, &id, "again");
    let second = c.answer("updated");
    assert!(
        second[0]["content"]
            .as_str()
            .unwrap()
            .contains("child-policy")
    );
    c.finished(4, "updated");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = c.root.join("home/sessions").join(format!("{id}.json"));
        assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
    }
}

#[cfg(any(unix, windows))]
#[test]
fn file_tools_reject_external_links_and_edits_through_links() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink as link;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as link;
    let mut c = Client::new();
    let project = c.root.join("repo");
    fs::create_dir_all(&project).unwrap();
    let outside = c.root.join("secret.txt");
    fs::write(&outside, "private-content").unwrap();
    if let Err(e) = link(&outside, project.join("AGENTS.md")) {
        // Windows 未开启开发人员模式时，普通用户可能没有创建符号链接的权限。
        if cfg!(windows) && e.raw_os_error() == Some(1314) {
            return;
        }
        panic!("无法建立测试链接 {e}");
    }
    let actual = project.join("a.txt");
    fs::write(&actual, "old").unwrap();
    link(&actual, project.join("alias.txt")).unwrap();
    let id = c.session("repo");
    c.prompt(3, &id, "inspect");
    let first = c.tool("read", json!({"path":"AGENTS.md"}));
    assert!(!first.to_string().contains("private-content"));
    let rejected = c.update("tool_call");
    c.status(&rejected, "failed");
    let second = c.tool("read", json!({"path":"a.txt"}));
    assert!(!second.to_string().contains("private-content"));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    c.tool("write", json!({"path":"alias.txt","content":"new"}));
    let edit = c.update("tool_call");
    c.status(&edit, "failed");
    c.answer("done");
    c.finished(3, "done");
    assert_eq!(fs::read_to_string(actual).unwrap(), "old");
}

#[test]
fn other_process_must_reload_before_acting_on_a_stale_session() {
    let mut first = Client::new();
    let id = first.agent_session("shared");
    let mut second = Client::with_memory(Some(first.root.join("home")));
    let load = json!({"cwd":first.root.join("shared"),"sessionId":id,"mcpServers":[]});
    second.request(2, "session/load", load.clone());
    second.result(2);
    first.prompt(3, &id, "check");
    first.tool("write", json!({"path":"unused.txt","content":"x"}));
    let call = first.update("tool_call");
    second.prompt(3, &id, "overlap");
    assert_eq!(second.recv()["error"]["code"], -32600);
    second.request(
        7,
        "session/set_config_option",
        json!({"sessionId":id,"configId":"thought_level","value":"max"}),
    );
    assert_eq!(second.recv()["error"]["code"], -32600);
    first.permission(&call, "reject");
    first.status(&call, "failed");
    first.answer("declined");
    first.finished(3, "declined");
    second.prompt(4, &id, "stale");
    assert_eq!(second.recv()["error"]["code"], -32600);
    assert!(second.model.accept().is_err());
    second.request(5, "session/load", load);
    second.update("user_message_chunk");
    second.update("tool_call");
    second.status(&call, "failed");
    second.update("agent_message_chunk");
    second.result(5);
    second.prompt(6, &id, "continue");
    let context = second.answer("ok");
    let turns = Value::Array(context.as_array().unwrap()[1..].to_vec()).to_string();
    assert!(turns.contains("declined"));
    assert!(!turns.contains("overlap"));
    second.finished(6, "ok");
    assert!(!first.root.join("shared/unused.txt").exists());
}

#[test]
fn glob_and_search_use_the_client_workspace() {
    let mut c = Client::new();
    let id = c.session("src");
    fs::write(c.root.join("src/inside.rs"), "const UNIQUE: i32 = 4;").unwrap();
    fs::write(c.root.join("outside.rs"), "const UNIQUE: i32 = 5;").unwrap();
    c.prompt(3, &id, "locate");
    for (tool, pattern) in [("glob", "*.rs"), ("search", "UNIQUE")] {
        let (stream, request) = c.accept();
        let schema = tool_schema(&request, tool).unwrap();
        assert_eq!(schema["properties"]["pattern"]["type"], "string");
        assert_eq!(schema["required"], json!(["pattern"]));
        assert!(
            !request["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("<tool>")
        );
        Client::reply_tool(stream, tool, json!({"pattern":pattern}));
        let call = c.update("tool_call");
        assert_eq!(call["kind"], "search");
        c.status(&call, "in_progress");
        let output = c.status(&call, "completed").to_string();
        assert!(output.contains("inside.rs"), "{output}");
        assert!(!output.contains("outside.rs"));
    }
    c.answer("done");
    c.finished(3, "done");
}

#[test]
fn streamed_text_before_a_call_is_progress_and_is_delivered_once() {
    let mut c = Client::new();
    let id = c.session("progress");
    c.prompt(3, &id, "find");
    let (mut stream, _) = c.accept();
    let start = json!({"choices":[{"delta":{"role":"assistant","content":"查找文件"}}]});
    let mut call = function_call("glob", json!({"pattern":"*.rs"}));
    call["index"] = json!(0);
    let end = json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":"tool_calls"}]});
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                    data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
    drop(stream);
    assert_eq!(
        c.update("agent_message_chunk")["content"]["text"],
        "查找文件"
    );
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "\n\n");
    let event = c.update("tool_call");
    c.status(&event, "in_progress");
    c.status(&event, "completed");
    let messages = c.answer("查找结束");
    assert_eq!(messages[2]["content"], "查找文件");
    assert_eq!(messages[3]["tool_call_id"], call["id"]);
    c.finished(3, "查找结束");
}

fn set_project_memory_enabled(
    data_dir: &Path,
    cwd: &Path,
    enabled: bool,
) -> goldbot_core::ProjectConfiguration {
    let engine = goldbot_core::CoreEngine::start(goldbot_core::CoreConfig::with_data_dir(data_dir))
        .unwrap()
        .without_user_mcp();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut req = goldbot_core::OpenSessionRequest::interactive_local(cwd);
        req.policy.mcp = goldbot_core::McpPolicy::Disabled;
        let opened = engine.create_session(req).await.unwrap();
        opened.handle.set_use_memory(enabled).await.unwrap();
        opened.handle.close().await.unwrap();
        engine.shutdown().await;
    });
    engine.project_configuration(cwd).unwrap()
}

#[test]
fn streamed_memory_requires_permission_and_only_the_next_answer_finishes() {
    let mut c = Client::new();
    let id = c.agent_session("notes");
    let memories = c.root.join("home/memory");
    let store = set_project_memory_enabled(&c.root.join("home"), &c.root.join("notes"), true);
    for (turn, choice) in [(3, "reject"), (4, "allow")] {
        c.prompt(turn, &id, "Remember user prefers Rust");
        let (mut stream, request) = c.accept();
        assert!(tool_schema(&request, "memory_add").is_some());
        assert!(tool_schema(&request, "memory").is_none());
        if turn == 4 {
            assert!(!request["messages"].to_string().contains("private-stream"));
            assert!(!request["messages"].to_string().contains("memory_3"));
        }
        let call_id = format!("memory_{turn}");
        let first = json!({"choices":[{"delta":{
            "role":"assistant","reasoning_content":"private-stream",
            "tool_calls":[{"index":0,"id":call_id,"type":"function",
                "function":{"name":"memory_add","arguments":"{\"note\":\"user prefers "}}]
        }}]});
        let tail = json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"Rust\"}"}}
        ]}}]});
        let done = json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]});
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {first}\n\ndata: {tail}\n\ndata: {done}\n\ndata: [DONE]\n\n"
        )
        .unwrap();
        drop(stream);
        // 工具参数分片与思考内容都不能作为正文发给编辑器。
        let call = c.update("tool_call");
        assert!(
            call["title"]
                .as_str()
                .unwrap()
                .contains("user prefers Rust")
        );
        c.permission(&call, choice);
        if choice == "reject" {
            c.status(&call, "failed");
            assert!(!Path::new(&store.memory_path_display()).exists());
        } else {
            c.status(&call, "in_progress");
            c.status(&call, "completed");
            let dir = fs::read_dir(&memories)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            assert!(
                fs::read_to_string(dir.join("MEMORY.md"))
                    .unwrap()
                    .contains("user prefers Rust")
            );
        }
        let followup = c.answer("answer");
        let messages = followup.as_array().unwrap();
        let assistant = &messages[messages.len() - 2];
        assert_eq!(assistant["tool_calls"][0]["id"], call_id);
        assert_eq!(assistant["reasoning_content"], "private-stream");
        assert_eq!(messages.last().unwrap()["tool_call_id"], call_id);
        c.finished(turn, "answer");
        let snapshot = fs::read_to_string(c.root.join(format!("home/sessions/{id}.json"))).unwrap();
        assert!(!snapshot.contains("private-stream"));
    }
}

#[test]
fn malformed_arguments_never_execute_and_plain_text_examples_stay_text() {
    let mut c = Client::new();
    let id = c.session("strict");
    c.prompt(3, &id, "example");
    let (stream, _) = c.accept();
    let mut call = function_call("write", json!({}));
    call["function"]["arguments"] = json!("{\"path\":\"bad.txt\",\"content\":\"private-partial");
    Client::reply_message(
        stream,
        json!({
            "role":"assistant","content":null,"tool_calls":[call]
        }),
    );
    let example = "<tool>write</tool><path>bad.txt</path><content>example</content>";
    let retry = c.answer(example);
    assert!(!retry.to_string().contains("private-partial"));
    c.finished(3, example);
    assert!(!c.root.join("strict/bad.txt").exists());
}
