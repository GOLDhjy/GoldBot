//! 恢复会话和更新标题共用持久化记录，标题通知不会混入对话历史。

use std::{thread, time::Instant};

use serde_json::json;

use super::{Client, WAIT, tool_schema};

impl Client {
    fn request_title(&mut self, request: u64, id: &str, title: &str) {
        self.request(
            request,
            "session/set_title",
            json!({"sessionId":id,"title":title}),
        );
    }
}

#[test]
fn resume_restores_context_and_options_without_replaying_messages() {
    let mut c = Client::new();
    let id = c.session("resume");
    let cwd = c.root.join("resume");
    c.prompt(3, &id, "上一个问题");
    c.answer("第一轮回复");
    c.finished(3, "第一轮回复");
    c.request(4, "session/close", json!({"sessionId":id}));
    c.result(4);

    c.request(
        5,
        "session/resume",
        json!({"sessionId":id,"cwd":c.root,"mcpServers":[]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32002);
    c.request(
        6,
        "session/resume",
        json!({
            "sessionId":id, "cwd":cwd, "mcpServers":[],
            "configOptions":[{"configId":"mode","value":"plan"}]
        }),
    );
    // 直接收到结果，前面没有历史回放。
    let resumed = c.result(6);
    assert_eq!(resumed["modes"]["currentModeId"], "plan");
    c.prompt(7, &id, "继续");
    let messages = c.answer("第二轮回复");
    assert_eq!(messages[1]["content"], "上一个问题");
    assert_eq!(messages[2]["content"], "第一轮回复");
    assert_eq!(messages[3]["content"], "继续");
    c.finished(7, "第二轮回复");
    let (loaded, replay) = c.reload(&id, &cwd);
    assert_eq!(resumed["configOptions"], loaded["configOptions"]);
    assert_eq!(replay.len(), 4);
    assert_eq!(replay[3]["content"]["text"], "第二轮回复");
}

#[test]
fn title_changes_during_turn_use_its_lease_and_survive_the_first_prompt() {
    let mut c = Client::new();
    let id = c.session("title");
    let mut peer = Client::with_memory(Some(c.root.join("home")));
    c.prompt(3, &id, "首个问题");
    let (stream, _) = c.accept();
    peer.request_title(4, &id, "冲突");
    assert_eq!(peer.recv()["error"]["code"], -32600);
    c.request_title(5, &id, "  手动\n 命名  ");
    assert_eq!(c.update("session_info_update")["title"], "手动 命名");
    assert_eq!(c.result(5)["title"], "手动 命名");
    let saved = c.history(&id);
    assert_eq!(saved["title"], "手动 命名");
    assert_eq!(saved["history"], json!([]));
    Client::reply(stream, "收到");
    c.finished(3, "收到");
    peer.request(6, "session/list", json!({}));
    assert_eq!(peer.result(6)["sessions"][0]["title"], "手动 命名");

    // 列表里的会话无需激活。另一个进程更新后，当前连接的旧版本不能覆盖它。
    peer.request_title(7, &id, "新标题");
    assert_eq!(peer.result(7)["title"], "新标题");
    peer.prompt(8, &id, "未激活");
    assert_eq!(peer.recv()["error"]["code"], -32002);
    c.request_title(9, &id, "过期");
    assert_eq!(c.recv()["error"]["code"], -32600);
    let (_, replay) = c.reload(&id, &c.root.join("title"));
    assert_eq!(replay.len(), 2);
    assert_eq!(c.history(&id)["title"], "新标题");
}

#[test]
fn invalid_and_missing_titles_are_rejected_without_changing_storage() {
    let mut c = Client::new();
    let id = c.session("invalid-title");
    let saved = c.history(&id);
    for title in ["", "  \t\r\n", "非法\u{1b}[0m"] {
        c.request_title(3, &id, title);
        assert_eq!(c.recv()["error"]["code"], -32602);
    }
    assert_eq!(c.history(&id), saved);
    c.request(4, "session/delete", json!({"sessionId":id}));
    c.result(4);
    c.request_title(5, &id, "已删除");
    let error = c.recv();
    assert_eq!(error["error"]["code"], -32002);
    assert_eq!(error["error"]["data"]["sessionId"], id);
}

#[test]
fn close_cancels_pending_resume_and_blocks_concurrent_changes() {
    let mut c = Client::new();
    let id = c.session("slow-resume");
    let cwd = c.root.join("slow-resume");
    let original = c.history(&id);
    c.request(
        3,
        "session/resume",
        json!({
            "sessionId":id, "cwd":cwd, "configOptions":[{"configId":"mode","value":"plan"}],
            "mcpServers":[{"name":"slow","command":std::env::current_exe().unwrap(),
                "args":["--ignored","--exact","local_mcp_fixture","--nocapture"],
                "env":[{"name":"GOLDBOT_TEST_TOKEN","value":"private-value"},
                       {"name":"GOLDBOT_TEST_DELAY","value":"1"}]}]
        }),
    );
    let start = Instant::now();
    while !cwd.join("discovery-started").exists() {
        assert!(start.elapsed() < WAIT, "MCP 未启动");
        thread::sleep(std::time::Duration::from_millis(5));
    }
    c.request_title(4, &id, "冲突");
    assert_eq!(c.recv()["error"]["code"], -32600);
    c.request(
        5,
        "session/load",
        json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32600);
    c.request(6, "session/close", json!({"sessionId":id}));
    let mut replies = [c.recv(), c.recv()];
    replies.sort_by_key(|r| r["id"].as_u64());
    assert_eq!(replies[0]["id"], 3);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["id"], 6);
    assert_eq!(replies[1]["result"], json!({}));
    assert_eq!(c.history(&id), original);
    c.prompt(7, &id, "已关闭");
    assert_eq!(c.recv()["error"]["code"], -32002);
}

#[test]
fn announced_children_are_observable_but_not_client_managed() {
    let mut c = Client::new_with_capabilities(json!({"subagents":{}}));
    let id = c.session("parent");
    let cwd = c.root.join("parent");
    c.prompt(3, &id, "派发");
    c.tool("spawn_agent", json!({"description":"分析","prompt":"检查"}));
    let mut calls = [c.accept(), c.accept()];
    calls.sort_by_key(|(_, req)| tool_schema(req, "wait_agent").is_none());
    let [(parent, _), (worker, _)] = calls;
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    let mut child = String::new();
    let mut waiting = false;
    loop {
        let msg = c.recv();
        assert_eq!(msg["method"], "session/update");
        if msg["params"]["sessionId"] == child {
            continue;
        }
        assert_eq!(msg["params"]["sessionId"], id);
        let update = &msg["params"]["update"];
        if update["sessionUpdate"] == "subagent_update" {
            assert_eq!(update["state"]["state"], "running");
            assert!(update["capabilities"]["cancel"].is_null());
            child = update["sessionId"].as_str().unwrap().to_owned();
        } else if update["name"] == "wait_agent" {
            waiting = true;
        } else if waiting && update["status"] == "in_progress" {
            break;
        }
    }
    assert!(!child.is_empty() && child != id);
    // 未协商独立取消。客户端既不能中断子任务，也不能把子会话当根会话使用。
    c.cancel(&child);
    for (method, mut params) in [
        ("session/close", json!({})),
        ("session/delete", json!({})),
        ("session/load", json!({"cwd":cwd,"mcpServers":[]})),
        ("session/resume", json!({"cwd":cwd,"mcpServers":[]})),
        (
            "session/prompt",
            json!({"prompt":[{"type":"text","text":"禁止直接提交"}]}),
        ),
        ("session/set_mode", json!({"modeId":"plan"})),
        (
            "session/set_config_option",
            json!({"configId":"mode","value":"plan"}),
        ),
        ("session/set_title", json!({"title":"禁止重命名"})),
        ("session/options", json!({"cwd":cwd})),
    ] {
        params["sessionId"] = json!(child);
        c.request(4, method, params);
        let mut reply = c.recv();
        while reply["method"] == "session/update" && reply["params"]["sessionId"] == child {
            reply = c.recv();
        }
        assert_eq!(reply["id"], 4, "{method} {reply}");
        assert_eq!(reply["error"]["code"], -32602, "{method} {reply}");
    }
    Client::reply(worker, "通过");
    c.answer("完成");
    let mut ended = false;
    loop {
        let msg = c.recv();
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        let update = &msg["params"]["update"];
        if update["sessionUpdate"] == "subagent_update" {
            assert_eq!(msg["params"]["sessionId"], id);
            assert_eq!(update["sessionId"], child);
            assert_eq!(update["state"]["stopReason"], "end_turn");
            ended = true;
        }
    }
    assert!(ended);
    c.request(5, "session/list", json!({"cwd":cwd}));
    let list = c.result(5);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["sessionId"], id);

    // 新连接只有在收到回放公告后才认识该子会话，旧客户端始终按未知 ID 幂等处理。
    for supported in [true, false] {
        let caps = if supported {
            json!({"subagents":{}})
        } else {
            json!({})
        };
        let mut peer = Client::start(Some(c.root.join("home")), &[], caps);
        peer.request(6, "session/close", json!({"sessionId":child}));
        peer.result(6);
        peer.request(
            7,
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        );
        let mut announced = false;
        loop {
            let msg = peer.recv();
            if msg["id"] == 7 {
                assert!(msg.get("result").is_some());
                break;
            }
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] == "subagent_update" {
                assert_eq!(update["sessionId"], child);
                announced = true;
            }
            if msg["params"]["sessionId"] == child {
                assert!(announced && supported);
            }
        }
        assert_eq!(announced, supported);
        for method in ["session/close", "session/delete"] {
            peer.request(8, method, json!({"sessionId":child}));
            if supported {
                assert_eq!(peer.recv()["error"]["code"], -32602);
            } else {
                peer.result(8);
            }
        }
    }
}
