//! 独立测试项目与合成事件，仅保存本窗口的 GPUI 帧缓冲。
use std::path::Path;

use goldbot_core::{McpPolicy, OpenSessionRequest};
use gpui_kit::{
    TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window,
};

use super::*;

fn finished() -> Vec<CoreEvent> {
    use WorkerPhase::*;
    let mut events = vec![CoreEvent::HistoryAppended(detail(
        "perm",
        WorkerEvent::Message {
            kind: goldbot_core::WorkerMessageKind::Incomplete,
            text: "已检查本地导出，远程路径仍需确认。".into(),
        },
    ))];
    for (id, phase, runs, elapsed_ms, tokens) in [
        ("perm", Incomplete, 2, 81450, 24508),
        ("empty", Cancelled, 0, 0, 0),
        ("build", Failed, 1, 23825, 4498),
        ("tests", TimedOut, 1, 60000, 0),
        ("report", Skipped, 0, 0, 0),
    ] {
        let graph = !matches!(id, "perm" | "empty");
        let deps = if id == "report" {
            vec!["build".into(), "tests".into()]
        } else {
            vec![]
        };
        let report = WorkerReport {
            group_id: if graph { "build" } else { "review" }.to_owned(),
            node: graph.then(|| id.to_owned()),
            role: None,
            dependencies: deps.clone(),
            waiting_for: deps,
            phase,
            failure: (phase == Failed).then_some(goldbot_core::WorkerFailure::ToolExit),
            dispatch: 0,
            runs,
            elapsed_ms,
            usage: Counts {
                tokens,
                reported: match id {
                    "perm" => 5,
                    "build" => 2,
                    _ => 0,
                },
                missing: u64::from(matches!(id, "perm" | "tests")),
            },
        };
        events.push(CoreEvent::HistoryAppended(job(id, id, report)));
    }
    events.push(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
        text: "本地导出权限和文件格式已检查。构建失败，回归测试超时，尚未生成汇总。".into(),
    }));
    events.push(CoreEvent::TurnFinished {
        status: TurnStatus::Completed,
        duration_ms: Some(92700),
        final_reply: None,
    });
    events
}

#[test]
#[ignore = "需要 Windows 原生窗口，输出至 target/verify-worker-panel"]
fn windows_worker_panel() {
    let root = std::env::temp_dir().join(format!("goldesk-workers-{}", uuid::Uuid::new_v4()));
    let project = root.join("Atlas");
    fs::create_dir_all(&project).unwrap();
    let shots = std::env::var_os("GOLDESK_WORKER_PANEL_SHOTS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/verify-worker-panel")
        });
    fs::create_dir_all(&shots).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let session = runtime.block_on(engine.create_session(request)).unwrap();
    runtime
        .block_on(session.handle.set_title("检查导出权限和测试结果"))
        .unwrap();
    let closing = engine.clone();
    let saved = shots.clone();
    const FRAMES: [&str; 6] = [
        "light",
        "dark",
        "expanded",
        "narrow-dark",
        "narrow-light",
        "ended",
    ];
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1320.), px(840.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(opts, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let key = desk.mount_chat(session, Default::default(), None, w, cx);
                desk.select(key.clone(), true, w, cx);
                desk.receive(&key, sample(), cx);
                let first = desk.chat().unwrap().history.worker_rows[0];
                desk.show_tab(crate::summary::Tab::Workers, w, cx);
                cx.spawn_in(w, async move |this, cx| {
                    for stage in FRAMES {
                        cx.background_executor()
                            .timer(Duration::from_millis(650))
                            .await;
                        cx.update(|w, cx| {
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{stage}.png")))
                                .unwrap();
                            assert!(w.find(("worker", first)).visible(), "{stage}");
                            match stage {
                                "light" => Theme::change(ThemeMode::Dark, Some(w), cx),
                                "dark" => w.click(("worker", first), cx),
                                "expanded" => {
                                    assert!(w.find(("worker-context", first)).visible());
                                    w.resize(size(px(620.), px(760.)));
                                }
                                "narrow-dark" => Theme::change(ThemeMode::Light, Some(w), cx),
                                "narrow-light" => {
                                    w.click(("worker", first), cx);
                                    w.resize(size(px(1320.), px(840.)));
                                }
                                _ => {
                                    assert!(w.find("workers-ended").visible());
                                    cx.quit();
                                }
                            }
                        })
                        .unwrap();
                        if stage == "narrow-light" {
                            this.update(cx, |desk, cx| desk.receive(&key, finished(), cx))
                                .unwrap();
                        }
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
    for stage in FRAMES {
        assert!(saved.join(format!("{stage}.png")).is_file());
    }
}
