use super::*;
use crate::conversation::links::{Action, Capture};

fn click_link(host: &Fixture, cx: &mut TestAppContext, markdown: &str) -> Option<Action> {
    host.window(cx, |_, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::HistoryAppended(HistoryItem::UserText {
                        text: "查看文件".into(),
                    }),
                    CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                        text: markdown.into(),
                    }),
                ],
                cx,
            );
        });
    });
    click_last(host, cx)
}

fn click_last(host: &Fixture, cx: &mut TestAppContext) -> Option<Action> {
    host.window(cx, |w, cx| {
        cx.set_global(Capture(None));
        w.render_frame(cx);
        let id = host.view.read(cx).active.as_ref().unwrap();
        let index = host.view.read(cx).chat().unwrap().history.lines.len() - 1;
        // 点击该条单行回复复制按钮上方的链接文字。
        let copy = w.find(("copy", index)).bounds();
        let messages = SharedString::from(format!("messages-{id}"));
        let offset = point(copy.left() + px(8.), copy.top() - px(17.))
            - w.find(messages.clone()).bounds().origin;
        w.click_at(messages, offset, cx);
    });
    cx.run_until_parked();
    cx.update(|cx| cx.global_mut::<Capture>().0.take())
}

#[gpui_kit::test]
fn highlighted_link_keeps_its_source_location(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let path = host.root.join("源文件.rs");
    fs::write(&path, "").unwrap();
    let md = format!("[源码](<{}#L5C6>)", path.display());
    let expected = Some(Action::Edit(path, Some((5, 6))));
    assert_eq!(click_link(&host, cx, &md), expected);
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| desk.focus_content(w, cx));
        w.press("secondary-f", cx);
        w.input("源码", cx);
    });
    cx.run_until_parked();
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.find.as_ref().unwrap().label(), "1 / 1");
    });
    assert_eq!(click_last(&host, cx), expected);
    host.close(cx);
}

#[gpui_kit::test]
fn chat_links(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let dir = host.root.join("项目 A+B");
    fs::create_dir(&dir).unwrap();
    for file in [
        "goldesk.exe",
        "main.rs",
        "说明 #1.txt",
        "run.cmd",
        "link.lnk",
    ] {
        fs::write(dir.join(file), "").unwrap();
    }
    let path = dir.to_str().unwrap().replace('\\', "/");
    let uri = format!(
        "file:///{}",
        path.trim_start_matches('/').replace(' ', "%20")
    );
    for (md, action) in [
        (
            format!("[goldesk.exe]({uri}/goldesk.exe)"),
            Action::Reveal(dir.join("goldesk.exe")),
        ),
        (
            format!("[说明.txt]({uri}/run.cmd#L50)"),
            Action::Reveal(dir.join("run.cmd")),
        ),
        (
            format!("[快捷方式]({uri}/link.lnk)"),
            Action::Reveal(dir.join("link.lnk")),
        ),
        (
            format!("[源码](<{path}/main.rs:64:2>)"),
            Action::Edit(dir.join("main.rs"), Some((64, 2))),
        ),
        (
            format!("[源码]({uri}/main.rs#L42)"),
            Action::Edit(dir.join("main.rs"), Some((42, 1))),
        ),
        (
            format!("[文档]({uri}/说明%20%231.txt)"),
            Action::Open(dir.join("说明 #1.txt")),
        ),
        (format!("[目录](<{path}>)"), Action::Open(dir.clone())),
    ] {
        assert_eq!(click_link(&host, cx, &md), Some(action), "{md}");
    }
    assert_eq!(
        click_link(&host, cx, "[网页](https://example.org/one%20two#L2)"),
        None
    );
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.org/one%20two#L2")
    );
    for (md, expected) in [
        (format!("[缺失]({uri}/missing.txt)"), "找不到"),
        ("[远程](file://server/share/test.txt)".into(), "只支持"),
        ("[协议](command:open)".into(), "只支持"),
    ] {
        assert_eq!(click_link(&host, cx, &md), None);
        host.window(cx, |w, cx| {
            let msg = host.view.read(cx).ui.notice.as_deref().unwrap();
            assert!(msg.contains(expected), "{msg}");
            w.click("dismiss", cx);
        });
    }
    assert_eq!(cx.opened_path(), None);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://example.org/one%20two#L2")
    );
    host.close(cx);
}
