//! 模拟编辑器拥有终端的完整生命周期。本机标记文件用来检测意外重放。

use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{
    Client,
    activity::{child_message, launch, worker_request},
};

const COMMAND: &str = "echo '不应在本地运行' > accidental.txt";
const TERMINAL: &str = "editor-transient-id";

fn editor() -> (Client, String) {
    let mut c = Client::new_with_capabilities(json!({"terminal": true}));
    let id = c.agent_session("terminal");
    (c, id)
}

fn request(c: &Client, session: &str, method: &str) -> Value {
    let req = c.recv();
    assert_eq!(req["method"], method, "{req}");
    assert_eq!(req["params"]["sessionId"], session);
    if method != "terminal/create" {
        assert_eq!(req["params"]["terminalId"], TERMINAL);
    }
    req
}

fn reply(c: &mut Client, req: &Value, result: Value) {
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":result}));
}

fn fail(c: &mut Client, req: &Value) {
    c.send(json!({"jsonrpc":"2.0","id":req["id"],
        "error":{"code":-32601,"message":"private-editor-error"}}));
}

fn ack(c: &mut Client, id: &str, method: &str) {
    let req = request(c, id, method);
    reply(c, &req, json!({}));
}

fn cancelled(c: &Client, req: &Value) {
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request", "{cancel}");
    assert_eq!(cancel["params"]["requestId"], req["id"]);
}

fn approve(c: &mut Client) -> Value {
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    call
}

