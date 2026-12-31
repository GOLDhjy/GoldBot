//! 仅通过模型请求和 Core 事件推进，保留子请求以确定主模型先答复的时点。
use std::sync::mpsc;

use goldbot_core::WorkerPhase;

use super::*;

const REPORT_PREFIX: &str = "[后台子代理的工具结果，请核对后继续]\n";

pub(super) fn reports(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str()?.strip_prefix(REPORT_PREFIX))
        .flat_map(str::lines)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn spawn(model: &MockModel, parent: TcpStream, name: &str) -> (TcpStream, TcpStream) {
    MockModel::reply_tool(
        parent,
        "spawn_agent",
        json!({"description":name,"prompt":name}),
    );
    let [(parent, _), (worker, req)] = parent_and_worker(model);
    assert_eq!(
        req["messages"].as_array().unwrap().last().unwrap()["content"],
        name
    );
    (parent, worker)
}

fn parent_and_worker(model: &MockModel) -> [(TcpStream, Value); 2] {
    let mut calls = [model.accept(), model.accept()];
    calls.sort_by_key(|(_, req)| {
        req["messages"].as_array().unwrap().last().unwrap()["role"] != "tool"
    });
    calls
}

async fn until_text(events: &mut EventReceiver, expected: &str) {
    let mut visible = String::new();
    while !visible.contains(expected) {
        match next_event(events).await {
            CoreEvent::HistoryAppended(HistoryItem::AssistantText { text }) => {
                visible.push_str(&text)
            }
            CoreEvent::TurnFinished { status, .. } => panic!("未收到阶段答复就结束了 {status:?}"),
            _ => {}
        }
    }
}

async fn finish(events: &mut EventReceiver, expected: TurnStatus, reply: Option<&str>) {
    loop {
        match next_event(events).await {
            CoreEvent::TurnFinished {
                status,
                final_reply,
                ..
            } => {
                assert_eq!(status, expected);
                assert_eq!(final_reply.as_deref(), reply);
                return;
            }
            CoreEvent::QueuedMessagesReturned(items) => panic!("消息意外退回 {items:?}"),
            _ => {}
        }
    }
}

