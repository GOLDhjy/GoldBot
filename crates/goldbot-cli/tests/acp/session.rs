//! 通过本机模拟模型，检查不同进程、前端和会话状态之间的实际请求与回放。

use std::{
    fs,
    io::Write,
    net::TcpStream,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Client, WAIT, function_call, tool_schema};

impl Client {
    pub(super) fn terminal(&self, cwd: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_GoldBot"));
        command
            .current_dir(cwd)
            .env("HOME", self.root.join("home"))
            .env("GOLDBOT_MEMORY_DIR", self.root.join("home"))
            .env("GOLDBOT_WORKSPACE", cwd)
            .env("LLM_PROVIDER", "deepseek")
            .env(
                "DEEPSEEK_BASE_URL",
                format!("http://{}", self.model.local_addr().unwrap()),
            )
            .env("DEEPSEEK_API_KEY", "local-terminal-key")
            .env("DEEPSEEK_MODEL", "deepseek-flash")
            .env("DEEPSEEK_EFFORT", "low")
            .env_remove("GOLDBOT_TASK")
            .env_remove("GOLDBOT_MAX_PARALLEL_AGENTS")
            .env_remove("GOLDBOT_DEBUG_LOG")
            .env_remove("GOLDBOT_IMAGE_MODELS")
            .env_remove("HTTP_PROXY")
            .env("NO_PROXY", "127.0.0.1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub(super) fn close(&mut self, id: &str) {
        self.request(60, "session/close", json!({"sessionId": id}));
        self.result(60);
    }

    pub(super) fn reload(&mut self, id: &str, cwd: &Path) -> (Value, Vec<Value>) {
        self.request(
            61,
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        );
        let mut updates = Vec::new();
        loop {
            let msg = self.recv();
            if msg["id"] == 61 {
                assert!(msg.get("result").is_some(), "{msg}");
                return (msg["result"].clone(), updates);
            }
            assert_eq!(msg["method"], "session/update");
            assert_eq!(msg["params"]["sessionId"], id);
            updates.push(msg["params"]["update"].clone());
        }
    }

    pub(super) fn history(&self, id: &str) -> Value {
        let path = self.root.join(format!("home/sessions/{id}.json"));
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn retry_log(&self) -> Vec<Value> {
        fs::read_to_string(self.root.join("home/tool_retries.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    // 保持两个请求都不应答，验证父子模型可同时运行。实际到达顺序由调度器决定。
    fn parent_and_worker(&self) -> [(TcpStream, Value); 2] {
        let mut requests = [self.accept(), self.accept()];
        requests.sort_by_key(|(_, req)| tool_schema(req, "spawn_agent").is_none());
        assert!(tool_schema(&requests[0].1, "spawn_agent").is_some());
        assert!(tool_schema(&requests[0].1, "wait_agent").is_some());
        assert!(tool_schema(&requests[0].1, "sub_agent").is_some());
        assert!(tool_schema(&requests[1].1, "spawn_agent").is_none());
        assert!(tool_schema(&requests[1].1, "wait_agent").is_none());
        for (_, request) in &requests {
            assert!(tool_schema(request, "task").is_none());
        }
        requests
    }

    /// 一次回复派发两个子代理。在三个请求全部到达前不向任何一个模型回复。
    pub(super) fn spawn_pair(&self) -> [TcpStream; 3] {
        let (initial, _) = self.accept();
        let mut calls = [
            function_call("spawn_agent", json!({"description":"first","prompt":"one"})),
            function_call(
                "spawn_agent",
                json!({"description":"second","prompt":"two"}),
            ),
        ];
        // 使标识符排序与调用顺序相反，避免错序回执碰巧通过测试。
        calls[0]["id"] = json!("call_z");
        calls[1]["id"] = json!("call_a");
        Client::reply_message(
            initial,
            json!({"role":"assistant","content":null,"tool_calls":calls}),
        );

        let mut streams = [None, None, None];
        for _ in 0..3 {
            let (stream, request) = self.accept();
            let messages = request["messages"].as_array().unwrap();
            let slot = if tool_schema(&request, "spawn_agent").is_some() {
                // 第一次续推前，主代理就必须收到整个批次的两条独立回执。
                let [.., batch, first, second] = messages.as_slice() else {
                    panic!("主代理未收到完整的启动回执");
                };
                assert_eq!(batch["tool_calls"], json!(calls));
                for (index, reply) in [first, second].into_iter().enumerate() {
                    assert_eq!(reply["tool_call_id"], calls[index]["id"]);
                    assert_eq!(agent_receipt(reply)["agent_id"], index + 1);
                }
                0
            } else {
                match messages.last().unwrap()["content"].as_str() {
                    Some("one") => 1,
                    Some("two") => 2,
                    _ => panic!("收到未派发的子任务"),
                }
            };
            assert!(streams[slot].replace(stream).is_none(), "重复请求模型");
        }
        streams.map(Option::unwrap)
    }

    // 启动调用已经完成，后续 ACP 进度、取消和最终结果都属于等待调用。
    pub(super) fn wait_for_worker(&self, spawn: &Value) -> (Value, TcpStream, Value) {
        self.status(spawn, "in_progress");
        self.status(spawn, "completed");
        let [(parent, request), (worker, initial)] = self.parent_and_worker();
        let id = agent_result(&request["messages"])["agent_id"]
            .as_u64()
            .unwrap();
        Client::reply_tool(parent, "wait_agent", json!({"agent_id":id}));
        let wait = self.update("tool_call");
        assert_ne!(wait["toolCallId"], spawn["toolCallId"]);
        self.status(&wait, "in_progress");
        (wait, worker, initial)
    }
}

fn agent_result(messages: &Value) -> Value {
    agent_receipt(messages.as_array().unwrap().last().unwrap())
}

pub(super) fn agent_receipt(result: &Value) -> Value {
    assert_eq!(result["role"], "tool");
    let text = result["content"].as_str().unwrap();
    let body = text.strip_prefix("Tool result (exit=0):\n").expect(text);
    serde_json::from_str(body).expect(text)
}

/// 单次唤醒只应包含这一位已完成成员的报告。多发一条也会导致 JSON 解析失败。
pub(super) fn worker_report(message: &Value) -> Value {
    assert_eq!(message["role"], "user");
    let text = message["content"].as_str().unwrap();
    let body = text
        .strip_prefix("[后台子代理的工具结果，请核对后继续]\n")
        .expect(text);
    serde_json::from_str(body).expect(text)
}

pub(super) fn terminal_output(mut child: Child) -> std::process::Output {
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > WAIT {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("终端任务没有按时退出");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

pub(super) fn terminal_done(child: Child, expected: &str) {
    let out = terminal_output(child);
    assert!(
        out.status.success(),
        "终端进程异常退出（{}）\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains(expected));
}

pub(super) fn reply_batch(stream: TcpStream, calls: &[Value]) {
    Client::reply_message(
        stream,
        json!({"role":"assistant","content":null,"tool_calls":calls}),
    );
}

pub(super) fn batch_replies<'a>(messages: &'a Value, calls: &[Value]) -> &'a [Value] {
    let messages = messages.as_array().unwrap();
    let (history, replies) = messages.split_at(messages.len() - calls.len());
    assert_eq!(history.last().unwrap()["tool_calls"], json!(calls));
    for (call, reply) in calls.iter().zip(replies) {
        assert_eq!(reply["tool_call_id"], call["id"]);
    }
    replies
}

fn edit_batch(after: &str) -> [Value; 2] {
    [
        function_call("write", json!({"path":"item.txt","content":"first\n"})),
        function_call(
            "update",
            json!({"path":"item.txt","edits":[{"oldText":"first","newText":after}]}),
        ),
    ]
}

#[test]
fn acp_batch_reads_keep_each_result_and_edits_approve_each_version_in_order() {
    let mut c = Client::new();
    let id = c.agent_session("batch");
    let file = c.root.join("batch/item.txt");
    fs::write(&file, "needle\ntail\n").unwrap();
    fs::write(c.root.join("secret.txt"), "outside-data").unwrap();
    c.prompt(3, &id, "检查并修改");
    let reads = [
        function_call("search", json!({"pattern":"needle"})),
        function_call("read", json!({"path":"../secret.txt"})),
        function_call("glob", json!({"pattern":"*.txt"})),
        function_call("read", json!({"path":"missing.txt"})),
        function_call("read", json!({"path":"item.txt","offset":2})),
    ];
    reply_batch(c.accept().0, &reads);
    let expected = [
        ("completed", "item.txt:1: needle"),
        ("failed", "工作区"),
        ("completed", "1 file matched"),
        ("failed", "读取失败"),
        ("completed", "2: tail"),
    ];
    // 同批读取也必须先完成当前项再启动下一项。越界请求不能进入执行状态。
    let mut receipts = Vec::new();
    for (index, (status, text)) in expected.into_iter().enumerate() {
        let call = c.update("tool_call");
        assert_eq!(call["name"], reads[index]["function"]["name"]);
        if index != 1 {
            c.status(&call, "in_progress");
        }
        let update = c.status(&call, status);
        let body = update["content"][0]["content"]["text"].as_str().unwrap();
        assert!(body.contains(text), "{body}");
        let code = if status == "completed" { 0 } else { -1 };
        receipts.push(format!("Tool result (exit={code}):\n{body}"));
    }
    let (stream, request) = c.accept();
    let replies = batch_replies(&request["messages"], &reads);
    assert!(!request.to_string().contains("outside-data"));
    for (reply, receipt) in replies.iter().zip(receipts) {
        assert_eq!(reply["content"], receipt);
    }

    let edits = edit_batch("second");
    reply_batch(stream, &edits);
    for expected in ["first\n", "second\n"] {
        let call = c.update("tool_call");
        let diff = &call["content"][0];
        assert_eq!(diff["oldText"], fs::read_to_string(&file).unwrap());
        assert_eq!(diff["newText"], expected);
        c.permission(&call, "allow");
        c.status(&call, "in_progress");
        assert_eq!(c.status(&call, "completed")["content"][0], *diff);
        assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    }
    batch_replies(&c.answer("完成"), &edits);
    c.finished(3, "完成");
}

#[test]
fn rejecting_an_edit_skips_later_edits_but_keeps_the_other_calls_in_order() {
    let mut c = Client::new();
    let id = c.agent_session("reject-edits");
    fs::write(c.root.join("reject-edits/check.txt"), "unchanged").unwrap();
    c.prompt(3, &id, "创建并修改");
    let [write, update] = edit_batch("second");
    let calls = [
        write,
        function_call("read", json!({"path":"check.txt"})),
        update,
        function_call("glob", json!({"pattern":"*.txt"})),
    ];
    reply_batch(c.accept().0, &calls);
    let call = c.update("tool_call");
    c.permission(&call, "reject");
    c.status(&call, "failed");
    for name in ["read", "glob"] {
        let call = c.update("tool_call");
        assert_eq!(call["name"], name);
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    }
    let messages = c.answer("已停止");
    let replies = batch_replies(&messages, &calls);
    let expected = ["未获得用户授权", "unchanged", "已跳过", "check.txt"];
    for (reply, text) in replies.iter().zip(expected) {
        assert!(reply["content"].as_str().unwrap().contains(text), "{reply}");
    }
    c.finished(3, "已停止");
    assert!(!c.root.join("reject-edits/item.txt").exists());
}

#[test]
fn terminal_and_worker_continue_a_mixed_batch_after_shell_failure_and_worker_wait() {
    let c = Client::new();
    let cwd = c.root.join("batch");
    fs::create_dir_all(&cwd).unwrap();
    let file = cwd.join("item.txt");
    fs::write(&file, "start\n").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let edit = |stream, before: &str, after: &str| {
        let [write, update] = edit_batch(after);
        let calls = [
            function_call("glob", json!({"pattern":"*.txt"})),
            function_call("read", json!({"path":"item.txt"})),
            function_call("shell", json!({"command":"exit 7"})),
            write,
            update,
            function_call("read", json!({"path":"item.txt"})),
        ];
        reply_batch(stream, &calls);
        let (next, request) = c.accept();
        let replies = batch_replies(&request["messages"], &calls);
        let expected = ["item.txt", before, "exit=7", "exit=0", "exit=0", after];
        for (reply, text) in replies.iter().zip(expected) {
            assert!(reply["content"].as_str().unwrap().contains(text), "{reply}");
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), format!("{after}\n"));
        next
    };
    let parent = edit(c.accept().0, "start", "main");
    Client::reply_tool(
        parent,
        "spawn_agent",
        json!({"description":"检查","prompt":"复核修改"}),
    );
    let [(parent, _), (worker, _)] = c.parent_and_worker();
    let wait = [
        function_call("wait_agent", json!({"agent_id":1})),
        function_call("read", json!({"path":"item.txt"})),
    ];
    reply_batch(parent, &wait);
    Client::reply(edit(worker, "main", "worker"), "checked");
    let messages = c.answer("done");
    let replies = batch_replies(&messages, &wait);
    assert_eq!(agent_receipt(&replies[0])["output"], "checked");
    assert!(
        replies[1]["content"]
            .as_str()
            .unwrap()
            .contains("1: worker")
    );
    terminal_done(terminal, "done");
}

#[test]
fn embedded_context_survives_acp_to_terminal_and_back() {
    let mut c = Client::new();
    let id = c.session("shared-attachment");
    let cwd = c.root.join("shared-attachment");
    let attachment = json!({
        "type":"resource", "resource":{"uri":"untitled:buffer", "text":"unsaved draft"},
        "_meta":{"source":"editor-only"}
    });
    c.request(
        3,
        "session/prompt",
        json!({"sessionId":id,"prompt":[attachment]}),
    );
    let first = c.answer("read");
    c.finished(3, "read");
    c.close(&id);

    let terminal = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "continue"])
        .spawn()
        .unwrap();
    let messages = c.answer("continued");
    assert_eq!(messages[1], first[1]);
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("unsaved draft")
    );
    assert!(!messages.to_string().contains("editor-only"));
    terminal_done(terminal, "continued");
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay.len(), 4);
    assert_eq!(replay[0]["content"], attachment);
    assert_eq!(replay[3]["content"]["text"], "continued");
}

#[test]
fn default_terminal_yolo_runs_without_yes_and_replays_execution_metadata() {
    let mut c = Client::new();
    let cwd = c.root.join("terminal-shell");
    fs::create_dir_all(&cwd).unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "ping"]).spawn().unwrap();
    c.tool(
        "shell",
        json!({"command":"echo shell-receipt > receipt.txt; echo shell-receipt"}),
    );
    let messages = c.answer("done");
    assert!(
        messages.as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("shell-receipt")
    );
    terminal_done(terminal, "done");
    assert!(cwd.join("receipt.txt").is_file());

    c.request(3, "session/list", json!({"cwd":cwd}));
    let list = c.result(3);
    let id = list["sessions"][0]["sessionId"].as_str().unwrap();
    let (_, replay) = c.reload(id, &cwd);
    assert_eq!(replay[1]["name"], "shell");
    let completed = replay
        .iter()
        .find(|event| event["status"] == "completed")
        .unwrap();
    assert_eq!(completed["toolCallId"], replay[1]["toolCallId"]);
    let metadata = &completed["rawOutput"];
    assert_eq!(metadata["exitCode"], 0);
    assert_eq!(metadata["timedOut"], false);
    assert!(metadata["durationMs"].is_u64());
}

