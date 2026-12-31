//! 回环只提供模型响应。读取、命令、队列、切换会话和重载均走正式路径。
use super::*;

const NEXT: &str = "让刚才那位继续，对照需求给出最小改法。";
const FIRST_TASK: &str = "核对运费门槛";
const NEXT_TASK: &str = "对照需求确认改法";
const FIRST_REPLY: &str =
    "会员订单直接免运费。普通订单实付超过 99 元才免运费，正好 99 元仍收 6 元。";
const SECOND_REPLY: &str = "需求写的是**满 99 元免运费**。\n\n把 `shipping.rs` 中的 `total > 99` 改成 `total >= 99`，会员判断保持不变。";
const ANSWER: &str =
    "将 `total > 99` 改为 `total >= 99`，刚好 **99 元** 就能免运费。会员规则不变。";

/// 派发和等待同批返回，避免主代理与子智能体竞速消费回环响应。
fn delegate(name: &str, args: Value) -> Value {
    let mut calls = tool(name, args);
    let mut wait = tool("wait_agent", json!({}));
    wait["tool_calls"][0]["id"] = json!(format!("wait_{name}"));
    calls["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(wait["tool_calls"][0].take());
    calls
}

fn loopback() -> TestModel {
    let say = |text: &str| json!({"role":"assistant","content":text});
    let mut rules = tool("read", json!({"path":"规则.md"}));
    rules["tool_calls"][0]["id"] = json!("read_rules");
    TestModel::new(vec![
        delegate(
            "spawn_agent",
            json!({
                "name":"结算",
                "description":FIRST_TASK,
                "prompt":"内部任务指令：读 shipping.rs，核对会员和普通订单的运费。"
            }),
        ),
        tool("read", json!({"path":"shipping.rs"})),
        say(FIRST_REPLY),
        tool(
            "question",
            json!({"text":"重点核对哪类订单的边界？","options":["普通订单","会员订单"]}),
        ),
        say("普通订单实付 **99 元** 仍需付 6 元运费，会员订单免运费。"),
        tool("list_agents", json!({})),
        delegate(
            "resume_agent",
            json!({"agent_id":1,"description":NEXT_TASK,"message":"读取规则.md，复核免运费条件，说明最小修改。保持只读。"}),
        ),
        rules,
        // 延迟只为在真实工具运行期间检查侧栏，文件和检查都限定在合成项目。
        tool(
            "shell",
            json!({"command":"Start-Sleep -Seconds 4; Select-String -LiteralPath shipping.rs -Pattern 'total > 99' -SimpleMatch -Quiet"}),
        ),
        say(SECOND_REPLY),
        say(ANSWER),
    ])
}

fn check_requests(requests: &[Value]) {
    assert_eq!(requests.len(), 11);
    let resumed = requests[7]["messages"].as_array().unwrap();
    assert_eq!(resumed[resumed.len() - 2]["content"], FIRST_REPLY);
    assert!(resumed.iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .unwrap()
                .contains("member || total > 99")
    }));
    assert_eq!(
        requests[5]["messages"].as_array().unwrap().last().unwrap()["content"],
        NEXT
    );
    assert!(
        requests[6]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains(FIRST_TASK)
    );
    let receipts = requests[9]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 3);
    assert_eq!(receipts[0]["tool_call_id"], "call_read");
    assert_eq!(receipts[1]["tool_call_id"], "read_rules");
    assert_eq!(receipts[2]["tool_call_id"], "call_shell");
    assert!(receipts[2]["content"].as_str().unwrap().contains("True"));
    assert!(
        receipts[1]["content"]
            .as_str()
            .unwrap()
            .contains("满 99 元免运费")
    );
    for req in requests {
        let system = req["messages"][0]["content"].as_str().unwrap();
        assert_eq!(
            system
                .matches("After making code changes, run the tests needed for those changes.")
                .count(),
            1
        );
        assert!(!system.contains("## Verification"));
    }
}

fn rows(history: &Timeline) -> [usize; 2] {
    let [first, second] = history.worker_rows[..] else {
        panic!("应只有两次派发")
    };
    let mut ids = Vec::new();
    for (i, dispatch, task, answer) in [
        (first, 1, FIRST_TASK, FIRST_REPLY),
        (second, 2, NEXT_TASK, SECOND_REPLY),
    ] {
        let Line::Worker {
            title,
            view,
            details,
            ..
        } = &history.lines[i]
        else {
            unreachable!()
        };
        let report = view.report.as_ref().unwrap();
        assert!(title.contains(task) && title.contains("结算"));
        assert_eq!(report.dispatch, dispatch);
        assert_eq!(report.phase, WorkerPhase::Completed);
        assert_eq!(details[view.reply.unwrap().0], answer);
        assert!(!details.join("").contains("内部任务指令"));
        ids.push(&view.id);
    }
    assert_eq!(ids[0], ids[1]);
    assert_ne!(first, second);
    assert_eq!(history.latest_worker(first), second);
    assert!(matches!(history.lines.last(), Some(Line::Assistant(s)) if s == ANSWER));
    [first, second]
}

