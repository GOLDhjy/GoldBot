//! 从真实 ACP 请求核对编辑器缓冲区、工具调用顺序和磁盘版本保护。

use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{
    Client,
    activity::{child_message, launch, worker_request},
    function_call,
    session::{batch_replies, reply_batch},
    tool_schema,
};

fn editor() -> (Client, String) {
    let mut c = Client::new_with_capabilities(json!({"fs":{"readTextFile":true}}));
    let id = c.session("work");
    (c, id)
}

fn agent_editor() -> (Client, String) {
    let mut c = Client::new_with_capabilities(json!({"fs":{"readTextFile":true}}));
    let id = c.agent_session("work");
    (c, id)
}

fn writable_editor(read: bool) -> (Client, String) {
    let mut c =
        Client::new_with_capabilities(json!({"fs":{"readTextFile":read,"writeTextFile":true}}));
    let id = c.agent_session("work");
    (c, id)
}

fn write_request(c: &Client, id: &str, content: &str) -> Value {
    let req = c.recv();
    assert_eq!(req["method"], "fs/write_text_file", "{req}");
    let params = &req["params"];
    assert_eq!(params["sessionId"], id);
    let path = Path::new(params["path"].as_str().unwrap());
    assert!(path.is_absolute());
    assert_eq!(path.file_name().unwrap(), "a.txt");
    assert_eq!(
        path.parent().unwrap().canonicalize().unwrap(),
        c.root.join("work").canonicalize().unwrap()
    );
    assert_eq!(params["content"], content);
    req
}

fn acknowledge(c: &mut Client, req: &Value) {
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{}}));
}

fn request(c: &Client, id: &str) -> Value {
    let req = c.recv();
    assert_eq!(req["method"], "fs/read_text_file", "{req}");
    assert_eq!(req["params"]["sessionId"], id);
    let path = Path::new(req["params"]["path"].as_str().unwrap());
    assert!(path.is_absolute());
    assert_eq!(
        path.parent().unwrap().canonicalize().unwrap(),
        c.root.join("work").canonicalize().unwrap()
    );
    // 审批按全文核对，行范围由文件工具统一裁剪。
    assert!(req["params"]["line"].is_null() && req["params"]["limit"].is_null());
    req
}

fn reply(c: &mut Client, req: &Value, text: &str) {
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":{"content":text}}));
}

fn fail(c: &mut Client, req: &Value, code: i32, data: Value) {
    c.send(json!({"jsonrpc":"2.0","id":req["id"],
        "error":{"code":code,"message":"private-editor-error","data":data}}));
}

fn read(c: &Client, id: &str) -> (Value, Value) {
    c.tool("read", json!({"path":"a.txt","offset":2,"limit":1}));
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    (call, request(c, id))
}

fn start_update(c: &Client, old_text: &str) -> Value {
    c.tool(
        "update",
        json!({"path":"a.txt","edits":[{"oldText":old_text,"newText":"新内容"}]}),
    );
    c.update("tool_call")
}

#[test]
fn editor_receives_tool_state_before_every_fast_buffer_request() {
    let (mut c, id) = editor();
    c.prompt(3, &id, "连续读取");
    for _ in 0..12 {
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, "a\nb\nc");
        c.status(&call, "completed");
    }
    c.answer("done");
    c.finished(3, "done");
}

#[test]
fn unsaved_buffer_is_readable_but_does_not_grant_a_disk_edit() {
    let (mut c, id) = editor();
    let file = c.root.join("work/a.txt");
    fs::write(&file, "甲\r\n原文\r\n丙").unwrap();
    c.prompt(3, &id, "检查未保存的草稿");
    let (call, req) = read(&c, &id);
    reply(&mut c, &req, "\u{feff}甲\r\n草稿✓\r\n丙");
    let out = c.status(&call, "completed");
    assert_eq!(
        out["content"][0]["content"]["text"],
        "2: 草稿✓\n... (1 more lines, use offset and limit to read further)\n"
    );
    let edit = start_update(&c, "草稿✓");
    assert!(c.status(&edit, "failed").to_string().contains("保存文件"));
    let context = c.answer("请先保存");
    assert!(context.to_string().contains("草稿✓"));
    assert!(!context.to_string().contains("原文"));
    c.finished(3, "请先保存");
    assert_eq!(fs::read_to_string(file).unwrap(), "甲\r\n原文\r\n丙");
}