#[test]
fn tool_result_survives_terminal_to_acp_and_back_without_reexecution() {
    let mut c = Client::new();
    let cwd = c.root.join("same-project");
    fs::create_dir_all(&cwd).unwrap();
    let file = cwd.join("item.txt");
    fs::write(&file, "only-in-the-read-result").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let (stream, _) = c.accept();
    let call = function_call("read", json!({"path":"item.txt"}));
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":null, "reasoning_content":"private-1",
            "tool_calls":[call]
        }),
    );
    let mut first = c.answer("done");
    assert_eq!(first[2]["tool_calls"][0], call);
    assert_eq!(first[2]["reasoning_content"], "private-1");
    assert_eq!(first[3]["role"], "tool");
    assert_eq!(first[3]["tool_call_id"], call["id"]);
    assert!(first.to_string().contains("only-in-the-read-result"));
    terminal_done(terminal, "done");
    fs::remove_file(file).unwrap();

    c.request(3, "session/list", json!({"cwd":cwd}));
    let listed = c.result(3);
    let entries = listed["sessions"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let id = entries[0]["sessionId"].as_str().unwrap();
    assert_eq!(entries[0]["title"], "inspect");
    let (session, replay) = c.reload(id, &cwd);
    assert_eq!(replay[1]["name"], "read");
    assert_eq!(session["modes"]["currentModeId"], "agent");
    assert!(
        json!(replay)
            .to_string()
            .contains("only-in-the-read-result")
    );
    assert!(!c.history(id).to_string().contains("private-1"));
    c.prompt(4, id, "next");
    let (stream, sent) = c.accept();
    assert_eq!(sent["reasoning_effort"], "low");
    // 思考内容不落盘，恢复时仅保留后端要求的空字段。调用参数和结果应当完整。
    first[2]["reasoning_content"] = json!("");
    assert_eq!(sent["messages"][1], first[1]);
    assert_eq!(sent["messages"][2], first[2]);
    assert_eq!(sent["messages"][3], first[3]);
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":"ok", "reasoning_content":"private-2"
        }),
    );
    c.finished(4, "ok");

    for (key, value) in [
        ("model", "deepseek/deepseek-v4-pro"),
        ("thought_level", "max"),
        ("mode", "plan"),
    ] {
        c.request(
            5,
            "session/set_config_option",
            json!({"sessionId":id,"configId":key,"value":value}),
        );
        c.result(5);
    }
    c.close(id);
    let listed = c.terminal(&cwd).arg("--list-sessions").output().unwrap();
    assert!(listed.status.success());
    assert!(String::from_utf8_lossy(&listed.stdout).contains(id));
    let resumed = c
        .terminal(&cwd)
        .args(["--session", id, "-p", "continue"])
        .spawn()
        .unwrap();
    let (stream, sent) = c.accept();
    assert_eq!(sent["model"], "deepseek-v4-pro");
    assert_eq!(sent["reasoning_effort"], "max");
    assert!(
        sent["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Plan Mode Rules")
    );
    assert!(
        sent["messages"]
            .to_string()
            .contains("only-in-the-read-result")
    );
    assert!(
        sent["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "assistant" && message["content"] == "ok" })
    );
    assert!(!sent["messages"].to_string().contains("private-2"));
    Client::reply(stream, "continued");
    terminal_done(resumed, "continued");
    assert_eq!(fs::read(c.root.join("home/.env")).unwrap(), b"");
    let (_, replay) = c.reload(id, &cwd);
    assert_eq!(replay.last().unwrap()["content"]["text"], "continued");
    assert_eq!(c.history(id)["history"].as_array().unwrap().len(), 3);
    let wrong = terminal_output(
        c.terminal(&c.root)
            .args(["--session", id, "-p", "wrong cwd"])
            .spawn()
            .unwrap(),
    );
    assert!(!wrong.status.success());
    assert!(c.model.accept().is_err());
}

