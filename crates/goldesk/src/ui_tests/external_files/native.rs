//! Windows 原生测试只读取自己的窗口帧，使用临时目录与本机回环模型。
use goldbot_core::{McpPolicy, OpenSessionRequest};
use gpui_kit::{
    TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window,
};

use super::*;

#[test]
#[ignore = "需要 Windows 桌面及 GOLDESK_PERMISSION_SHOTS 截图目录"]
fn windows_file_permissions() {
    let shots = PathBuf::from(std::env::var_os("GOLDESK_PERMISSION_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-grants-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let project = root.join("文档工具");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("README.md"), "# 文档工具\n").unwrap();
    let [a, b] = skills(&root);
    let model = TestModel::new(vec![
        tool("read", json!({"path":a})),
        update(&b),
        json!({"role":"assistant","content":"已读取项目规范，未修改个人规范。"}),
        tool(
            "shell",
            json!({"command":r"Test-Path -LiteralPath .\README.md -PathType Leaf"}),
        ),
        json!({"role":"assistant","content":"当前项目中有 README.md。"}),
    ]);
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut req = OpenSessionRequest::desktop_interactive(&project);
    req.policy.mcp = McpPolicy::Disabled;
    let session = runtime.block_on(engine.create_session(req)).unwrap();
    runtime
        .block_on(session.handle.set_title("同步技能说明"))
        .unwrap();
    let closing = engine.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            focus: false,
            window_bounds: Some(WindowBounds::centered(None, size(px(1160.), px(800.)), cx)),
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let id = desk.mount_chat(session, Default::default(), None, w, cx);
                desk.select(id, true, w, cx);
                desk.chat().unwrap().input.update(cx, |s, cx| {
                    s.set_value("先读取项目规范，再把个人规范中的「保持简洁」改为「保留示例」。", w, cx)
                });
                cx.spawn_in(w, async move |this, cx| {
                    for stage in ["start", "modes", "read", "update", "next", "command", "done"] {
                        let mut ready = false;
                        for _ in 0..30 {
                            cx.background_executor().timer(Duration::from_millis(350)).await;
                            ready = this.update_in(cx, |desk, w, _| {
                                let chat = desk.chat().unwrap();
                                if stage == "start" {
                                    return true;
                                }
                                if matches!(stage, "next" | "done") {
                                    return !chat.busy();
                                }
                                if stage == "modes" {
                                    assert!(w.find(("option", 2usize)).label().unwrap().contains("完全访问"));
                                    assert!(w.find(("option", 1usize)).label().unwrap().contains("命令逐次审批"));
                                } else if stage == "command" {
                                    if w.try_find("command-detail").is_none() {
                                        return false;
                                    }
                                    assert!(w.find("command-detail").label().unwrap().contains("Test-Path"));
                                    assert!(w.try_find(("decision", 2usize)).is_none());
                                } else if !chat.history.approvals.iter().any(|r| {
                                    matches!(r.kind, ApprovalKind::ExternalFile { operation, .. } if operation.tool_name() == stage)
                                }) || w.try_find("external-paths").is_none() {
                                    return false;
                                }
                                w.render_to_image().unwrap().save(shots.join(format!("permissions-{stage}.png"))).unwrap();
                                true
                            }).unwrap();
                            if ready {
                                break;
                            }
                        }
                        assert!(ready, "未到达截图阶段 {stage}");
                        cx.update(|w, cx| match stage {
                            "start" => w.click("mode", cx),
                            "modes" => {
                                w.click("mode", cx);
                                w.click("send", cx);
                            }
                            "read" => {
                                w.click(("decision", 2usize), cx);
                                Theme::change(ThemeMode::Dark, Some(w), cx);
                            }
                            "update" => w.click(("decision", 0usize), cx),
                            "next" => {
                                // 由用户另起一轮，不把命令当作绕过文件拒绝的手段。
                                Theme::change(ThemeMode::Light, Some(w), cx);
                                w.input("再单独检查项目中是否有 README.md 文件。", cx);
                                w.click("send", cx);
                            }
                            "command" => w.click(("decision", 1usize), cx),
                            "done" => cx.quit(),
                            _ => unreachable!(),
                        }).unwrap();
                    }
                }).detach();
                desk
            })
        }).detach_and_log_err(cx);
    });
    runtime.block_on(closing.shutdown());
    let requests = model.requests();
    assert_eq!(requests.len(), 5);
    assert!(
        requests[4]["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("True")
    );
    assert_eq!(fs::read_to_string(&b).unwrap(), "# 个人规范\n保持简洁\n");
    fs::remove_dir_all(root).unwrap();
}
