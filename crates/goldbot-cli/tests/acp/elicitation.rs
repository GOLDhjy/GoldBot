use serde_json::{Value, json};

use super::{
    Client, function_call,
    session::{batch_replies, reply_batch},
};

fn form() -> Client {
    Client::new_with_capabilities(json!({"elicitation":{"form":{}}}))
}

fn ask(c: &mut Client, session: &str, custom: bool) -> Value {
    c.prompt(3, session, "选择目标");
    c.tool(
        "question",
        json!({"text":"去哪？","options":["月球","火星"],"allow_custom":custom}),
    );
    let req = c.recv();
    assert_eq!(req["method"], "elicitation/create", "{req}");
    let params = &req["params"];
    assert_eq!(params["sessionId"], session, "{req}");
    assert_eq!(params["mode"], "form");
    assert_eq!(params["message"], "去哪？");
    let schema = &params["requestedSchema"];
    assert_eq!(
        schema["properties"]["answer"]["enum"],
        json!(["月球", "火星"])
    );
    assert_eq!(schema["properties"].get("custom").is_some(), custom);
    if !custom {
        assert_eq!(schema["required"], json!(["answer"]));
    }
    assert!(!params.to_string().contains("<user_input>"));
    req["id"].clone()
}

fn reply(c: &mut Client, id: &Value, result: Value) {
    c.send(json!({"jsonrpc":"2.0","id":id,"result":result}));
}

#[test]
fn preset_and_custom_answers_continue_the_current_turn_and_replay_exactly_once() {
    let mut c = form();
    let id = c.session("form");
    for (custom, content, answer) in [
        (false, json!({"answer":"火星"}), "火星"),
        (true, json!({"custom":"木星"}), "木星"),
    ] {
        let request = ask(&mut c, &id, custom);
        reply(
            &mut c,
            &request,
            json!({"action":"accept","content":content}),
        );
        let context = c.answer("出发");
        let last = context.as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], format!("[回答]: {answer}"));
        c.finished(3, "出发");
    }
    let (_, events) = c.reload(&id, &c.root.join("form"));
    let texts: Vec<_> = events
        .iter()
        .map(|v| v["content"]["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "选择目标",
            "去哪？\n- 月球\n- 火星",
            "火星",
            "出发",
            "选择目标",
            "去哪？\n- 月球\n- 火星",
            "木星",
            "出发"
        ]
    );
    assert_eq!(events[2]["sessionUpdate"], "user_message_chunk");
}

#[test]
fn answering_a_question_mid_batch_resumes_the_next_call_with_no_interleaved_messages() {
    let mut c = form();
    let id = c.session("batch");
    std::fs::write(c.root.join("batch/item.txt"), "data").unwrap();
    let calls = [
        function_call("question", json!({"text":"继续？","options":["好"]})),
        function_call("read", json!({"path":"item.txt"})),
    ];
    c.prompt(3, &id, "问后读取");
    reply_batch(c.accept().0, &calls);
    let req = c.recv();
    assert_eq!(req["method"], "elicitation/create");
    reply(
        &mut c,
        &req["id"],
        json!({"action":"accept","content":{"answer":"好"}}),
    );
    let read = c.update("tool_call");
    assert_eq!(read["name"], "read");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    let messages = c.answer("完成");
    let replies = batch_replies(&messages, &calls);
    assert_eq!(replies[0]["content"], "[回答]: 好");
    assert!(replies[1]["content"].as_str().unwrap().contains("1: data"));
    c.finished(3, "完成");
    let (_, replay) = c.reload(&id, &c.root.join("batch"));
    assert_eq!(replay[1]["content"]["text"], "继续？\n- 好");
    assert_eq!(replay[2]["sessionUpdate"], "user_message_chunk");
    assert_eq!(replay[2]["content"]["text"], "好");
    assert_eq!(replay[3]["name"], "read");
}

#[test]
fn a_blank_custom_field_keeps_the_selected_option_and_the_current_file_version() {
    let mut c = form();
    let id = c.agent_session("same-turn");
    let file = c.root.join("same-turn/demo");
    std::fs::write(&file, "旧内容").unwrap();
    c.prompt(3, &id, "读后提问并更新");
    c.tool("read", json!({"path":"demo"}));
    let read = c.update("tool_call");
    c.status(&read, "in_progress");
    c.status(&read, "completed");
    c.tool(
        "question",
        json!({"text":"写什么？","options":["新内容"],"allow_custom":true}),
    );
    let req = c.recv();
    assert_eq!(req["method"], "elicitation/create");
    reply(
        &mut c,
        &req["id"],
        json!({"action":"accept","content":{"answer":"新内容","custom":""}}),
    );
    let messages = c.tool("write", json!({"path":"demo","content":"新内容"}));
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "[回答]: 新内容"
    );
    let write = c.update("tool_call");
    assert_eq!(write["content"][0]["oldText"], "旧内容");
    c.permission(&write, "allow");
    c.status(&write, "in_progress");
    c.status(&write, "completed");
    c.answer("完成");
    c.finished(3, "完成");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "新内容");
    assert_eq!(c.history(&id)["history"].as_array().unwrap().len(), 1);
}

