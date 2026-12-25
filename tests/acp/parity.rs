//! 共同的模型输入、工具回执和轮次终态必须一致。工作区授权取决于当前宿主。

use std::{fs, path::Path};

use serde_json::json;

use super::{
    Client, function_call,
    session::{batch_replies, reply_batch, terminal_done, terminal_output},
    tool_schema,
};

fn only_session(c: &mut Client, cwd: &Path) -> String {
    c.request(50, "session/list", json!({"cwd":cwd}));
    let listed = c.result(50);
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    sessions[0]["sessionId"].as_str().unwrap().to_owned()
}

#[test]
fn terminal_and_acp_share_the_same_read_and_final_answer() {
    let mut c = Client::configured(None, &[("DEEPSEEK_EFFORT", "low")]);
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    // 带行号的 "1: " 与正文前缀合计 11,999 字节，截断点落在汉字中间。
    let prefix = "x".repeat(11_996);
    let line = format!("{prefix}界shared-data");
    fs::write(cwd.join("item.txt"), &line).unwrap();
    fs::write(cwd.join("AGENTS.md"), "shared-rule").unwrap();
    let call = function_call("read", json!({"path":"item.txt"}));
    let response = json!({"role":"assistant","content":null,"tool_calls":[call]});

    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let (stream, local) = c.accept();
    Client::reply_message(stream, response.clone());
    let local_messages = c.answer("done");
    terminal_done(terminal, "done");
    let local_id = only_session(&mut c, &cwd);

    let id = c.session("work");
    c.prompt(3, &id, "inspect");
    let (stream, client) = c.accept();
    Client::reply_message(stream, response);
    let started = c.update("tool_call");
    c.status(&started, "in_progress");
    let live = c.status(&started, "completed");
    let client_messages = c.answer("done");
    c.finished(3, "done");

    for request in [&local, &client] {
        assert_eq!(request["model"], "deepseek-flash");
        assert_eq!(request["reasoning_effort"], "low");
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("shared-rule")
        );
        assert_eq!(messages[1], json!({"role":"user","content":"inspect"}));
    }
    for name in ["read", "write", "update", "glob", "search", "shell"] {
        assert!(tool_schema(&local, name).is_some());
        assert_eq!(tool_schema(&local, name), tool_schema(&client, name));
    }
    for name in ["set_mode", "create_mcp"] {
        assert!(tool_schema(&local, name).is_some());
        assert!(tool_schema(&client, name).is_none());
    }
    // 两次模型响应使用同一个调用 ID，避免为比较回执而忽略调用配对。
    let local = &local_messages.as_array().unwrap()[1..];
    assert_eq!(local, &client_messages.as_array().unwrap()[1..]);
    let [_, request, receipt] = local else {
        panic!("预期用户消息、工具调用和工具结果");
    };
    assert_eq!(request["tool_calls"], json!([call]));
    assert_eq!(receipt["tool_call_id"], call["id"]);
    assert!(receipt["content"].as_str().unwrap().contains(&line));
    let visible = live["content"][0]["content"]["text"].as_str().unwrap();
    assert_eq!(visible, format!("1: {prefix}\n…（输出已截断）"));
    for session in [&local_id, &id] {
        let saved = c.history(session);
        assert_eq!(saved["history"][0]["status"], "completed");
        assert_eq!(
            saved["context"]["messages"][2]["content"],
            receipt["content"]
        );
        let (_, replay) = c.reload(session, &cwd);
        let result = replay
            .iter()
            .find(|event| event["status"] == "completed")
            .unwrap();
        assert_eq!(result["toolCallId"], replay[1]["toolCallId"]);
        assert_eq!(result["content"], live["content"]);
        assert_eq!(replay.last().unwrap()["content"]["text"], "done");
    }
}

