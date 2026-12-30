//! Windows 原生验收仅保存本测试窗口的帧缓冲，不接触桌面其余窗口。
use std::path::PathBuf;

use goldbot_core::McpPolicy;
use gpui_kit::{
    TaskExt, WindowBounds, WindowOptions, application, assets,
    component::{Theme, ThemeMode, TitleBar},
    open_window,
};

use super::*;
use crate::settings::Page;

#[test]
#[ignore = "需要 Windows 桌面及 GOLDESK_USAGE_SHOTS 输出目录"]
fn windows_usage_calendar() {
    let shots = PathBuf::from(std::env::var_os("GOLDESK_USAGE_SHOTS").unwrap());
    fs::create_dir_all(&shots).unwrap();
    let root = std::env::temp_dir().join(format!("goldesk-usage-{}", uuid::Uuid::new_v4()));
    let today = Local::now().date_naive();
    let projects = ["GoldBot", "Atlas", "Build Tools"];
    for name in projects {
        fs::create_dir_all(root.join(name)).unwrap();
    }
    for n in 0..342 {
        let date = today - Days::new(n);
        if (78..85).contains(&n) {
            continue;
        }
        let amount = match n {
            0 => 68472,
            1 => 135610,
            2 => 87320,
            22 => 52374,
            _ if (n * 7 + 9) % 17 < 2
                || (date.weekday().num_days_from_monday() >= 5 && n % 3 != 0) =>
            {
                0
            }
            _ => ((n * 53 + 3) % 131).pow(2) * 7 + 500,
        };
        let a = amount * 58 / 100;
        let b = amount * 27 / 100;
        for ((name, model), count) in projects
            .into_iter()
            .zip(["glm/glm-5.4", "deepseek/deepseek-flash", "kimi/kimi-k2.5"])
            .zip([a, b, amount - a - b])
        {
            add(&root, date, name, model, Some(count));
        }
    }
    add(&root, today - Days::new(48), "Atlas", "glm/glm-5.4", None);
    let engine = CoreEngine::start(CoreConfig::with_data_dir(root.join("data")))
        .unwrap()
        .without_user_mcp();
    let closing = engine.clone();
    let saved = shots.clone();
    let dirs = projects.map(|p| root.join(p).canonicalize().unwrap());
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(740.)), cx)),
            focus: false,
            ..TitleBar::window_options()
        };
        open_window(opts, cx, move |w, cx| {
            cx.new(|cx| {
                let mut desk = Goldesk::new(engine, Launch::default(), McpPolicy::Disabled, w, cx);
                for path in dirs {
                    desk.workspace.prefs.remember(&path);
                }
                Theme::change(ThemeMode::Light, Some(w), cx);
                desk.show_settings(Page::Usage, w, cx);
                cx.spawn_in(w, async move |_, cx| {
                    let chosen = today - Days::new(22);
                    for stage in ["light", "hover", "selected", "dark", "narrow"] {
                        cx.background_executor()
                            .timer(Duration::from_millis(750))
                            .await;
                        cx.update(|w, cx| {
                            w.render_to_image()
                                .unwrap()
                                .save(shots.join(format!("{stage}.png")))
                                .unwrap();
                            let visible = if stage == "narrow" { chosen } else { today };
                            assert!(w.find(day(visible)).visible(), "{stage} {visible}");
                            match stage {
                                "light" => w.hover(day(chosen), cx),
                                "hover" => {
                                    w.click(day(chosen), cx);
                                    w.click("usage-models", cx);
                                    assert!(w.find("usage-ranges").visible());
                                }
                                "selected" => Theme::change(ThemeMode::Dark, Some(w), cx),
                                "dark" => {
                                    Theme::change(ThemeMode::Light, Some(w), cx);
                                    w.resize(size(px(620.), px(730.)));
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
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(closing.shutdown());
    fs::remove_dir_all(root).unwrap();
    for stage in ["light", "hover", "selected", "dark", "narrow"] {
        assert!(saved.join(format!("{stage}.png")).is_file())
    }
}