#[test]
fn explicit_decline_and_cancel_leave_no_pending_answer() {
    let mut c = form();
    let id = c.session("decline");
    for action in ["decline", "cancel"] {
        c.prompt(3, &id, "是否继续");
        let calls = [
            function_call("question", json!({"text":"继续？","options":["好"]})),
            function_call("write", json!({"path":"stale.txt","content":"discard"})),
        ];
        reply_batch(c.accept().0, &calls);
        let req = c.recv();
        assert_eq!(req["method"], "elicitation/create");
        reply(&mut c, &req["id"], json!({"action":action}));
        if action == "decline" {
            c.finished(3, "用户已跳过该问题。");
        } else {
            assert_eq!(c.result(3)["stopReason"], "cancelled");
        }
        c.prompt(4, &id, "另一件事");
        let context = c.answer("好");
        assert!(!context.to_string().contains("[回答]:"));
        c.finished(4, "好");
        assert!(!c.root.join("decline/stale.txt").exists());
    }
}

#[test]
fn cancelling_a_pending_form_discards_late_answers() {
    let mut c = form();
    let id = c.session("cancel");
    let req = ask(&mut c, &id, true);
    c.cancel(&id);
    let cancel = c.recv();
    assert_eq!(cancel["method"], "$/cancel_request");
    assert_eq!(cancel["params"]["requestId"], req);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    reply(
        &mut c,
        &req,
        json!({"action":"accept","content":{"custom":"迟到"}}),
    );
    c.prompt(4, &id, "新任务");
    let context = c.answer("好");
    assert!(!context.to_string().contains("迟到"));
    c.finished(4, "好");
    assert!(!c.history(&id).to_string().contains("迟到"));
}

#[test]
fn malformed_responses_and_missing_method_fall_back_to_a_text_question() {
    let mut c = form();
    for (i, content) in [
        json!({"answer":"意外字段"}),
        json!({"custom":"意外字段"}),
        json!({"answer":"火星","other":"意外字段"}),
        json!({"answer":"火星","custom":"意外字段"}),
        json!({"answer":true}),
        json!({"custom":"  "}),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let id = c.session(&format!("case{i}"));
        let req = ask(&mut c, &id, i >= 2);
        if content.is_null() {
            c.send(
                json!({"jsonrpc":"2.0","id":req,"error":{"code":-32601,"message":"unsupported"}}),
            );
        } else {
            reply(&mut c, &req, json!({"action":"accept","content":content}));
        }
        c.finished(3, "去哪？\n- 月球\n- 火星");
        c.prompt(4, &id, "地球");
        let context = c.answer("收到");
        assert!(context.to_string().contains("[回答]: 地球"));
        assert!(!context.to_string().contains("意外字段"));
        c.finished(4, "收到");
    }
}

#[test]
fn an_empty_or_url_only_capability_does_not_enable_forms() {
    for advertised in [json!({}), json!({"url":{}}), json!({"form":null})] {
        let mut c = Client::new_with_capabilities(json!({"elicitation":advertised}));
        let id = c.session("old");
        c.prompt(3, &id, "提问");
        c.tool("question", json!({"text":"好？","options":["好"]}));
        c.finished(3, "好？\n- 好");
    }
}

#[test]
fn recommended_option_sets_acp_hint_and_preserves_clean_answer() {
    let mut c = form();
    let id = c.session("recommended");
    for (custom, content, expected) in [
        (false, json!({"answer":"月球"}), "月球"),
        (true, json!({"custom":"木星"}), "木星"),
    ] {
        c.prompt(3, &id, "选择目标");
        c.tool(
            "question",
            json!({
                "text":"去哪？",
                "options":["月球","火星"],
                "allow_custom":custom,
                "recommended":true
            }),
        );
        let req = c.recv();
        assert_eq!(req["method"], "elicitation/create", "{req}");
        let answer = &req["params"]["requestedSchema"]["properties"]["answer"];
        assert_eq!(answer["enum"], json!(["月球", "火星"]));
        assert_eq!(answer["description"], json!("推荐：月球"));
        if custom {
            assert!(answer.get("default").is_none());
        } else {
            assert_eq!(answer["default"], json!("月球"));
        }
        reply(
            &mut c,
            &req["id"],
            json!({"action":"accept","content":content}),
        );
        let context = c.answer("出发");
        let last = context.as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], format!("[回答]: {expected}"));
        c.finished(3, "出发");
    }
    let (_, events) = c.reload(&id, &c.root.join("recommended"));
    assert_eq!(
        events[1]["content"]["text"],
        "去哪？\n- 月球（推荐）\n- 火星"
    );
    assert_eq!(events[2]["content"]["text"], "月球");
}