#[test]
fn serial_reads_obey_workspace_and_keep_model_order_in_plan_mode() {
    let (mut c, id) = editor();
    c.request(
        3,
        "session/set_mode",
        json!({"sessionId":id,"modeId":"plan"}),
    );
    c.update("current_mode_update");
    c.result(3);
    c.prompt(4, &id, "读两份草稿");
    let expected = [
        ("a.txt", "completed", "草稿甲"),
        ("../secret.txt", "failed", "工作区"),
        ("b.txt", "completed", "草稿乙"),
    ];
    let calls = expected.map(|(path, _, _)| function_call("read", json!({"path":path})));
    reply_batch(c.accept().0, &calls);
    for (path, status, text) in expected {
        let call = c.update("tool_call");
        assert_eq!(call["name"], "read");
        // 越界项应直接返回失败，不能向编辑器查询文件，也不能阻止后面的合法读取。
        if status == "completed" {
            c.status(&call, "in_progress");
            let req = request(&c, &id);
            assert!(Path::new(req["params"]["path"].as_str().unwrap()).ends_with(path));
            reply(&mut c, &req, text);
        }
        assert!(c.status(&call, status).to_string().contains(text));
    }
    let messages = c.answer("已检查");
    for (receipt, (_, _, text)) in batch_replies(&messages, &calls).iter().zip(expected) {
        assert!(receipt["content"].as_str().unwrap().contains(text));
    }
    c.finished(4, "已检查");
}

#[test]
fn only_an_unsupported_method_falls_back_to_disk() {
    let (mut c, id) = editor();
    fs::write(c.root.join("work/a.txt"), "甲\n磁盘内容").unwrap();
    for (i, code) in [-32800, -32000, -32603, -32002, -32601]
        .into_iter()
        .enumerate()
    {
        let n = 3 + i as u64;
        c.prompt(n, &id, "看一下");
        let (call, req) = read(&c, &id);
        fail(&mut c, &req, code, Value::Null);
        let fallback = code == -32601;
        let status = if fallback { "completed" } else { "failed" };
        assert_eq!(
            c.status(&call, status).to_string().contains("磁盘内容"),
            fallback
        );
        let messages = c.answer("好").to_string();
        assert_eq!(messages.contains("磁盘内容"), fallback);
        assert!(!messages.contains("private-editor-error"));
        c.finished(n, "好");
    }
}

#[test]
fn unsupported_editor_can_still_edit_a_file_read_from_disk() {
    let (mut c, id) = agent_editor();
    let file = c.root.join("work/a.txt");
    fs::write(&file, "甲\r\n乙\r\n").unwrap();
    c.prompt(3, &id, "修改文件");
    let (call, req) = read(&c, &id);
    fail(&mut c, &req, -32601, Value::Null);
    c.status(&call, "completed");
    let edit = start_update(&c, "乙");
    c.permission(&edit, "allow");
    let req = request(&c, &id);
    fail(&mut c, &req, -32601, Value::Null);
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    c.answer("已修改");
    c.finished(3, "已修改");
    assert_eq!(fs::read_to_string(file).unwrap(), "甲\r\n新内容\r\n");
}

#[test]
fn session_permission_never_bypasses_the_buffer_version_check() {
    let (mut c, id) = agent_editor();
    let file = c.root.join("work/a.txt");
    fs::write(&file, "甲\r\n乙\r\n").unwrap();
    for n in [3, 4] {
        let original = fs::read_to_string(&file).unwrap();
        c.prompt(n, &id, "修改文件");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, &original);
        c.status(&call, "completed");
        c.tool(
            "write",
            json!({"path":"a.txt","content":format!("甲\r\n第{n}轮\r\n")}),
        );
        let edit = c.update("tool_call");
        if n == 3 {
            c.permission(&edit, "allow_always");
        }
        let req = request(&c, &id);
        if n == 3 {
            reply(&mut c, &req, &original);
            c.status(&edit, "in_progress");
            c.status(&edit, "completed");
        } else {
            // 仅换行符变化也代表版本不同，不能猜测用户是否打算保存。
            reply(&mut c, &req, &original.replace("\r\n", "\n"));
            c.status(&edit, "failed");
        }
        c.answer("结束");
        c.finished(n, "结束");
        assert_eq!(fs::read_to_string(&file).unwrap(), "甲\r\n第3轮\r\n");
    }
}

