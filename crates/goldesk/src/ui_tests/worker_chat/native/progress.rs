//! 仅注入公开事件，按正式路径渲染、切换主题、点击并保存 Windows 测试窗口帧。
use super::*;

const FRAMES: [&str; 6] = [
    "running",
    "closed",
    "linked",
    "narrow-dark",
    "partial",
    "finished",
];

#[test]
#[ignore = "需要 Windows 桌面及 GOLDESK_LIVE_WORKER_SHOTS 输出目录"]
fn windows_live_workers() {
    let shots = PathBuf::from(std::env::var_os("GOLDESK_LIVE_WORKER_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-live-{}", uuid::Uuid::new_v4()));
    let project = root.join("Maple");
    fs::create_dir_all(&project).unwrap();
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
        .block_on(session.handle.set_title("梳理工程结构"))
        .unwrap();
    let closing = engine.clone();
    let saved = shots.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let wide = size(px(1340.), px(860.));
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
                let id = desk.mount_chat(session, Default::default(), None, w, cx);
                desk.select(id.clone(), true, w, cx);
                desk.receive(&id, live::scenario(), cx);
                desk.active_chat_mut().unwrap().history.started =
                    Some(Instant::now() - Duration::from_secs(110));
                cx.spawn_in(w, async move |this, cx| {
                    for frame in FRAMES {
                        cx.background_executor()
                            .timer(Duration::from_millis(650))
                            .await;
                        cx.update(|w, cx| {
                            let header = ("detail", 1usize);
                            assert_eq!(w.find_all(header).len(), 1);
                            match frame {
                                "finished" => {
                                    assert!(w.find(header).label().unwrap().contains("全部完成"));
                                    assert!(w.try_find(("worker-link", 1usize)).is_none());
                                    assert!(
                                        w.find(header).bounds().bottom()
                                            < w.find(("copy", 4usize)).bounds().top()
                                    );
                                }
                                "partial" => {
                                    assert!(w.find(header).label().unwrap().contains("完成 1"))
                                }
                                _ => live::check_waiting(w),
                            }
                            if frame == "linked" {
                                assert!(w.find(("worker-details", 2usize)).visible());
                            }
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{frame}.png")))
                                .unwrap();
                            match frame {
                                "running" => w.click("review", cx),
                                "closed" => w.click(("worker-link", 2usize), cx),
                                "linked" => {
                                    w.click("hide-review", cx);
                                    Theme::change(ThemeMode::Dark, Some(w), cx);
                                    w.resize(size(px(540.), px(800.)));
                                }
                                "narrow-dark" => {
                                    Theme::change(ThemeMode::Light, Some(w), cx);
                                    w.resize(wide);
                                }
                                "partial" => {}
                                _ => cx.quit(),
                            }
                        })
                        .unwrap();
                        if matches!(frame, "narrow-dark" | "partial") {
                            let events = if frame == "partial" {
                                live::finish()
                            } else {
                                vec![live::member(0, WorkerPhase::Completed)]
                            };
                            this.update_in(cx, |d, _, cx| d.receive(&id, events, cx))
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
    for frame in FRAMES {
        assert!(saved.join(format!("{frame}.png")).is_file());
    }
}