fn create(c: &mut Client, id: &str) -> (Value, Value) {
    c.prompt(3, id, "运行");
    c.tool("shell", json!({"command":COMMAND}));
    let call = approve(c);
    assert_eq!(call["name"], "shell");
    let req = request(c, id, "terminal/create");
    let p = &req["params"];
    assert_eq!(
        Path::new(p["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        c.root.join("terminal").canonicalize().unwrap()
    );
    assert_eq!(p["outputByteLimit"], 10_000);
    assert!(p.get("env").is_none_or(|env| env == &json!([])));
    if cfg!(windows) {
        assert!(matches!(p["command"].as_str(), Some("pwsh" | "powershell")));
        assert_eq!(p["args"][0], "-NoProfile");
        assert_eq!(p["args"][1], "-Command");
        assert!(p["args"][2].as_str().unwrap().starts_with(COMMAND));
    } else {
        assert_eq!(p["command"], "bash");
        assert_eq!(p["args"], json!(["-lc", COMMAND]));
    }
    (call, req)
}

fn attach(c: &mut Client, id: &str, call: &Value, create: &Value) -> Value {
    reply(c, create, json!({"terminalId":TERMINAL}));
    let live = c.status(call, "in_progress");
    assert_eq!(
        live["content"],
        json!([{"type":"terminal","terminalId":TERMINAL}])
    );
    request(c, id, "terminal/wait_for_exit")
}

fn text(result: &Value) -> &str {
    result["content"][0]["content"]["text"].as_str().unwrap()
}

fn finish(c: &Client, id: &str) -> String {
    let messages = c.answer("完成");
    c.finished(3, "完成");
    let history = c.history(id).to_string();
    for secret in [TERMINAL, "private-editor-error"] {
        assert!(!messages.to_string().contains(secret));
        assert!(!history.contains(secret));
    }
    assert!(!c.root.join("terminal/accidental.txt").exists());
    messages.as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
#[cfg(windows)]
fn hosted_powershell_protects_a_leading_variable_after_approval() {
    let (mut c, id) = editor();
    let script = "$value = 42; Write-Output $value";
    c.prompt(3, &id, "运行");
    c.tool("shell", json!({"command":script}));
    let call = approve(&mut c);
    assert_eq!(call["rawInput"]["command"], script);
    let create = request(&c, &id, "terminal/create");
    let arg = create["params"]["args"][2].as_str().unwrap();
    assert!(arg.starts_with(&format!(" {script}")), "{arg}");
    let wait = attach(&mut c, &id, &call, &create);
    reply(&mut c, &wait, json!({"exitCode":0}));
    let output = request(&c, &id, "terminal/output");
    reply(&mut c, &output, json!({"output":"42","truncated":false}));
    ack(&mut c, &id, "terminal/release");
    c.status(&call, "completed");
    assert!(finish(&c, &id).contains("42"));
}

#[test]
fn disabled_terminal_capability_keeps_local_execution() {
    let mut c = Client::new_with_capabilities(json!({"terminal":false}));
    let id = c.agent_session("local");
    c.prompt(3, &id, "本地执行");
    c.tool("shell", json!({"command":"echo local-result"}));
    let call = approve(&mut c);
    let done = c.status(&call, "completed");
    assert!(text(&done).contains("local-result"));
    assert_eq!(done["rawOutput"]["exitCode"], 0);
    c.answer("完成");
    c.finished(3, "完成");
}

#[test]
fn terminal_is_embedded_live_and_only_the_bounded_final_output_replays() {
    let (mut c, id) = editor();
    let (call, create) = create(&mut c, &id);
    let wait = attach(&mut c, &id, &call, &create);
    reply(&mut c, &wait, json!({"exitCode":7}));
    let output = request(&c, &id, "terminal/output");
    let long = format!("{}诊断\u{1b}[2J", "例".repeat(5000));
    reply(
        &mut c,
        &output,
        json!({"output":long,"truncated":false,"exitStatus":{"exitCode":7}}),
    );
    ack(&mut c, &id, "terminal/release");
    let done = c.status(&call, "failed");
    assert_eq!(done["rawOutput"]["exitCode"], 7);
    assert_eq!(done["rawOutput"]["timedOut"], false);
    assert!(text(&done).starts_with("...[truncated]\n例"));
    assert!(text(&done).ends_with("诊断[2J"));
    assert!(text(&done).len() < 10_030);
    assert!(finish(&c, &id).contains(text(&done)));
    let cwd = c.root.join("terminal");
    let (_, replay) = c.reload(&id, &cwd);
    assert!(replay.contains(&done));
    assert!(!json!(replay).to_string().contains(TERMINAL));
}

#[test]
fn cancellation_kills_and_releases_the_terminal_before_the_next_turn() {
    let (mut c, id) = editor();
    let (call, create) = create(&mut c, &id);
    let wait = attach(&mut c, &id, &call, &create);
    c.cancel(&id);
    cancelled(&c, &wait);
    let kill = request(&c, &id, "terminal/kill");
    fail(&mut c, &kill);
    ack(&mut c, &id, "terminal/release");
    let final_update = c.status(&call, "failed");
    assert_eq!(final_update["rawOutput"]["interrupted"], true);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    reply(&mut c, &wait, json!({"exitCode":0}));
    c.prompt(4, &id, "继续");
    c.answer("恢复");
    c.finished(4, "恢复");
}

#[test]
fn cancelling_an_output_read_releases_the_exited_terminal_and_ignores_late_text() {
    let (mut c, id) = editor();
    let (call, create) = create(&mut c, &id);
    let wait = attach(&mut c, &id, &call, &create);
    reply(&mut c, &wait, json!({"exitCode":0}));
    let output = request(&c, &id, "terminal/output");
    c.cancel(&id);
    cancelled(&c, &output);
    ack(&mut c, &id, "terminal/release");
    c.status(&call, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    reply(
        &mut c,
        &output,
        json!({"output":"late-output","truncated":false}),
    );
    c.prompt(4, &id, "继续");
    assert!(!c.answer("恢复").to_string().contains("late-output"));
    c.finished(4, "恢复");
}

#[test]
fn a_late_create_reply_after_cancellation_still_releases_the_terminal() {
    let (mut c, id) = editor();
    let (call, create) = create(&mut c, &id);
    c.cancel(&id);
    cancelled(&c, &create);
    c.status(&call, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    reply(&mut c, &create, json!({"terminalId":TERMINAL}));
    ack(&mut c, &id, "terminal/kill");
    ack(&mut c, &id, "terminal/release");
    c.prompt(4, &id, "继续");
    c.answer("恢复");
    c.finished(4, "恢复");
}

#[test]
fn terminal_timeout_returns_partial_output_and_releases_after_kill() {
    let mut c = Client::start(
        None,
        &[("GOLDBOT_CMD_TIMEOUT", "1")],
        json!({"terminal":true}),
    );
    let id = c.agent_session("terminal");
    let (call, create) = create(&mut c, &id);
    let wait = attach(&mut c, &id, &call, &create);
    cancelled(&c, &wait);
    ack(&mut c, &id, "terminal/kill");
    let output = request(&c, &id, "terminal/output");
    reply(&mut c, &output, json!({"output":"末行","truncated":true}));
    ack(&mut c, &id, "terminal/release");
    let done = c.status(&call, "failed");
    assert_eq!(done["rawOutput"]["timedOut"], true);
    assert_eq!(done["rawOutput"]["exitCode"], -1);
    assert!(done["rawOutput"]["durationMs"].as_u64().unwrap() >= 1000);
    assert!(text(&done).contains("...[truncated]\n末行"));
    assert!(finish(&c, &id).contains("末行"));
}

#[test]
fn terminal_rpc_errors_never_replay_an_uncertain_command_locally() {
    for stage in ["create", "wait", "output", "release"] {
        let (mut c, id) = editor();
        let (call, create) = create(&mut c, &id);
        if stage == "create" {
            fail(&mut c, &create);
        } else {
            let wait = attach(&mut c, &id, &call, &create);
            if stage == "wait" {
                fail(&mut c, &wait);
                ack(&mut c, &id, "terminal/kill");
            } else {
                reply(&mut c, &wait, json!({"signal":"SIGTERM"}));
                let output = request(&c, &id, "terminal/output");
                if stage == "output" {
                    fail(&mut c, &output);
                } else {
                    reply(&mut c, &output, json!({"output":"终止","truncated":false}));
                }
            }
            let release = request(&c, &id, "terminal/release");
            if stage == "release" {
                fail(&mut c, &release);
            } else {
                reply(&mut c, &release, json!({}));
            }
        }
        let done = c.status(&call, "failed");
        assert!(text(&done).contains("编辑器"), "{done}");
        assert!(finish(&c, &id).contains("编辑器"));
    }
}

#[test]
fn rejected_commands_do_not_create_a_terminal() {
    let (mut c, id) = editor();
    c.prompt(3, &id, "运行");
    c.tool("shell", json!({"command":COMMAND}));
    let call = c.update("tool_call");
    c.permission(&call, "reject");
    c.status(&call, "failed");
    finish(&c, &id);
}

fn worker_permission(c: &mut Client, req: &Value, id: &str, decision: &str) {
    assert_eq!(req["method"], "session/request_permission", "{req}");
    assert_eq!(req["params"]["sessionId"], id);
    assert_eq!(req["params"]["toolCall"]["rawInput"]["command"], COMMAND);
    reply(
        c,
        req,
        json!({"outcome":{"outcome":"selected","optionId":decision}}),
    );
}

#[test]
fn worker_without_subagent_support_uses_parent_permissions_and_never_replays_locally() {
    let (mut c, id) = editor();
    c.prompt(3, &id, "委派命令");
    c.tool(
        "spawn_agent",
        json!({"description":"执行","prompt":"运行命令"}),
    );
    let (wait, worker, initial) = c.wait_for_worker(&c.update("tool_call"));
    assert!(super::tool_schema(&initial, "shell").is_some());
    super::parity::assert_verification_prompt(&initial["messages"], true);
    Client::reply_tool(worker, "shell", json!({"command":COMMAND}));
    let denied = c.recv();
    worker_permission(&mut c, &denied, &id, "reject");
    let messages = c.tool("shell", json!({"command":COMMAND}));
    assert!(messages.to_string().contains("未获得用户授权"));
    let approved = c.recv();
    worker_permission(&mut c, &approved, &id, "allow");
    let create = request(&c, &id, "terminal/create");
    assert!(create["params"]["args"].to_string().contains(COMMAND));
    // 客户端不展示子代理工具时无需关联终端，但仍由它负责执行和回收。
    reply(&mut c, &create, json!({"terminalId":TERMINAL}));
    let exit = request(&c, &id, "terminal/wait_for_exit");
    fail(&mut c, &exit);
    ack(&mut c, &id, "terminal/kill");
    ack(&mut c, &id, "terminal/release");
    let messages = c.answer("无法确认");
    let result = messages.as_array().unwrap().last().unwrap();
    assert!(
        result["content"].as_str().unwrap().contains("编辑器"),
        "{result}"
    );
    assert!(!messages.to_string().contains("private-editor-error"));
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    finish(&c, &id);
}

#[test]
fn worker_shell_uses_the_same_child_id_for_approval_and_terminal() {
    let mut c = Client::new_with_capabilities(json!({"terminal":true, "subagents":{}}));
    let id = c.agent_session("terminal");
    let (child, wait, worker) = launch(&mut c, &id, 3);
    Client::reply_tool(worker, "shell", json!({"command":COMMAND}));
    let (call, approval) = worker_request(&c, &child, "shell");
    let tool = &approval["params"]["toolCall"];
    assert_eq!(tool["toolCallId"], call["toolCallId"]);
    worker_permission(&mut c, &approval, &child, "allow");
    let create = request(&c, &child, "terminal/create");
    let exit = attach(&mut c, &child, &call, &create);
    reply(&mut c, &exit, json!({"exitCode":0}));
    let output = request(&c, &child, "terminal/output");
    reply(
        &mut c,
        &output,
        json!({"output":"worker-result","truncated":false}),
    );
    ack(&mut c, &child, "terminal/release");
    let done = c.status(&call, "completed");
    assert!(!done.to_string().contains("worker-result"));
    assert!(c.answer("已执行").to_string().contains("worker-result"));
    child_message(&c, &child, "已执行");
    assert_eq!(c.update("subagent_update")["sessionId"], child);
    c.status(&wait, "completed");
    finish(&c, &id);
    assert!(!c.history(&id).to_string().contains("worker-result"));
}

#[test]
fn yolo_worker_cancellation_releases_the_editor_terminal_before_finishing() {
    let mut c = Client::new_with_capabilities(json!({"terminal":true, "subagents":{}}));
    let id = c.session("terminal");
    let (child, wait, worker) = launch(&mut c, &id, 3);
    Client::reply_tool(worker, "shell", json!({"command":COMMAND}));
    let (call, create) = worker_request(&c, &child, "shell");
    assert_eq!(create["method"], "terminal/create");
    let exit = attach(&mut c, &child, &call, &create);
    c.cancel(&id);
    cancelled(&c, &exit);
    ack(&mut c, &child, "terminal/kill");
    ack(&mut c, &child, "terminal/release");
    c.status(&call, "failed");
    assert_eq!(
        c.update("subagent_update")["state"]["stopReason"],
        "cancelled"
    );
    c.status(&wait, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    assert!(!c.root.join("terminal/accidental.txt").exists());
}

#[test]
fn default_yolo_runs_a_hosted_command_but_requires_approval_for_project_verification() {
    let mut c = Client::new_with_capabilities(json!({"terminal":true}));
    let id = c.session("terminal");
    let config = c.root.join("terminal/.goldbot");
    fs::create_dir_all(&config).unwrap();
    let command = "echo checking";
    fs::write(
        config.join("verify.toml"),
        format!("commands = [\"{command}\"]"),
    )
    .unwrap();

    c.prompt(3, &id, "执行命令并写入");
    c.tool("shell", json!({"command":command}));
    let shell = c.update("tool_call");
    c.status(&shell, "in_progress");
    let create = request(&c, &id, "terminal/create");
    assert!(create["params"]["args"].to_string().contains(command));
    let wait = attach(&mut c, &id, &shell, &create);
    reply(&mut c, &wait, json!({"exitCode":0}));
    let output = request(&c, &id, "terminal/output");
    reply(
        &mut c,
        &output,
        json!({"output":"checking","truncated":false}),
    );
    ack(&mut c, &id, "terminal/release");
    c.status(&shell, "completed");

    c.tool("write", json!({"path":"note.txt","content":"ok"}));
    let edit = c.update("tool_call");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    c.answer("完成");
    // 相同命令来自项目配置时仍需单独授权。拒绝后不能再创建终端。
    let check = c.update("tool_call");
    assert_eq!(check["rawInput"]["command"], command);
    c.permission(&check, "reject");
    c.status(&check, "failed");
    let message = c.update("agent_message_chunk");
    assert!(
        message["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证未完成")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
}

#[test]
fn verification_uses_a_new_approved_terminal_and_preserves_the_verdict() {
    let (mut c, id) = editor();
    let config = c.root.join("terminal/.goldbot");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("verify.toml"), "commands = [\"echo checking\"]").unwrap();
    c.prompt(3, &id, "写入");
    c.tool("write", json!({"path":"note.txt","content":"ok"}));
    let edit = approve(&mut c);
    c.status(&edit, "completed");
    c.answer("完成");
    let call = approve(&mut c);
    let create = request(&c, &id, "terminal/create");
    assert!(
        create["params"]["args"]
            .to_string()
            .contains("echo checking")
    );
    let wait = attach(&mut c, &id, &call, &create);
    reply(&mut c, &wait, json!({"exitCode":0}));
    let output = request(&c, &id, "terminal/output");
    reply(
        &mut c,
        &output,
        json!({"output":"verified","truncated":false}),
    );
    ack(&mut c, &id, "terminal/release");
    let done = c.status(&call, "completed");
    assert!(text(&done).contains("verified"));
    assert_eq!(done["rawOutput"]["exitCode"], 0);
    let final_text = c.update("agent_message_chunk");
    assert!(
        final_text["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证通过")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
}
