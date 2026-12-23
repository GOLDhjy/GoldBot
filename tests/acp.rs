//! 通过真正的 stdio 子进程和本机模拟模型，验证协议、审批与工作区边界。

use std::{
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

#[path = "acp/config.rs"]
mod config;

const WAIT: Duration = Duration::from_secs(10);

struct Client {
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
            .env("KIMI_API_KEY", "your_kimi_api_key_here")
            .env("KIMI_BASE_URL", &url)
            .env("KIMI_MODEL", "kimi-k2.5")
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
        let mut client = Self {
            root,
            child,
            rx,
            model,
        };
        client.request(
            1,
            "initialize",
            json!({"protocolVersion":1, "clientCapabilities":{}}),
        );
        let hello = client.result(1);
        assert_eq!(hello["protocolVersion"], 1);
        assert_eq!(hello["agentInfo"]["name"], "goldbot");
        assert_eq!(hello["agentCapabilities"]["loadSession"], true);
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

    fn recv(&self) -> Value {
        let line = self.rx.recv_timeout(WAIT).expect("ACP 无应答");
        let msg: Value = serde_json::from_str(&line).expect("stdout 混入协议外的内容");
        assert_eq!(msg["jsonrpc"], "2.0");
        msg
    }

    fn result(&self, id: u64) -> Value {
        let response = self.recv();
        assert_eq!(response["id"], id, "{response}");
        assert!(response.get("result").is_some(), "{response}");
        response["result"].clone()
    }

    fn session(&mut self, folder: &str) -> String {
        let cwd = self.root.join(folder);
        fs::create_dir_all(&cwd).unwrap();
        self.request(2, "session/new", json!({"cwd":cwd, "mcpServers":[]}));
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

    fn update(&self, kind: &str) -> Value {
        let msg = self.recv();
        assert_eq!(msg["method"], "session/update", "{msg}");
        let update = &msg["params"]["update"];
        assert_eq!(update["sessionUpdate"], kind, "{update}");
        update.clone()
    }

    fn permission(&mut self, call: &Value, decision: &str) {
        let req = self.recv();
        assert_eq!(req["method"], "session/request_permission");
        assert_eq!(req["params"]["toolCall"]["toolCallId"], call["toolCallId"]);
        self.send(json!({"jsonrpc":"2.0","id":req["id"],
            "result":{"outcome":{"outcome":"selected","optionId":decision}}}));
    }

    fn status(&self, call: &Value, expected: &str) -> Value {
        let update = self.update("tool_call_update");
        assert_eq!(update["toolCallId"], call["toolCallId"]);
        assert_eq!(update["status"], expected, "{update}");
        update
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
        (reader.into_inner(), serde_json::from_slice(&body).unwrap())
    }

    fn answer(&self, text: &str) -> Value {
        let (stream, request) = self.accept();
        Self::reply(stream, text);
        request["messages"].clone()
    }

    fn reply(mut stream: TcpStream, text: &str) {
        let body=json!({"choices":[{"message":{"content":text},"finish_reason":"stop"}],"usage":{"total_tokens":42}}).to_string();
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
    let messages = c.answer("<thought>private</thought><final>你好</final>");
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("file:///notes.txt")
    );
    c.finished(3, "你好");
    c.prompt(4, &id, "继续");
    let messages = c.answer("<final>完成</final>");
    assert!(messages.to_string().contains("<final>你好</final>"));
    c.finished(4, "完成");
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
    let restored = c.answer("<final>收到</final>");
    assert!(restored.to_string().contains("<final>完成</final>"));
    assert!(!restored.to_string().contains("<thought>private"));
    c.finished(8, "收到");
}

#[test]
fn permissions_are_scoped_to_the_exact_file_version() {
    let mut c = Client::new();
    let id = c.session("work");
    let file = c.root.join("work/a.txt");
    fs::write(&file, "original\n").unwrap();
    for (i, decision) in ["unrecognized", "allow", "allow"].into_iter().enumerate() {
        c.prompt(3, &id, "更新");
        c.answer("<tool>read</tool><path>a.txt</path>");
        let read = c.update("tool_call");
        c.status(&read, "in_progress");
        c.status(&read, "completed");
        c.answer("<tool>update</tool><path>a.txt</path><line_start>1</line_start><line_end>1</line_end><new_string>new</new_string>");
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
        c.answer("<final>已处理</final>");
        c.finished(3, "已处理");
    }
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
    c.answer("<tool>read</tool><path>b.txt</path>");
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    assert!(c.status(&call, "completed").to_string().contains("only-b"));
    c.cancel(&a);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    c.answer("<final>ok</final>");
    c.finished(5, "ok");
    c.prompt(6, &a, "other project");
    c.answer("<tool>read</tool><path>../b/b.txt</path>");
    let call = c.update("tool_call");
    assert!(!c.status(&call, "failed").to_string().contains("only-b"));
    c.answer("<final>done</final>");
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
        json!({"sessionId":id,"modeId":"yolo"}),
    );
    assert_eq!(c.recv()["error"]["code"], -32602);
    c.prompt(8, &id, "continue");
    c.answer("<final>OK</final>");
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
    c.answer(r#"<tool>todo</tool><todo>[{"label":"Check","status":"running"}]</todo><tool>set_mode</tool><mode>yolo</mode><tool>write</tool><path>no.txt</path><content>oops</content>"#);
    assert_eq!(c.update("plan")["entries"][0]["status"], "in_progress");
    let call = c.update("tool_call");
    c.status(&call, "failed");
    assert!(!c.root.join("plan/no.txt").exists());
    c.answer(
        "<tool>question</tool><question>继续吗</question><option>好</option><option>不</option>",
    );
    c.finished(4, "继续吗\n- 好\n- 不");
    c.prompt(5, &id, "好");
    let context = c.answer("<final>计划</final>");
    assert!(context.to_string().contains("[回答]: 好"));
    c.finished(5, "计划");
}

#[test]
fn cancel_during_permission_never_executes_the_command() {
    let mut c = Client::new();
    let id = c.session("work");
    c.prompt(3, &id, "cancel");
    c.answer("<tool>shell</tool><command>echo unsafe > ignored</command>");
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
    c.answer("<final>ok</final>");
    c.finished(4, "ok");
    assert!(!c.root.join("work/ignored").exists());
}

#[test]
fn verification_gets_a_separate_permission_after_edit() {
    let mut c = Client::new();
    let id = c.session("project");
    fs::create_dir_all(c.root.join("project/.goldbot")).unwrap();
    fs::write(
        c.root.join("project/.goldbot/verify.toml"),
        "commands = [\"echo verified\"]",
    )
    .unwrap();
    c.prompt(3, &id, "write");
    c.answer("<tool>write</tool><path>note.txt</path><content>OK</content>");
    let edit = c.update("tool_call");
    c.permission(&edit, "allow");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    assert_eq!(
        fs::read_to_string(c.root.join("project/note.txt")).unwrap(),
        "OK"
    );
    c.answer("<final>完成</final>");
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
        json!({"cwd":cwd,"mcpServers":[{
            "name":"fixture","command":std::env::current_exe().unwrap(),
            "args":["--ignored","--exact","local_mcp_fixture","--nocapture"],
            "env":[{"name":"GOLDBOT_TEST_TOKEN","value":"private-value"}]
        }]}),
    );
    let id = c.result(2)["sessionId"].as_str().unwrap().to_owned();
    c.prompt(3, &id, "mcp");
    let context = c.answer(r#"<tool>mcp_fixture_echo</tool><arguments>{"q":"hello"}</arguments>"#);
    assert!(
        context[0]["content"]
            .as_str()
            .unwrap()
            .contains("mcp_fixture_echo")
    );
    assert!(!context.to_string().contains("private-value"));
    let call = c.update("tool_call");
    assert_eq!(call["rawInput"]["q"], "hello");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    let result = c.status(&call, "completed");
    assert_eq!(result["content"][0]["content"]["text"], "hello");
    let followup = c.answer("<final>done</final>");
    assert!(!followup.to_string().contains("private-value"));
    c.finished(3, "done");
    let saved = fs::read_to_string(c.root.join(format!("home/acp/sessions/{id}.json"))).unwrap();
    assert!(!saved.contains("private-value"));
    let other = c.session("other");
    c.prompt(4, &other, "new");
    let context = c.answer("<final>ok</final>");
    assert!(!context.to_string().contains("mcp_fixture_echo"));
    c.finished(4, "ok");
}

/// 本测试二进制也可作为本地 MCP 服务，避免测试要求安装其他解释器。
#[test]
#[ignore = "仅由 MCP 集成测试以子进程启动"]
fn local_mcp_fixture() {
    if std::env::var("GOLDBOT_TEST_TOKEN").as_deref() != Ok("private-value") {
        return;
    }
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let msg: Value = serde_json::from_str(&line).unwrap();
        let result = match msg["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}),
            "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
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
    let id = c.session("stream");
    c.prompt(3, &id, "stream");
    let (mut stream, _) = c.accept();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    for chunk in ["<thou", "ght>private</thought><fi", "nal>  测试 "] {
        let event = json!({"choices":[{"delta":{"content":chunk,"reasoning_content":"secret"}}]});
        write!(stream, "data: {event}\n\n").unwrap();
    }
    stream.flush().unwrap();
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "测试");
    for chunk in ["hello <x>", " world\n</fi", "nal>"] {
        let event = json!({"choices":[{"delta":{"content":chunk}}]});
        write!(stream, "data: {event}\n\n").unwrap();
    }
    write!(stream, "data: [DONE]\n\n").unwrap();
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
    let history = fs::read_to_string(c.root.join(format!("home/acp/sessions/{id}.json"))).unwrap();
    assert!(history.contains(&answer));
    assert!(!history.contains("secret") && !history.contains("private"));
}

#[test]
fn approved_shell_uses_only_the_selected_workspace_and_can_be_cancelled() {
    let mut c = Client::new();
    let id = c.session("shell");
    c.prompt(3, &id, "run");
    c.answer("<tool>shell</tool><command>echo hello > result.txt</command>");
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    c.status(&call, "completed");
    assert!(c.root.join("shell/result.txt").exists());
    assert!(!c.root.join("result.txt").exists());
    c.answer("<final>done</final>");
    c.finished(3, "done");
    c.prompt(4, &id, "long");
    let command = if cfg!(windows) {
        "echo yes > started.txt; Start-Sleep -Seconds 60"
    } else {
        "echo yes > started.txt; sleep 60"
    };
    c.answer(&format!("<tool>shell</tool><command>{command}</command>"));
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    let start = Instant::now();
    while !c.root.join("shell/started.txt").exists() {
        assert!(start.elapsed() < WAIT);
        thread::sleep(Duration::from_millis(10));
    }
    c.cancel(&id);
    c.status(&call, "failed");
    assert_eq!(c.result(4)["stopReason"], "cancelled");
    c.prompt(5, &id, "again");
    c.answer("<final>yes</final>");
    c.finished(5, "yes");
}

#[test]
fn delegated_tasks_cannot_bypass_the_editor_approval_policy() {
    let mut c = Client::new();
    let id = c.session("dag");
    c.prompt(3, &id, "delegate");
    c.answer("<tool>task</tool><description>inspect</description><subagent_type>explore</subagent_type><prompt>inspect the project</prompt>");
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    c.answer("<tool>write</tool><path>bad.txt</path><content>bad</content>");
    let messages = c.answer("<final>done</final>");
    assert!(messages.to_string().contains("子代理只可读取"));
    assert!(!c.root.join("bad.txt").exists() && !c.root.join("dag/bad.txt").exists());
    c.update("agent_message_chunk");
    c.status(&call, "completed");
    c.answer("<final>ok</final>");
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
    let first = c.answer("<final>ready</final>");
    let context = first[0]["content"].as_str().unwrap();
    assert!(context.contains("child-skill"));
    assert!(!context.contains("<tool>set_mode</tool>"));
    assert!(!context.contains("parent-skill"));
    assert!(!context.contains("parent-secret"));
    c.finished(3, "ready");
    fs::write(project.join("AGENTS.md"), "child-policy").unwrap();
    c.prompt(4, &id, "again");
    let second = c.answer("<final>updated</final>");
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
        let file = c.root.join("home/acp/sessions").join(format!("{id}.json"));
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
    let first = c.answer("<tool>read</tool><path>AGENTS.md</path>");
    assert!(!first.to_string().contains("private-content"));
    let rejected = c.update("tool_call");
    c.status(&rejected, "failed");
    let second = c.answer("<tool>read</tool><path>a.txt</path>");
    assert!(!second.to_string().contains("private-content"));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    c.answer("<tool>write</tool><path>alias.txt</path><content>new</content>");
    let edit = c.update("tool_call");
    c.status(&edit, "failed");
    c.answer("<final>done</final>");
    c.finished(3, "done");
    assert_eq!(fs::read_to_string(actual).unwrap(), "old");
}

#[test]
fn other_process_must_reload_before_acting_on_a_stale_session() {
    let mut first = Client::new();
    let id = first.session("shared");
    let mut second = Client::with_memory(Some(first.root.join("home")));
    let load = json!({"cwd":first.root.join("shared"),"sessionId":id,"mcpServers":[]});
    second.request(2, "session/load", load.clone());
    second.result(2);
    first.prompt(3, &id, "check");
    first.answer("<tool>write</tool><path>unused.txt</path><content>x</content>");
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
    first.answer("<final>declined</final>");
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
    let context = second.answer("<final>ok</final>");
    assert!(context.to_string().contains("declined"));
    assert!(!context.to_string().contains("overlap"));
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
        c.answer(&format!(
            "<tool>{tool}</tool><pattern>{pattern}</pattern><path>.</path>"
        ));
        let call = c.update("tool_call");
        assert_eq!(call["kind"], "search");
        c.status(&call, "in_progress");
        let output = c.status(&call, "completed").to_string();
        assert!(output.contains("inside.rs"), "{output}");
        assert!(!output.contains("outside.rs"));
    }
    c.answer("<final>done</final>");
    c.finished(3, "done");
}

#[test]
fn streamed_final_with_memory_still_requests_permission_without_repeating_text() {
    let mut c = Client::new();
    let id = c.session("notes");
    let memories = c.root.join("home/memory");
    for (turn, choice) in [(3, "reject"), (4, "allow")] {
        c.prompt(turn, &id, "save");
        let (mut stream, _) = c.accept();
        let chunk = "<final>answer</final><memory>user prefers Rust</memory>";
        let event = json!({"choices":[{"delta":{"content":chunk}}]});
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\ndata: [DONE]\n\n"
        )
        .unwrap();
        drop(stream);
        assert_eq!(c.update("agent_message_chunk")["content"]["text"], "answer");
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
            assert!(!memories.exists());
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
        assert_eq!(c.result(turn)["stopReason"], "end_turn");
    }
}
