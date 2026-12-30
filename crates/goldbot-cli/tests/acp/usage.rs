//! 只给本机回环模型预置回执。正常退出后由新引擎读取共享目录，独立核对请求数、缺报和总量。

use std::{collections::BTreeMap, fs, io::Write};

use goldbot_core::{
    CoreConfig, CoreEngine,
    usage::{Counts, UsageReport, project_key},
};
use serde_json::json;

use super::{Client, session::terminal_done};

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
    let (mut stream, req) = c.accept();
    assert_eq!(req["model"], "glm-5.4");
    let first = json!({"choices":[{"delta":{"content":"done"}}],"usage":{"total_tokens":4}});
    let stop = json!({"choices":[{"finish_reason":"stop"}]});
    let tail = json!({"choices":[],"usage":{"total_tokens":23}});
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
        data: {first}\n\ndata: {stop}\n\ndata: {tail}\n\ndata: {tail}\n\ndata: [DONE]\n\n"
    )
    .unwrap();
    drop(stream);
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
