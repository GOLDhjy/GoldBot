//! 只在隔离的数据目录写入合成回执，从 Core 正常查询并经 GPUI 正式事件路径操作。
#[cfg(windows)]
mod native;

use std::{io::Write, path::Path};

use chrono::{Datelike, Days, Local, NaiveDate};
use goldbot_core::usage::project_key;

use super::*;

fn day(date: NaiveDate) -> (&'static str, usize) {
    ("usage-day", date.num_days_from_ce() as usize)
}

fn add(root: &Path, date: NaiveDate, project: &str, model: &str, tokens: Option<u64>) {
    let dir = root.join("data/usage");
    fs::create_dir_all(&dir).unwrap();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join(format!("{}.jsonl", date.format("%Y-%m"))))
        .unwrap();
    let entry = json!({
        "date":date.to_string(),"id":uuid::Uuid::new_v4().to_string(),
        "project":project_key(&root.join(project).canonicalize().unwrap()),
        "model":model,"tokens":tokens
    });
    writeln!(file, "{entry}").unwrap();
}

fn wait_for(host: &Fixture, cx: &mut TestAppContext, check: impl Fn(&Window) -> bool) {
    let start = Instant::now();
    loop {
        cx.run_until_parked();
        if host.window(cx, |w, cx| {
            w.render_frame(cx);
            check(w)
        }) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(8), "未等到用量快照");
        thread::sleep(Duration::from_millis(10));
    }
}

#[gpui_kit::test]
fn calendar_queries_core_and_preserves_the_draft(cx: &mut TestAppContext) {
    let today = Local::now().date_naive();
    let yesterday = today - Days::new(1);
    let first = today - Days::new(364);
    let host = Fixture::open_configured(cx, None, goldbot_core::McpPolicy::Disabled, |root| {
        for (offset, model, tokens) in [
            (0, "a/one", Some(60)),
            (0, "b/two", Some(40)),
            (1, "a/one", Some(12345)),
            (1, "a/one", None),
            (2, "a/one", None),
            (3, "a/one", Some(0)),
            (364, "a/one", Some(25)),
            (365, "a/one", Some(75)),
        ] {
            add(root, today - Days::new(offset), "测试工作区", model, tokens);
        }
    });
    host.window(cx, |w, cx| {
        w.input("草稿不变", cx);
        w.click("settings", cx);
        w.click(("setting", 2usize), cx);
    });
    wait_for(&host, cx, |w| w.try_find(day(today)).is_some());
    host.window(cx, |w, cx| {
        assert!(w.try_find(day(today + Days::new(1))).is_none());
        assert!(w.try_find(day(first - Days::new(1))).is_none());
        assert!(w.find(day(first)).visible());
        assert!(
            w.find(day(yesterday))
                .label()
                .unwrap()
                .contains("已知 12,345 Tokens · 缺报 1 次")
        );
        assert!(
            w.find(day(today - Days::new(2)))
                .label()
                .unwrap()
                .ends_with("缺报 1 次")
        );
        assert!(
            w.find(day(today - Days::new(3)))
                .label()
                .unwrap()
                .ends_with(" · 0 Tokens")
        );
        assert!(
            w.find(day(today - Days::new(4)))
                .label()
                .unwrap()
                .ends_with("无记录")
        );
        assert_eq!(
            w.find(("usage-row", 0usize)).label(),
            Some("测试工作区 · 100 · 100.0%")
        );
        w.click("usage-models", cx);
        assert_eq!(
            w.find(("usage-row", 0usize)).label(),
            Some("a/one · 60 · 60.0%")
        );
        w.hover(day(yesterday), cx);
        assert!(w.try_find("usage-ranges").is_none());
        w.click(day(yesterday), cx);
        assert!(w.find("usage-ranges").visible());
        assert_eq!(
            w.find(("usage-period", 0usize)).label(),
            Some("当日 · 已知 12,345 · 缺报 1 次")
        );
        assert!(
            w.find(("usage-row", 0usize))
                .label()
                .unwrap()
                .contains("已知 12,345")
        );
        w.click("usage-today", cx);
        w.click("usage-projects", cx);
    });
    add(&host.root, today, "测试工作区", "c/three", Some(10));
    cx.executor().advance_clock(Duration::from_secs(6));
    wait_for(&host, cx, |w| {
        w.find(day(today)).label().unwrap().ends_with("110 Tokens")
    });
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(670.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find(day(today)).bounds().right() <= px(620.));
        w.press("home", cx);
        assert!(w.find(day(first)).visible());
        assert!(w.find("usage-ranges").visible());
        let week = if first.weekday().num_days_from_monday() == 0 {
            "所在周 · 25"
        } else {
            "所在周 · 100"
        };
        let month = if first.day() == 1 {
            "所在月 · 25"
        } else {
            "所在月 · 100"
        };
        assert_eq!(w.find(("usage-period", 1usize)).label(), Some(week));
        assert_eq!(w.find(("usage-period", 2usize)).label(), Some(month));
        w.press("end", cx);
        assert!(w.find(day(today)).visible());
        w.press("escape", cx);
        assert!(host.view.read(cx).ui.settings.is_none());
        assert_eq!(
            host.view.read(cx).chat().unwrap().input.read(cx).value(),
            "草稿不变"
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn storage_warning_preserves_known_values_and_settings_navigation(cx: &mut TestAppContext) {
    let today = Local::now().date_naive();
    let host = Fixture::open_configured(cx, None, goldbot_core::McpPolicy::Disabled, |root| {
        add(root, today, "测试工作区", "a/one", Some(42));
        fs::write(root.join("data/usage/incomplete"), "").unwrap();
    });
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 2usize), cx);
    });
    wait_for(&host, cx, |w| w.try_find("usage-degraded").is_some());
    host.window(cx, |w, cx| {
        assert!(w.find(day(today)).label().unwrap().ends_with("42 Tokens"));
        w.click(("setting", 0usize), cx);
    });
    cx.executor().advance_clock(Duration::from_secs(6));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("usage-degraded").is_none());
        assert!(w.try_find(day(today)).is_none());
    });
    host.close(cx);
}