#[test]
fn cancelling_a_buffer_read_releases_the_session_and_discards_late_content() {
    let (mut c, id) = editor();
    c.prompt(3, &id, "读文件");
    let (call, req) = read(&c, &id);
    c.cancel(&id);
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], req["id"]);
    c.status(&call, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    reply(&mut c, &req, "late-content");
    c.prompt(4, &id, "继续");
    assert!(!c.answer("好").to_string().contains("late-content"));
    c.finished(4, "好");
}

#[test]
fn approval_rechecks_the_entire_buffer_and_preserves_bom_and_crlf() {
    let (mut c, id) = agent_editor();
    let file = c.root.join("work/a.txt");
    let original = "\u{feff}甲\r\n乙\r\n";
    fs::write(&file, original).unwrap();
    for n in 3..=5 {
        c.prompt(n, &id, "修改第二行");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, original);
        c.status(&call, "completed");
        let edit = start_update(&c, "乙");
        assert_eq!(edit["content"][0]["oldText"], original);
        c.permission(&edit, "allow");
        let req = request(&c, &id);
        match n {
            3 => reply(&mut c, &req, "\u{feff}已修改\r\n乙\r\n"),
            4 => fail(&mut c, &req, -32601, Value::Null),
            _ => reply(&mut c, &req, original),
        }
        if n == 5 {
            c.status(&edit, "in_progress");
            c.status(&edit, "completed");
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                "\u{feff}甲\r\n新内容\r\n"
            );
        } else {
            c.status(&edit, "failed");
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
        }
        c.answer("结束");
        c.finished(n, "结束");
    }
}

#[test]
fn revoking_write_access_or_yolo_during_buffer_verification_prevents_publication() {
    for (start, next) in [("agent", "plan"), ("yolo", "agent")] {
        let mut c = Client::new_with_capabilities(json!({"fs":{"readTextFile":true}}));
        let id = c.session_with_mode("work", Some(start));
        let file = c.root.join("work/a.txt");
        let original = "甲\n乙\n";
        fs::write(&file, original).unwrap();
        c.prompt(3, &id, "改第二行");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, original);
        c.status(&call, "completed");
        let edit = start_update(&c, "乙");
        if start == "agent" {
            c.permission(&edit, "allow");
        }
        let req = request(&c, &id);
        c.request(4, "session/set_mode", json!({"sessionId":id,"modeId":next}));
        c.update("current_mode_update");
        c.result(4);
        reply(&mut c, &req, original);
        let failure = c.status(&edit, "failed");
        if start == "yolo" {
            assert!(failure.to_string().contains("退出 Yolo"));
        }
        c.answer("已停止");
        c.finished(3, "已停止");
        assert_eq!(fs::read_to_string(file).unwrap(), original);
    }
}

#[test]
fn a_new_file_needs_an_absent_buffer_and_an_active_session() {
    let (mut c, id) = agent_editor();
    let path = c.root.join("work/new.txt");
    for n in 3..=5 {
        c.prompt(n, &id, "创建文件");
        c.tool("write", json!({"path":"new.txt","content":"created"}));
        let edit = c.update("tool_call");
        c.permission(&edit, "allow");
        let req = request(&c, &id);
        match n {
            3 => reply(&mut c, &req, "未保存的新文件"),
            4 => fail(&mut c, &req, -32002, json!({"sessionId":id})),
            _ => fail(&mut c, &req, -32002, Value::Null),
        }
        if n == 5 {
            c.status(&edit, "in_progress");
            c.status(&edit, "completed");
            assert_eq!(fs::read_to_string(&path).unwrap(), "created");
        } else {
            c.status(&edit, "failed");
            assert!(!path.exists());
        }
        c.answer("结束");
        c.finished(n, "结束");
    }
}

