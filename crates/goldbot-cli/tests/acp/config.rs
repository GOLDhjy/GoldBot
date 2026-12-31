//! 通过模拟模型收到的完整 HTTP 请求验证会话选择，而不只检查配置回显。

use std::fs;

use serde_json::{Value, json};

use super::{Client, function_call, tool_schema};

const FLASH: &str = "deepseek/deepseek-flash";
const PRO: &str = "deepseek/deepseek-v4-pro";
const GLM: &str = "glm/glm-5.4";
const MIMO: &str = "mimo/mimo-v2-pro";
const MINIMAX: &str = "minimax/MiniMax-M2.5";

fn option<'a>(result: &'a Value, id: &str) -> &'a Value {
    result["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap_or(&Value::Null)
}

fn current(result: &Value, id: &str) -> String {
    option(result, id)["currentValue"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn assert_mode(result: &Value, mode: &str) {
    assert_eq!(result["modes"]["currentModeId"], mode);
    assert_eq!(current(result, "mode"), mode);
    let modes = result["modes"]["availableModes"].as_array().unwrap();
    let choices = option(result, "mode")["options"].as_array().unwrap();
    for id in ["yolo", "agent", "plan"] {
        assert!(modes.iter().any(|m| m["id"] == id));
        assert!(choices.iter().any(|m| m["value"] == id));
    }
}

impl Client {
    pub(super) fn select(&mut self, session: &str, key: &str, value: &str) -> Value {
        self.request(
            100,
            "session/set_config_option",
            json!({
                "sessionId":session, "configId":key, "value":value
            }),
        );
        self.result(100)
    }

    fn options(&mut self, cwd: &std::path::Path, id: Option<&str>) -> Value {
        self.request(101, "session/options", json!({"cwd":cwd,"sessionId":id}));
        self.result(101)
    }

    fn ask_and_capture(&mut self, session: &str) -> Value {
        self.prompt(103, session, "test");
        let (stream, body) = self.accept();
        assert!(tool_schema(&body, "glob").is_some());
        Self::reply(stream, "done");
        self.finished(103, "done");
        body
    }
}

#[test]
fn options_are_read_only_and_session_setup_applies_initial_values_in_order() {
    let mut c = Client::new();
    let cwd = c.root.clone();
    let defaults = c.options(&cwd, None);
    assert_mode(&defaults, "yolo");
    assert_eq!(current(&defaults, "model"), FLASH);
    assert_eq!(current(&defaults, "thought_level"), "high");
    assert_eq!(
        option(&defaults, "thought_level")["category"],
        "thought_level"
    );
    assert!(!defaults.to_string().contains("kimi-k2.5"));
    assert!(!defaults.to_string().contains("local-test"));
    assert!(!defaults.to_string().contains("127.0.0.1"));
    c.request(
        2,
        "session/new",
        json!({"cwd":cwd,"mcpServers":[],"configOptions":[
            {"configId":"model","value":GLM},{"configId":"model","value":PRO}
        ]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32602);
    c.request(3, "session/list", json!({}));
    assert_eq!(c.result(3)["sessions"], json!([]));
    c.request(
        4,
        "session/new",
        json!({"cwd":cwd,"mcpServers":[],"configOptions":[
            {"configId":"model","value":MIMO},{"configId":"thought_level","value":"on"},
            {"configId":"unknown","value":"skip"},{"configId":"mode","value":"plan"}
        ]}),
    );
    let session = c.result(4);
    let id = session["sessionId"].as_str().unwrap();
    assert_eq!(current(&session, "model"), MIMO);
    assert_eq!(current(&session, "thought_level"), "on");
    assert_mode(&session, "plan");
    let file = c.root.join(format!("home/sessions/{id}.json"));
    let saved = fs::read(&file).unwrap();
    let snapshot = c.options(&cwd, Some(id));
    assert_eq!(snapshot["configOptions"], session["configOptions"]);
    assert_eq!(fs::read(&file).unwrap(), saved);
    c.request(
        5,
        "session/load",
        json!({"sessionId":id, "cwd":cwd,"mcpServers":[],"configOptions":[
            {"configId":"model","value":GLM},{"configId":"thought_level","value":"off"}
        ]}),
    );
    let loaded = c.result(5);
    assert_eq!(current(&loaded, "model"), GLM);
    assert_eq!(current(&loaded, "thought_level"), "low");
    assert_eq!(current(&loaded, "mode"), "plan");
    let sent = c.ask_and_capture(id);
    assert_eq!(sent["model"], "glm-5.4");
    assert_eq!(sent["thinking"]["type"], "enabled");
    assert_eq!(sent["reasoning_effort"], "low");
}

#[test]
fn new_sessions_default_to_yolo_and_both_mode_apis_select_all_three_modes() {
    let mut c = Client::new();
    let cwd = c.root.clone();
    c.request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}));
    let session = c.result(2);
    let id = session["sessionId"].as_str().unwrap();
    assert_mode(&session, "yolo");
    for mode in ["plan", "agent", "yolo"] {
        c.request(3, "session/set_mode", json!({"sessionId":id,"modeId":mode}));
        assert_eq!(c.update("current_mode_update")["currentModeId"], mode);
        c.result(3);
        // 无关的模型配置更新必须保留当前活动权限。
        assert_eq!(current(&c.select(id, "model", FLASH), "mode"), mode);
    }
    for mode in ["agent", "plan", "yolo"] {
        assert_eq!(current(&c.select(id, "mode", mode), "mode"), mode);
        assert_mode(&c.options(&cwd, Some(id)), mode);
        let request = c.ask_and_capture(id);
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(
            system
                .to_ascii_lowercase()
                .contains(&format!("{mode} mode is enabled"))
        );
    }
    let other = cwd.join("other");
    fs::create_dir_all(&other).unwrap();
    c.request(4, "session/options", json!({"cwd":other,"sessionId":id}));
    assert!(c.recv()["error"].is_object());
    let (loaded, _) = c.reload(id, &cwd);
    assert_mode(&loaded, "agent");
}

#[test]
fn initial_mode_is_explicit_and_resume_never_inherits_yolo() {
    let mut c = Client::new();
    let cwd = c.root.clone();
    for (mode, restored) in [("yolo", "agent"), ("agent", "agent"), ("plan", "plan")] {
        c.request(
            2,
            "session/new",
            json!({"cwd":c.root,"mcpServers":[],"configOptions":[{"configId":"mode","value":mode}]}),
        );
        let session = c.result(2);
        assert_mode(&session, mode);
        let id = &session["sessionId"];
        c.request(3, "session/close", json!({"sessionId":id}));
        c.result(3);
        let options = c.options(&cwd, id.as_str());
        assert_mode(&options, restored);
        c.request(
            4,
            "session/resume",
            json!({"cwd":c.root,"sessionId":id,"mcpServers":[]}),
        );
        assert_mode(&c.result(4), restored);
    }
}

#[test]
fn live_switch_takes_effect_on_next_request_and_leaves_parallel_sessions_alone() {
    let mut c = Client::new();
    let a = c.session("a");
    let b = c.session("b");
    fs::write(c.root.join("a/item.txt"), "one").unwrap();
    c.prompt(3, &a, "read");
    let (pending, original) = c.accept();
    assert_eq!(original["model"], "deepseek-flash");
    assert_eq!(original["reasoning_effort"], "high");
    c.select(&a, "model", PRO);
    let after = c.select(&a, "thought_level", "max");
    assert_eq!(current(&after, "mode"), "yolo");
    assert_eq!(current(&after, "model"), PRO);
    assert_eq!(current(&after, "thought_level"), "max");
    let other = c.ask_and_capture(&b);
    assert_eq!(other["model"], "deepseek-flash");
    assert_eq!(other["reasoning_effort"], "high");
    c.select(&b, "thought_level", "off");
    Client::reply_tool(pending, "read", json!({"path":"item.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    let (next, sent) = c.accept();
    assert_eq!(sent["model"], "deepseek-v4-pro");
    assert_eq!(sent["reasoning_effort"], "max");
    assert_eq!(sent["thinking"]["type"], "enabled");
    Client::reply(next, "finished");
    c.finished(3, "finished");
    let disabled = c.ask_and_capture(&b);
    assert_eq!(disabled["thinking"]["type"], "disabled");
    assert!(disabled.get("reasoning_effort").is_none());
    assert_eq!(c.ask_and_capture(&a)["reasoning_effort"], "max");
    let third = c.session("c");
    let untouched = c.ask_and_capture(&third);
    assert_eq!(untouched["model"], "deepseek-flash");
    assert_eq!(untouched["reasoning_effort"], "high");
    assert_eq!(fs::read(c.root.join("home/.env")).unwrap(), b"");
}

#[test]
fn switching_providers_keeps_tool_results_and_drops_private_reasoning() {
    let mut c = Client::new();
    let id = c.session("history");
    fs::write(c.root.join("history/a.txt"), "shared result").unwrap();
    c.prompt(3, &id, "read");
    let (stream, _) = c.accept();
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":null, "reasoning_content":"private-deepseek",
            "tool_calls":[function_call("read", json!({"path":"a.txt"}))]
        }),
    );
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    let messages = c.answer("done");
    assert_eq!(messages[2]["reasoning_content"], "private-deepseek");
    c.finished(3, "done");

    c.select(&id, "model", GLM);
    let next = c.ask_and_capture(&id);
    assert_eq!(next["model"], "glm-5.4");
    assert!(!next.to_string().contains("private-deepseek"));
    assert_eq!(next["messages"][2]["tool_calls"], messages[2]["tool_calls"]);
    assert_eq!(next["messages"][3], messages[3]);
    assert!(
        next["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("shared result")
    );
}

#[test]
fn invalid_or_unconfigured_choices_do_not_modify_session_configuration() {
    let mut c = Client::new();
    let id = c.session("unsupported");
    let snapshot = c.select(&id, "model", MINIMAX);
    assert!(option(&snapshot, "thought_level").is_null());
    let file = c.root.join(format!("home/sessions/{id}.json"));
    let saved = fs::read(&file).unwrap();
    for (key, value) in [
        ("thought_level", "high"),
        ("model", "kimi/kimi-k2.5"),
        ("model", "missing"),
        ("mode", "unknown-mode"),
        ("api_key", "private-key"),
        ("base_url", "private-url"),
    ] {
        c.request(
            4,
            "session/set_config_option",
            json!({"sessionId":id,"configId":key,"value":value}),
        );
        let error = c.recv();
        assert_eq!(error["error"]["code"], -32602);
        assert!(!error.to_string().contains("private-"));
    }
    c.request(
        5,
        "session/set_config_option",
        json!({"sessionId":id,"configId":"model","type":"boolean","value":true}),
    );
    assert_eq!(c.recv()["error"]["code"], -32602);
    assert_eq!(fs::read(file).unwrap(), saved);
    let result = c.select(&id, "model", MIMO);
    assert_eq!(current(&result, "thought_level"), "off");
    c.select(&id, "thought_level", "on");
    let body = c.ask_and_capture(&id);
    assert_eq!(body["model"], "mimo-v2-pro");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn saved_settings_survive_restart_and_older_sessions_still_load() {
    let mut first = Client::new();
    let a = first.session("saved");
    let b = first.session("legacy");
    first.select(&a, "model", PRO);
    first.select(&a, "thought_level", "max");
    first.select(&a, "mode", "plan");
    let memory = first.root.join("home");
    let old_path = memory.join(format!("sessions/{b}.json"));
    let old = fs::read_to_string(&old_path).unwrap().replace(
        r#""model":"deepseek/deepseek-flash","thought_level":"high","#,
        "",
    );
    assert!(!old.contains("thought_level"));
    fs::write(&old_path, old).unwrap();
    let saved_path = memory.join(format!("sessions/{a}.json"));
    let data = fs::read_to_string(saved_path).unwrap();
    assert!(!data.contains("local-test") && !data.contains("127.0.0.1"));
    first.child.stdin.take();
    assert!(first.child.wait().unwrap().success());
    let mut second = Client::configured(Some(memory), &[("DEEPSEEK_EFFORT", "low")]);
    let cwd = first.root.join("saved");
    let before = second.options(&cwd, Some(&a));
    assert_eq!(current(&before, "model"), PRO);
    second.request(
        5,
        "session/load",
        json!({"sessionId":a, "cwd":cwd, "mcpServers":[]}),
    );
    let loaded = second.result(5);
    assert_eq!(current(&loaded, "thought_level"), "max");
    assert_eq!(loaded["modes"]["currentModeId"], "plan");
    let sent = second.ask_and_capture(&a);
    assert_eq!(sent["model"], "deepseek-v4-pro");
    assert_eq!(sent["reasoning_effort"], "max");
    second.request(
        6,
        "session/load",
        json!({"sessionId":b, "cwd":first.root.join("legacy"), "mcpServers":[]}),
    );
    let legacy = second.result(6);
    assert_eq!(current(&legacy, "thought_level"), "low");
    second.select(&b, "thought_level", "high");
    assert!(
        fs::read_to_string(old_path)
            .unwrap()
            .contains("thought_level")
    );
}

#[test]
fn delegated_tasks_inherit_the_session_even_when_the_graph_requests_another_model() {
    let mut c = Client::new();
    let id = c.session("dag");
    c.select(&id, "model", PRO);
    c.select(&id, "thought_level", "max");
    c.prompt(3, &id, "delegate");
    c.tool(
        "sub_agent",
        json!({
            "nodes":[{"id":"inspect","task":"inspect","model":"deepseek-flash"}],
            "output_nodes":["inspect"]
        }),
    );
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    let (stream, child) = c.accept();
    assert_eq!(child["model"], "deepseek-v4-pro");
    assert_eq!(child["reasoning_effort"], "max");
    assert!(tool_schema(&child, "read").is_some());
    assert!(tool_schema(&child, "write").is_some());
    assert!(tool_schema(&child, "sub_agent").is_none());
    c.select(&id, "model", FLASH);
    c.select(&id, "thought_level", "low");
    Client::reply_tool(stream, "write", json!({"path":"item.txt","content":"ok"}));
    let (stream, next) = c.accept();
    assert_eq!(next["model"], "deepseek-flash");
    assert_eq!(next["reasoning_effort"], "low");
    assert_eq!(
        fs::read_to_string(c.root.join("dag/item.txt")).unwrap(),
        "ok"
    );
    assert_eq!(
        next["messages"].as_array().unwrap().last().unwrap()["role"],
        "tool"
    );
    Client::reply(stream, "inspected");
    c.update("agent_message_chunk");
    c.status(&call, "completed");
    c.answer("ok");
    c.finished(3, "ok");
}

#[test]
fn change_during_compaction_is_used_by_the_following_request() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "64000")]);
    let id = c.session("compact");
    c.select(&id, "thought_level", "max");
    c.prompt(10, &id, "original-task");
    let earlier = "earlier-answer".repeat(100);
    c.answer(&earlier);
    c.finished(10, &earlier);
    // 构造一批两个调用，让按消息条数切分的边界恰好落在工具调用和结果之间。
    fs::write(c.root.join("compact/item.txt"), "item").unwrap();
    c.prompt(3, &id, "inspect");
    let (stream, _) = c.accept();
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":null, "reasoning_content":"private-compaction",
            "tool_calls":[
                function_call("todo", json!({"items":[{"label":"Read","status":"running"}]})),
                function_call("read", json!({"path":"item.txt"}))
            ]
        }),
    );
    c.update("plan");
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    c.answer("done");
    c.finished(3, "done");
    c.ask_and_capture(&id);
    // 最后一次输入才进入动态预留范围，保留首任务后仍有可以概括的早期答复。
    c.prompt(4, &id, &"continue".repeat(14_000));
    let (stream, summary) = c.accept();
    assert_eq!(summary["messages"].as_array().unwrap().len(), 2);
    assert!(summary.get("tools").is_none());
    assert!(summary.to_string().contains(&earlier));
    assert!(!summary.to_string().contains("item.txt"));
    assert!(!summary.to_string().contains("private-compaction"));
    assert_eq!(summary["model"], "deepseek-flash");
    assert_eq!(summary["reasoning_effort"], "max");
    c.select(&id, "model", GLM);
    c.select(&id, "thought_level", "low");
    Client::reply(stream, "summary");
    let (stream, main) = c.accept();
    assert_eq!(main["model"], "glm-5.4");
    assert_eq!(main["reasoning_effort"], "low");
    assert!(tool_schema(&main, "glob").is_some());
    assert!(main["messages"].to_string().contains("[Context compacted]"));
    assert!(main["messages"].to_string().contains("original-task"));
    assert!(main["messages"].to_string().contains("item.txt"));
    assert!(!main["messages"].to_string().contains(&earlier));
    assert!(!main.to_string().contains("private-compaction"));
    Client::reply(stream, "ok");
    c.finished(4, "ok");
    // 前四次回复和压缩由旧模型完成，只在压缩后的主请求切到 GLM。
    c.check_usage(&[(FLASH, 210, 5, 0), (GLM, 42, 1, 0)]);
}