#[test]
fn interrupted_stream_is_visible_but_never_reconstructed_as_a_final_answer() {
    let mut c = Client::new();
    let id = c.session("partial");
    let cwd = c.root.join("partial");
    c.prompt(3, &id, "abort");
    let (mut stream, _) = c.accept();
    let event = json!({"choices":[{"delta":{"content":"unfinished text","reasoning_content":"private-thought"}}]});
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").unwrap();
    stream.flush().unwrap();
    assert_eq!(
        c.update("agent_message_chunk")["content"]["text"],
        "unfinished text"
    );
    c.cancel(&id);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    drop(stream);
    c.close(&id);
    assert_eq!(c.history(&id)["history"][0]["status"], "cancelled");
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay[1]["content"]["text"], "unfinished text");
    assert_eq!(replay[2]["content"]["text"], "\n\n[任务已取消]");
    c.prompt(4, &id, "after");
    let messages = c.answer("ok");
    assert!(messages.to_string().contains("[任务已取消]"));
    assert!(!messages.to_string().contains("unfinished text"));
    assert!(!c.history(&id).to_string().contains("private-thought"));
    c.finished(4, "ok");
}

#[test]
fn waiting_for_answer_survives_both_frontends_and_resets_after_the_reply() {
    let mut c = Client::new();
    let id = c.session("question");
    let cwd = c.root.join("question");
    c.prompt(3, &id, "ask me");
    let calls = [
        function_call(
            "question",
            json!({"text":"Proceed?", "options":["Yes","No"], "allow_custom":true}),
        ),
        function_call("write", json!({"path":"stale.txt","content":"old action"})),
    ];
    reply_batch(c.accept().0, &calls);
    c.finished(3, "Proceed?\n- Yes\n- No");
    assert!(!cwd.join("stale.txt").exists());
    c.close(&id);
    assert_eq!(c.history(&id)["history"][0]["status"], "waiting_for_answer");
    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "Yes"])
        .spawn()
        .unwrap();
    let messages = c.tool("question", json!({"text":"Again?", "options":["Yes","No"]}));
    // 跨轮补答之前必须配齐原批次的全部回执，不能恢复上一轮未执行的写入。
    assert_eq!(messages[3]["tool_call_id"], calls[0]["id"]);
    assert_eq!(messages[4]["tool_call_id"], calls[1]["id"]);
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "[回答]: Yes"
    );
    terminal_done(child, "Again?");
    assert!(!cwd.join("stale.txt").exists());
    c.reload(&id, &cwd);
    c.prompt(4, &id, "No");
    let messages = c.answer("done");
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "[回答]: No"
    );
    assert!(messages.to_string().contains("Again?"));
    c.finished(4, "done");
    assert!(c.history(&id)["context"]["question"].is_null());
    c.close(&id);
    c.reload(&id, &cwd);
    c.prompt(5, &id, "new task");
    let messages = c.answer("fresh");
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "new task"
    );
    c.finished(5, "fresh");
}

#[test]
fn close_cancels_loading_without_replay_or_late_registration() {
    let mut c = Client::new();
    let id = c.session("slow");
    let cwd = c.root.join("slow");
    let load = json!({"sessionId":id,"cwd":cwd,
        "configOptions":[{"configId":"mode","value":"plan"}],
        "mcpServers":[{"name":"slow","command":std::env::current_exe().unwrap(),
        "args":["--ignored","--exact","local_mcp_fixture","--nocapture"],
        "env":[{"name":"GOLDBOT_TEST_TOKEN","value":"private-value"},{"name":"GOLDBOT_TEST_DELAY","value":"1"}]}]});
    c.prompt(3, &id, "start");
    let (stream, _) = c.accept();
    c.request(4, "session/load", load.clone());
    assert_eq!(c.recv()["error"]["code"], -32600);
    assert!(!cwd.join("discovery-started").exists());
    Client::reply(stream, "ok");
    c.finished(3, "ok");
    c.request(5, "session/load", load);
    let start = Instant::now();
    while !cwd.join("discovery-started").exists() {
        assert!(start.elapsed() < WAIT, "MCP 未启动");
        thread::sleep(Duration::from_millis(5));
    }
    c.request(6, "session/close", json!({"sessionId":id}));
    let mut replies = [c.recv(), c.recv()];
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["id"], 5);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["id"], 6);
    assert_eq!(replies[1]["result"], json!({}));
    c.prompt(7, &id, "still closed?");
    assert_eq!(c.recv()["error"]["code"], -32002);
    assert!(!cwd.join("discovery-finished").exists());
    let (loaded, replay) = c.reload(&id, &cwd);
    assert_eq!(loaded["modes"]["currentModeId"], "agent");
    assert_eq!(replay.len(), 2);
}

#[test]
fn close_during_approval_commits_cancellation_before_another_client_resumes() {
    let mut c = Client::new();
    let id = c.agent_session("close-approval");
    let cwd = c.root.join("close-approval");
    fs::write(cwd.join("before.txt"), "already read").unwrap();
    c.prompt(3, &id, "prepare an edit");
    let calls = [
        function_call("read", json!({"path":"before.txt"})),
        function_call(
            "write",
            json!({"path":"pending.txt","content":"must not execute"}),
        ),
        function_call("shell", json!({"command":"echo late > late.txt"})),
    ];
    reply_batch(c.accept().0, &calls);
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    let call = c.update("tool_call");
    assert_eq!(call["name"], "write");
    let permission = c.recv();
    assert_eq!(permission["method"], "session/request_permission");
    c.request(4, "session/close", json!({"sessionId":id}));
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], permission["id"]);
    c.status(&call, "failed");
    let mut replies = [c.recv(), c.recv()];
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["id"], 3);
    assert_eq!(replies[0]["result"]["stopReason"], "cancelled");
    assert_eq!(replies[1]["id"], 4);
    assert_eq!(replies[1]["result"], json!({}));
    assert_eq!(c.history(&id)["history"][0]["status"], "cancelled");

    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "resume"])
        .spawn()
        .unwrap();
    c.send(json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
    let messages = c.answer("resumed");
    terminal_done(child, "resumed");
    assert_eq!(messages[2]["tool_calls"], json!(calls));
    for (i, call) in calls.iter().enumerate() {
        assert_eq!(messages[3 + i]["tool_call_id"], call["id"]);
    }
    assert!(
        messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("already read")
    );
    assert_eq!(messages[4]["content"], "任务已取消");
    assert_eq!(messages[5]["content"], "任务已取消");
    assert_eq!(messages[6]["content"], "[任务已取消]");
    assert!(!cwd.join("pending.txt").exists() && !cwd.join("late.txt").exists());
    let (_, replay) = c.reload(&id, &cwd);
    assert!(!replay.iter().any(|event| event["name"] == "shell"));
    assert_eq!(replay.last().unwrap()["content"]["text"], "resumed");
}

#[test]
fn delete_is_idempotent_close_keeps_history_and_busy_turns_are_protected() {
    let mut c = Client::new();
    let id = c.session("delete");
    let cwd = c.root.join("delete");
    c.prompt(3, &id, "start");
    let (stream, _) = c.accept();
    c.request(4, "session/delete", json!({"sessionId":id}));
    assert_eq!(c.recv()["error"]["code"], -32600);
    Client::reply(stream, "ok");
    c.finished(3, "ok");
    c.close(&id);
    c.request(5, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(5)["sessions"][0]["sessionId"], id);
    for target in [&id, &id, &Uuid::new_v4().to_string()] {
        c.request(6, "session/delete", json!({"sessionId":target}));
        c.result(6);
    }
    c.request(7, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(7)["sessions"], json!([]));
    c.request(
        8,
        "session/load",
        json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32002);
    let out = c.terminal(&cwd).arg("--list-sessions").output().unwrap();
    assert!(out.stdout.is_empty());
}