#[test]
fn a_single_worker_read_uses_the_same_editor_session() {
    let (mut c, id) = editor();
    c.prompt(3, &id, "请子代理读取");
    c.tool(
        "spawn_agent",
        json!({"description":"读草稿","prompt":"检查草稿"}),
    );
    let spawn = c.update("tool_call");
    let (wait, worker, _) = c.wait_for_worker(&spawn);
    Client::reply_tool(worker, "read", json!({"path":"a.txt"}));
    let req = request(&c, &id);
    reply(&mut c, &req, "子代理可见的草稿");
    assert!(c.answer("已查看").to_string().contains("子代理可见的草稿"));
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    c.answer("已完成");
    c.finished(3, "已完成");
}

#[test]
fn worker_approval_previews_the_draft_and_rechecks_editor_and_disk_versions() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    let draft = "甲\n草稿";
    let updated = "甲\n新内容";
    for (n, choice, buffer, disk, expected) in [
        (3, "reject", draft, "磁盘原文", "未获得用户授权"),
        (4, "allow", "并发编辑", "磁盘原文", "重新 read"),
        (5, "allow", draft, "磁盘并发修改", "重新 read"),
        (6, "allow", draft, "磁盘原文", "exit=0"),
    ] {
        fs::write(&file, "磁盘原文").unwrap();
        c.prompt(n, &id, "请子代理编辑文件");
        c.tool(
            "spawn_agent",
            json!({"description":"编辑","prompt":"修改 a.txt"}),
        );
        let (wait, worker, initial) = c.wait_for_worker(&c.update("tool_call"));
        for name in ["write", "update"] {
            assert!(tool_schema(&initial, name).is_some(), "{name}");
        }
        Client::reply_tool(worker, "read", json!({"path":"a.txt"}));
        let read = request(&c, &id);
        reply(&mut c, &read, draft);
        let messages = c.tool(
            "update",
            json!({"path":"a.txt","edits":[{"oldText":"草稿","newText":"新内容"}]}),
        );
        assert!(messages.to_string().contains("草稿"));
        let permission = c.recv();
        assert_eq!(
            permission["method"], "session/request_permission",
            "{permission}"
        );
        assert_eq!(permission["params"]["sessionId"], id);
        let diff = &permission["params"]["toolCall"]["content"][0];
        assert_eq!(diff["oldText"], draft);
        assert_eq!(diff["newText"], updated);
        c.send(json!({"jsonrpc":"2.0","id":permission["id"],
            "result":{"outcome":{"outcome":"selected","optionId":choice}}}));
        if choice == "allow" {
            let check = request(&c, &id);
            fs::write(&file, disk).unwrap();
            reply(&mut c, &check, buffer);
            if expected == "exit=0" {
                let write = write_request(&c, &id, updated);
                acknowledge(&mut c, &write);
            }
        }
        let messages = c.answer("已处理");
        let result = messages.as_array().unwrap().last().unwrap();
        assert!(
            result["content"].as_str().unwrap().contains(expected),
            "{result}"
        );
        c.update("agent_message_chunk");
        c.status(&wait, "completed");
        c.answer("已结束");
        c.finished(n, "已结束");
        assert_eq!(fs::read_to_string(&file).unwrap(), disk);
    }
}