#[test]
fn direct_and_queued_interjections_answer_before_the_worker_wakes_the_parent() {
    for queued in [false, true] {
        let model = MockModel::start();
        let env = EnvFixture::new(&model.base_url);
        let engine = env.engine();
        let (release, visible) = mpsc::channel();
        let server = thread::spawn(move || {
            let (parent, worker) = spawn(&model, model.accept().0, "慢任务");
            MockModel::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
            let (parent, req) = model.accept();
            let [.., wait, receipt, user] = req["messages"].as_array().unwrap().as_slice() else {
                panic!("等待回执或插话缺失");
            };
            assert_eq!(wait["tool_calls"][0]["function"]["name"], "wait_agent");
            assert_eq!(receipt["tool_call_id"], wait["tool_calls"][0]["id"]);
            assert!(receipt["content"].as_str().unwrap().contains("waiting"));
            assert_eq!(user["role"], "user");
            assert_eq!(user["content"], "先答我的问题");
            MockModel::reply_text(parent, "阶段答复");

            // 主模型休息时还能再次插话，接着只靠成员返回唤醒。
            let (mut parent, req) = model.accept();
            let last = req["messages"].as_array().unwrap().last().unwrap();
            assert_eq!(last["content"], "补充一点");
            // 只发前半段，确认子任务运行时正文仍能流出。
            let start = json!({"choices":[{"delta":{"content":"补充"}}]});
            write!(
                parent,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {start}\n\n"
            ).unwrap();
            visible.recv_timeout(Duration::from_secs(10)).unwrap();
            let end = json!({"choices":[{"delta":{"content":"答复"},"finish_reason":"stop"}]});
            write!(parent, "data: {end}\n\ndata: [DONE]\n\n").unwrap();
            drop(parent);
            visible.recv_timeout(Duration::from_secs(10)).unwrap();
            MockModel::reply_text(worker, "子任务完成证据");
            let (parent, req) = model.accept();
            let rows = reports(&req);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["agent_id"], 1);
            assert_eq!(rows[0]["dispatch"], 1);
            assert_eq!(rows[0]["status"], "已完成");
            assert_eq!(rows[0]["output"], "子任务完成证据");
            for answer in ["阶段答复", "补充答复"] {
                let count = req["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| m["role"] == "assistant" && m["content"] == answer)
                    .count();
                assert_eq!(count, 1);
            }
            MockModel::reply_text(parent, "自主汇报");
        });

        drive_interjection(async {
            let mut opened = engine
                .create_session(env.desktop_request(AssistMode::Yolo))
                .await
                .unwrap();
            let handle = &opened.handle;
            handle.submit_text("派发").await.unwrap();
            let mut waiting = None;
            loop {
                match next_event(&mut opened.events).await {
                    CoreEvent::HistoryAppended(HistoryItem::ToolCall(call))
                        if call.name.as_deref() == Some("wait_agent") =>
                    {
                        waiting = Some(call.id)
                    }
                    CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(update))
                        if waiting.as_ref() == Some(&update.id)
                            && update.status == Some(ToolStatus::InProgress) =>
                    {
                        break;
                    }
                    CoreEvent::TurnFinished { status, .. } => panic!("提前结束 {status:?}"),
                    _ => {}
                }
            }
            if queued {
                handle.enqueue_followup("先答我的问题").unwrap();
                handle
                    .send_queued_now(&handle.snapshot().queued_followups[0])
                    .unwrap();
            } else {
                handle.interject("先答我的问题").await.unwrap();
            }
            until_text(&mut opened.events, "阶段答复").await;
            assert!(handle.snapshot().queued_followups.is_empty());
            handle.interject("补充一点").await.unwrap();
            until_text(&mut opened.events, "补充").await;
            release.send(()).unwrap();
            until_text(&mut opened.events, "答复").await;
            assert!(handle.snapshot().running);
            release.send(()).unwrap();
            finish(&mut opened.events, TurnStatus::Completed, Some("自主汇报")).await;
            let turns = handle.history().await.unwrap();
            assert_eq!(turns.len(), 1);
            let mut users = Vec::new();
            let mut text = String::new();
            for item in &turns[0].items {
                match item {
                    HistoryItem::UserText { text } => users.push(text.as_str()),
                    HistoryItem::AssistantText { text: part } => text.push_str(part),
                    _ => {}
                }
            }
            assert_eq!(users, ["派发", "先答我的问题", "补充一点"]);
            for answer in ["阶段答复", "补充答复", "自主汇报"] {
                assert_eq!(text.matches(answer).count(), 1);
            }
            handle.close().await.unwrap();
        });
        server.join().unwrap();
    }
}