#[test]
fn mimo_catalog_merges_presets_and_preserves_gateway_model_ids() {
    let mut c = Client::configured(
        None,
        &[
            ("LLM_PROVIDER", "mimo"),
            ("MIMO_MODEL", "  "),
            ("MIMO_EFFORT", "on"),
            (
                "MIMO_MODELS",
                " MiMo-V2-6-Flash , ,Team/Next,Team/Next,bad id",
            ),
        ],
    );
    let cwd = c.root.clone();
    let options = c.options(&cwd, None);
    assert_eq!(current(&options, "model"), "mimo/mimo-v2.6-pro");
    let models = option(&options, "model")["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["value"].as_str().unwrap().strip_prefix("mimo/"))
        .collect::<Vec<_>>();
    assert_eq!(models.len(), 4);
    for model in [
        "mimo-v2.6-pro",
        "mimo-v2.6-flash",
        "mimo-v2.6-pro-ultraspeed",
        "Team/Next",
    ] {
        assert!(models.contains(&model), "{models:?}");
    }

    let id = c.session("mimo-gateway");
    assert_eq!(current(&options, "thought_level"), "on");
    let body = c.ask_and_capture(&id);
    assert_eq!(body["model"], "mimo-v2.6-pro");
    assert_eq!(body["thinking"]["type"], "enabled");
    assert!(body.get("reasoning_effort").is_none());
    let unknown = c.select(&id, "model", "mimo/Team/Next");
    assert!(option(&unknown, "thought_level").is_null());
    let body = c.ask_and_capture(&id);
    assert_eq!(body["model"], "Team/Next");
    assert!(body.get("thinking").is_none() && body.get("reasoning_effort").is_none());
}

#[test]
fn mimo_gateway_levels_follow_the_model_profile_and_do_not_leak_to_official_models() {
    let home = std::env::temp_dir().join(format!("goldbot-mimo-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("models.toml"),
        r#"
        ["mimo/Team/Chat"]
        thinking = "graded"
        context_window_tokens = 128000
        max_input_tokens = 100000
        max_output_tokens = 24000
        images = false
    "#,
    )
    .unwrap();
    let mut c = Client::configured(
        Some(home.clone()),
        &[
            ("LLM_PROVIDER", "mimo"),
            ("MIMO_MODEL", "Team/Chat"),
            ("MIMO_EFFORT", "medium"),
        ],
    );
    let id = c.session("mimo-effort");
    let picked = c.select(&id, "model", "mimo/Team/Chat");
    assert_eq!(current(&picked, "thought_level"), "medium");
    for level in ["low", "medium", "high"] {
        c.select(&id, "thought_level", level);
        let body = c.ask_and_capture(&id);
        assert_eq!(body["model"], "Team/Chat");
        assert_eq!(body["max_completion_tokens"], 24000);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], level);
    }
    let picked = c.select(&id, "model", "mimo/mimo-v2.6-flash");
    assert_eq!(current(&picked, "thought_level"), "off");
    let body = c.ask_and_capture(&id);
    assert_eq!(body["thinking"]["type"], "disabled");
    assert!(body.get("max_completion_tokens").is_none());
    assert!(body.get("reasoning_effort").is_none());
    drop(c);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn removed_custom_model_keeps_history_accessible_but_requires_a_new_selection() {
    let mut first = Client::configured(None, &[("MIMO_MODEL", "custom-v1")]);
    let id = first.session("removed");
    first.select(&id, "model", "mimo/custom-v1");
    first.select(&id, "thought_level", "on");
    first.child.stdin.take();
    assert!(first.child.wait().unwrap().success());
    let mut second = Client::configured(
        Some(first.root.join("home")),
        &[("MIMO_MODEL", "custom-v2")],
    );
    let cwd = first.root.join("removed");
    assert_eq!(
        current(&second.options(&cwd, Some(&id)), "model"),
        "mimo/custom-v1"
    );
    let mut load = json!({"sessionId":id,"cwd":cwd,"mcpServers":[]});
    second.request(4, "session/load", load.clone());
    assert_eq!(current(&second.result(4), "model"), "mimo/custom-v1");
    second.prompt(5, &id, "blocked");
    assert_eq!(second.recv()["error"]["code"], -32602);
    assert!(second.model.accept().is_err());
    load["configOptions"] = json!([{"configId":"model","value":"mimo/custom-v2"}]);
    second.request(6, "session/load", load);
    assert_eq!(current(&second.result(6), "thought_level"), "on");
    assert_eq!(second.ask_and_capture(&id)["model"], "custom-v2");
}

#[test]
fn custom_kimi_model_uses_the_session_thinking_switch() {
    let mut c = Client::configured(
        None,
        &[
            ("KIMI_API_KEY", "local-kimi"),
            ("KIMI_MODEL", "custom-local"),
        ],
    );
    let id = c.session("custom");
    let result = c.select(&id, "model", "kimi/custom-local");
    assert_eq!(current(&result, "thought_level"), "off");
    c.select(&id, "thought_level", "on");
    let body = c.ask_and_capture(&id);
    assert_eq!(body["model"], "custom-local");
    assert_eq!(body["thinking"]["type"], "enabled");
}

#[test]
fn plan_revokes_a_workers_pending_edit_and_updates_its_next_request() {
    let mut c = Client::new();
    let id = c.agent_session("worker-mode");
    c.prompt(3, &id, "delegate");
    c.tool(
        "spawn_agent",
        json!({"description":"edit","prompt":"write file"}),
    );
    let (wait, worker, _) = c.wait_for_worker(&c.update("tool_call"));
    Client::reply_tool(
        worker,
        "write",
        json!({"path":"no.txt","content":"blocked"}),
    );
    let permission = c.recv();
    assert_eq!(permission["method"], "session/request_permission");
    c.select(&id, "mode", "plan");
    c.send(json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
    let (stream, next) = c.accept();
    assert!(next["messages"].to_string().contains("计划模式"));
    for name in ["write", "update", "shell", "web_search"] {
        assert!(tool_schema(&next, name).is_none());
    }
    Client::reply(stream, "stopped");
    c.update("agent_message_chunk");
    c.status(&wait, "completed");
    c.answer("done");
    c.finished(3, "done");
    assert!(!c.root.join("worker-mode/no.txt").exists());
}

#[test]
fn switching_to_plan_while_waiting_for_permission_prevents_the_write() {
    let mut c = Client::new();
    let id = c.agent_session("work");
    c.prompt(3, &id, "write");
    c.tool("write", json!({"path":"no.txt","content":"blocked"}));
    let call = c.update("tool_call");
    let permission = c.recv();
    assert_eq!(permission["method"], "session/request_permission");
    c.select(&id, "mode", "plan");
    c.send(json!({"jsonrpc":"2.0","id":permission["id"],
        "result":{"outcome":{"outcome":"selected","optionId":"allow"}}}));
    c.status(&call, "failed");
    let messages = c.answer("stopped");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Plan mode is enabled")
    );
    c.finished(3, "stopped");
    assert!(!c.root.join("work/no.txt").exists());
}