fn stage_ready(chat: &crate::Chat, stage: &str) -> bool {
    let log = &chat.history;
    match stage {
        "queue" => log.question.is_some() && !log.submitting,
        "running" => {
            let [_, i] = log.worker_rows[..] else {
                return false;
            };
            matches!(
                &log.lines[i],
                Line::Worker { view, state: ActivityState::Running, .. } if view.steps.len() >= 3
            )
        }
        "result" => !chat.busy() && log.started.is_none() && log.worker_rows.len() == 2,
        _ => unreachable!(),
    }
}

fn running_rows(log: &Timeline) -> [usize; 2] {
    let [first, second] = log.worker_rows[..] else {
        unreachable!()
    };
    let Line::Worker { view, details, .. } = &log.lines[second] else {
        unreachable!()
    };
    let text = details.join("");
    assert!(view.reply.is_none() && !text.contains(FIRST_REPLY));
    assert!(text.contains("规则.md") && !text.contains("shipping.rs"));
    assert_eq!(log.latest_worker(first), second);
    [first, second]
}

fn check_frame(w: &mut Window, frame: &str, first: usize, second: usize) {
    if frame == "chat" {
        for (i, label) in [(first, FIRST_TASK), (second, NEXT_TASK)] {
            let header = w.find(("detail", i));
            let title = header.label().unwrap();
            assert!(title.contains("子智能体") && title.contains(label));
        }
    } else {
        assert!(w.find(("worker-result", second)).visible());
        assert!(w.find(("worker-copy", second)).visible());
        assert!(w.find(("worker-steps", second)).visible());
        assert!(w.try_find(("worker", first)).is_none());
        assert!(w.try_find(("worker-result", first)).is_none());
        assert!(w.try_find(("worker-dispatch", second)).is_none());
        let expanded = matches!(
            frame,
            "expanded" | "expanded-dark" | "narrow-dark" | "earlier-link"
        );
        assert_eq!(
            w.try_find(("worker-process", second)).is_some(),
            expanded,
            "{frame}"
        );
        let state = if frame == "reopened" {
            "仅可回看"
        } else {
            "可续派"
        };
        let worker = w.find(("worker", second));
        let title = worker.label().unwrap();
        assert!(title.contains(state) && title.contains(NEXT_TASK));
    }
}

