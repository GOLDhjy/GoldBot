//! Windows 原生窗口，仅使用临时工作区和回环模型，截图只读本窗口帧缓冲。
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
#[ignore = "需 Windows 桌面、GOLDESK_COMPACTION_SHOTS 及 GOLDBOT_CONTEXT_WINDOW_TOKENS=32768"]
fn windows_context_compaction() {
    assert_eq!(
        std::env::var("GOLDBOT_CONTEXT_WINDOW_TOKENS").unwrap(),
        "32768"
    );
    let shots = PathBuf::from(std::env::var_os("GOLDESK_COMPACTION_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-context-{}", uuid::Uuid::new_v4()));
    let project = root.join("离线地图");
    fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    let reply = |text: &str| json!({"role":"assistant","content":text});
    let auto = "已核对离线地图的瓦片索引，缺失区域按城市分组。下一步验证断网恢复和资源更新。";
    let manual = "已确定断网续传和增量更新的验收步骤。";
    let model = TestModel::new(vec![
        reply(&format!(
            "索引记录\n{}",
            "瓦片编号 1042，缓存有效。\n".repeat(2000)
        )),
        reply(&format!(
            "按城市汇总完成。北区有 3 张瓦片缺失，南区的资源齐全。\n{}",
            "坐标数据，瓦片版本与本地索引一致。\n".repeat(140)
        )),
        reply("先校验本地索引，再只下载缺失的 3 张瓦片。遇到断网时保存下载进度。"),
        reply("恢复连接后从上次成功的分片继续，原有地图保持可用。"),
        reply(auto),
        reply("建议在下载第 2 张瓦片时断网，恢复连接后检查是否只补齐剩余的 2 张。"),
        reply(
            "已补充校验步骤。更新结束后比对索引版本，再断网打开地图，确认街道和地名都能正常显示。",
        ),
        reply(manual),
    ]);
    model.configure(&engine);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut request = OpenSessionRequest::interactive_local(&project);
    request.policy.mcp = McpPolicy::Disabled;
    let mut session = runtime.block_on(engine.create_session(request)).unwrap();
    let history = runtime.block_on(async {
        session
            .handle
            .set_title("离线地图 · 断网恢复验收")
            .await
            .unwrap();
        for text in [
            "请核对离线地图的瓦片索引。",
            "按城市汇总缺失的区域。",
            "怎么才能减少重复下载？",
            "中途断网时，已有地图还能用吗？",
            "给我一个可以复现的断网测试。",
            "再补一条更新后的校验步骤。",
        ] {
            session.handle.submit_text(text).await.unwrap();
            loop {
                if let CoreEvent::TurnFinished { status, .. } = session.events.recv().await.unwrap()
                {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
            }
        }
        assert_eq!(
            session.handle.context_summary_preview().as_deref(),
            Some(auto)
        );
        assert!(
            !session
                .handle
                .snapshot()
                .context_usage
                .unwrap()
                .should_compact
        );
        Timeline::replay(session.handle.history().await.unwrap())
    });
    let closing = engine.clone();
    let saved = shots.clone();
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1140.), px(810.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(opts, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                desk.workspace.prefs.notifications.enabled = false;
                Theme::change(ThemeMode::Light, Some(w), cx);
                let id = desk.mount_chat(session, history, None, w, cx);
                desk.select(id, true, w, cx);
                cx.spawn_in(w, async move |this, cx| {
                    for stage in [
                        "expand",
                        "tail",
                        "ready",
                        "automatic",
                        "command",
                        "manual",
                        "preview",
                    ] {
                        cx.background_executor()
                            .timer(Duration::from_millis(1000))
                            .await;
                        this.update_in(cx, |desk, _, _| {
                            let chat = desk.chat().unwrap();
                            let status = chat.history.compaction_status().unwrap();
                            println!("{stage} {status}");
                            assert!(status.contains("已压缩") && status.contains("→"));
                            if stage == "manual" {
                                assert!(status.contains("手动压缩"));
                                assert_eq!(
                                    chat.handle.context_summary_preview().as_deref(),
                                    Some(manual)
                                );
                            }
                        })
                        .unwrap();
                        cx.update(|w, cx| {
                            if !matches!(stage, "ready" | "expand" | "tail") {
                                w.render_to_image()
                                    .unwrap()
                                    .save(shots.join(format!("{stage}.png")))
                                    .unwrap();
                            }
                            match stage {
                                "expand" => w.click(("process", 9usize), cx),
                                "tail" => w.click("to-end", cx),
                                "ready" | "manual" => w.hover("context-status", cx),
                                "automatic" => {
                                    assert!(w.find("context-summary-preview").visible());
                                    w.hover("send", cx);
                                    w.input("/compact", cx);
                                }
                                "command" => w.press("enter", cx),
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
    let requests = model.requests();
    assert_eq!(requests.len(), 8);
    for index in [4, 7] {
        assert!(requests[index].get("tools").is_none());
    }
    assert!(!requests[7].to_string().contains(auto));
    assert!(!requests[7].to_string().contains("/compact"));
    fs::remove_dir_all(root).unwrap();
    for name in ["automatic", "command", "manual", "preview"] {
        assert!(saved.join(format!("{name}.png")).is_file());
    }
}