#[test]
fn compaction_reloads_the_summary_and_tail_but_replays_every_visible_turn() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "100")]);
    let id = c.session("compressed");
    let cwd = c.root.join("compressed");
    for n in 1..=4 {
        c.prompt(10 + n, &id, &format!("original-request-{n}"));
        let reply = format!("reply-{n}").repeat(20);
        c.answer(&reply);
        c.finished(10 + n, &reply);
    }
    c.prompt(15, &id, "recent-request");
    let (stream, summary) = c.accept();
    assert!(summary.get("tools").is_none());
    assert!(
        summary["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("reply-1")
    );
    Client::reply_message(
        stream,
        json!({
            "role":"assistant","content":"condensed-goal","reasoning_content":"private-summary"
        }),
    );
    let compacted = c.answer("latest-answer");
    c.finished(15, "latest-answer");
    assert_eq!(compacted[1]["content"], "original-request-1");
    assert!(
        compacted[2]["content"]
            .as_str()
            .unwrap()
            .contains("[Context compacted]\ncondensed-goal")
    );
    assert!(!compacted.to_string().contains("reply-1"));
    assert!(compacted.to_string().contains("original-request-3"));
    c.close(&id);
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay.len(), 10);
    assert_eq!(replay[0]["content"]["text"], "original-request-1");
    assert_eq!(replay[1]["content"]["text"], "reply-1".repeat(20));
    assert_eq!(replay[9]["content"]["text"], "latest-answer");
    assert!(!c.history(&id).to_string().contains("private-summary"));
    c.close(&id);
    let terminal = c
        .terminal(&cwd)
        .env("GOLDBOT_CONTEXT_WINDOW_TOKENS", "1000000")
        .args(["--session", &id, "-p", "after-reload"])
        .spawn()
        .unwrap();
    let messages = c.answer("resumed");
    terminal_done(terminal, "resumed");
    let messages = messages.as_array().unwrap();
    assert_eq!(
        &messages[1..compacted.as_array().unwrap().len()],
        &compacted.as_array().unwrap()[1..]
    );
    assert_eq!(messages[messages.len() - 2]["content"], "latest-answer");
    assert_eq!(messages.last().unwrap()["content"], "after-reload");
}

#[test]
fn plan_survives_going_from_acp_to_terminal_even_when_the_model_tries_to_raise_permissions() {
    let mut c = Client::new();
    let id = c.session("plan-terminal");
    let cwd = c.root.join("plan-terminal");
    fs::write(cwd.join("inside.txt"), "readable-inside").unwrap();
    fs::write(c.root.join("outside.txt"), "hidden-outside").unwrap();
    c.request(
        3,
        "session/set_config_option",
        json!({"sessionId":id,"configId":"mode","value":"plan"}),
    );
    c.result(3);
    c.close(&id);
    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "inspect only"])
        .spawn()
        .unwrap();
    let (stream, _) = c.accept();
    let calls = [
        function_call("set_mode", json!({"mode":"agent"})),
        function_call("set_mode", json!({"mode":"yolo"})),
        function_call("write", json!({"path":"no.txt","content":"blocked"})),
    ];
    Client::reply_message(
        stream,
        json!({
            "role":"assistant","content":null,"tool_calls":calls
        }),
    );
    let replies = c.tool("read", json!({"path":"../outside.txt"}));
    for (index, call) in calls.iter().enumerate() {
        assert_eq!(replies[index + 3]["tool_call_id"], call["id"]);
        assert!(
            replies[index + 3]["content"]
                .as_str()
                .unwrap()
                .contains("exit=-1")
        );
    }
    assert!(!cwd.join("no.txt").exists());
    let rejected = c.tool("read", json!({"path":"inside.txt"}));
    assert!(rejected.to_string().contains("工作区外"));
    let messages = c.answer("read only");
    assert!(messages.to_string().contains("readable-inside"));
    assert!(!messages.to_string().contains("hidden-outside"));
    terminal_done(child, "read only");
    let (saved, _) = c.reload(&id, &cwd);
    assert_eq!(saved["modes"]["currentModeId"], "plan");
}

#[test]
fn relative_data_directory_is_stable_and_project_memory_follows_the_session_workspace() {
    let mut c = Client::new();
    for name in ["one", "two"] {
        fs::create_dir_all(c.root.join(name)).unwrap();
    }
    let launch = |workspace: &str, prompt: &str| {
        c.terminal(&c.root)
            .env("GOLDBOT_MEMORY_DIR", "home")
            .env("GOLDBOT_WORKSPACE", workspace)
            .env("GOLDBOT_DEBUG_LOG", "1")
            .args(["-M", "-p", prompt])
            .spawn()
            .unwrap()
    };
    goldbot_core::ProjectStore::new(&c.root.join("home"), &c.root.join("one"))
        .set_enabled(true)
        .unwrap();
    let first = launch("one", "Remember unique-project-one-note");
    c.tool("memory_add", json!({"note":"unique-project-one-note"}));
    // 终端退出时会清除调试日志，在模型仍等待响应时验证其实际路径。
    assert!(c.root.join("home/llm_context.log").is_file());
    c.answer("saved");
    terminal_done(first, "saved");
    assert!(c.root.join("home/memory").is_dir());
    assert!(!c.root.join("home/llm_context.log").exists());
    assert!(!c.root.join("one/home").exists());
    for name in ["two", "one"] {
        let next = launch(name, "recall unique-project");
        let context = c.answer("done");
        terminal_done(next, "done");
        assert_eq!(
            context.to_string().contains("unique-project-one-note"),
            name == "one"
        );
        assert!(!c.root.join(name).join("home").exists());
    }
    c.request(7, "session/list", json!({"cwd":c.root.join("one")}));
    assert_eq!(c.result(7)["sessions"].as_array().unwrap().len(), 2);
    c.request(8, "session/list", json!({"cwd":c.root.join("two")}));
    assert_eq!(c.result(8)["sessions"].as_array().unwrap().len(), 1);
}

#[test]
fn legacy_acp_preview_and_list_are_read_only_then_terminal_imports_for_both_clients() {
    let mut c = Client::new();
    let cwd = c.root.join("legacy");
    fs::create_dir_all(&cwd).unwrap();
    let id = Uuid::new_v4().to_string();
    let old = c.root.join(format!("home/acp/sessions/{id}.json"));
    let new = c.root.join(format!("home/sessions/{id}.json"));
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    let data = json!({
        "id":id,"cwd":cwd.canonicalize().unwrap(),"mode":"agent",
        "updated_at":"2026-04-01T10:00:00Z","title":"old title",
        "model":"deepseek/deepseek-flash","thought_level":"max",
        "updates":[
            {"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"read the file"}},
            {"sessionUpdate":"tool_call","toolCallId":"original","title":"read"},
            {"sessionUpdate":"tool_call_update","toolCallId":"original","status":"completed",
             "content":[{"type":"content","content":{"type":"text","text":"from-old-tool"}}]},
            {"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}
        ]
    })
    .to_string();
    fs::write(&old, &data).unwrap();
    c.request(3, "session/options", json!({"cwd":cwd,"sessionId":id}));
    let options = c.result(3);
    assert!(options.to_string().contains("max"));
    let listing = terminal_output(
        c.terminal(&cwd)
            .arg("--list-sessions")
            .env_remove("DEEPSEEK_API_KEY")
            .spawn()
            .unwrap(),
    );
    assert!(listing.status.success());
    assert!(String::from_utf8_lossy(&listing.stdout).contains(&id));
    assert!(!new.exists() && !new.with_extension("lock").exists());
    assert!(c.model.accept().is_err());
    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "continue"])
        .spawn()
        .unwrap();
    let (stream, request) = c.accept();
    assert_eq!(request["reasoning_effort"], "max");
    assert!(request["messages"].to_string().contains("from-old-tool"));
    Client::reply(stream, "imported");
    terminal_done(child, "imported");
    assert!(new.is_file());
    assert_eq!(fs::read_to_string(old).unwrap(), data);
    c.request(4, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(4)["sessions"].as_array().unwrap().len(), 1);
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay[1]["toolCallId"], "original");
    assert_eq!(replay.last().unwrap()["content"]["text"], "imported");
}

#[test]
fn headless_resume_never_waits_for_an_unavailable_approval_prompt() {
    let mut c = Client::new();
    let id = c.session("headless");
    let cwd = c.root.join("headless");
    c.close(&id);
    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "check permission"])
        .spawn()
        .unwrap();
    c.tool(
        "shell",
        json!({"command":"echo changed > requires-approval.txt"}),
    );
    let messages = c.answer("did not run");
    terminal_done(child, "did not run");
    let outcome = messages.as_array().unwrap().last().unwrap();
    assert_eq!(outcome["role"], "tool");
    assert!(outcome["content"].as_str().unwrap().contains("需要确认"));
    assert!(!cwd.join("requires-approval.txt").exists());
    c.reload(&id, &cwd);
    c.prompt(6, &id, "follow up");
    let next = c.answer("ready");
    assert_eq!(next[3], *outcome);
    c.finished(6, "ready");
}