#[test]
fn worker_write_does_not_advance_the_parents_read_version() {
    let mut c =
        Client::new_with_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    let id = c.session("work");
    c.prompt(3, &id, "检查同一文件的并发修改");
    let (parent, read_request) = read(&c, &id);
    reply(&mut c, &read_request, "a\nb");
    c.status(&parent, "completed");
    c.tool(
        "spawn_agent",
        json!({"description":"编辑","prompt":"修改 a.txt"}),
    );
    let (wait, worker, _) = c.wait_for_worker(&c.update("tool_call"));
    Client::reply_tool(worker, "read", json!({"path":"a.txt"}));
    let read_request = request(&c, &id);
    reply(&mut c, &read_request, "a\nb");
    c.tool("write", json!({"path":"a.txt","content":"child"}));
    let check = request(&c, &id);
    reply(&mut c, &check, "a\nb");
    let write = write_request(&c, &id, "child");
    acknowledge(&mut c, &write);
    c.answer("已修改");
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    let edit = start_update(&c, "b");
    let check = request(&c, &id);
    reply(&mut c, &check, "child");
    assert!(c.status(&edit, "failed").to_string().contains("重新 read"));
    c.answer("需重新读取");
    c.finished(3, "需重新读取");
}

#[test]
fn yolo_worker_creates_through_the_editor_and_never_retries_unknown_writes_on_disk() {
    let mut c = Client::new_with_capabilities(
        json!({"subagents":{}, "fs":{"readTextFile":true,"writeTextFile":true}}),
    );
    let id = c.session("work");
    for (n, status) in [(3, "failed"), (4, "completed")] {
        if n == 4 {
            let config = c.root.join("work/.goldbot");
            fs::create_dir_all(&config).unwrap();
            fs::write(config.join("verify.toml"), "commands = ['echo checked']").unwrap();
        }
        let (child, wait, worker) = launch(&mut c, &id, n);
        Client::reply_tool(worker, "write", json!({"path":"a.txt","content":"新文件"}));
        let (call, check) = worker_request(&c, &child, "write");
        assert_eq!(check["method"], "fs/read_text_file");
        fail(&mut c, &check, -32002, Value::Null);
        let write = write_request(&c, &child, "新文件");
        if status == "failed" {
            fail(&mut c, &write, -32603, Value::Null);
        } else {
            acknowledge(&mut c, &write);
        }
        c.status(&call, status);
        c.answer("已处理");
        child_message(&c, &child, "已处理");
        assert_eq!(c.update("subagent_update")["sessionId"], child);
        c.status(&wait, "completed");
        c.answer("已结束");
        // 新文件只存在于编辑器，父会话不能在旧磁盘内容上报告验证通过。
        let message = c.update("agent_message_chunk");
        assert_eq!(
            message.to_string().contains("请保存后重新验证"),
            n == 4,
            "{message}"
        );
        assert_eq!(c.result(n)["stopReason"], "end_turn");
        assert!(!c.root.join("work/a.txt").exists());
    }
}

#[test]
fn default_yolo_rechecks_the_buffer_before_writing_without_a_permission_request() {
    let mut c =
        Client::new_with_capabilities(json!({"fs":{"readTextFile":true,"writeTextFile":true}}));
    let id = c.session("work");
    let file = c.root.join("work/a.txt");
    fs::write(&file, "磁盘原文").unwrap();
    let draft = "甲\n草稿";
    for (n, current) in [(3, "甲\n并发编辑"), (4, draft)] {
        c.prompt(n, &id, "更新草稿");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, draft);
        c.status(&call, "completed");
        let edit = start_update(&c, "草稿");
        assert_eq!(edit["content"][0]["oldText"], draft);
        // 默认模式直接请求版本复核，发生冲突时不得发出写请求。
        let check = request(&c, &id);
        reply(&mut c, &check, current);
        if current == draft {
            c.status(&edit, "in_progress");
            let write = write_request(&c, &id, "甲\n新内容");
            acknowledge(&mut c, &write);
            c.status(&edit, "completed");
        } else {
            c.status(&edit, "failed");
        }
        c.answer("结束");
        c.finished(n, "结束");
        assert_eq!(fs::read_to_string(&file).unwrap(), "磁盘原文");
    }
}

