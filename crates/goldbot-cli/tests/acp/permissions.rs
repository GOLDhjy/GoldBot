//! 使用真实协议请求验证一次性选择、当前会话内的记忆和每次执行前的权限检查。

use std::fs;

use serde_json::{Value, json};

use super::{Client, function_call};

fn choose(c: &mut Client, call: &Value, choice: &str) {
    let request = c.recv();
    assert_eq!(request["method"], "session/request_permission", "{request}");
    let params = &request["params"];
    assert_eq!(params["toolCall"]["toolCallId"], call["toolCallId"]);
    let options = params["options"].as_array().unwrap();
    for (id, kind) in [
        ("allow", "allow_once"),
        ("reject", "reject_once"),
        ("allow_always", "allow_always"),
        ("reject_always", "reject_always"),
    ] {
        assert!(
            options
                .iter()
                .any(|o| o["optionId"] == id && o["kind"] == kind)
        );
    }
    c.send(json!({"jsonrpc":"2.0","id":request["id"],
        "result":{"outcome":{"outcome":"selected","optionId":choice}}}));
}

fn shell(c: &mut Client, command: &str, choice: Option<&str>, allowed: bool) {
    c.tool("shell", json!({"command":command}));
    let call = c.update("tool_call");
    assert_eq!(call["rawInput"]["command"], command);
    if let Some(choice) = choice {
        choose(c, &call, choice);
    }
    if allowed {
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    } else {
        c.status(&call, "failed");
    }
}

#[test]
fn default_yolo_skips_approval_but_enforces_path_version_and_command_checks() {
    let mut c = Client::new();
    let id = c.session("default-yolo");
    let cwd = c.root.join("default-yolo");
    let file = cwd.join("note.txt");
    c.prompt(3, &id, "编辑工作区");
    c.tool("write", json!({"path":"note.txt","content":"first"}));
    let edit = c.update("tool_call");
    assert_eq!(edit["content"][0]["newText"], "first");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    assert_eq!(fs::read_to_string(&file).unwrap(), "first");

    fs::write(&file, "external").unwrap();
    for path in ["note.txt", "../outside.txt"] {
        c.tool("write", json!({"path":path,"content":"blocked"}));
        let denied = c.update("tool_call");
        c.status(&denied, "failed");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "external");
    assert!(!c.root.join("outside.txt").exists());
    shell(&mut c, "sudo --version", None, false);
    shell(&mut c, "echo approved > approved.txt", None, true);
    assert!(cwd.join("approved.txt").is_file());
    c.answer("完成");
    c.finished(3, "完成");

    // 重开后的 Agent 必须实际请求审批，不能只切换显示的模式。
    c.reload(&id, &cwd);
    c.prompt(4, &id, "继续编辑");
    c.tool("write", json!({"path":"next.txt","content":"denied"}));
    let edit = c.update("tool_call");
    c.permission(&edit, "reject");
    c.status(&edit, "failed");
    c.answer("已取消");
    c.finished(4, "已取消");
    assert!(!cwd.join("next.txt").exists());
}

#[test]
fn a_cancelled_batch_stops_between_edits_even_when_the_path_is_already_approved() {
    let mut c = Client::new();
    let id = c.agent_session("interrupt");
    c.prompt(3, &id, "连续写入");
    let (stream, _) = c.accept();
    let calls: Vec<_> = (1..=128)
        .map(|i| function_call("write", json!({"path":"count", "content":i.to_string()})))
        .collect();
    Client::reply_message(
        stream,
        json!({"role":"assistant","content":null,"tool_calls":calls}),
    );
    let first = c.update("tool_call");
    c.permission(&first, "allow_always");
    c.status(&first, "in_progress");
    c.status(&first, "completed");
    c.cancel(&id);
    let mut completed = 1;
    loop {
        let msg = c.recv();
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            break;
        }
        assert_eq!(msg["method"], "session/update", "{msg}");
        if msg["params"]["update"]["status"] == "completed" {
            completed += 1;
        }
    }
    assert!(completed < calls.len());
    assert_eq!(
        fs::read_to_string(c.root.join("interrupt/count")).unwrap(),
        completed.to_string()
    );
    c.prompt(4, &id, "继续");
    c.answer("已停止");
    c.finished(4, "已停止");
}