#[test]
fn busy_parent_keeps_its_tool_batch_then_receives_success_and_failure_once() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let (release, finished) = mpsc::channel();
    let server = thread::spawn(move || {
        let (parent, first) = spawn(&model, model.accept().0, "甲");
        MockModel::reply_tool(
            parent,
            "spawn_agent",
            json!({"description":"乙","prompt":"乙"}),
        );
        // 如果本机只允许一个执行槽，等主模型收到第二个编号后立即腾出槽位。
        let (stream, req) = model.accept();
        let (parent, mut second) =
            if req["messages"].as_array().unwrap().last().unwrap()["role"] == "tool" {
                MockModel::reply_text(first, "甲的结论");
                (stream, model.accept().0)
            } else {
                let (parent, _) = model.accept();
                MockModel::reply_text(first, "甲的结论");
                (parent, stream)
            };
        write!(
            second,
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        drop(second);
        // 主请求一直未返回，两个独立终态都已发布，不能抢占请求或拆散它的工具批次。
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
        MockModel::reply_tool(parent, "list_agents", json!({}));
        let (parent, req) = model.accept();
        let [.., call, result, report] = req["messages"].as_array().unwrap().as_slice() else {
            panic!("遗漏回执或成员报告");
        };
        assert_eq!(call["tool_calls"][0]["function"]["name"], "list_agents");
        assert_eq!(call["tool_calls"][0]["id"], result["tool_call_id"]);
        assert!(
            report["content"]
                .as_str()
                .unwrap()
                .starts_with(REPORT_PREFIX)
        );
        let mut rows = reports(&req);
        rows.sort_by_key(|r| r["agent_id"].as_u64().unwrap());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["agent_id"], 1);
        assert_eq!(rows[0]["status"], "已完成");
        assert_eq!(rows[0]["output"], "甲的结论");
        assert_eq!(rows[1]["agent_id"], 2);
        assert_eq!(rows[1]["status"], "失败");
        assert_ne!(rows[0]["worker_id"], rows[1]["worker_id"]);
        MockModel::reply_tool(parent, "list_agents", json!({}));
        let (parent, req) = model.accept();
        assert_eq!(reports(&req).len(), 2);
        MockModel::reply_text(parent, "都已核对");
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        opened.handle.submit_text("并发派发").await.unwrap();
        let mut phases = Vec::new();
        while phases.len() < 2 {
            match next_event(&mut opened.events).await {
                CoreEvent::HistoryAppended(HistoryItem::Worker {
                    report: Some(r), ..
                }) if matches!(r.phase, WorkerPhase::Completed | WorkerPhase::Failed) => {
                    phases.push(r.phase)
                }
                CoreEvent::TurnFinished { status, .. } => panic!("提前结束 {status:?}"),
                _ => {}
            }
        }
        assert!(phases.contains(&WorkerPhase::Completed) && phases.contains(&WorkerPhase::Failed));
        release.send(()).unwrap();
        finish(&mut opened.events, TurnStatus::Completed, Some("都已核对")).await;
        opened.handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn early_resume_cannot_replace_an_undelivered_dispatch() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let (release, completed) = mpsc::channel();
    let server = thread::spawn(move || {
        let (parent, worker) = spawn(&model, model.accept().0, "初审");
        MockModel::reply_text(worker, "初审证据");
        // 让主请求跨过成员结束时刻。主模型尚未读到报告，此时不能覆盖上一派发。
        completed.recv_timeout(Duration::from_secs(10)).unwrap();
        let resume = |stream| {
            MockModel::reply_tool(
                stream,
                "resume_agent",
                json!({"agent_id":1, "message":"复审"}),
            )
        };
        resume(parent);
        let (parent, request) = model.accept();
        let [.., rejected, _] = request["messages"].as_array().unwrap().as_slice() else {
            panic!("缺少过早续派的回执");
        };
        assert_eq!(rejected["role"], "tool");
        assert!(rejected["content"].as_str().unwrap().contains("exit=-1"));
        let rows = reports(&request);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["output"], "初审证据");
        assert_eq!(rows[0]["dispatch"], 1);

        resume(parent);
        let [(parent, _), (worker, context)] = parent_and_worker(&model);
        let [.., first, new] = context["messages"].as_array().unwrap().as_slice() else {
            panic!("成员上下文已丢失");
        };
        assert_eq!(first["content"], "初审证据");
        assert_eq!(new["content"], "复审");
        MockModel::reply_text(parent, "已续派");
        MockModel::reply_text(worker, "复审证据");
        let (parent, request) = model.accept();
        let rows = reports(&request);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["worker_id"], rows[1]["worker_id"]);
        assert_eq!(rows[1]["dispatch"], 2);
        assert_eq!(rows[1]["output"], "复审证据");
        MockModel::reply_text(parent, "两次已核对");
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        opened.handle.submit_text("两次核对").await.unwrap();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::HistoryAppended(HistoryItem::Worker {
                    report: Some(r), ..
                }) if r.phase == WorkerPhase::Completed => break,
                CoreEvent::TurnFinished { status, .. } => panic!("提前结束 {status:?}"),
                _ => {}
            }
        }
        release.send(()).unwrap();
        finish(
            &mut opened.events,
            TurnStatus::Completed,
            Some("两次已核对"),
        )
        .await;
        opened.handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn stopping_a_resting_parent_cannot_restart_it_or_wake_a_different_session() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let (release, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let (parent, _silent) = spawn(&model, model.accept().0, "甲的成员");
        MockModel::reply_text(parent, "甲先休息");
        let (parent, second) = spawn(&model, model.accept().0, "乙的成员");
        MockModel::reply_text(parent, "乙先休息");
        stopped.recv_timeout(Duration::from_secs(10)).unwrap();
        MockModel::reply_text(second, "仅属于乙");
        let (parent, req) = model.accept();
        let rows = reports(&req);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["agent_id"], 1);
        assert_eq!(rows[0]["output"], "仅属于乙");
        assert!(!req.to_string().contains("甲的成员"));
        MockModel::reply_text(parent, "乙已汇报");
        let (parent, req) = model.accept();
        assert_eq!(
            req["messages"].as_array().unwrap().last().unwrap()["content"],
            "甲的新任务"
        );
        assert!(reports(&req).is_empty());
        MockModel::reply_text(parent, "新任务完成");
    });
    drive_interjection(async {
        let mut first = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let mut second = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        first.handle.submit_text("甲").await.unwrap();
        until_text(&mut first.events, "甲先休息").await;
        second.handle.submit_text("乙").await.unwrap();
        until_text(&mut second.events, "乙先休息").await;
        first.handle.cancel_turn();
        finish(&mut first.events, TurnStatus::Cancelled, None).await;
        assert!(!first.handle.snapshot().running);
        release.send(()).unwrap();
        finish(&mut second.events, TurnStatus::Completed, Some("乙已汇报")).await;
        first.handle.submit_text("甲的新任务").await.unwrap();
        finish(&mut first.events, TurnStatus::Completed, Some("新任务完成")).await;
        let history = first.handle.history().await.unwrap();
        assert_eq!(history.len(), 2);
        assert!(history[0].items.iter().any(|item| matches!(
            item, HistoryItem::Worker { report: Some(r), .. } if r.phase == WorkerPhase::Cancelled
        )));
        first.handle.close().await.unwrap();
        second.handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn worker_review_and_completion_do_not_resolve_an_open_question() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let (release, asked) = mpsc::channel();
    let server = thread::spawn(move || {
        let (parent, worker) = spawn(&model, model.accept().0, "核对内容");
        MockModel::reply_tool(
            parent,
            "question",
            json!({"text":"核对哪项？","options":["价格","数量"]}),
        );
        asked.recv_timeout(Duration::from_secs(10)).unwrap();
        MockModel::reply_tool(
            worker,
            "write",
            json!({"path":"blocked.txt","content":"未获批准"}),
        );
        let (worker, request) = model.accept();
        let last = request["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "tool");
        assert!(last["content"].as_str().unwrap().contains("exit=-1"));
        MockModel::reply_text(worker, "只读核对完毕");
        let (parent, request) = model.accept();
        let [.., question, receipt, answer, _] = request["messages"].as_array().unwrap().as_slice()
        else {
            panic!("提问、回答或结果缺失");
        };
        assert_eq!(question["tool_calls"][0]["function"]["name"], "question");
        assert_eq!(question["tool_calls"][0]["id"], receipt["tool_call_id"]);
        assert_eq!(answer["content"], "[回答]: 价格");
        let rows = reports(&request);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["output"], "只读核对完毕");
        MockModel::reply_text(parent, "价格已核对");
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Off))
            .await
            .unwrap();
        opened.handle.submit_text("派发并提问").await.unwrap();
        let mut question = None;
        let mut denied = false;
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::QuestionRequested(req) => {
                    assert!(question.replace(req.id).is_none());
                    release.send(()).unwrap();
                }
                CoreEvent::ApprovalRequested(req) => {
                    assert!(question.is_some() && req.worker_id.is_some());
                    opened
                        .handle
                        .respond_approval(req.id, ApprovalDecision::RejectOnce)
                        .unwrap();
                    denied = true;
                }
                CoreEvent::HistoryAppended(HistoryItem::Worker {
                    report: Some(r), ..
                }) if r.phase == WorkerPhase::Completed => break,
                CoreEvent::TurnFinished { status, .. } => panic!("提问期间提前结束 {status:?}"),
                _ => {}
            }
        }
        assert!(denied && !env.cwd.join("blocked.txt").exists());
        opened
            .handle
            .respond_question(question.unwrap(), QuestionReply::Answer("价格".into()))
            .unwrap();
        finish(
            &mut opened.events,
            TurnStatus::Completed,
            Some("价格已核对"),
        )
        .await;
        opened.handle.close().await.unwrap();
    });
    server.join().unwrap();
}
