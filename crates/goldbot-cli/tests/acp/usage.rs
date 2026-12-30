//! 只给本机回环模型预置回执。正常退出后由新引擎读取共享目录，独立核对请求数、缺报和总量。

use std::{collections::BTreeMap, fs, io::Write, net::TcpStream};

use goldbot_core::{
    CoreConfig, CoreEngine,
    usage::{Counts, UsageReport, project_key},
};
use serde_json::{Value, json};

use super::{
    Client, function_call,
    session::{agent_receipt, batch_replies, reply_batch, terminal_done},
    tool_schema,
};

const FLASH: &str = "deepseek/deepseek-flash";
const GLM: &str = "glm/glm-5.4";

pub(super) fn sum(items: impl Iterator<Item = Counts>) -> Counts {
    items.fold(Counts::default(), |mut a, b| {
        a.tokens += b.tokens;
        a.reported += b.reported;
        a.missing += b.missing;
        a
    })
}

impl Client {
    fn usage_after_exit(&mut self) -> UsageReport {
        self.child.stdin.take();
        assert!(self.child.wait().unwrap().success());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let config = CoreConfig::with_data_dir(self.root.join("home"));
            let engine = CoreEngine::with_runtime(config, rt.handle().clone()).unwrap();
            let report = engine.token_usage().await;
            assert_eq!(engine.token_usage().await.days, report.days);
            engine.shutdown().await;
            report
        })
    }

    /// 按实际日期核对，测试恰好跨过午夜也不要求所有请求落在同一天。
    pub(super) fn check_usage(&mut self, expected: &[(&str, u64, u64, u64)]) -> UsageReport {
        let report = self.usage_after_exit();
        assert!(!report.degraded);
        let mut actual = BTreeMap::new();
        for (&date, day) in &report.days {
            assert_eq!(sum(day.projects.values().copied()), day.total);
            assert_eq!(sum(day.models.values().copied()), day.total);
            for (key, count) in &day.models {
                let value = actual.entry(key.as_str()).or_default();
                *value = sum([*value, *count].into_iter());
            }
            for (start, end, total) in [report.week(date), report.month(date)] {
                assert_eq!(
                    total,
                    sum(report.days.range(start..=end).map(|(_, d)| d.total))
                );
            }
        }
        let expected = expected
            .iter()
            .map(|&(model, tokens, reported, missing)| {
                (
                    model,
                    Counts {
                        tokens,
                        reported,
                        missing,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual, expected);
        eprintln!("用量对账通过 {actual:?}");
        report
    }
}

fn reply_repeated_usage(mut stream: TcpStream, content: &str, tokens: u64) {
    let first = json!({"choices":[{"delta":{"content":content}}],"usage":{"total_tokens":4}});
    let stop = json!({"choices":[{"finish_reason":"stop"}]});
    let tail = json!({"choices":[],"usage":{"total_tokens":tokens}});
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
        data: {first}\n\ndata: {stop}\n\ndata: {tail}\n\ndata: {tail}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
}

#[test]
fn concurrent_cli_and_acp_attribute_search_and_repeated_sse_usage_once() {
    let mut c = Client::new();
    let id = c.session("editor-project");
    c.select(&id, "model", GLM);
    c.prompt(3, &id, "private-search");
    c.tool("web_search", json!({"query":"private-query"}));
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    let (search, req) = c.accept();
    assert_eq!(req["model"], "deepseek-flash");
    assert_eq!(req["stream"], false);
    assert_eq!(req["tools"][0]["type"], "deepseek_web_search");

    // 搜索与另一工作区的终端请求同时在途。
    let cwd = c.root.join("terminal-project");
    fs::create_dir(&cwd).unwrap();
    let child = c
        .terminal(&cwd)
        .args(["-p", "terminal request"])
        .spawn()
        .unwrap();
    let (terminal, _) = c.accept();
    Client::reply(terminal, "terminal answer");
    Client::reply_json(
        search,
        json!({
            "choices":[{"finish_reason":"stop","message":{
                "server_tool_calls":[{"calls":[{"kind":"search","status":"completed","sources":[]}]}]
            }}],
            "usage":{"prompt_tokens":11,"completion_tokens":7,
                     "prompt_tokens_details":{"cached_tokens":6},
                     "completion_tokens_details":{"reasoning_tokens":2}}
        }),
    );
    terminal_done(child, "terminal answer");
    c.status(&call, "completed");
    let (stream, req) = c.accept();
    assert_eq!(req["model"], "glm-5.4");
    reply_repeated_usage(stream, "done", 23);
    c.finished(3, "done");
    c.close(&id);
    c.reload(&id, &c.root.join("editor-project"));
    // 终端 42，ACP 的两次主请求 42 + 23，搜索 11 + 7。回放和累计帧不增加总数。
    let report = c.check_usage(&[(FLASH, 60, 2, 0), (GLM, 65, 2, 0)]);
    for entry in fs::read_dir(c.root.join("home/usage")).unwrap() {
        let saved = fs::read_to_string(entry.unwrap().path()).unwrap();
        for private in [
            "private-search",
            "private-query",
            "editor-project",
            "terminal-project",
            "local-test",
            "local-glm",
            "local-terminal-key",
            "terminal answer",
            "127.0.0.1",
        ] {
            assert!(!saved.contains(private));
        }
    }
    for (folder, tokens) in [("editor-project", 83), ("terminal-project", 42)] {
        let key = project_key(&c.root.join(folder).canonicalize().unwrap());
        let actual = sum(report
            .days
            .values()
            .filter_map(|day| day.projects.get(&key).copied()));
        assert_eq!(actual.tokens, tokens);
    }
}

#[test]
fn cancellation_keeps_only_terminal_usage_and_distinguishes_zero() {
    let mut c = Client::new();
    let id = c.session("cancel");
    for (turn, reason) in [(3, None), (4, Some("stop"))] {
        c.prompt(turn, &id, "cancel");
        let (mut stream, _) = c.accept();
        let event = json!({
            "choices":[{"delta":{"content":"visible"},"finish_reason":reason}],
            "usage":{"total_tokens":17}
        });
        // 已收到正文，但 HTTP 流仍保持打开。只有第二次已经包含明确的终值。
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").unwrap();
        assert_eq!(
            c.update("agent_message_chunk")["content"]["text"],
            "visible"
        );
        c.cancel(&id);
        assert_eq!(c.result(turn)["stopReason"], "cancelled");
    }
    // 真实零、一项缺失、空回执和无法解析的计数均不能阻断正文，也不能触发额外重试。
    for (turn, usage) in [
        (5, json!({"total_tokens":0})),
        (6, json!({"prompt_tokens":88})),
        (7, json!(null)),
        (8, json!({"total_tokens":"unknown"})),
    ] {
        c.prompt(turn, &id, "next");
        Client::reply_json(
            c.accept().0,
            json!({
                "choices":[{"message":{"role":"assistant","content":"ok"}}],
                "usage":usage
            }),
        );
        c.finished(turn, "ok");
    }
    c.check_usage(&[(FLASH, 17, 2, 4)]);
}

/// 所有请求都在途后再应答。子请求按独有的输入识别，不依赖网络到达顺序。
fn pending_workers<const N: usize>(
    c: &Client,
    prompts: [&str; N],
) -> ((TcpStream, Value), [TcpStream; N]) {
    let mut parent = None;
    let mut workers = [const { None }; N];
    for _ in 0..=N {
        let (stream, request) = c.accept();
        let messages = &request["messages"];
        if tool_schema(&request, "spawn_agent").is_some() {
            assert!(parent.replace((stream, messages.clone())).is_none());
        } else {
            let text = &messages.as_array().unwrap().last().unwrap()["content"];
            let index = prompts.iter().position(|p| text == *p).expect("未知子请求");
            assert!(workers[index].replace(stream).is_none());
        }
    }
    (parent.unwrap(), workers.map(Option::unwrap))
}

fn finish_worker_turn(c: &Client, turn: u64, prompt: &str, answer: &str, tokens: u64) {
    let ((parent, messages), [worker]) = pending_workers(c, [prompt]);
    assert_eq!(
        agent_receipt(messages.as_array().unwrap().last().unwrap())["agent_id"],
        1
    );
    Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
    Client::reply_json(
        worker,
        json!({
            "choices":[{"message":{"role":"assistant","content":answer},"finish_reason":"stop"}],
            "usage":{"total_tokens":tokens}
        }),
    );
    let messages = c.answer("完成");
    assert_eq!(
        agent_receipt(messages.as_array().unwrap().last().unwrap())["output"],
        answer
    );
    loop {
        let msg = c.recv();
        if msg["id"] == turn {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        assert_eq!(msg["method"], "session/update", "{msg}");
    }
}

/// 用公开结果反查对应的任务标识，再核对该次结束时的累计值。
fn completed_worker<'a>(
    turn: &'a Value,
    answer: &str,
    runs: u64,
    (tokens, reported, missing): (u64, u64, u64),
) -> &'a Value {
    let events = turn["events"].as_array().unwrap();
    let result = events
        .iter()
        .find(|e| {
            e["event"] == "worker_detail"
                && e["detail"]["type"] == "message"
                && e["detail"]["text"] == answer
        })
        .expect("缺少子任务结果");
    let end = events
        .iter()
        .find(|e| {
            e["event"] == "worker"
                && e["id"] == result["id"]
                && e["state"] == "completed"
                && e["report"]["runs"] == runs
        })
        .expect("缺少对应的子任务终态");
    assert_eq!(end["title"], "核对");
    let report = &end["report"];
    assert!(report["group_id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(report["node"].is_null());
    assert_eq!(report["dependencies"], json!([]));
    assert_eq!(report["waiting_for"], json!([]));
    assert_eq!(report["phase"], "completed");
    assert!(report["elapsed_ms"].is_u64());
    assert_eq!(
        report["usage"],
        json!({"tokens":tokens,"reported":reported,"missing":missing})
    );
    end
}

#[test]
fn same_named_workers_isolate_usage_across_retry_resume_and_reload() {
    let mut c = Client::configured(None, &[("GOLDBOT_MAX_PARALLEL_AGENTS", "2")]);
    let id = c.session("worker-usage");
    c.prompt(3, &id, "并行核对");
    let spawns = ["甲", "乙"]
        .map(|prompt| function_call("spawn_agent", json!({"description":"核对","prompt":prompt})));
    reply_batch(c.accept().0, &spawns);
    let ((parent, messages), [mut first, second]) = pending_workers(&c, ["甲", "乙"]);
    for (i, reply) in batch_replies(&messages, &spawns).iter().enumerate() {
        assert_eq!(agent_receipt(reply)["agent_id"], i + 1);
    }
    let waits = [2, 1].map(|id| function_call("wait_agent", json!({"agent_id":id})));
    reply_batch(parent, &waits);

    // 甲的 503 有可信回执，退避时乙完成但未报告用量。甲重试的累计尾帧只算一次。
    let body = r#"{"usage":{"total_tokens":9}}"#;
    write!(
        first,
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    drop(first);
    Client::reply_json(
        second,
        json!({
            "choices":[{"message":{"role":"assistant","content":"乙完成"},"finish_reason":"stop"}]
        }),
    );
    let (retry, request) = c.accept();
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        "甲"
    );
    reply_repeated_usage(retry, "甲完成", 11);
    let messages = c.tool("resume_agent", json!({"agent_id":1,"message":"复核甲"}));
    for (reply, answer) in batch_replies(&messages, &waits)
        .iter()
        .zip(["乙完成", "甲完成"])
    {
        assert_eq!(agent_receipt(reply)["output"], answer);
    }
    finish_worker_turn(&c, 3, "复核甲", "复核完成", 7);
    let saved = c.history(&id);
    let first_turn = &saved["history"][0];
    let a = completed_worker(first_turn, "甲完成", 1, (20, 2, 0));
    let b = completed_worker(first_turn, "乙完成", 1, (0, 0, 1));
    let resumed = completed_worker(first_turn, "复核完成", 2, (27, 3, 0));
    assert_ne!(a["id"], b["id"]);
    assert_eq!(a["id"], resumed["id"]);
    assert_eq!(a["report"]["group_id"], b["report"]["group_id"]);
    assert_eq!(a["report"]["group_id"], resumed["report"]["group_id"]);
    assert!(resumed["report"]["elapsed_ms"].as_u64() >= a["report"]["elapsed_ms"].as_u64());

    // 重开后复用轮内编号 1。真零是一次已报告的请求，不能延续上一轮的累计值。
    c.close(&id);
    c.reload(&id, &c.root.join("worker-usage"));
    c.prompt(4, &id, "再次核对");
    c.tool("spawn_agent", json!({"description":"核对","prompt":"丙"}));
    finish_worker_turn(&c, 4, "丙", "丙完成", 0);
    let reopened = c.history(&id);
    assert_eq!(&reopened["history"][0], first_turn);
    let next = completed_worker(&reopened["history"][1], "丙完成", 1, (0, 1, 0));
    assert_ne!(next["id"], a["id"]);
    assert_ne!(next["id"], b["id"]);
    assert_ne!(next["report"]["group_id"], a["report"]["group_id"]);
    // 主代理分别发出五次和三次请求。重开、任务报告和重复尾帧均不重复入账。
    c.check_usage(&[(FLASH, 8 * 42 + 27, 12, 1)]);
}

#[test]
fn unavailable_usage_directory_never_blocks_chat() {
    let mut c = Client::new();
    fs::write(c.root.join("home/usage"), "not a directory").unwrap();
    let id = c.session("storage-fault");
    c.prompt(3, &id, "hello");
    c.answer("still works");
    c.finished(3, "still works");
    let report = c.usage_after_exit();
    assert!(report.degraded);
    assert!(report.days.is_empty());
}