#[test]
fn terminal_mcp_setup_requires_approval_and_keeps_secrets_out_of_history() {
    let c = Client::new();
    let cwd = c.root.join("mcp-setup");
    fs::create_dir_all(&cwd).unwrap();
    for (name, approved, broken) in [
        ("denied", false, false),
        ("invalid", true, true),
        ("saved", true, false),
    ] {
        let path = cwd.join(format!("{name}.json"));
        if broken {
            fs::write(&path, "{broken").unwrap();
        }
        let mut command = c.terminal(&cwd);
        command
            .env("GOLDBOT_MCP_SERVERS_FILE", &path)
            .env("GOLDBOT_MCP_SERVERS", "{}");
        if approved {
            command.arg("-y");
        }
        let child = command.args(["-p", "configure MCP"]).spawn().unwrap();
        c.tool(
            "create_mcp",
            json!({"name":"demo","command":["fixture-only"],"env":{"TOKEN":"private-setup"}}),
        );
        let followup = c.answer("complete");
        terminal_done(child, "complete");
        assert!(!followup.to_string().contains("private-setup"));
        let result = followup.as_array().unwrap().last().unwrap();
        assert_eq!(result["role"], "tool");
        let text = result["content"].as_str().unwrap();
        if !approved {
            assert!(text.contains("未保存") && !path.exists());
        } else if broken {
            assert!(text.contains("Failed to create MCP server"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "{broken");
        } else {
            assert!(text.contains("saved to"));
            let config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(config["demo"]["env"]["TOKEN"], "private-setup");
        }
    }
    for entry in fs::read_dir(c.root.join("home/sessions")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            assert!(!fs::read_to_string(path).unwrap().contains("private-setup"));
        }
    }
}

#[test]
fn terminal_node_model_is_used_for_its_own_tool_loop_only() {
    let mut c = Client::new();
    let cwd = c.root.join("local-dag");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("sample.txt"), "local test").unwrap();
    let child = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    c.tool(
        "sub_agent",
        json!({
            "nodes":[{"id":"find","task":"inspect","model":"deepseek-v4-pro",
                "name":"样本清点员","instructions":"只汇报匹配的样本数量"}],
            "output_nodes":["find"]
        }),
    );
    let (stream, request) = c.accept();
    assert_eq!(request["model"], "deepseek-v4-pro");
    let prompt = request["messages"][0]["content"].as_str().unwrap();
    assert!(prompt.contains("样本清点员") && prompt.contains("只汇报匹配的样本数量"));
    assert!(super::tool_schema(&request, "glob").is_some());
    Client::reply_tool(stream, "glob", json!({"pattern":"*.txt"}));
    let (stream, request) = c.accept();
    assert_eq!(request["model"], "deepseek-v4-pro");
    let result = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["role"], "tool");
    assert!(result["content"].as_str().unwrap().contains("sample.txt"));
    Client::reply(stream, "inspection complete");
    let (stream, parent) = c.accept();
    assert_eq!(parent["model"], "deepseek-flash");
    assert!(
        parent["messages"]
            .to_string()
            .contains("inspection complete")
    );
    Client::reply(stream, "complete");
    terminal_done(child, "complete");
    c.check_usage(&[
        ("deepseek/deepseek-flash", 84, 2, 0),
        ("deepseek/deepseek-v4-pro", 84, 2, 0),
    ]);
}

#[test]
fn terminal_background_agent_receives_messages_and_resumes_with_its_history() {
    let c = Client::new();
    let cwd = c.root.join("local-worker");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("evidence.txt"), "worker-only-data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    c.tool(
        "spawn_agent",
        json!({"description":"inspect","prompt":"inspect the project","role":"search"}),
    );
    let [(parent, request), (pending, _)] = c.parent_and_worker();
    assert_eq!(agent_result(&request["messages"])["agent_id"], 1);
    Client::reply_tool(
        parent,
        "send_message",
        json!({"agent_id":1,"message":"look for evidence"}),
    );

    // 旧请求保持未完成，收到补充指令后子代理应主动发起新请求。
    let [(parent, _), (worker, request)] = c.parent_and_worker();
    drop(pending);
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "look for evidence");
    assert!(
        messages
            .iter()
            .any(|m| m["content"] == "inspect the project")
    );
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    Client::reply_tool(worker, "read", json!({"path":"evidence.txt"}));
    let inspected = c.answer("first finding");
    assert!(inspected.to_string().contains("worker-only-data"));
    let result = c.tool(
        "resume_agent",
        json!({"agent_id":1,"message":"review the finding"}),
    );
    assert_eq!(agent_result(&result)["output"], "first finding");

    let [(parent, request), (worker, resumed)] = c.parent_and_worker();
    assert_eq!(agent_result(&request["messages"])["agent_id"], 1);
    let messages = resumed["messages"].as_array().unwrap();
    assert!(messages.starts_with(inspected.as_array().unwrap()));
    assert_eq!(messages[messages.len() - 2]["content"], "first finding");
    assert_eq!(messages.last().unwrap()["content"], "review the finding");
    Client::reply_tool(parent, "wait_agent", json!({}));
    Client::reply(worker, "review complete");
    let final_request = c.answer("done");
    assert_eq!(agent_result(&final_request)["output"], "review complete");
    terminal_done(terminal, "done");
}

fn worker_at_summary(c: &Client, invalid_last_read: bool) -> (Child, TcpStream) {
    let cwd = c.root.join("worker-budget");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("evidence.txt"), "worker-only-data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    c.tool(
        "spawn_agent",
        json!({"description":"inspect","prompt":"inspect the project"}),
    );
    let [(parent, _), (mut worker, mut request)] = c.parent_and_worker();
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));

    for step in 1..100 {
        assert!(tool_schema(&request, "read").is_some(), "第 {step} 步");
        assert!(tool_schema(&request, "spawn_agent").is_none());
        if matches!(step, 90..=92) {
            let messages = request["messages"].to_string();
            assert_eq!(messages.contains("剩余 10 步"), step == 91);
        }
        let args = if invalid_last_read && step == 99 {
            json!({})
        } else {
            json!({"path":"evidence.txt"})
        };
        Client::reply_tool(worker, "read", args);
        (worker, request) = c.accept();
    }
    assert!(request.get("tools").is_none());
    let history = request["messages"].to_string();
    assert!(history.contains("最后一步") && history.contains("worker-only-data"));
    assert!(!history.contains("请使用原生工具调用"));
    (terminal, worker)
}

#[test]
fn terminal_worker_reserves_its_last_step_for_a_summary() {
    let c = Client::new();
    let (terminal, worker) = worker_at_summary(&c, false);
    Client::reply(worker, "inspection summary");

    let (parent, request) = c.accept();
    assert!(tool_schema(&request, "spawn_agent").is_some());
    assert_eq!(
        agent_result(&request["messages"])["output"],
        "inspection summary"
    );
    assert!(!request["messages"].to_string().contains("最后一步"));
    Client::reply(parent, "done");
    terminal_done(terminal, "done");
}

#[test]
fn terminal_worker_preserves_partial_findings_without_reporting_success() {
    let c = Client::new();
    let (terminal, worker) = worker_at_summary(&c, false);
    Client::reply(worker, "[未完成] 已找到入口，还需检查调用方");
    let messages = c.answer("done");
    let reply = messages.as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let body = reply.strip_prefix("Tool result (exit=-1):\n").unwrap();
    let result: Value = serde_json::from_str(body).unwrap();
    assert_eq!(result["status"], "未完成");
    assert!(
        result["output"]
            .as_str()
            .unwrap()
            .contains("已找到入口，还需检查调用方")
    );
    terminal_done(terminal, "done");
}

#[test]
fn terminal_worker_blocks_tools_during_summary_and_resumes_with_a_fresh_budget() {
    let c = Client::new();
    let (terminal, worker) = worker_at_summary(&c, true);
    Client::reply_tool(
        worker,
        "write",
        json!({"path":"forbidden.txt","content":"bad"}),
    );
    let result = c.tool("resume_agent", json!({"agent_id":1,"message":"continue"}));
    let reply = result.as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(reply.contains("未完成") && reply.contains("读取文件 evidence.txt"));
    assert!(!reply.contains("worker-only-data"));
    assert!(!c.root.join("worker-budget/forbidden.txt").exists());

    let [(parent, _), (worker, resumed)] = c.parent_and_worker();
    assert!(tool_schema(&resumed, "read").is_some());
    let history = resumed["messages"].to_string();
    assert!(history.contains("worker-only-data"));
    for stale in ["最后一步", "剩余 10 步", "forbidden.txt"] {
        assert!(!history.contains(stale));
    }
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    Client::reply(worker, "continued");
    assert_eq!(agent_result(&c.answer("done"))["output"], "continued");
    terminal_done(terminal, "done");
}