#[test]
fn terminal_and_acp_run_a_mixed_batch_once_and_replay_its_ordered_results() {
    let mut c = Client::new();
    let cwd = c.root.join("mixed");
    fs::create_dir(&cwd).unwrap();
    let file = cwd.join("item.txt");
    fs::write(&file, "before\n").unwrap();
    let calls = [
        function_call("read", json!({"path":"item.txt"})),
        function_call("search", json!({"pattern":"before"})),
        function_call("shell", json!({"command":"echo first-command"})),
        function_call("shell", json!({"command":"echo second-command"})),
        function_call(
            "update",
            json!({"path":"item.txt","line_start":1,"line_end":1,"new_string":"after"}),
        ),
        function_call("read", json!({"path":"item.txt"})),
    ];

    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    reply_batch(c.accept().0, &calls);
    let local = c.answer("done");
    terminal_done(terminal, "done");
    assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
    let local_id = only_session(&mut c, &cwd);

    fs::write(&file, "before\n").unwrap();
    let id = c.agent_session("mixed");
    c.prompt(3, &id, "inspect");
    reply_batch(c.accept().0, &calls);
    // 每一项收到终态后才能启动下一项，连续读取也一样。两条命令和编辑须分别审批。
    for name in ["read", "search", "shell", "shell", "update", "read"] {
        let call = c.update("tool_call");
        assert_eq!(call["name"], name);
        if matches!(name, "shell" | "update") {
            c.permission(&call, "allow");
        }
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    }
    let hosted = c.answer("done");
    c.finished(3, "done");
    let replies = batch_replies(&local, &calls);
    assert_eq!(replies, batch_replies(&hosted, &calls));
    let expected = [
        "1: before",
        "item.txt:1: before",
        "first-command",
        "second-command",
        "exit=0",
        "1: after",
    ];
    for (reply, text) in replies.iter().zip(expected) {
        assert!(reply["content"].as_str().unwrap().contains(text), "{reply}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
    fs::write(&file, "external\n").unwrap();
    for session in [&local_id, &id] {
        assert_eq!(c.history(session)["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        let mut events = replay
            .iter()
            .filter(|e| e["sessionUpdate"] == "tool_call" || e["status"] == "completed");
        for call in &calls {
            let start = events.next().unwrap();
            let end = events.next().unwrap();
            assert_eq!(start["name"], call["function"]["name"]);
            assert_eq!(end["status"], "completed");
            assert_eq!(start["toolCallId"], end["toolCallId"]);
        }
        assert!(events.next().is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), "external\n");
    }
}

#[test]
fn reopening_a_terminal_session_in_acp_rechecks_workspace_and_permissions() {
    let mut c = Client::new();
    let cwd = c.root.join("child");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(c.root.join(".git")).unwrap();
    fs::write(c.root.join("AGENTS.md"), "parent-rule").unwrap();
    fs::write(c.root.join("outside.txt"), "parent-data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let first = c.answer("ready");
    terminal_done(terminal, "ready");
    assert!(
        first[0]["content"]
            .as_str()
            .unwrap()
            .contains("parent-rule")
    );

    let id = only_session(&mut c, &cwd);
    let (settings, _) = c.reload(&id, &cwd);
    assert_eq!(settings["modes"]["currentModeId"], "agent");
    c.prompt(3, &id, "continue");
    let (stream, next) = c.accept();
    assert_eq!(next["messages"][2]["content"], "ready");
    assert!(!next["messages"].to_string().contains("parent-rule"));
    assert!(tool_schema(&next, "set_mode").is_none());
    Client::reply_tool(stream, "read", json!({"path":"../outside.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "failed");
    let after_read = c.tool("write", json!({"path":"draft.txt","content":"draft"}));
    assert!(!after_read.to_string().contains("parent-data"));
    let write = c.update("tool_call");
    c.permission(&write, "reject");
    c.status(&write, "failed");
    c.answer("stopped");
    c.finished(3, "stopped");
    assert!(!cwd.join("draft.txt").exists());
}

#[test]
fn answering_a_terminal_question_in_acp_loads_current_verification_rules() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "ask first"]).spawn().unwrap();
    c.tool(
        "question",
        json!({"text":"Proceed?", "options":["Yes","No"]}),
    );
    terminal_done(terminal, "Proceed?");
    let id = only_session(&mut c, &cwd);
    // 换端前才新增的规则也要生效，不能从旧轮次继承验证授权。
    fs::create_dir(cwd.join(".goldbot")).unwrap();
    fs::write(
        cwd.join(".goldbot/verify.toml"),
        "commands = ['echo verify']",
    )
    .unwrap();
    c.reload(&id, &cwd);
    c.prompt(3, &id, "Yes");
    let messages = c.tool("write", json!({"path":"note.txt","content":"ok"}));
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "[回答]: Yes"
    );
    let edit = c.update("tool_call");
    c.permission(&edit, "allow");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    c.answer("done");
    let check = c.update("tool_call");
    assert_eq!(check["rawInput"]["command"], "echo verify");
    c.permission(&check, "reject");
    c.status(&check, "failed");
    assert!(
        c.update("agent_message_chunk")["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证未完成")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
    assert!(c.history(&id)["context"]["question"].is_null());
}

const TURN_LIMIT: usize = 128;
const LIMIT_REASON: &str = "任务已达到调用次数上限";

fn check_limit_and_resume(c: &mut Client, id: &str, cwd: &Path) {
    assert_eq!(c.history(id)["history"][0]["status"], "limit_reached");
    let (_, replay) = c.reload(id, cwd);
    assert_eq!(
        replay
            .iter()
            .filter(|event| event["status"] == "completed")
            .count(),
        TURN_LIMIT
    );
    assert_eq!(
        replay.last().unwrap()["content"]["text"],
        format!("\n\n[{LIMIT_REASON}]")
    );
    c.prompt(4, id, "continue");
    let messages = c.answer("resumed");
    let messages = messages.as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "continue");
    assert_eq!(
        messages[messages.len() - 2]["content"],
        format!("[{LIMIT_REASON}]")
    );
    c.finished(4, "resumed");
    assert_eq!(c.history(id)["history"][1]["status"], "completed");
}

#[test]
fn terminal_stops_at_the_turn_limit_and_can_resume() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("item.txt"), "data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    for _ in 0..TURN_LIMIT {
        Client::reply_tool(c.accept().0, "read", json!({"path":"item.txt"}));
    }
    let output = terminal_output(terminal);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(LIMIT_REASON));
    let id = only_session(&mut c, &cwd);
    check_limit_and_resume(&mut c, &id, &cwd);
}