#[test]
fn editor_writes_preserve_unsaved_text_and_recheck_the_last_acknowledged_version() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    fs::write(&file, "本机旧版本").unwrap();
    c.prompt(3, &id, "继续编辑草稿");
    let draft = "\u{feff}甲\r\n草稿\r\n丙";
    let (call, req) = read(&c, &id);
    reply(&mut c, &req, draft);
    c.status(&call, "completed");
    let edit = start_update(&c, "草稿");
    let updated = "\u{feff}甲\r\n新内容\r\n丙";
    assert_eq!(edit["content"][0]["oldText"], draft);
    assert_eq!(edit["content"][0]["newText"], updated);
    c.permission(&edit, "allow_always");
    let req = request(&c, &id);
    reply(&mut c, &req, draft);
    c.status(&edit, "in_progress");
    let req = write_request(&c, &id, updated);
    // SDK 兼容返回 null 的客户端。只更新编辑器缓冲区，磁盘仍保持原状。
    c.send(json!({"jsonrpc":"2.0","id":req["id"],"result":null}));
    c.status(&edit, "completed");
    assert_eq!(fs::read_to_string(&file).unwrap(), "本机旧版本");

    c.tool(
        "update",
        json!({"path":"a.txt","edits":[{"oldText":"丙","newText":"完成"}]}),
    );
    let edit = c.update("tool_call");
    assert_eq!(edit["content"][0]["oldText"], updated);
    let req = request(&c, &id);
    // 等待复核期间自动保存了第一项修改，不能误报为第三方冲突。
    fs::write(&file, updated).unwrap();
    reply(&mut c, &req, updated);
    c.status(&edit, "in_progress");
    let saved = "\u{feff}甲\r\n新内容\r\n完成";
    let req = write_request(&c, &id, saved);
    // 本次编辑器决定保存。之后的预览和审批必须以第二版为准。
    fs::write(&file, saved).unwrap();
    acknowledge(&mut c, &req);
    c.status(&edit, "completed");

    c.tool("write", json!({"path":"a.txt","content":saved}));
    let unchanged = c.update("tool_call");
    assert_eq!(unchanged["content"][0]["oldText"], saved);
    c.permission(&unchanged, "allow");
    let req = request(&c, &id);
    reply(&mut c, &req, saved);
    c.status(&unchanged, "in_progress");
    c.status(&unchanged, "completed");
    let messages = c.answer("好");
    assert!(!messages.to_string().contains("本机旧版本"));
    c.finished(3, "好");
    assert_eq!(fs::read_to_string(file).unwrap(), saved);
}

#[test]
fn editor_write_rejects_buffer_and_disk_conflicts_and_respects_denial() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    let draft = "甲\n草稿";
    for n in 3..=7 {
        fs::write(&file, "磁盘").unwrap();
        c.prompt(n, &id, "修改草稿");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, draft);
        c.status(&call, "completed");
        let edit = start_update(&c, "草稿");
        c.permission(&edit, if n == 3 { "reject" } else { "allow" });
        if n != 3 {
            let req = request(&c, &id);
            match n {
                4 => reply(&mut c, &req, "甲\n其他编辑"),
                5 => fail(&mut c, &req, -32601, Value::Null),
                6 => {
                    fs::write(&file, "磁盘冲突").unwrap();
                    reply(&mut c, &req, draft);
                    c.status(&edit, "in_progress");
                }
                _ => {
                    reply(&mut c, &req, draft);
                    c.status(&edit, "in_progress");
                    let req = write_request(&c, &id, "甲\n新内容");
                    fs::write(&file, "磁盘冲突").unwrap();
                    acknowledge(&mut c, &req);
                }
            }
        }
        c.status(&edit, "failed");
        assert!(!c.answer("停止").to_string().contains("磁盘冲突"));
        c.finished(n, "停止");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if n >= 6 { "磁盘冲突" } else { "磁盘" }
        );
    }
}

fn begin_create(c: &mut Client, id: &str, prompt: u64) -> (Value, Value) {
    c.prompt(prompt, id, "创建文件");
    c.tool("write", json!({"path":"a.txt","content":"新文件"}));
    let edit = c.update("tool_call");
    c.permission(&edit, "allow");
    let read = request(c, id);
    fail(c, &read, -32002, Value::Null);
    c.status(&edit, "in_progress");
    let write = write_request(c, id, "新文件");
    (edit, write)
}