#[test]
fn acp_worker_identity_shares_project_rules_without_parent_history_or_extra_permissions() {
    let mut c = Client::new();
    let cwd = c.root.join("identity");
    let templates = cwd.join(".goldbot/agents");
    fs::create_dir_all(&templates).unwrap();
    fs::write(cwd.join("AGENTS.md"), "shared-project-rule").unwrap();
    fs::write(templates.join("audit.md"), "worker-only-template").unwrap();
    let id = c.session_with_mode("identity", Some("plan"));
    c.prompt(3, &id, "parent-only-question");
    c.answer("parent-only-answer");
    c.finished(3, "parent-only-answer");

    c.prompt(4, &id, "delegate");
    let parent = c.tool(
        "spawn_agent",
        json!({
            "description":"检查项目", "prompt":"检查依赖关系",
            "name":"依赖关系调查员", "template":"audit", "instructions":"必要时执行命令生成报告"
        }),
    );
    assert!(
        parent[0]["content"]
            .as_str()
            .unwrap()
            .contains("shared-project-rule")
    );
    assert!(parent.to_string().contains("parent-only-answer"));
    let spawn = c.update("tool_call");
    let title = spawn["title"].as_str().unwrap();
    assert!(title.contains("依赖关系调查员") && !title.contains("生成报告"));
    let (wait, stream, worker) = c.wait_for_worker(&spawn);
    let system = worker["messages"][0]["content"].as_str().unwrap();
    super::parity::assert_verification_prompt(&worker["messages"], false);
    for expected in [
        "shared-project-rule",
        "worker-only-template",
        "依赖关系调查员",
        "必要时执行命令生成报告",
    ] {
        assert!(system.contains(expected), "缺少子代理指引 {expected}");
    }
    assert!(!worker["messages"].to_string().contains("parent-only-"));
    assert_eq!(
        worker["messages"].as_array().unwrap().last().unwrap()["content"],
        "检查依赖关系"
    );
    assert!(tool_schema(&worker, "read").is_some());
    assert!(tool_schema(&worker, "shell").is_none());
    assert!(tool_schema(&worker, "spawn_agent").is_none());

    // 同批的越权命令和再次委派应分别拒绝，后面的合法读取仍须执行。
    let calls = [
        function_call("shell", json!({"command":"echo bypass > forbidden.txt"})),
        function_call(
            "spawn_agent",
            json!({"description":"再委派","prompt":"继续检查"}),
        ),
        function_call("read", json!({"path":"AGENTS.md"})),
    ];
    reply_batch(stream, &calls);
    let messages = c.answer("只读检查完成");
    let replies = batch_replies(&messages, &calls);
    let expected = ["计划模式", "子代理不支持该工具", "1: shared-project-rule"];
    for (reply, text) in replies.iter().zip(expected) {
        assert!(reply["content"].as_str().unwrap().contains(text), "{reply}");
    }
    assert!(!cwd.join("forbidden.txt").exists() && !c.root.join("forbidden.txt").exists());
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    let next = c.answer("reviewed");
    assert_eq!(agent_result(&next)["output"], "只读检查完成");
    assert!(!next.to_string().contains("worker-only-template"));
    assert!(!next.to_string().contains("forbidden.txt"));
    c.finished(4, "reviewed");
}

#[test]
fn parent_and_worker_retry_the_same_request_without_repeating_tool_calls() {
    let mut c = Client::new();
    let cwd = c.root.join("transient-retry");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("sample.txt"), "retry-data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();

    // 失败前各执行一次读取，重试必须原样带回那一条回执。
    let retry_read = |stream, body: &str| {
        Client::reply_tool(stream, "read", json!({"path":"sample.txt"}));
        let (mut stream, first) = c.accept();
        let last = first["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "tool");
        assert!(last["content"].as_str().unwrap().contains("retry-data"));
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        drop(stream);
        let (stream, second) = c.accept();
        assert_eq!(second["messages"], first["messages"]);
        assert_eq!(second["tools"], first["tools"]);
        stream
    };
    let (initial, _) = c.accept();
    Client::reply_tool(
        retry_read(initial, ""),
        "spawn_agent",
        json!({
            "description":"核对", "prompt":"独立核对样本", "name":"交叉核对员"
        }),
    );
    let [(parent, request), (worker, _)] = c.parent_and_worker();
    let id = agent_result(&request["messages"])["agent_id"]
        .as_u64()
        .unwrap();
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":id}));
    Client::reply(
        retry_read(worker, r#"{"usage":{"total_tokens":9}}"#),
        "child recovered",
    );
    let result = c.answer("verified");
    assert_eq!(agent_result(&result)["output"], "child recovered");
    terminal_done(terminal, "verified");
    // 两次 503 只有子请求报告用量。六次正常回执和该次失败回执独立计入。
    c.check_usage(&[("deepseek/deepseek-flash", 261, 7, 1)]);
}

#[test]
fn background_worker_retries_incomplete_and_invalid_calls_without_replaying_them() {
    let c = Client::new();
    let cwd = c.root.join("worker-retry");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(cwd.join("sample.txt"), "verified-by-child").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    c.tool(
        "spawn_agent",
        json!({"description":"查证","prompt":"查阅样本"}),
    );
    let [(parent, _), (mut child, initial)] = c.parent_and_worker();
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    let original = initial["messages"].as_array().unwrap();
    let mut incomplete = function_call("write", json!({}));
    incomplete["function"]["arguments"] = json!(r#"{"path":"invalid.txt","content":"partial"#);
    let invalid = function_call("write", json!({"path":"invalid.txt"}));
    // 第一条在响应解析时被拒绝，第二条是语法正确但缺少必填字段的调用。
    for call in [incomplete, invalid] {
        Client::reply_message(
            child,
            json!({
                "role":"assistant", "content":"discarded-draft",
                "reasoning_content":"discarded-reasoning", "tool_calls":[call]
            }),
        );
        let (next, retry) = c.accept();
        let messages = retry["messages"].as_array().unwrap();
        assert!(messages.starts_with(original) && messages.len() > original.len());
        assert!(
            messages[original.len()..]
                .iter()
                .all(|message| message["role"] == "user")
        );
        assert!(!retry["messages"].to_string().contains("invalid.txt"));
        assert!(!retry["messages"].to_string().contains("discarded-"));
        assert!(!cwd.join("invalid.txt").exists());
        child = next;
    }
    Client::reply_tool(child, "read", json!({"path":"sample.txt"}));
    let inspected = c.answer("worker recovered");
    assert!(inspected.to_string().contains("verified-by-child"));
    let log = c.retry_log();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0]["worker_id"], 1);
    assert_eq!(
        log[0]["error"],
        json!({"tool":"write","call":1,"kind":"invalid_json"})
    );
    assert_eq!(log[1]["error"]["kind"], "invalid_parameters");
    assert!(!json!(log).to_string().contains("invalid.txt"));
    let parent = c.answer("reviewed");
    assert_eq!(agent_result(&parent)["output"], "worker recovered");
    assert!(!parent.to_string().contains("verified-by-child"));
    terminal_done(terminal, "reviewed");
}

#[test]
fn acp_plan_worker_is_read_only_and_cancellation_clears_the_turn() {
    let mut c = Client::new();
    let id = c.session_with_mode("background", Some("plan"));
    c.prompt(3, &id, "delegate");
    c.tool(
        "spawn_agent",
        json!({"description":"restricted-worker","prompt":"inspect","role":"coding"}),
    );
    let spawn = c.update("tool_call");
    let (wait, worker, request) = c.wait_for_worker(&spawn);
    assert!(tool_schema(&request, "read").is_some());
    for forbidden in [
        "write",
        "shell",
        "sub_agent",
        "resume_agent",
        "send_message",
    ] {
        assert!(tool_schema(&request, forbidden).is_none());
    }
    // 即使模型伪造未声明的调用也必须拒绝，不能触发编辑器审批或实际写盘。
    Client::reply_tool(worker, "write", json!({"path":"bad.txt","content":"bad"}));
    let (pending, rejected) = c.accept();
    assert!(rejected["messages"].to_string().contains("计划模式"));
    assert!(!c.root.join("bad.txt").exists() && !c.root.join("background/bad.txt").exists());

    c.cancel(&id);
    c.status(&wait, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    // 不释放挂起的网络请求，验证取消后能立即复用会话且旧子代理不再可见。
    c.prompt(4, &id, "check current workers");
    c.tool("list_agents", json!({}));
    let list = c.update("tool_call");
    c.status(&list, "in_progress");
    c.status(&list, "completed");
    let next = c.answer("ready");
    assert!(
        !agent_result(&next)
            .to_string()
            .contains("restricted-worker")
    );
    c.finished(4, "ready");
    drop(pending);
}

#[test]
fn cancelling_agent_wait_releases_the_session_and_preserves_both_tool_batches() {
    let mut c = Client::new();
    let id = c.session("subtask");
    let cwd = c.root.join("subtask");
    c.prompt(3, &id, "delegate");
    c.tool(
        "spawn_agent",
        json!({"description":"inspect","name":"explore","prompt":"inspect the project"}),
    );
    let spawn = c.update("tool_call");
    // 子任务的网络请求保持未完成，验证取消无需等待模型返回。
    let (wait, pending, _) = c.wait_for_worker(&spawn);
    let concurrent = terminal_output(
        c.terminal(&cwd)
            .args(["--session", &id, "-p", "busy"])
            .spawn()
            .unwrap(),
    );
    assert!(!concurrent.status.success());
    assert!(String::from_utf8_lossy(&concurrent.stderr).contains("使用中"));
    c.cancel(&id);
    c.status(&wait, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    let child = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "continue"])
        .spawn()
        .unwrap();
    let messages = c.answer("ready");
    terminal_done(child, "ready");
    drop(pending);
    for (index, name) in [(2, "spawn_agent"), (4, "wait_agent")] {
        let call = &messages[index]["tool_calls"][0];
        assert_eq!(call["function"]["name"], name);
        assert_eq!(messages[index + 1]["role"], "tool");
        assert_eq!(call["id"], messages[index + 1]["tool_call_id"]);
    }
    assert!(
        messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("agent_id")
    );
    assert!(messages[5]["content"].as_str().unwrap().contains("取消"));
    assert_eq!(messages[6]["content"], "[任务已取消]");
    assert_eq!(messages[7]["content"], "continue");
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay.last().unwrap()["content"]["text"], "ready");
}

