//! 从原生 GPUI 窗口读取帧缓冲，只使用隔离的项目、会话与回环模型。
use std::path::PathBuf;

use goldbot_core::{McpPolicy, OpenSessionRequest};
use gpui_kit::{
    TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window,
};

use super::*;
use crate::timeline::Timeline;

#[test]
#[ignore = "需要 Windows 桌面与 GOLDESK_MEMORY_SHOTS"]
fn windows_project_memory() {
    let shots = PathBuf::from(std::env::var_os("GOLDESK_MEMORY_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-memory-{}", uuid::Uuid::new_v4()));
    let project = root.join("GoldBot");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    let model = TestModel::new(vec![
        json!({"role":"assistant","content":"建议把模型目录放在项目里维护，让离线环境也能查看可用模型。"}),
        json!({"role":"assistant","content":"后续调整模型目录时，我会直接更新本地清单，并检查离线加载。"}),
    ]);
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::desktop_interactive(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let mut session = runtime.block_on(engine.create_session(request)).unwrap();
    let history = runtime.block_on(async {
        session.handle.set_title("模型目录维护约定").await.unwrap();
        session.handle.set_use_memory(true).await.unwrap();
        for message in [
            "离线时也需要浏览模型列表，你有什么建议？",
            "就这样定。模型目录由本地维护，取消从 models.dev 自动同步。",
        ] {
            session.handle.submit_text(message).await.unwrap();
            loop {
                match session.events.recv().await.unwrap() {
                    CoreEvent::TurnFinished { status, .. } => {
                        assert_eq!(status, TurnStatus::Completed);
                        break;
                    }
                    CoreEvent::Failed { message, .. } => panic!("{message}"),
                    _ => {}
                }
            }
        }
        Timeline::replay(session.handle.history().await.unwrap())
    });
    let config = engine.project_configuration(&project).unwrap();
    config
        .append_memory("Goldesk 交互验收请附中文界面的 Windows 截图")
        .unwrap();
    config
        .append_memory("模型目录从 models.dev 自动同步")
        .unwrap();
    let old = config.memory_entries().unwrap();
    config.set_memory_pinned(&old[0], true).unwrap();
    let closing = engine.clone();
    let saved = shots.clone();
    const STAGES: [&str; 7] = [
        "01-message",
        "02-save",
        "02b-confirm",
        "03-manage",
        "04-source",
        "05-off",
        "06-on",
    ];
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1200.), px(890.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let id = desk.mount_chat(session, history, None, w, cx);
                desk.select(id, true, w, cx);
                cx.spawn_in(w, async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(650))
                        .await;
                    cx.update(|w, cx| {
                        if w.try_find("review").is_some() {
                            w.click("review", cx);
                        }
                        w.hover(("save-memory", 2usize), cx);
                    })
                    .unwrap();
                    for stage in STAGES {
                        cx.background_executor()
                            .timer(Duration::from_millis(850))
                            .await;
                        if stage == "02-save" {
                            cx.update(|w, cx| {
                                w.press("ctrl-a", cx);
                                w.input("模型目录由本地维护，取消从 models.dev 自动同步。", cx);
                                w.hover("add-memory", cx);
                            })
                            .unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(400))
                                .await;
                        }
                        if stage == "05-off" {
                            this.update_in(cx, |desk, w, cx| {
                                desk.show_settings(Page::Memory, w, cx)
                            })
                            .unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(650))
                                .await;
                            cx.update(|w, cx| w.click("use-memory", cx)).unwrap();
                            cx.background_executor()
                                .timer(Duration::from_millis(650))
                                .await;
                        }
                        this.update_in(cx, |desk, _, _| {
                            if matches!(stage, "05-off" | "06-on") {
                                assert_eq!(
                                    desk.chat().unwrap().handle.snapshot().use_memory,
                                    stage == "06-on"
                                );
                            }
                            if stage == "04-source" {
                                assert_eq!(desk.chat().unwrap().history.memory_highlight, Some(2));
                            }
                        })
                        .unwrap();
                        cx.update(|w, cx| {
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{stage}.png")))
                                .unwrap();
                            match stage {
                                "01-message" => w.click(("save-memory", 2usize), cx),
                                "02-save" => w.click(("memory-replace", 1usize), cx),
                                "02b-confirm" => w.click("confirm-setting", cx),
                                "03-manage" => w.click(("memory-source", 2usize), cx),
                                "04-source" => (),
                                "05-off" => w.click("use-memory", cx),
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
    assert_eq!(model.requests().len(), 2);
    let entries = config.memory_entries().unwrap();
    assert_eq!(entries.len(), 3);
    assert!(!entries[1].active && entries[2].active && entries[2].source.is_some());
    fs::remove_dir_all(root).unwrap();
    for stage in STAGES {
        assert!(saved.join(format!("{stage}.png")).is_file());
    }
}
