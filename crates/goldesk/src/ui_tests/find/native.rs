//! 仅打开测试窗口，使用独立项目和引擎目录。截图来自 GPUI 窗口自身的帧缓冲。
use std::{fs, path::Path, time::Duration};

use goldbot_core::{CoreConfig, CoreEngine, McpPolicy, OpenSessionRequest};
use gpui_kit::{
    AppContext, Keystroke, TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window, px, size,
};

use crate::{Goldesk, Launch, timeline::Timeline};

#[test]
#[ignore = "需要 Windows 桌面，生成浅深主题原生窗口截图"]
fn windows_chat_find() {
    let shots = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/find-in-chat");
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-find-{}", uuid::Uuid::new_v4()));
    let project = root.join("Atlas");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data"))).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let session = runtime.block_on(engine.create_session(request)).unwrap();
    runtime
        .block_on(session.handle.set_title("核对发布前的缓存策略"))
        .unwrap();
    let closing = engine.clone();
    let saved = shots.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(790.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                let id = desk.mount_chat(session, Timeline::default(), None, w, cx);
                desk.select(id.clone(), true, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                desk.receive(&id, vec![
                    super::start("帮我核对静态资源的缓存策略。哪些地方需要调整？"),
                    super::call(),
                    super::receipt("首页   /index.html    缓存时间 24 小时\n脚本   /app.71bc.js   缓存时间 1 年"),
                    super::assistant("建议缩短首页的**缓存时间**，让用户发布后能立即加载新版。\n\n- 首页设置为 `no-cache`，每次访问都向服务器验证。\n- 带版本号的脚本可以保留一年缓存。"),
                    super::finish(),
                    super::start("怎么验证改动生效了？"),
                    super::assistant("连续请求首页两次，确认第二次请求带上 `If-None-Match`。文件未变时，服务器应该返回 **304**。"),
                    super::finish(),
                ], cx);
                cx.spawn_in(w, async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(650)).await;
                    cx.update(|w, cx| w.dispatch_keystroke(Keystroke::parse("ctrl-f").unwrap(), cx)).unwrap();
                    this.update_in(cx, |desk, w, cx| {
                        let input = desk.chat().unwrap().find.as_ref().unwrap().input.clone();
                        input.update(cx, |s, cx| s.replace("缓存", w, cx));
                    }).unwrap();
                    for (stage, presses, expected) in [
                        ("user", 0, "1 / 5"),
                        ("tool", 1, "2 / 5"),
                        ("light", 2, "4 / 5"),
                        ("dark", 0, "4 / 5"),
                    ] {
                        for _ in 0..presses {
                            cx.background_executor().timer(Duration::from_millis(250)).await;
                            cx.update(|w, cx| w.dispatch_keystroke(Keystroke::parse("enter").unwrap(), cx)).unwrap();
                        }
                        cx.background_executor().timer(Duration::from_millis(800)).await;
                        this.update_in(cx, |desk, w, cx| {
                            let find = desk.chat().unwrap().find.as_ref().unwrap();
                            println!("{stage} {}", find.label());
                            assert_eq!(find.label(), expected);
                            w.render_to_image().unwrap().save(shots.join(format!("{stage}.png"))).unwrap();
                            match stage {
                                "user" | "tool" => {}
                                "light" => desk.switch_theme(w, cx),
                                _ => cx.quit(),
                            }
                        }).unwrap();
                    }
                }).detach();
                desk
            })
        }).detach_and_log_err(cx);
    });
    runtime.block_on(closing.shutdown());
    fs::remove_dir_all(root).unwrap();
    for stage in ["user", "tool", "light", "dark"] {
        assert!(saved.join(format!("{stage}.png")).is_file());
    }
}
