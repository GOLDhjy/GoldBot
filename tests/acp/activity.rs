//! 运行时事件通过真实 stdio 连接验证。用量是上下文快照，压缩和子任务保留稳定标识供回放。

use std::{fs, io::Write, net::TcpStream};

use serde_json::{Value, json};

use super::{Client, tool_schema};

fn usage(c: &Client, id: &str) -> Value {
    let msg = c.recv_raw();
    assert_eq!(msg["params"]["sessionId"], id, "{msg}");
    let update = &msg["params"]["update"];
    assert_eq!(update["sessionUpdate"], "usage_update", "{msg}");
    assert!(update["used"].as_u64().unwrap() > 0);
    update.clone()
}

#[test]
fn usage_tracks_the_current_window_separately_from_cumulative_tokens_and_history() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "128000")]);
    let id = c.session("budget");
    assert_eq!(
        c.recv_raw()["params"]["update"]["sessionUpdate"],
        "available_commands_update"
    );
    c.prompt(3, &id, "输入");
    let first = usage(&c, &id);
    assert_eq!(first["size"], 128000);
    c.answer(&"输出".repeat(1024));
    let next = usage(&c, &id);
    assert_eq!(next["size"], 128000);
    assert_ne!(next["used"], first["used"]);
    c.finished(3, &"输出".repeat(1024));
    assert!(!c.history(&id).to_string().contains("usage_update"));
}

fn start_compaction() -> (Client, String, std::net::TcpStream, Value) {
    let mut c = Client::start(
        None,
        &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "100")],
        json!({"session":{"compaction":{}}}),
    );
    let id = c.session("compact");
    for i in 1..=3 {
        c.prompt(10 + i, &id, "较早消息");
        c.answer("旧答复");
        c.finished(10 + i, "旧答复");
    }
    c.prompt(14, &id, "新任务");
    let (stream, req) = c.accept();
    assert!(req.get("tools").is_none());
    let start = c.update("compaction_update");
    assert_eq!(start["status"], "in_progress");
    (c, id, stream, start["compactionId"].clone())
}

