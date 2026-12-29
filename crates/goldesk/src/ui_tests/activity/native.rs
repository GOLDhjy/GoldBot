//! Windows 原生验收。新建独立数据目录、测试应用标识与项目，不运行更新、工具、模型或 MCP。
use std::{cell::Cell, fs, path::Path, rc::Rc, time::Duration};

use goldbot_core::{CoreConfig, CoreEngine, CoreEvent, McpPolicy, OpenSessionRequest, TurnStatus};
use gpui_kit::{
    AppContext, Context, TaskExt, Window, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window, px, size,
};

use crate::{Goldesk, Launch, timeline::Timeline};

fn run_demo(
    desk: &mut Goldesk,
    keys: Vec<String>,
    passed: Rc<Cell<bool>>,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    w.set_window_title("Goldesk Activity Test");
    Theme::change(ThemeMode::Light, Some(w), cx);
    desk.select(keys[2].clone(), true, w, cx);
    desk.show_activity(w, cx);
    desk.workspace.prefs.notifications.enabled = false;
    for (i, events) in [
        vec![
            super::start(),
            CoreEvent::QuestionRequested(super::question()),
        ],
        vec![
            super::start(),
            CoreEvent::ApprovalRequested(super::approval()),
        ],
        vec![super::start(), super::finish(TurnStatus::Failed)],
        vec![super::start()],
        vec![super::start(), super::finish(TurnStatus::Completed)],
    ]
    .into_iter()
    .enumerate()
    {
        desk.receive(&keys[i], events, cx);
        desk.sync_question(&keys[i], w, cx);
        desk.sync_activity(w, cx);
    }
    let shots = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/activity-evidence");
    fs::create_dir_all(&shots).unwrap();
    let simulate = std::env::var("GOLDESK_TEST_SIMULATE_CLICK").as_deref() == Ok("1");
    cx.spawn_in(w, async move |this, cx| {
        for (delay, stage) in [
            (1800, "light"),
            (1800, "dark"),
            (1200, "toast"),
            (if simulate { 6200 } else { 20000 }, "click"),
            (1500, "end"),
        ] {
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            this.update_in(cx, |desk, w, cx| {
                println!(
                    "stage={stage} active={} visible={}",
                    w.is_window_active(),
                    w.is_visible()
                );
                let target = &keys[3];
                match stage {
                    "light" | "dark" => {
                        w.render_to_image()
                            .unwrap()
                            .save(shots.join(format!("{stage}.png")))
                            .unwrap();
                        if stage == "light" {
                            desk.switch_theme(w, cx);
                        } else {
                            w.minimize_window();
                        }
                    }
                    "toast" => {
                        desk.workspace.prefs.notifications.enabled = true;
                        desk.ui.foreground = crate::activity::foreground(w);
                        desk.receive(
                            target,
                            vec![CoreEvent::ApprovalRequested(super::approval())],
                            cx,
                        );
                        if simulate {
                            desk.receive(
                                &keys[2],
                                vec![super::start(), super::finish(TurnStatus::Failed)],
                                cx,
                            );
                            desk.receive(
                                &keys[4],
                                vec![super::start(), super::finish(TurnStatus::Completed)],
                                cx,
                            );
                            desk.receive(
                                &keys[0],
                                vec![CoreEvent::QuestionRequested(super::question())],
                                cx,
                            );
                            desk.sync_question(&keys[0], w, cx);
                        }
                        desk.sync_activity(w, cx);
                    }
                    "click" => {
                        if simulate && let Some(tag) = desk.ui.notifications.test_tag(target) {
                            println!("Injecting a simulated activation for the approval tag");
                            desk.activate_notification(&tag, w, cx);
                        }
                    }
                    _ => {
                        let routed = desk.active.as_ref() == Some(target) && !desk.ui.activity;
                        let pending = desk.chats[target].pending_count();
                        println!("simulated={simulate} routed={routed} pending={pending}");
                        passed.set(routed && pending == 1 && crate::activity::foreground(w));
                        if passed.get() {
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join("restored.png"))
                                .unwrap();
                        }
                        cx.quit();
                    }
                }
            })
            .unwrap();
        }
    })
    .detach();
}

#[test]
#[ignore = "需要交互式 Windows 桌面，启动临时窗口并点击原生通知"]
fn windows_activity() {
    let id = format!("com.goldbot.goldesk.Test.{}", uuid::Uuid::new_v4().simple());
    let root = std::env::temp_dir().join(&id);
    fs::create_dir(&root).unwrap();
    let key = format!(r"Software\Classes\AppUserModelId\{id}");
    assert!(windows_registry::CURRENT_USER.open(&key).is_err());
    println!("Smoke identity {id}");
    let data = root.join("data");
    let engine = CoreEngine::start(CoreConfig::with_data_dir(data)).unwrap();
    let mut sessions = vec![];
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for (project, title) in [
        ("Atlas", "整理本周交付报告"),
        ("Goldesk", "检查桌面端回归测试"),
        ("Atlas", "同步离线文档索引"),
        ("Studio", "优化资源加载策略"),
        ("Studio", "核对浅色与深色主题"),
    ] {
        let cwd = root.join(project);
        fs::create_dir_all(&cwd).unwrap();
        let mut req = OpenSessionRequest::interactive_local(&cwd);
        req.policy.mcp = McpPolicy::Disabled;
        let session = runtime.block_on(engine.create_session(req)).unwrap();
        runtime.block_on(session.handle.set_title(title)).unwrap();
        sessions.push(session);
    }
    let result = Rc::new(Cell::new(false));
    let passed = result.clone();
    let closing = engine.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        cx.set_app_identity(&id, "Goldesk Test");
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1140.), px(940.)), cx)),
            app_id: Some(id.clone()),
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                let keys = sessions
                    .into_iter()
                    .map(|session| desk.mount_chat(session, Timeline::default(), None, w, cx))
                    .collect();
                run_demo(&mut desk, keys, passed, w, cx);
                desk
            })
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    runtime.block_on(closing.shutdown());
    if let Ok(k) = windows_registry::CURRENT_USER.open(&key)
        && k.get_string("DisplayName")
            .is_ok_and(|name| name == "Goldesk Test")
    {
        windows_registry::CURRENT_USER.remove_tree(&key).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
    assert!(result.get(), "未观察到原窗口恢复、定位目标并保留待审批请求");
}
