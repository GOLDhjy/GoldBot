//! 在临时项目中使用回环模型，截图只读取本测试窗口自身的渲染结果。
use std::{fs, path::Path, time::Duration};

use goldbot_core::{CoreConfig, CoreEngine, McpPolicy, OpenSessionRequest};
use gpui_kit::{
    AppContext, TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window, px, size,
};

use crate::{Goldesk, Launch, ui_tests::TestModel};

#[test]
#[ignore = "需要 Windows 原生窗口，输出到 target/queue"]
fn windows_queue_themes() {
    let root = std::env::temp_dir().join(format!("goldesk-queue-{}", uuid::Uuid::new_v4()));
    let project = root.join("设计文档");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data"))).unwrap();
    let model = TestModel::new(vec![super::question()]);
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let session = runtime.block_on(engine.create_session(request)).unwrap();
    runtime
        .block_on(session.handle.set_title("整理设计方案"))
        .unwrap();
    let closing = engine.clone();
    let shots = std::env::var_os("GOLDESK_QUEUE_SHOTS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/queue"));
    fs::create_dir_all(&shots).unwrap();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            focus: false,
            window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(820.)), cx)),
            ..TitleBar::window_options()
        };
        open_window(options, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let id = desk.mount_chat(session, Default::default(), None, w, cx);
                desk.select(id, true, w, cx);
                let input = desk.chat().unwrap().input.clone();
                input.update(cx, |s, cx| {
                    s.set_value("先确认方案，再整理一页设计说明。", w, cx)
                });
                desk.submit(w, cx);
                cx.spawn_in(w, async move |this, cx| {
                    for stage in [
                        "准备",
                        "empty-light",
                        "empty-dark",
                        "queue-dark",
                        "queue-light",
                        "narrow-light",
                        "narrow-dark",
                        "sending-dark",
                        "sending-light",
                        "returned-light",
                        "returned-dark",
                    ] {
                        let mut ready = false;
                        for _ in 0..20 {
                            cx.background_executor()
                                .timer(Duration::from_millis(450))
                                .await;
                            ready = this
                                .update_in(cx, |desk, w, cx| {
                                    let chat = desk.chat().unwrap();
                                    if stage == "准备" {
                                        if chat.history.question.is_none()
                                            || chat.history.submitting
                                        {
                                            return false;
                                        }
                                        chat.handle
                                            .enqueue_followup("核对两种布局在窄屏上的差异")
                                            .unwrap();
                                        chat.handle
                                            .enqueue_followup("整理测试结果，补充到设计说明，并逐一核对每个窄屏场景下的文字截断、左右间距和操作区域是否清晰可见")
                                            .unwrap();
                                    } else {
                                        if stage.starts_with("returned") {
                                            if chat.drafts.returned.len() != 2 {
                                                return false;
                                            }
                                        } else {
                                            assert!(chat.history.started.is_some());
                                            assert_eq!(
                                                chat.handle.snapshot().queued_followups[0].sending,
                                                stage.starts_with("sending")
                                            );
                                            assert_eq!(
                                                input.read(cx).value().is_empty(),
                                                stage.starts_with("empty")
                                            );
                                        }
                                        w.render_to_image()
                                            .unwrap()
                                            .save(shots.join(format!("{stage}.png")))
                                            .unwrap();
                                        match stage {
                                            "empty-dark" => input.update(cx, |s, cx| {
                                                s.set_value("请保留原有的键盘操作", w, cx)
                                            }),
                                            "queue-light" => w.resize(size(px(620.), px(600.))),
                                            "narrow-dark" => {
                                                let queue = chat.handle.snapshot().queued_followups;
                                                chat.handle.send_queued_now(&queue[0]).unwrap();
                                            }
                                            "sending-light" => desk.stop_sending(cx),
                                            "returned-dark" => (),
                                            _ => desk.switch_theme(w, cx),
                                        }
                                    }
                                    cx.notify();
                                    true
                                })
                                .unwrap();
                            if ready {
                                break;
                            }
                        }
                        assert!(ready, "未进入截图阶段 {stage}");
                    }
                    cx.update(|_, cx| cx.quit()).unwrap();
                })
                .detach();
                desk
            })
        })
        .detach_and_log_err(cx);
    });
    runtime.block_on(closing.shutdown());
    assert_eq!(model.requests().len(), 1);
    fs::remove_dir_all(root).unwrap();
}