#[test]
#[ignore = "需要 Windows 桌面，截图写入 target/verify-session-workers/final"]
fn windows_worker_continuation() {
    let root = std::env::temp_dir().join(format!("goldesk-continuation-{}", uuid::Uuid::new_v4()));
    let project = root.join("Maple");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("shipping.rs"),
        "fn fee(total: u32, member: bool) -> u32 { if member || total > 99 { 0 } else { 6 } }",
    )
    .unwrap();
    fs::write(
        project.join("规则.md"),
        "普通订单实付满 99 元免运费，会员订单免运费。",
    )
    .unwrap();
    let shots =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/verify-session-workers/final");
    fs::create_dir_all(&shots).unwrap();
    let saved = shots.clone();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    let model = loopback();
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let session = |title: &str| {
        let mut request = OpenSessionRequest::interactive_local(&project);
        request.policy.mcp = McpPolicy::Disabled;
        let session = runtime.block_on(engine.create_session(request)).unwrap();
        runtime.block_on(session.handle.set_title(title)).unwrap();
        session
    };
    let current = session("核对免运费门槛");
    let other = session("整理订单列表");
    let closing = engine.clone();
    const FRAMES: [&str; 7] = [
        "completed",
        "expanded",
        "expanded-dark",
        "narrow-dark",
        "chat",
        "earlier-link",
        "reopened",
    ];
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let wide = size(px(1340.), px(880.));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, wide, cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let id = desk.mount_chat(current, Default::default(), None, w, cx);
                let other = desk.mount_chat(other, Default::default(), None, w, cx);
                desk.select(id.clone(), true, w, cx);
                desk.chat().unwrap().input.clone().update(cx, |s, cx| {
                    s.set_value(
                        "让子智能体查一下，普通订单和会员订单的免运费门槛一样吗？",
                        w,
                        cx,
                    )
                });
                desk.submit(w, cx);
                cx.spawn_in(w, async move |this, cx| {
                    for stage in ["queue", "running", "result"] {
                        let start = Instant::now();
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                            let ready = this
                                .update(cx, |desk, _| stage_ready(desk.chat().unwrap(), stage))
                                .unwrap();
                            if ready {
                                break;
                            }
                            assert!(start.elapsed() < Duration::from_secs(10), "{stage}");
                        }
                        if stage == "running" {
                            let [first, second] = this
                                .update(cx, |desk, _| running_rows(&desk.chat().unwrap().history))
                                .unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(540))
                                .await;
                            cx.update(|w, _| {
                                assert!(w.find(("worker-process", second)).visible());
                                assert!(w.try_find(("worker-steps", second)).is_none());
                                for i in [first, second] {
                                    assert!(w.try_find(("worker-result", i)).is_none());
                                }
                                w.render_to_image()
                                    .unwrap()
                                    .save(shots.join("running.png"))
                                    .unwrap();
                            })
                            .unwrap();
                        } else if stage == "queue" {
                            cx.update(|w, cx| {
                                w.click("composer-input", cx);
                                w.input(NEXT, cx);
                                w.press("alt-enter", cx);
                            })
                            .unwrap();
                            this.update_in(cx, |desk, w, cx| {
                                assert_eq!(
                                    desk.chat().unwrap().handle.snapshot().queued_messages,
                                    [NEXT]
                                );
                                desk.select(other.clone(), true, w, cx);
                                let snapshot = desk.chat().unwrap().handle.snapshot();
                                assert!(
                                    snapshot.resumable_workers.is_empty()
                                        && snapshot.queued_messages.is_empty()
                                );
                            })
                            .unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(180))
                                .await;
                            let first = this
                                .update_in(cx, |desk, w, cx| {
                                    desk.select(id.clone(), true, w, cx);
                                    desk.chat().unwrap().history.worker_rows[0]
                                })
                                .unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(240))
                                .await;
                            cx.update(|w, cx| {
                                assert!(w.find(("queued", 0usize)).visible());
                                w.render_to_image()
                                    .unwrap()
                                    .save(shots.join("queued.png"))
                                    .unwrap();
                                // 让侧栏保持在旧答复上，下一次派发必须清空旧正文和步骤。
                                w.click(("detail", first), cx);
                                w.click(("worker-link", first), cx);
                                assert!(w.find(("worker-result", first)).visible());
                                w.click(("detail", first), cx);
                                w.click(("answer", 0usize), cx);
                            })
                            .unwrap();
                        }
                    }
                    let [first, second] = this
                        .update(cx, |desk, _| {
                            let chat = desk.chat().unwrap();
                            let snapshot = chat.handle.snapshot();
                            assert!(snapshot.queued_messages.is_empty());
                            assert_eq!(snapshot.resumable_workers.len(), 1);
                            rows(&chat.history)
                        })
                        .unwrap();
                    for frame in FRAMES {
                        if frame == "reopened" {
                            this.update_in(cx, |desk, w, cx| desk.reload_chat(w, cx))
                                .unwrap();
                            let start = Instant::now();
                            loop {
                                cx.background_executor()
                                    .timer(Duration::from_millis(150))
                                    .await;
                                if this.update(cx, |desk, _| !desk.workspace.loading).unwrap() {
                                    break;
                                }
                                assert!(start.elapsed() < Duration::from_secs(10));
                            }
                            this.update(cx, |desk, _| {
                                let chat = desk.chat().unwrap();
                                assert!(chat.handle.snapshot().resumable_workers.is_empty());
                                assert_eq!(rows(&chat.history), [first, second]);
                            })
                            .unwrap();
                            cx.update(|w, cx| {
                                w.click(("detail", first), cx);
                                w.click(("worker-link", first), cx);
                            })
                            .unwrap();
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(550))
                            .await;
                        cx.update(|w, cx| {
                            check_frame(w, frame, first, second);
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{frame}.png")))
                                .unwrap();
                            match frame {
                                "completed" => w.click(("worker-steps", second), cx),
                                "expanded" => Theme::change(ThemeMode::Dark, Some(w), cx),
                                "expanded-dark" => w.resize(size(px(620.), px(820.))),
                                "narrow-dark" => {
                                    w.click("hide-review", cx);
                                    w.resize(wide);
                                    Theme::change(ThemeMode::Light, Some(w), cx);
                                }
                                "chat" => {
                                    w.click(("detail", first), cx);
                                    w.click(("worker-link", first), cx);
                                }
                                "earlier-link" => {}
                                _ => cx.quit(),
                            }
                        })
                        .unwrap();
                    }
                })
                .detach();
                desk
            })
        })
        .detach_and_log_err(cx);
    });
    runtime.block_on(closing.shutdown());
    check_requests(&model.requests());
    fs::remove_dir_all(root).unwrap();
    for frame in FRAMES.into_iter().chain(["queued", "running"]) {
        assert!(saved.join(format!("{frame}.png")).is_file());
    }
}