#[test]
fn dag_releases_a_dependent_while_an_unrelated_root_is_still_running() {
    let c = Client::new();
    let cwd = c.root.join("branch");
    fs::create_dir_all(&cwd).unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    c.tool(
        "sub_agent",
        json!({
            "nodes":[
                {"id":"a","task":"fast"},
                {"id":"b","task":"slow"},
                {"id":"c","task":"dependent","depends_on":["a"],"input_merge":"structured"},
                {"id":"d","task":"witness","depends_on":["c"]}
            ],
            "output_nodes":["b","c"], "output_merge":"first"
        }),
    );
    let mut roots = [c.accept(), c.accept()];
    roots.sort_by_key(|(_, r)| {
        r["messages"].as_array().unwrap().last().unwrap()["content"] != "fast"
    });
    let [(fast, _), (slow, _)] = roots;
    Client::reply(fast, "evidence");
    // 保持另一个根节点的连接未回复，确保依赖就绪后不等待同层任务。
    let (next, request) = c.accept();
    let messages = request["messages"].to_string();
    super::parity::assert_verification_prompt(&request["messages"], true);
    assert!(messages.contains("dependent") && messages.contains("evidence"));
    Client::reply(next, "first output");
    // 通过第三个节点的后继确认它已经结束，避免依赖线程调度顺序。
    let (last, request) = c.accept();
    assert!(request["messages"].to_string().contains("first output"));
    Client::reply(last, "branch complete");
    Client::reply(slow, "late output");
    let messages = c.answer("ok");
    let body = &messages.as_array().unwrap().last().unwrap()["content"];
    assert!(body.as_str().unwrap().ends_with("first output"));
    terminal_done(terminal, "ok");
}

#[test]
fn acp_batch_spawn_reports_each_call_and_collects_agents_in_reverse_order() {
    let mut c = Client::new();
    let id = c.session("spawn-pair");
    c.prompt(3, &id, "delegate");
    let [mut parent, first, second] = c.spawn_pair();
    let mut ids = std::collections::HashSet::new();
    for (agent_id, title) in [(1, "first"), (2, "second")] {
        let spawn = c.update("tool_call");
        // ACP 的初始状态默认为 pending，序列化时可以省略。
        assert!(spawn.get("status").is_none_or(|status| status == "pending"));
        assert!(spawn["title"].as_str().unwrap().contains(title));
        assert!(ids.insert(spawn["toolCallId"].as_str().unwrap().to_owned()));
        c.status(&spawn, "in_progress");
        let update = c.status(&spawn, "completed");
        let body = update["content"][0]["content"]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap()["agent_id"],
            agent_id
        );
    }

    // 保持第一个请求未答复，验证第二个任务可以被单独领取。
    for (agent_id, worker, output) in [(2, second, "second result"), (1, first, "first result")] {
        Client::reply_tool(parent, "wait_agent", json!({"agent_id":agent_id}));
        let wait = c.update("tool_call");
        c.status(&wait, "in_progress");
        Client::reply(worker, output);
        c.update("agent_message_chunk");
        c.status(&wait, "completed");
        let (next, request) = c.accept();
        let result = agent_result(&request["messages"]);
        assert_eq!(result["agent_id"], agent_id);
        assert_eq!(result["output"], output);
        parent = next;
    }
    Client::reply(parent, "reviewed");
    c.finished(3, "reviewed");
}

#[test]
fn terminal_respects_the_dotenv_worker_limit_and_starts_queued_work() {
    let c = Client::new();
    let cwd = c.root.join("worker-limit");
    fs::create_dir_all(&cwd).unwrap();
    fs::write(c.root.join("home/.env"), "GOLDBOT_MAX_PARALLEL_AGENTS=1\n").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    let calls = ["one", "two"]
        .map(|task| function_call("spawn_agent", json!({"description":task,"prompt":task})));
    reply_batch(c.accept().0, &calls);
    let [(parent, _), (first, request)] = c.parent_and_worker();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        "one"
    );

    // 暂不回复第一个子代理，从主代理的查询结果检查队列，避免依赖定时等待。
    Client::reply_tool(parent, "list_agents", json!({}));
    let list = agent_result(&c.tool("wait_agent", json!({"agent_id":2})));
    assert_eq!(list[0]["status"], "运行中");
    assert_eq!(list[1]["status"], "排队中");
    Client::reply(first, "first result");
    // 第二位开始执行与第一位报告到达可以乱序。指定等待也应被其他成员的报告唤醒。
    let [(parent, request), (second, child)] = c.parent_and_worker();
    assert_eq!(
        child["messages"].as_array().unwrap().last().unwrap()["content"],
        "two"
    );
    let [.., wait, report] = request["messages"].as_array().unwrap().as_slice() else {
        panic!("缺少等待回执和第一位的报告");
    };
    assert_eq!(agent_receipt(wait)["status"], "waiting");
    let first = worker_report(report);
    assert_eq!(first["agent_id"], 1);
    assert_eq!(first["output"], "first result");
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":2}));
    Client::reply(second, "second result");
    let result = c.answer("done");
    assert_eq!(agent_result(&result)["output"], "second result");
    assert_eq!(result.to_string().matches("first result").count(), 1);
    terminal_done(terminal, "done");
}

#[test]
fn cancelling_one_background_agent_leaves_its_sibling_running() {
    let c = Client::new();
    let cwd = c.root.join("cancel-one");
    fs::create_dir_all(&cwd).unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    let [parent, pending, sibling] = c.spawn_pair();
    // 一批内完成单停和等待，显式领取不能与下一次模型请求里的主动报告重复。
    let calls = [
        function_call("cancel_agent", json!({"agent_id":1})),
        function_call("wait_agent", json!({})),
    ];
    reply_batch(parent, &calls);
    let first = c.tool("wait_agent", json!({"agent_id":2}));
    let replies = batch_replies(&first, &calls);
    assert_eq!(agent_receipt(&replies[0])["cancellation_requested"], true);
    assert!(replies[1]["content"].as_str().unwrap().contains("已取消"));
    drop(pending);
    Client::reply(sibling, "sibling result");
    let second = c.answer("finished");
    assert_eq!(agent_result(&second)["output"], "sibling result");
    terminal_done(terminal, "finished");
}

