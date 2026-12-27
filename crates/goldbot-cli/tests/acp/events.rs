//! 协商只改变实时展示与回放格式，临时事件不进入共享会话。

use std::io::Write;

use serde_json::json;

use super::{Client, function_call};

#[test]
fn plan_format_follows_the_current_connection_on_live_updates_and_replay() {
    let mut c = Client::new_with_capabilities(json!({"plan":{}}));
    let id = c.session("plans");
    let cwd = c.root.join("plans");
    c.prompt(3, &id, "check");
    let mut plans = Vec::new();
    for (status, expected) in [("running", "in_progress"), ("done", "completed")] {
        c.tool("todo", json!({"items":[{"label":"Check","status":status}]}));
        let update = c.update("plan_update");
        assert_eq!(update["plan"]["type"], "items");
        assert_eq!(update["plan"]["entries"][0]["status"], expected);
        plans.push(update);
    }
    assert!(plans[0]["plan"]["planId"].is_string());
    assert_eq!(plans[0]["plan"]["planId"], plans[1]["plan"]["planId"]);
    c.answer("ok");
    c.finished(3, "ok");

    // 共享会话历史以领域 `todo` 事件保存，同一轮内只保留最新一份快照。
    let stored_events = c.history(&id)["history"][0]["events"]
        .as_array()
        .unwrap()
        .clone();
    let stored_todos: Vec<_> = stored_events
        .iter()
        .filter(|event| event["event"] == "todo")
        .collect();
    assert_eq!(stored_todos.len(), 1);
    assert_eq!(stored_todos[0]["items"][0]["status"], "done");
    assert!(!stored_events.iter().any(|event| event["event"] == "plan"));

    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay[1], plans[1]);
    assert_eq!(replay[2]["sessionUpdate"], "agent_message_chunk");

    let mut older = Client::with_memory(Some(c.root.join("home")));
    let (_, replay) = older.reload(&id, &cwd);
    assert_eq!(replay[1]["sessionUpdate"], "plan");
    assert_eq!(replay[1]["entries"], plans[1]["plan"]["entries"]);
    assert_eq!(replay[2]["sessionUpdate"], "agent_message_chunk");
}

#[test]
fn thought_summaries_stream_separately_and_never_replay() {
    let mut c = Client::new_with_capabilities(json!({"session":{"notices":{}}}));
    let folder = "private/thought";
    let id = c.session(folder);
    let reasoning = "acp-thought-raw-reasoning";
    let detail = "acp-thought-raw-detail";
    c.prompt(3, &id, "check");
    let (mut stream, _) = c.accept();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let first = json!({"choices":[{"delta":{
        "reasoning_content":reasoning, "reasoning_summary":"公开摘要"
    }}]});
    write!(stream, "data: {first}\n\n").unwrap();
    stream.flush().unwrap();
    // 在工具调用与流结束之前即可看到摘要。
    assert_eq!(
        c.update("agent_thought_chunk")["content"]["text"],
        "公开摘要"
    );
    let mut call = function_call("glob", json!({"pattern":"*.rs"}));
    call["index"] = json!(0);
    let last = json!({"choices":[{"delta":{
        "content":"检查文件", "tool_calls":[call],
        "reasoning_details":[{"type":"reasoning.summary","summary":"第二段","text":detail}]
    },"finish_reason":"tool_calls"}]});
    write!(stream, "data: {last}\n\ndata: [DONE]\n\n").unwrap();
    drop(stream);
    assert_eq!(c.update("agent_thought_chunk")["content"]["text"], "第二段");
    assert_eq!(
        c.update("agent_message_chunk")["content"]["text"],
        "检查文件"
    );
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "\n\n");
    let tool = c.update("tool_call");
    c.status(&tool, "in_progress");
    c.status(&tool, "completed");
    let (stream, req) = c.accept();
    assert_eq!(req["messages"][2]["content"], "检查文件");
    Client::reply_message(
        stream,
        json!({
            "role":"assistant", "content":"完成", "reasoning_summary":"非流式摘要"
        }),
    );
    assert_eq!(
        c.update("agent_thought_chunk")["content"]["text"],
        "非流式摘要"
    );
    c.finished(3, "完成");

    let snapshot = c.history(&id).to_string();
    for marker in ["公开摘要", "第二段", "非流式摘要", reasoning, detail] {
        assert!(!snapshot.contains(marker), "会话中出现了 {marker}");
    }
    let (_, replay) = c.reload(&id, &c.root.join(folder));
    assert!(
        !replay
            .iter()
            .any(|u| u["sessionUpdate"] == "agent_thought_chunk")
    );
    assert_eq!(replay[1]["content"]["text"], "检查文件\n\n");
    assert_eq!(replay.last().unwrap()["content"]["text"], "完成");
}

#[test]
fn disabled_thinking_suppresses_even_explicit_summaries() {
    let mut c = Client::configured(None, &[("DEEPSEEK_EFFORT", "off")]);
    let id = c.session("off");
    c.prompt(3, &id, "hello");
    let (stream, request) = c.accept();
    assert_eq!(request["thinking"]["type"], "disabled");
    Client::reply_message(
        stream,
        json!({
            "role":"assistant","content":"ok","reasoning_content":"private","reasoning_summary":"ignored"
        }),
    );
    c.finished(3, "ok");
}

#[test]
fn worker_progress_is_live_only_with_or_without_notices() {
    for notices in [false, true] {
        let mut c = if notices {
            Client::new_with_capabilities(json!({"session":{"notices":{}}}))
        } else {
            Client::new()
        };
        let id = c.session("notices");
        c.prompt(3, &id, "delegate");
        c.tool(
            "spawn_agent",
            json!({"description":"inspect","prompt":"check"}),
        );
        let spawn = c.update("tool_call");
        let (wait, worker, _) = c.wait_for_worker(&spawn);
        Client::reply(worker, "ready");
        let text = if notices {
            let notice = c.update("notice");
            assert_eq!(notice["severity"], "info");
            notice["title"].clone()
        } else {
            c.update("agent_message_chunk")["content"]["text"].clone()
        };
        let progress = text.as_str().unwrap().trim();
        assert!(progress.contains("子任务"));
        c.status(&wait, "completed");
        c.answer("ok");
        c.finished(3, "ok");
        assert!(!c.history(&id).to_string().contains(progress));
        let (_, replay) = c.reload(&id, &c.root.join("notices"));
        assert!(!replay.iter().any(|u| u["sessionUpdate"] == "notice"));
        let replies: Vec<_> = replay
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(replies, ["ok"]);
    }
}
