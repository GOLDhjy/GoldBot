//! 用临时会话渲染真实窗口。仅保存该窗口的 GPUI 帧缓冲，不读取桌面或其他应用。
use std::{fs, path::PathBuf, time::Duration};

use goldbot_core::{
    CoreConfig, CoreEngine, HistoryEvent, McpPolicy, OpenSessionRequest, TurnInput,
};
use gpui_kit::{
    AppContext, TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window, px, size,
};

use serde_json::json;

use crate::{
    Goldesk, Launch,
    ui_tests::{TestModel, tool},
};

#[test]
#[ignore = "需要 Windows 原生桌面和 GOLDDESK_RECOVERY_SHOTS 截图目录"]
fn windows_model_recovery_themes() {
    let shots = PathBuf::from(std::env::var_os("GOLDDESK_RECOVERY_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-recovery-{}", uuid::Uuid::new_v4()));
    let project = root.join("桌面客户端");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data"))).unwrap();
    let model = TestModel::new(vec![
        tool(
            "write",
            json!({"path":"验收清单.md","content":"- 离线安装\n- 版本回滚\n"}),
        ),
        json!({"disconnect":true}),
    ]);
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let session = runtime.block_on(engine.create_session(request)).unwrap();
    runtime
        .block_on(session.handle.set_title("核对发布清单"))
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let network = runtime.block_on(engine.create_session(request)).unwrap();
    runtime
        .block_on(network.handle.set_title("整理验收清单"))
        .unwrap();
    let task = TurnInput::new(vec![HistoryEvent::user(
        "请把离线安装、版本回滚写入验收清单，并概述修改。",
    )])
    .unwrap();
    runtime
        .block_on(network.handle.submit_turn_with_recovery(task))
        .unwrap();
    let closing = engine.clone();
    let saved = shots.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(800.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let net = desk.mount_chat(network, Default::default(), None, w, cx);
                let id = desk.mount_chat(session, Default::default(), None, w, cx);
                desk.select(id.clone(), true, w, cx);
                let mut events = super::failed(
                    "帮我核对发布清单，找出遗漏的验收项。",
                    super::limited(Some(45)),
                );
                events.extend(super::failed(
                    "请先检查离线安装和版本回滚。",
                    super::unavailable(),
                ));
                desk.receive(&id, events, cx);
                desk.chat()
                    .unwrap()
                    .input
                    .update(cx, |s, cx| s.set_value("再补充一份测试步骤。", w, cx));
                cx.spawn_in(w, async move |this, cx| {
                    for theme in ["light", "dark", "network-dark", "network-light"] {
                        cx.background_executor()
                            .timer(Duration::from_millis(850))
                            .await;
                        this.update_in(cx, |desk, w, cx| {
                            assert_eq!(Theme::global(cx).is_dark(), theme.ends_with("dark"));
                            if theme.starts_with("network") {
                                assert!(
                                    desk.chat()
                                        .unwrap()
                                        .handle
                                        .model_retry()
                                        .unwrap()
                                        .text_only()
                                );
                            }
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{theme}.png")))
                                .unwrap();
                            match theme {
                                "light" | "network-dark" => desk.switch_theme(w, cx),
                                "dark" => {
                                    desk.select(net.clone(), true, w, cx);
                                    desk.chat().unwrap().input.update(cx, |s, cx| {
                                        s.set_value("还需要补充升级场景。", w, cx)
                                    });
                                }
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
    assert!(project.join("验收清单.md").is_file());
    fs::remove_dir_all(root).unwrap();
    for name in [
        "light.png",
        "dark.png",
        "network-light.png",
        "network-dark.png",
    ] {
        assert!(saved.join(name).is_file());
    }
}