#[test]
fn editor_errors_do_not_fall_back_to_local_creation_or_leak_error_details() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    for (i, code) in [-32601, -32800, -32603].into_iter().enumerate() {
        let n = i as u64 + 3;
        let (edit, write) = begin_create(&mut c, &id, n);
        fail(&mut c, &write, code, json!({"private":"secret-message"}));
        let result = c.status(&edit, "failed");
        // 未知结果也包括创建请求，必须先显式读取才能再次请求写入。
        c.tool("write", json!({"path":"a.txt","content":"再试"}));
        let retry = c.update("tool_call");
        c.status(&retry, "failed");
        for value in [result, c.answer("结束")] {
            let text = value.to_string();
            assert!(!text.contains("secret-message") && !text.contains("private-editor-error"));
        }
        c.finished(n, "结束");
        assert!(!file.exists());
    }
}

#[test]
fn cancelling_editor_write_sends_cancellation_and_ignores_late_success() {
    let (mut c, id) = writable_editor(true);
    let (edit, write) = begin_create(&mut c, &id, 3);
    c.cancel(&id);
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], write["id"]);
    c.status(&edit, "failed");
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    acknowledge(&mut c, &write);
    let (edit, write) = begin_create(&mut c, &id, 4);
    acknowledge(&mut c, &write);
    c.status(&edit, "completed");
    c.answer("好");
    c.finished(4, "好");
    assert!(!c.root.join("work/a.txt").exists());
}

#[test]
fn cancellation_before_and_after_editor_write_preserves_only_acknowledged_edits() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    fs::write(&file, "磁盘原文").unwrap();
    let mut edits = Vec::new();
    for n in [3, 4] {
        c.prompt(n, &id, "修改草稿");
        let (call, req) = read(&c, &id);
        reply(&mut c, &req, "甲\n草稿");
        c.status(&call, "completed");
        let edit = start_update(&c, "草稿");
        edits.push(edit["toolCallId"].clone());
        c.permission(&edit, "allow");
        let check = request(&c, &id);
        if n == 3 {
            // 审批通过但版本复核未结束，不应发出任何写请求。
            c.cancel(&id);
            let cancel = c.recv();
            assert_eq!(cancel["method"], "$/cancel_request");
            assert_eq!(cancel["params"]["requestId"], check["id"]);
            c.status(&edit, "failed");
            assert_eq!(c.result(n)["stopReason"], "cancelled");
            reply(&mut c, &check, "甲\n草稿");
            assert_eq!(fs::read_to_string(&file).unwrap(), "磁盘原文");
        } else {
            reply(&mut c, &check, "甲\n草稿");
            c.status(&edit, "in_progress");
            let write = write_request(&c, &id, "甲\n新内容");
            fs::write(&file, "甲\n新内容").unwrap();
            acknowledge(&mut c, &write);
            c.status(&edit, "completed");
            // 模型接到写入结果后的取消不应把成功的工具改判失败，也不能撤回编辑器保存。
            let (_pending, _) = c.accept();
            c.cancel(&id);
            assert_eq!(c.result(n)["stopReason"], "cancelled");
            assert_eq!(fs::read_to_string(&file).unwrap(), "甲\n新内容");
        }
    }
    let (_, replay) = c.reload(&id, &c.root.join("work"));
    let final_states: Vec<_> = replay
        .iter()
        .filter(|event| {
            event["sessionUpdate"] == "tool_call_update" && edits.contains(&event["toolCallId"])
        })
        .filter_map(|event| event["status"].as_str())
        .filter(|status| matches!(*status, "completed" | "failed"))
        .collect();
    assert_eq!(final_states, ["failed", "completed"]);
}

#[test]
fn write_only_client_must_publish_the_requested_content_on_disk() {
    let (mut c, id) = writable_editor(false);
    let file = c.root.join("work/a.txt");
    fs::write(&file, "甲\n原文").unwrap();
    for n in 3..=4 {
        c.prompt(n, &id, "修改文件");
        c.tool("read", json!({"path":"a.txt"}));
        let read = c.update("tool_call");
        c.status(&read, "in_progress");
        assert!(c.status(&read, "completed").to_string().contains("原文"));
        let edit = start_update(&c, "原文");
        c.permission(&edit, "allow");
        c.status(&edit, "in_progress");
        let write = write_request(&c, &id, "甲\n新内容");
        if n == 4 {
            fs::write(&file, "甲\n新内容").unwrap();
        }
        acknowledge(&mut c, &write);
        c.status(&edit, if n == 4 { "completed" } else { "failed" });
        c.answer("结束");
        c.finished(n, "结束");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if n == 4 {
                "甲\n新内容"
            } else {
                "甲\n原文"
            }
        );
    }
}

