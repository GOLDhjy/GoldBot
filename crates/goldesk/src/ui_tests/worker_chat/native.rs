//! 并行场景注入公开事件，单任务由本机回环模型驱动并重开。仅截取隔离测试窗口的原生帧缓冲。
mod continuation;
mod progress;

use std::path::PathBuf;

use goldbot_core::{
    ActivityState, McpPolicy, OpenSessionRequest, ToolCategory, WorkerEvent, WorkerPhase,
    WorkerReport, usage::Counts,
};
use gpui_kit::{
    TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window,
};

use super::*;

const INDEX: &str = "检查唯一索引";
const IMPORT: &str = "并发导入";
const COUNT: &str = "核对订单数";

/// 两个独立会话分别展示完成和超时。每个任务只收到一次终态。
fn scenario(large: bool) -> (Vec<CoreEvent>, Vec<CoreEvent>) {
    use CoreEvent::HistoryAppended;
    use WorkerEvent::{Message, ToolFinished, ToolStarted, Usage};
    use WorkerPhase::*;

    let (group, prompt) = if large {
        ("large", "用 10 万行订单测试并发导入。")
    } else {
        (
            "regular",
            "同一份订单 CSV 同时导入两次，会不会产生重复记录？",
        )
    };
    let node = |name: &str, phase, elapsed_ms, (tokens, reported)| {
        let waiting = matches!(phase, Waiting | Skipped);
        let mut report = WorkerReport {
            group_id: group.into(),
            node: Some(name.into()),
            dispatch: 1,
            phase,
            runs: u32::from(!waiting),
            elapsed_ms,
            usage: Counts {
                tokens,
                reported,
                missing: 0,
            },
            ..Default::default()
        };
        let mut title = format!("DAG · {name}");
        if name == COUNT {
            title.push_str(&format!(" ← {IMPORT}"));
            report.dependencies.push(IMPORT.into());
            if waiting {
                report.waiting_for.push(IMPORT.into());
            }
        }
        HistoryAppended(HistoryItem::Worker {
            id: format!("{group}-{name}"),
            title,
            state: match phase {
                Completed => ActivityState::Completed,
                TimedOut => ActivityState::Failed,
                Skipped => ActivityState::Cancelled,
                _ => ActivityState::Running,
            },
            report: Some(Box::new(report)),
        })
    };
    let step = |name, detail| {
        HistoryAppended(HistoryItem::WorkerDetail {
            id: format!("{group}-{name}"),
            dispatch: 1,
            detail,
        })
    };
    let message = |name, text: &str| {
        step(
            name,
            Message {
                kind: goldbot_core::WorkerMessageKind::Final,
                text: text.into(),
            },
        )
    };
    let tool = |name: &str, category, target: &str| {
        step(
            IMPORT,
            ToolStarted {
                call_id: name.into(),
                name: name.into(),
                category: Some(category),
                target: Some(target.into()),
            },
        )
    };
    let done = |name: &str, exit_code, summary: &str| {
        step(
            IMPORT,
            ToolFinished {
                call_id: name.into(),
                exit_code,
                summary: summary.into(),
            },
        )
    };
    let text = |text: &str| HistoryAppended(HistoryItem::AssistantText { text: text.into() });
    let running = vec![
        CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: prompt.into(),
            }],
        },
        text("我会并行检查唯一索引和导入逻辑，等两次导入都结束后，再核对订单数。"),
        node(INDEX, Running, 0, (0, 0)),
        node(IMPORT, Running, 24_000, (6_284, 2)),
        node(COUNT, Waiting, 0, (0, 0)),
        message(INDEX, "订单号已有唯一索引。"),
        node(INDEX, Completed, 8_600, (3_412, 1)),
        tool("read", ToolCategory::Read, "import_orders.rs"),
        done("read", 0, "已读取 86 行"),
        step(
            IMPORT,
            Usage {
                used: 8_320,
                size: 128_000,
            },
        ),
        tool("shell", ToolCategory::Execute, "cargo test"),
    ];
    let (mut finished, answer, duration_ms) = if large {
        (
            vec![
                done("shell", -1, "子任务已超时"),
                node(IMPORT, TimedOut, 120_000, (6_284, 2)),
                node(COUNT, Skipped, 0, (0, 0)),
            ],
            "导入在 2 分钟后超时，未能核对订单数。建议先用 1 万行复测，排查锁等待。",
            122_000,
        )
    } else {
        (
            vec![
                done("shell", 0, "并发测试通过"),
                message(IMPORT, "两次导入均已结束。"),
                node(IMPORT, Completed, 36_000, (7_548, 3)),
                node(COUNT, Running, 0, (0, 0)),
                message(COUNT, "共 1,200 条订单，订单号均唯一。"),
                node(COUNT, Completed, 4_500, (2_146, 1)),
            ],
            "同一份 CSV 同时导入两次，最终保留了 **1,200 条订单**。订单总数与源文件一致，没有重复记录。",
            42_000,
        )
    };
    finished.push(text(answer));
    finished.push(CoreEvent::TurnFinished {
        status: TurnStatus::Completed,
        final_reply: Some(answer.into()),
        duration_ms: Some(duration_ms),
    });
    (running, finished)
}