#[test]
fn shell_choices_match_the_complete_command_and_never_override_plan_mode() {
    let mut c = Client::new();
    let id = c.agent_session("shell-choices");
    let allowed = "echo approved";
    let rejected = "echo approved > denied.txt";
    c.prompt(3, &id, "授权两条命令");
    shell(&mut c, allowed, Some("allow_always"), true);
    shell(&mut c, rejected, Some("reject_always"), false);
    c.answer("已记录");
    c.finished(3, "已记录");

    c.prompt(4, &id, "再次执行");
    shell(&mut c, allowed, None, true);
    shell(&mut c, rejected, None, false);
    // 追加字符后需要重新询问，单次选择不能影响下一次相同调用。
    let other = "echo approved > denied.txt.bak";
    shell(&mut c, other, Some("reject"), false);
    shell(&mut c, other, Some("allow"), true);
    shell(&mut c, other, Some("reject"), false);
    c.answer("已检查");
    c.finished(4, "已检查");
    assert!(!c.root.join("shell-choices/denied.txt").exists());
    assert!(c.root.join("shell-choices/denied.txt.bak").is_file());

    c.request(
        5,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"plan"}),
    );
    c.update("current_mode_update");
    c.result(5);
    c.prompt(6, &id, "只读分析");
    shell(&mut c, allowed, None, false);
    let messages = c.answer("不执行");
    let denial = messages.as_array().unwrap().last().unwrap();
    assert_eq!(denial["role"], "tool");
    assert!(denial["content"].as_str().unwrap().contains("计划模式"));
    c.finished(6, "不执行");

    // Yolo 不得覆盖会话内的明确拒绝，也不能把自动放行记成永久授权。
    c.request(
        7,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"yolo"}),
    );
    assert_eq!(c.update("current_mode_update")["currentModeId"], "yolo");
    c.result(7);
    c.prompt(8, &id, "自动执行");
    shell(&mut c, rejected, None, false);
    shell(&mut c, other, None, true);
    // 父会话记住的拒绝同样约束 Yolo 下的子代理。
    c.tool(
        "spawn_agent",
        json!({"description":"执行命令","prompt":"检查授权范围"}),
    );
    let (wait, worker, _) = c.wait_for_worker(&c.update("tool_call"));
    Client::reply_tool(worker, "shell", json!({"command":rejected}));
    let messages = c.answer("已拒绝");
    assert!(messages.to_string().contains("未获得用户授权"));
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    c.answer("完成");
    c.finished(8, "完成");
    assert!(!c.root.join("shell-choices/denied.txt").exists());
    c.request(
        9,
        "session/set_config_option",
        json!({"sessionId":id,"configId":"mode","value":"agent"}),
    );
    c.result(9);
    c.prompt(10, &id, "重新审批");
    shell(&mut c, other, Some("reject"), false);
    c.answer("已拒绝");
    c.finished(10, "已拒绝");
}

#[test]
fn file_access_is_scoped_to_the_operation_and_path_but_requires_a_current_version() {
    let mut c = Client::new();
    let id = c.agent_session("file-choices");
    let file = c.root.join("file-choices/a.txt");
    c.prompt(3, &id, "编辑文件");
    c.tool("write", json!({"path":"a.txt","content":"first"}));
    let write = c.update("tool_call");
    c.permission(&write, "allow_always");
    c.status(&write, "in_progress");
    c.status(&write, "completed");

    c.tool("write", json!({"path":"./a.txt","content":"second"}));
    let next = c.update("tool_call");
    assert_eq!(next["content"][0]["oldText"], "first");
    assert_eq!(next["content"][0]["newText"], "second");
    c.status(&next, "in_progress");
    c.status(&next, "completed");
    assert_eq!(fs::read_to_string(&file).unwrap(), "second");

    c.tool("write", json!({"path":"a.txt.bak","content":"other"}));
    let other = c.update("tool_call");
    c.permission(&other, "reject");
    c.status(&other, "failed");
    assert!(!file.with_extension("txt.bak").exists());
    for text in ["third", "fourth"] {
        c.tool(
            "update",
            json!({"path":"a.txt","line_start":1,"line_end":1,"new_string":text}),
        );
        let update = c.update("tool_call");
        if text == "third" {
            c.permission(&update, "reject_always");
        }
        c.status(&update, "failed");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "second");

    fs::write(&file, "external").unwrap();
    c.tool("write", json!({"path":"a.txt","content":"stale"}));
    let stale = c.update("tool_call");
    assert!(c.status(&stale, "failed").to_string().contains("重新 read"));
    assert_eq!(fs::read_to_string(&file).unwrap(), "external");
    c.tool("read", json!({"path":"a.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    c.tool("write", json!({"path":"a.txt","content":"fresh"}));
    let fresh = c.update("tool_call");
    assert_eq!(fresh["content"][0]["oldText"], "external");
    c.status(&fresh, "in_progress");
    c.status(&fresh, "completed");
    assert_eq!(fs::read_to_string(&file).unwrap(), "fresh");
    c.answer("完成");
    c.finished(3, "完成");
}

#[test]
fn neither_another_session_nor_resume_inherits_remembered_choices() {
    let mut c = Client::new();
    let id = c.agent_session("same-workspace");
    let allowed = "echo first";
    let rejected = "echo second";
    c.prompt(3, &id, "先记住选择");
    shell(&mut c, allowed, Some("allow_always"), true);
    shell(&mut c, rejected, Some("reject_always"), false);
    c.answer("已完成");
    c.finished(3, "已完成");
    let snapshot = c.history(&id).to_string();
    assert!(!snapshot.contains("allow_always") && !snapshot.contains("reject_always"));

    let other = c.agent_session("same-workspace");
    assert_ne!(id, other);
    c.prompt(4, &other, "同一工作区的新会话");
    shell(&mut c, allowed, Some("reject"), false);
    shell(&mut c, rejected, Some("reject"), false);
    c.answer("已拒绝");
    c.finished(4, "已拒绝");

    c.request(5, "session/close", json!({"sessionId":id}));
    c.result(5);
    c.request(
        6,
        "session/resume",
        json!({
            "sessionId":id,"cwd":c.root.join("same-workspace"),"mcpServers":[]
        }),
    );
    c.result(6);
    c.prompt(7, &id, "恢复原会话");
    shell(&mut c, allowed, Some("reject"), false);
    shell(&mut c, rejected, Some("allow"), true);
    c.answer("已复核");
    c.finished(7, "已复核");
}