#[test]
fn verification_only_checks_acknowledged_editor_text_after_it_reaches_disk() {
    let (mut c, id) = writable_editor(true);
    let project = c.root.join("work");
    let file = project.join("a.txt");
    let config = project.join(".goldbot");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("verify.toml"), "commands = [\"echo checked\"]").unwrap();
    for n in [3, 4, 5] {
        if n == 3 {
            // 不存在的文件也必须参与验证范围，否则会把未落盘的新增文件漏掉。
            let (edit, write) = begin_create(&mut c, &id, n);
            acknowledge(&mut c, &write);
            c.status(&edit, "completed");
        } else {
            fs::write(&file, "甲\n旧内容").unwrap();
            c.prompt(n, &id, "修改文件");
            let (call, req) = read(&c, &id);
            reply(&mut c, &req, "甲\n草稿");
            c.status(&call, "completed");
            let edit = start_update(&c, "草稿");
            c.permission(&edit, "allow");
            let check = request(&c, &id);
            reply(&mut c, &check, "甲\n草稿");
            c.status(&edit, "in_progress");
            let write = write_request(&c, &id, "甲\n新内容");
            acknowledge(&mut c, &write);
            c.status(&edit, "completed");
            if n == 5 {
                // 客户端在写请求返回后才自动保存。
                fs::write(&file, "甲\n新内容").unwrap();
            }
        }
        c.answer("编辑完成");
        if n == 5 {
            let check = c.update("tool_call");
            assert_eq!(check["rawInput"]["command"], "echo checked");
            c.permission(&check, "allow");
            c.status(&check, "in_progress");
            c.status(&check, "completed");
        }
        let final_chunk = c.update("agent_message_chunk");
        let message = final_chunk["content"]["text"].as_str().unwrap();
        assert_eq!(message.contains("自动验证通过"), n == 5, "{message}");
        assert_eq!(message.contains("请保存后重新验证"), n != 5, "{message}");
        assert_eq!(message.matches("编辑完成").count(), 1);
        assert_eq!(c.result(n)["stopReason"], "end_turn");
    }
}

#[test]
fn unread_update_reads_editor_buffer_on_demand_and_respects_approval_conflicts() {
    let (mut c, id) = writable_editor(true);
    let file = c.root.join("work/a.txt");
    fs::write(&file, "磁盘旧稿\n").unwrap();
    let draft = "第一行\n草稿\n第三行\n";
    let expected = "第一行\n新内容\n第三行\n";

    // 未提前调用 read 时，update 直接向编辑器读取缓冲区生成预览；审批期间若缓冲区被修改须拒绝写入。
    for (n, verify_reply, ok) in [(3, "第一行\n并发改写\n第三行\n", false), (4, draft, true)]
    {
        c.prompt(n, &id, "直接修改草稿");
        c.tool(
            "update",
            json!({"path":"a.txt","edits":[{"oldText":"草稿","newText":"新内容"}]}),
        );
        let initial_read = request(&c, &id);
        reply(&mut c, &initial_read, draft);
        let edit = c.update("tool_call");
        assert_eq!(edit["content"][0]["oldText"], draft);
        assert_eq!(edit["content"][0]["newText"], expected);
        c.permission(&edit, "allow");
        let check = request(&c, &id);
        reply(&mut c, &check, verify_reply);
        if ok {
            c.status(&edit, "in_progress");
            let write = write_request(&c, &id, expected);
            acknowledge(&mut c, &write);
            c.status(&edit, "completed");
        } else {
            c.status(&edit, "failed");
        }
        c.answer("完成");
        c.finished(n, "完成");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "磁盘旧稿\n");
}