#[test]
#[ignore = "需要 Windows 桌面及 GOLDESK_WORKER_CHAT_SHOTS 输出目录"]
fn windows_worker_chat() {
    let shots = PathBuf::from(std::env::var_os("GOLDESK_WORKER_CHAT_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-worker-chat-{}", uuid::Uuid::new_v4()));
    let project = root.join("Atlas");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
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
    let regular = session("验证订单导入去重");
    let large = session("并发导入压测");
    // 另用一个真实 Core 会话执行读工具，确认历史中的调度命令和私有任务正文未进入展示。
    fs::write(
        project.join("orders.sql"),
        "CREATE UNIQUE INDEX orders_no ON orders(order_no);",
    )
    .unwrap();
    let model = TestModel::new(vec![
        tool(
            "sub_agent",
            json!({"nodes":[{"id":"检查订单号索引","task":"内部任务指令：只读检查 orders.sql"}]}),
        ),
        tool("read", json!({"path":"orders.sql"})),
        json!({"role":"assistant","content":"订单号字段设置了唯一索引。"}),
        json!({"role":"assistant","content":"是的，orders.sql 在 order_no 上创建了唯一索引 orders_no。"}),
    ]);
    model.configure(&engine);
    let (reopened, history) = runtime.block_on(async {
        let mut request = OpenSessionRequest::interactive_local(&project);
        request.policy.mcp = McpPolicy::Disabled;
        let mut run = engine.create_session(request.clone()).await.unwrap();
        let key = run.handle.id().to_owned();
        run.handle.set_title("核对订单表结构").await.unwrap();
        run.handle
            .submit_text("订单表里有防止订单号重复的约束吗？")
            .await
            .unwrap();
        loop {
            match run.events.recv().await.unwrap() {
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
                CoreEvent::Failed { message, .. } => panic!("{message}"),
                CoreEvent::ApprovalRequested(_) | CoreEvent::QuestionRequested(_) => {
                    panic!("只读检查不应等待输入")
                }
                _ => {}
            }
        }
        run.handle.close().await.unwrap();
        let reopened = engine.open_session(key, request).await.unwrap();
        let history = Timeline::replay(reopened.handle.history().await.unwrap());
        (reopened, history)
    });
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].to_string().contains("CREATE UNIQUE INDEX"));
    assert!(
        !history
            .lines
            .iter()
            .any(|line| matches!(line, Line::Tools(_)))
    );
    let [index] = history.worker_rows[..] else {
        panic!("应只展示一个任务")
    };
    let Line::Worker { view, details, .. } = &history.lines[index] else {
        unreachable!()
    };
    assert!(!details.join("").contains("内部任务指令"));
    let report = view.report.as_ref().unwrap();
    assert_eq!(report.phase, WorkerPhase::Completed);
    assert_eq!((report.usage.missing, report.usage.reported), (2, 0));
    let closing = engine.clone();
    let saved = shots.clone();
    const FRAMES: [&str; 7] = [
        "running-light",
        "expanded-light",
        "linked-light",
        "expanded-narrow-dark",
        "finished-light",
        "timeout-dark",
        "timeout-narrow-dark",
    ];
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let wide = size(px(1280.), px(820.));
        let narrow = size(px(620.), px(820.));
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
                let id = desk.mount_chat(regular, Default::default(), None, w, cx);
                let other = desk.mount_chat(large, Default::default(), None, w, cx);
                let single = desk.mount_chat(reopened, history, None, w, cx);
                desk.select(id.clone(), true, w, cx);
                let (running, mut finished) = scenario(false);
                desk.receive(&id, running, cx);
                desk.active_chat_mut().unwrap().history.started =
                    Some(Instant::now() - Duration::from_secs(26));
                assert!(desk.chat().unwrap().show_review);
                cx.spawn_in(w, async move |this, cx| {
                    let header = ("detail", 2usize);
                    let link = ("worker-link", 3usize);
                    cx.background_executor()
                        .timer(Duration::from_millis(650))
                        .await;
                    cx.update(|w, cx| w.click("review", cx)).unwrap();
                    for stage in FRAMES {
                        cx.background_executor()
                            .timer(Duration::from_millis(650))
                            .await;
                        cx.update(|w, cx| {
                            assert!(w.find(header).visible(), "{stage}");
                            if matches!(stage, "running-light" | "timeout-dark") {
                                assert!(w.try_find(link).is_none());
                            } else {
                                for row in 2..=4usize {
                                    assert!(w.find(("worker-link", row)).visible(), "{stage}");
                                }
                            }
                            if stage == "linked-light" {
                                assert!(w.find(("worker-details", 3usize)).visible());
                                assert!(w.find(("worker-context", 3usize)).visible());
                            }
                            if stage == "finished-light" || stage.starts_with("timeout") {
                                assert!(w.find(("copy", 5usize)).visible(), "{stage}");
                            }
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{stage}.png")))
                                .unwrap();
                            match stage {
                                "running-light" => w.click(header, cx),
                                "expanded-light" => w.click(link, cx),
                                "linked-light" => {
                                    w.click("review", cx);
                                    Theme::change(ThemeMode::Dark, Some(w), cx);
                                    w.resize(narrow);
                                }
                                "expanded-narrow-dark" => {
                                    Theme::change(ThemeMode::Light, Some(w), cx);
                                    w.resize(wide);
                                }
                                "finished-light" => Theme::change(ThemeMode::Dark, Some(w), cx),
                                "timeout-dark" => {
                                    w.click(header, cx);
                                    w.resize(narrow);
                                }
                                "timeout-narrow-dark" => {
                                    Theme::change(ThemeMode::Light, Some(w), cx);
                                    w.resize(wide);
                                }
                                _ => unreachable!(),
                            }
                        })
                        .unwrap();
                        if stage == "expanded-narrow-dark" {
                            this.update_in(cx, |desk, _, cx| {
                                desk.receive(&id, std::mem::take(&mut finished), cx)
                            })
                            .unwrap();
                        } else if stage == "finished-light" {
                            this.update_in(cx, |desk, w, cx| {
                                desk.select(other.clone(), true, w, cx);
                                let (mut events, end) = scenario(true);
                                events.extend(end);
                                desk.receive(&other, events, cx);
                            })
                            .unwrap();
                        }
                    }
                    this.update_in(cx, |desk, w, cx| desk.select(single, true, w, cx))
                        .unwrap();
                    for frame in ["single-light", "expand", "single-linked"] {
                        cx.background_executor()
                            .timer(Duration::from_millis(650))
                            .await;
                        cx.update(|w, cx| {
                            if frame == "expand" {
                                w.click(("worker-link", index), cx);
                                return;
                            }
                            let header = ("detail", index);
                            assert!(
                                w.find(header)
                                    .label()
                                    .unwrap()
                                    .contains("检查订单号索引 · 已完成")
                            );
                            if frame == "single-linked" {
                                assert!(w.find(("worker-details", index)).visible());
                                assert!(w.find(("worker-result", index)).visible());
                                assert!(w.find(("worker-copy", index)).visible());
                                assert!(w.find(("worker-steps", index)).visible());
                                assert!(w.try_find(("worker-process", index)).is_none());
                                assert!(
                                    w.find(("worker", index))
                                        .label()
                                        .unwrap()
                                        .contains("用量缺报 2 次")
                                );
                            }
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{frame}.png")))
                                .unwrap();
                            if frame == "single-light" {
                                w.click(header, cx);
                            } else {
                                cx.quit();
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
    fs::remove_dir_all(root).unwrap();
    for stage in FRAMES.into_iter().chain(["single-light", "single-linked"]) {
        assert!(saved.join(format!("{stage}.png")).is_file());
    }
}