#[test]
fn acp_stops_at_the_turn_limit_and_can_resume() {
    let mut c = Client::new();
    let id = c.session("work");
    let cwd = c.root.join("work");
    fs::write(cwd.join("item.txt"), "data").unwrap();
    c.prompt(3, &id, "inspect");
    for _ in 0..TURN_LIMIT {
        Client::reply_tool(c.accept().0, "read", json!({"path":"item.txt"}));
        let call = c.update("tool_call");
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    }
    assert_eq!(c.result(3)["stopReason"], "max_turn_requests");
    check_limit_and_resume(&mut c, &id, &cwd);
}

#[test]
fn terminal_allows_outside_read_while_acp_enforces_workspace_boundary() {
    let mut c = Client::new();
    let cwd = c.root.join("child");
    fs::create_dir(&cwd).unwrap();
    fs::write(c.root.join("outside.txt"), "outside-secret").unwrap();

    // 终端本地模式（restrict_files=false）在非 Plan 模式下允许读取工作区外文件（用于项目记忆等本机路径）。
    let terminal = c
        .terminal(&cwd)
        .args(["-p", "read outside"])
        .spawn()
        .unwrap();
    Client::reply_tool(c.accept().0, "read", json!({"path":"../outside.txt"}));
    let local_msgs = c.answer("local-ok");
    terminal_done(terminal, "local-ok");
    assert!(
        local_msgs.as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("outside-secret")
    );

    // 同一工作区下 ACP（restrict_files=true）拒绝访问工作区外路径。
    let id = only_session(&mut c, &cwd);
    c.reload(&id, &cwd);
    c.prompt(3, &id, "read outside again");
    Client::reply_tool(c.accept().0, "read", json!({"path":"../outside.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "failed");
    let acp_msgs = c.answer("acp-blocked");
    c.finished(3, "acp-blocked");
    assert!(
        !acp_msgs.as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("outside-secret")
    );
}