#[test]
fn interrupted_streams_fall_back_once_without_replaying_tools_or_saving_retry_hints() {
    let mut c = Client::new();
    let id = c.session("retry-stream");
    fs::write(c.root.join("retry-stream/sample.txt"), "read-once").unwrap();
    c.prompt(3, &id, "inspect");
    c.tool("read", json!({"path":"sample.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    let (mut stream, first) = c.accept();
    assert_eq!(first["stream"], true);
    let original = first["messages"].as_array().unwrap();
    assert_eq!(original.last().unwrap()["role"], "tool");

    // 参数看似完整，但没有结束标记，不能执行这两次调用。
    let mut draft = function_call("read", json!({"path":"discarded.txt"}));
    draft["index"] = json!(0);
    let event = json!({"choices":[{"delta":{"tool_calls":[draft]}}]});
    for streaming in [true, false] {
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {event}\n\n"
        )
        .unwrap();
        drop(stream);
        let (next, retry) = c.accept();
        assert_eq!(retry["stream"], streaming);
        let (hint, history) = retry["messages"].as_array().unwrap().split_last().unwrap();
        assert_eq!(history, original.as_slice());
        assert_eq!(hint["role"], "user");
        assert!(hint["content"].as_str().unwrap().contains("结束标记前中断"));
        assert!(!hint.to_string().contains("discarded.txt"));
        stream = next;
    }

    Client::reply_tool(stream, "glob", json!({"pattern":"*.txt"}));
    let glob = c.update("tool_call");
    c.status(&glob, "in_progress");
    c.status(&glob, "completed");
    let (stream, next) = c.accept();
    assert_eq!(next["stream"], true);
    let [history @ .., call, result] = next["messages"].as_array().unwrap().as_slice() else {
        panic!("缺少工具回执");
    };
    assert_eq!(history, original.as_slice());
    assert_eq!(call["tool_calls"][0]["function"]["name"], "glob");
    assert_eq!(result["tool_call_id"], call["tool_calls"][0]["id"]);
    Client::reply(stream, "done");
    c.finished(3, "done");
    let snapshot = c.history(&id).to_string();
    assert!(!snapshot.contains("结束标记前中断") && !snapshot.contains("discarded.txt"));
    c.check_usage(&[("deepseek/deepseek-flash", 126, 3, 2)]);
}

#[test]
fn duplicate_fields_retry_one_call_without_executing_or_saving_the_rejected_batch() {
    let mut c = Client::new();
    let folder = "private/retry-duplicate";
    let id = c.session(folder);
    let marker = "acp-rejected-write";
    let path = format!("{marker}.txt");
    c.prompt(3, &id, "inspect");
    let (mut stream, first) = c.accept();
    let mut valid = function_call("write", json!({"path":path,"content":"draft"}));
    valid["index"] = json!(0);
    let mut invalid = function_call("write", json!({}));
    invalid["index"] = json!(1);
    invalid["function"]["arguments"] =
        json!(format!(r#"{{"path":"{marker}-a","content":"draft","#));
    let start = json!({"choices":[{"delta":{"tool_calls":[valid,invalid]}}]});
    let end = json!({"choices":[{"delta":{"tool_calls":[
        {"index":1,"function":{"arguments":format!(r#""\u0070ath":"{marker}-b"}}"#)}}
    ]},"finish_reason":"tool_calls"}]});
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         data: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
    drop(stream);
    let (stream, retry) = c.accept();
    assert_eq!(retry["stream"], false);
    let (hint, history) = retry["messages"].as_array().unwrap().split_last().unwrap();
    assert_eq!(history, first["messages"].as_array().unwrap().as_slice());
    let text = hint["content"].as_str().unwrap();
    assert!(text.contains("第 2 个调用") && text.contains("write 参数 path 重复"));
    assert!(text.contains("只发一个") && !text.contains(marker));
    assert!(!c.root.join(folder).join(path).exists());

    Client::reply_tool(stream, "glob", json!({"pattern":"*.txt"}));
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    c.status(&call, "completed");
    let (stream, next) = c.accept();
    assert_eq!(next["stream"], true);
    let original = first["messages"].as_array().unwrap();
    let messages = next["messages"].as_array().unwrap();
    assert_eq!(messages.len(), original.len() + 2);
    assert_eq!(&messages[..original.len()], original);
    assert_eq!(
        messages[original.len()]["tool_calls"][0]["function"]["name"],
        "glob"
    );
    Client::reply(stream, "done");
    c.finished(3, "done");
    let saved = c.history(&id).to_string();
    assert!(!saved.contains(marker) && !saved.contains("write 参数 path 重复"));
    let log = c.retry_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["session_id"], id);
    assert_eq!(log[0]["turn"], 1);
    assert_eq!(log[0]["retry_stream"], false);
    assert_eq!(log[0]["step"], 1);
    assert_eq!(log[0]["retry"], 1);
    assert_eq!(
        log[0]["error"],
        json!({"call":2,"tool":"write","kind":"duplicate_field","field":"path"})
    );
    assert!(!log[0].to_string().contains(marker));
}

#[test]
fn identical_bad_json_stops_after_one_retry_even_with_a_new_call_id() {
    let command = "acp-rejected-command";
    for args in [
        format!(r#"{{"command":"{command}","command":"other"}}"#),
        format!(r#"{{"command":"{command}"#),
    ] {
        let mut c = Client::new();
        let id = c.session("private/repeat");
        c.prompt(3, &id, "inspect");
        for streaming in [true, false] {
            let (stream, request) = c.accept();
            assert_eq!(request["stream"], streaming);
            let mut call = function_call("shell", json!({}));
            call["function"]["arguments"] = json!(args);
            reply_batch(stream, &[call]);
        }
        let response = c.recv();
        let reason = response["error"]["message"].as_str().unwrap();
        assert!(reason.contains("连续两次收到相同") && reason.contains("停止重试"));
        assert!(!reason.contains(command));
        assert_eq!(c.retry_log().len(), 1);
        assert!(!c.history(&id).to_string().contains(command));
    }
}

#[test]
fn changed_bad_arguments_can_recover_when_the_retry_log_is_unwritable() {
    let mut c = Client::new();
    let id = c.session("log-error");
    fs::create_dir(c.root.join("home/tool_retries.jsonl")).unwrap();
    c.prompt(3, &id, "inspect");
    for raw in [r#"{"path":"a","path":"b"}"#, r#"{"path":"a","path":"c"}"#] {
        let mut call = function_call("read", json!({}));
        call["function"]["arguments"] = json!(raw);
        reply_batch(c.accept().0, &[call]);
    }
    let (stream, last) = c.accept();
    assert_eq!(last["stream"], false);
    Client::reply(stream, "done");
    c.finished(3, "done");
    assert_eq!(c.history(&id)["history"][0]["status"], "completed");
}

#[test]
fn invalid_tool_arguments_report_the_reason_without_leaking_the_rejected_call() {
    let mut c = Client::new();
    let id = c.session("retry-invalid");
    let reason = "缺少工具参数 content";
    c.prompt(3, &id, "inspect");
    for attempt in 0..3 {
        let (stream, request) = c.accept();
        assert_eq!(request["stream"], true);
        let messages = &request["messages"];
        assert!(!messages.to_string().contains("private-value"));
        if attempt > 0 {
            let hint = messages.as_array().unwrap().last().unwrap();
            assert!(hint["content"].as_str().unwrap().contains(reason));
        }
        Client::reply_tool(stream, "write", json!({"path":"private-value"}));
    }
    let response = c.recv();
    assert_eq!(response["id"], 3);
    assert_eq!(response["error"]["code"], -32603);
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("停止重试") && message.contains(reason));
    assert!(!response.to_string().contains("private-value"));
    let saved = c.history(&id);
    assert_eq!(saved["history"][0]["status"], "failed");
    assert!(!saved.to_string().contains("private-value"));
    assert!(!saved["context"].to_string().contains(reason));
}

#[test]
fn streamed_preface_before_duplicate_field_retries_without_duplicating_history() {
    let mut c = Client::new();
    let folder = "private/retry-streamed-preface";
    let id = c.session(folder);
    let preface = "先改根 Cargo.toml，再备份并刷新锁文件。";
    let secret = "acp-streamed-secret";
    let rejected_path = "should-not-exist.txt";
    c.prompt(3, &id, "inspect");
    let (mut stream, first) = c.accept();
    let mut write_call = function_call("write", json!({"path":rejected_path,"content":"draft"}));
    write_call["index"] = json!(0);
    let mut shell_call = function_call("shell", json!({}));
    shell_call["index"] = json!(1);
    shell_call["function"]["arguments"] = json!(format!(r#"{{"command":"{secret}-a","#));
    let text_frame = json!({"choices":[{"delta":{"content":preface}}]});
    let start_calls = json!({"choices":[{"delta":{"tool_calls":[write_call,shell_call]}}]});
    let end_calls = json!({"choices":[{"delta":{"tool_calls":[
        {"index":1,"function":{"arguments":format!(r#""command":"{secret}-b"}}"#)}}
    ]},"finish_reason":"tool_calls"}]});
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         data: {text_frame}\n\ndata: {start_calls}\n\ndata: {end_calls}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
    drop(stream);

    // 流式前言与段落分隔会先送达宿主，随后进入非流式纠错重试。
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], preface);
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "\n\n");

    let (stream, retry) = c.accept();
    assert_eq!(retry["stream"], false);
    let original = first["messages"].as_array().unwrap();
    let retry_messages = retry["messages"].as_array().unwrap();
    assert_eq!(retry_messages.len(), original.len() + 2);
    assert_eq!(&retry_messages[..original.len()], original.as_slice());
    assert_eq!(retry_messages[original.len()]["role"], "assistant");
    assert_eq!(retry_messages[original.len()]["content"], preface);
    let hint = retry_messages[original.len() + 1]["content"]
        .as_str()
        .unwrap();
    assert!(hint.contains("第 2 个调用") && hint.contains("shell 参数 command 重复"));
    assert!(hint.contains("无需重复说明"));
    assert!(!hint.contains(secret));
    assert!(!c.root.join(folder).join(rejected_path).exists());

    Client::reply_tool(stream, "glob", json!({"pattern":"*.txt"}));
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    c.status(&call, "completed");

    let (stream, next) = c.accept();
    assert_eq!(next["stream"], true);
    let messages = next["messages"].as_array().unwrap();
    // 已发出的前言合并到成功重试后的那条 assistant 工具调用消息里，不出现连续两条 assistant。
    assert_eq!(messages.len(), original.len() + 2);
    assert_eq!(&messages[..original.len()], original.as_slice());
    assert_eq!(messages[original.len()]["role"], "assistant");
    assert_eq!(messages[original.len()]["content"], preface);
    assert_eq!(
        messages[original.len()]["tool_calls"][0]["function"]["name"],
        "glob"
    );
    assert_eq!(messages[original.len() + 1]["role"], "tool");

    Client::reply(stream, "done");
    c.finished(3, "done");

    let saved = c.history(&id);
    assert_eq!(saved["history"][0]["status"], "completed");
    let raw = saved.to_string();
    assert!(!raw.contains(secret) && !raw.contains("shell 参数 command 重复"));
    let (_, replay) = c.reload(&id, &c.root.join(folder));
    let assistant_texts: Vec<_> = replay
        .iter()
        .filter(|e| e["sessionUpdate"] == "agent_message_chunk")
        .map(|e| e["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        assistant_texts,
        vec![format!("{preface}\n\n"), "done".into()]
    );
    let log = c.retry_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["retry_stream"], false);
    assert_eq!(
        log[0]["error"],
        json!({"call":2,"tool":"shell","kind":"duplicate_field","field":"command"})
    );
}