#[test]
fn compaction_starts_before_summary_and_replays_only_for_negotiated_clients() {
    let (mut c, id, stream, key) = start_compaction();
    Client::reply(stream, "模型内部摘要");
    let done = c.update("compaction_update");
    assert_eq!(done["compactionId"], key);
    assert_eq!(done["status"], "completed");
    assert!(!done.to_string().contains("模型内部摘要"));
    assert!(c.answer("继续").to_string().contains("模型内部摘要"));
    c.finished(14, "继续");
    let cwd = c.root.join("compact");
    let (_, updates) = c.reload(&id, &cwd);
    let states: Vec<_> = updates
        .iter()
        .filter(|u| u["compactionId"] == key)
        .map(|u| u["status"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["in_progress", "completed"]);
    let mut other = Client::with_memory(Some(c.root.join("home")));
    let (_, replay) = other.reload(&id, &cwd);
    assert_eq!(replay.len(), 8);
    assert!(
        replay
            .iter()
            .all(|u| u["sessionUpdate"] != "compaction_update")
    );
}

#[test]
fn cancellation_terminates_a_pending_compaction_without_replacing_the_context() {
    let (mut c, id, _stream, key) = start_compaction();
    c.cancel(&id);
    let cancelled = c.update("compaction_update");
    assert_eq!(cancelled["compactionId"], key);
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(c.result(14)["stopReason"], "cancelled");
    let saved = c.history(&id).to_string();
    assert!(!saved.contains("[Context compacted]"));
    assert!(saved.contains("较早消息"));
}

fn spawn_worker(c: &mut Client, id: &str) -> (String, TcpStream, TcpStream) {
    c.tool(
        "spawn_agent",
        json!({"description":"分析草稿","prompt":"检查草稿"}),
    );
    started_worker(c, id, "spawn_agent")
}

fn started_worker(c: &Client, id: &str, tool: &str) -> (String, TcpStream, TcpStream) {
    let spawn = c.update("tool_call");
    assert_eq!(spawn["name"], tool);
    c.status(&spawn, "in_progress");
    let mut child = None;
    for _ in 0..2 {
        let msg = c.recv();
        assert_eq!(msg["params"]["sessionId"], id);
        let update = &msg["params"]["update"];
        match update["sessionUpdate"].as_str().unwrap() {
            "subagent_update" => {
                assert_eq!(update["state"]["state"], "running", "{update}");
                assert!(update["title"].as_str().unwrap().contains("分析草稿"));
                child = Some(update["sessionId"].as_str().unwrap().to_owned());
            }
            "tool_call_update" => {
                assert_eq!(update["toolCallId"], spawn["toolCallId"]);
                assert_eq!(update["status"], "completed");
            }
            _ => panic!("未知更新 {update}"),
        }
    }
    let child = child.unwrap();
    assert_ne!(child, id);
    let mut calls = [c.accept(), c.accept()];
    calls.sort_by_key(|(_, req)| tool_schema(req, "wait_agent").is_none());
    let [(parent, _), (worker, _)] = calls;
    (child, parent, worker)
}

pub(super) fn launch(c: &mut Client, id: &str, request: u64) -> (String, Value, TcpStream) {
    c.prompt(request, id, "派发");
    let (child, parent, worker) = spawn_worker(c, id);
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    let wait = c.update("tool_call");
    c.status(&wait, "in_progress");
    (child, wait, worker)
}

// 宿主请求和活动通知可能按任意顺序送达，两者必须携带相同的子会话标识。
pub(super) fn worker_request(c: &Client, child: &str, name: &str) -> (Value, Value) {
    let mut pair = [c.recv(), c.recv()];
    pair.sort_by_key(|m| m["method"] != "session/update");
    let [event, req] = pair;
    assert_eq!(event["params"]["sessionId"], child);
    assert_eq!(req["params"]["sessionId"], child);
    let call = &event["params"]["update"];
    assert_eq!(call["sessionUpdate"], "tool_call");
    assert_eq!(call["name"], name);
    (call.clone(), req)
}

pub(super) fn child_message(c: &Client, child: &str, text: &str) {
    let msg = c.recv();
    assert_eq!(msg["params"]["sessionId"], child, "{msg}");
    let update = &msg["params"]["update"];
    assert_eq!(update["sessionUpdate"], "agent_message_chunk");
    assert_eq!(update["content"]["text"], text);
}

#[test]
fn resumed_worker_reuses_its_id_and_sends_only_structured_status() {
    let mut c = Client::new_with_capabilities(json!({"subagents":{}, "session":{"notices":{}}}));
    let id = c.session("resume-worker");
    let (child, wait, worker) = launch(&mut c, &id, 3);
    Client::reply(worker, "初稿");
    child_message(&c, &child, "初稿");
    assert_eq!(c.update("subagent_update")["sessionId"], child);
    c.status(&wait, "completed");
    c.tool("resume_agent", json!({"agent_id":1,"message":"复核"}));
    let (resumed, parent, worker) = started_worker(&c, &id, "resume_agent");
    assert_eq!(resumed, child);
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    let wait = c.update("tool_call");
    c.status(&wait, "in_progress");
    Client::reply(worker, "复核通过");
    child_message(&c, &child, "复核通过");
    let ended = c.update("subagent_update");
    assert_eq!(ended["sessionId"], child);
    assert_eq!(ended["state"]["stopReason"], "end_turn");
    c.status(&wait, "completed");
    c.answer("完成");
    c.finished(3, "完成");
}

#[test]
fn failed_repair_closes_the_worker_before_the_parent_turn_ends() {
    let mut c = Client::new_with_capabilities(json!({"subagents":{}}));
    let id = c.agent_session("repair");
    let cwd = c.root.join("repair");
    let config = cwd.join(".goldbot");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("verify.toml"), "commands = [\"exit 7\"]").unwrap();
    c.prompt(3, &id, "写入");
    c.tool("write", json!({"path":"note.txt","content":"ok"}));
    for status in ["completed", "failed"] {
        let call = c.update("tool_call");
        c.permission(&call, "allow");
        c.status(&call, "in_progress");
        c.status(&call, status);
        if status == "completed" {
            c.answer("已写入");
        }
    }
    // 保持子任务的请求挂起。修复阶段的主模型调用失败时，仍要发出子任务终态。
    let (child, mut parent, _worker) = spawn_worker(&mut c, &id);
    write!(
        parent,
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    drop(parent);
    let message = c.update("agent_message_chunk");
    assert!(
        message["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动修复中断")
    );
    let ended = c.update("subagent_update");
    assert_eq!(ended["sessionId"], child);
    assert_eq!(ended["state"]["stopReason"], "cancelled");
    assert_eq!(c.result(3)["stopReason"], "end_turn");
    let (_, replay) = c.reload(&id, &cwd);
    assert!(replay.contains(&ended));
}

#[test]
fn worker_association_precedes_file_traffic_and_cancellation_closes_the_child() {
    let mut c = Client::new_with_capabilities(json!({"subagents":{}, "fs":{"readTextFile":true}}));
    let id = c.session("workers");
    let (child, wait, worker) = launch(&mut c, &id, 3);
    Client::reply_tool(worker, "read", json!({"path":"draft"}));
    // 文件 RPC 与进度由两个通道独立送达。都必须使用已登记的子会话 ID。
    let mut call = None;
    let mut result = None;
    let mut got_request = false;
    let mut live = Vec::new();
    while result.is_none() {
        let msg = c.recv_raw();
        if msg["params"]["sessionId"] == id {
            assert_eq!(msg["params"]["update"]["sessionUpdate"], "usage_update");
            continue;
        }
        assert_eq!(msg["params"]["sessionId"], child, "{msg}");
        if msg["method"] == "fs/read_text_file" {
            assert!(!got_request);
            got_request = true;
            c.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":"草稿正文"}}));
            continue;
        }
        let update = &msg["params"]["update"];
        match update["sessionUpdate"].as_str().unwrap() {
            "usage_update" => assert!(update["size"].is_u64()),
            "tool_call" => {
                assert_eq!(update["name"], "read");
                assert_eq!(update["status"], "in_progress");
                call = Some(update["toolCallId"].clone());
            }
            "tool_call_update" => {
                assert_eq!(update["status"], "completed");
                assert_eq!(update["toolCallId"], call.clone().unwrap());
                assert!(!update.to_string().contains("草稿正文"));
                result = Some(update.clone());
            }
            _ => panic!("意外子会话消息 {msg}"),
        }
        live.push(update.clone());
    }
    assert!(got_request);
    assert!(c.answer("已检查").to_string().contains("草稿正文"));
    child_message(&c, &child, "已检查");
    let ended = c.update("subagent_update");
    assert_eq!(ended["sessionId"], child);
    assert_eq!(ended["state"]["state"], "idle");
    assert_eq!(ended["state"]["stopReason"], "end_turn");
    c.status(&wait, "completed");
    c.answer("完成");
    c.finished(3, "完成");
    let (second, wait, _worker) = launch(&mut c, &id, 4);
    assert_ne!(second, child);
    c.cancel(&id);
    let ended = c.update("subagent_update");
    assert_eq!(ended["sessionId"], second);
    assert_eq!(ended["state"]["stopReason"], "cancelled");
    c.status(&wait, "failed");
    assert_eq!(c.result(4)["stopReason"], "cancelled");
    c.request(
        61,
        "session/load",
        json!({"sessionId":id,"cwd":c.root.join("workers"),"mcpServers":[]}),
    );
    let mut replay = Vec::new();
    let mut child_replay = Vec::new();
    loop {
        let msg = c.recv_raw();
        if msg["id"] == 61 {
            assert!(msg.get("result").is_some());
            break;
        }
        let update = msg["params"]["update"].clone();
        let target = msg["params"]["sessionId"].as_str().unwrap();
        if target == id {
            replay.push(update);
        } else if target == child {
            child_replay.push(update);
        } else {
            assert_eq!(target, second);
        }
    }
    assert!(
        child_replay
            .iter()
            .any(|u| u["sessionUpdate"] == "usage_update")
    );
    assert_eq!(child_replay.last().unwrap()["content"]["text"], "已检查");
    for update in live {
        assert!(child_replay.contains(&update));
    }
    let workers: Vec<_> = replay
        .iter()
        .filter(|u| u["sessionUpdate"] == "subagent_update")
        .collect();
    assert_eq!(workers.len(), 4);
    assert_eq!(workers[0]["sessionId"], child);
    assert_eq!(workers[3]["sessionId"], second);
    let mut old = Client::with_memory(Some(c.root.join("home")));
    let (_, legacy) = old.reload(&id, &c.root.join("workers"));
    assert!(
        legacy
            .iter()
            .all(|u| u["sessionUpdate"] != "subagent_update")
    );
}

#[test]
fn cancellation_finishes_all_parallel_worker_tools_before_idle_and_replays_in_order() {
    let mut c = Client::new_with_capabilities(json!({"subagents":{}, "fs":{"readTextFile":true}}));
    let id = c.session("parallel-worker");
    let (child, wait, worker) = launch(&mut c, &id, 3);
    let reads =
        ["first.txt", "second.txt"].map(|path| super::function_call("read", json!({"path":path})));
    Client::reply_message(
        worker,
        json!({"role":"assistant","content":null,"tool_calls":reads}),
    );

    // 独立等待两个文件请求和两个工具开始事件。保持请求挂起，避免依赖调度顺序或定时休眠。
    let mut requests = Vec::new();
    let mut calls = Vec::new();
    let mut live = Vec::new();
    while requests.len() < reads.len() || calls.len() < reads.len() {
        let msg = c.recv();
        let params = &msg["params"];
        assert_eq!(params["sessionId"], child, "{msg}");
        if msg["method"] == "fs/read_text_file" {
            assert!(!requests.contains(&msg["id"]));
            requests.push(msg["id"].clone());
        } else {
            assert_eq!(msg["method"], "session/update");
            let update = &params["update"];
            assert_eq!(update["sessionUpdate"], "tool_call");
            assert_eq!(update["name"], "read");
            assert_eq!(update["status"], "in_progress");
            assert!(update["toolCallId"].is_string());
            assert!(!calls.contains(&update["toolCallId"]));
            calls.push(update["toolCallId"].clone());
            live.push(params.clone());
        }
    }
    assert_eq!(requests.len(), reads.len());
    assert_eq!(calls.len(), reads.len());

    c.cancel(&id);
    let mut cancelled = Vec::new();
    let mut idle = false;
    let mut wait_failed = false;
    loop {
        let msg = c.recv();
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "cancelled");
            break;
        }
        let params = &msg["params"];
        if msg["method"] == "$/cancel_request" {
            let request = &params["requestId"];
            assert!(requests.contains(request) && !cancelled.contains(request));
            cancelled.push(request.clone());
            continue;
        }
        assert_eq!(msg["method"], "session/update", "{msg}");
        let update = &params["update"];
        if params["sessionId"] == child {
            assert!(!idle, "子任务结束后仍收到工具事件 {msg}");
            assert_eq!(update["sessionUpdate"], "tool_call_update");
            assert_eq!(update["status"], "failed");
            assert_eq!(update["rawOutput"]["exitCode"], -1);
            let index = calls
                .iter()
                .position(|call| call == &update["toolCallId"])
                .expect("工具必须已开始且仅结束一次");
            calls.swap_remove(index);
        } else {
            assert_eq!(params["sessionId"], id);
            if update["sessionUpdate"] == "subagent_update" {
                assert!(calls.is_empty() && !idle, "{msg}");
                assert_eq!(update["sessionId"], child);
                assert_eq!(update["state"]["state"], "idle");
                assert_eq!(update["state"]["stopReason"], "cancelled");
                idle = true;
            } else {
                assert!(idle && !wait_failed, "{msg}");
                assert_eq!(update["sessionUpdate"], "tool_call_update");
                assert_eq!(update["toolCallId"], wait["toolCallId"]);
                assert_eq!(update["status"], "failed");
                wait_failed = true;
            }
        }
        live.push(params.clone());
    }
    assert!(idle && wait_failed);
    assert_eq!(cancelled.len(), requests.len());

    // 模拟客户端迟到的成功回执。重新加载时只应重放已配对的工具、子会话终态与父调用终态。
    for request in requests {
        c.send(json!({"jsonrpc":"2.0","id":request,"result":{"content":"late-worker-content"}}));
    }
    c.request(
        61,
        "session/load",
        json!({"sessionId":id,"cwd":c.root.join("parallel-worker"),"mcpServers":[]}),
    );
    let mut replay = Vec::new();
    loop {
        let msg = c.recv();
        if msg["id"] == 61 {
            assert!(msg.get("result").is_some(), "{msg}");
            break;
        }
        assert_eq!(msg["method"], "session/update", "{msg}");
        assert!(!msg.to_string().contains("late-worker-content"));
        let params = &msg["params"];
        let update = &params["update"];
        if params["sessionId"] == child
            || (update["sessionUpdate"] == "subagent_update" && update["state"]["state"] == "idle")
            || (update["toolCallId"] == wait["toolCallId"] && update["status"] == "failed")
        {
            replay.push(params.clone());
        }
    }
    assert_eq!(replay, live);
}
