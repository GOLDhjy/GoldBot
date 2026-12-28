//! 从平台文件事件进入正式命中测试、草稿与发送链路。文件位于测试项目外，不授权其父目录。
use std::path::PathBuf;

use goldbot_core::{ImageInput, MAX_ATTACHMENTS, MAX_TEXT_ATTACHMENT_BYTES};
use gpui_kit::{ExternalPaths, FileDropEvent, Focusable, Pixels, PlatformInput, Point};

use super::*;

fn enter(w: &mut Window, cx: &mut App, position: Point<Pixels>, paths: &[PathBuf]) {
    let paths = ExternalPaths(paths.iter().cloned().collect());
    w.dispatch_event(
        PlatformInput::FileDrop(FileDropEvent::Entered { position, paths }),
        cx,
    );
    w.render_frame(cx);
}

fn drop_at(w: &mut Window, cx: &mut App, position: Point<Pixels>, paths: &[PathBuf]) {
    enter(w, cx, position, paths);
    assert!(w.find("attachment-drop-hint").visible());
    w.dispatch_event(
        PlatformInput::FileDrop(FileDropEvent::Submit { position }),
        cx,
    );
    w.render_frame(cx);
    assert!(w.try_find("attachment-drop-hint").is_none());
}

#[gpui_kit::test]
fn leaving_or_cancelling_does_not_change_the_draft(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let paths = [host.root.join("资料.txt")];
    fs::write(&paths[0], "测试资料").unwrap();
    host.window(cx, |w, cx| {
        w.input("继续编辑", cx);
        let position = w.find("composer-input").bounds().center();
        let sidebar = w.find("new").bounds().center();
        for cancel in 0..3 {
            enter(w, cx, position, &paths);
            assert!(w.find("attachment-drop-hint").visible());
            w.dispatch_event(
                PlatformInput::FileDrop(FileDropEvent::Pending { position: sidebar }),
                cx,
            );
            w.render_frame(cx);
            assert!(!w.find("attachment-drop-hint").visible());
            if cancel == 0 {
                w.dispatch_event(
                    PlatformInput::FileDrop(FileDropEvent::Submit { position: sidebar }),
                    cx,
                );
            } else {
                w.dispatch_event(
                    PlatformInput::FileDrop(FileDropEvent::Pending { position }),
                    cx,
                );
                w.render_frame(cx);
                assert!(w.find("attachment-drop-hint").visible());
                if cancel == 1 {
                    w.dispatch_event(PlatformInput::FileDrop(FileDropEvent::Exited), cx);
                } else {
                    w.press("escape", cx);
                }
            }
            w.render_frame(cx);
            assert!(!cx.has_active_drag());
            assert!(w.try_find("attachment-drop-hint").is_none());
            let chat = host.view.read(cx).chat().unwrap();
            assert!(!chat.attaching && chat.files.is_empty() && chat.history.lines.is_empty());
            assert_eq!(chat.input.read(cx).value().as_str(), "继续编辑");
        }
    });
    host.close(cx);
}

#[gpui_kit::test]
fn partial_drop_stays_with_the_original_chat(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let first = host.window(cx, |w, cx| {
        w.input("原草稿", cx);
        let first = host.view.read(cx).active.clone().unwrap();
        w.click("new", cx);
        first
    });
    host.ready(cx);
    let file = host.root.join("说明 文档.md");
    let invalid = host.root.join("二进制.bin");
    let large = host.root.join("超限.txt");
    fs::write(&file, "正文").unwrap();
    fs::write(&invalid, b"abc\0def").unwrap();
    fs::write(&large, vec![b'x'; MAX_TEXT_ATTACHMENT_BYTES + 1]).unwrap();
    let paths = [
        host.root.clone(),
        host.root.join("已删除.txt"),
        file.clone(),
        invalid,
        large,
        file,
    ];
    let second = host.window(cx, |w, cx| {
        w.input("另一个草稿", cx);
        let second = host.view.read(cx).active.clone().unwrap();
        host.view
            .update(cx, |desk, cx| desk.select(first.clone(), true, w, cx));
        w.render_frame(cx);
        let position = w.find("composer-input").bounds().center();
        drop_at(w, cx, position, &paths);
        host.view
            .update(cx, |desk, cx| desk.select(second.clone(), true, w, cx));
        second
    });
    host.until(cx, |desk| !desk.chats[&first].attaching);
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        let original = &desk.chats[&first];
        assert_eq!(original.files.len(), 1);
        assert_eq!(original.files[0].name, "说明 文档.md");
        assert_eq!(original.input.read(cx).value().as_str(), "原草稿");
        let notice = original.history.notice.as_deref().unwrap();
        for reason in [
            "未添加 5 项",
            "不支持文件夹",
            "已删除.txt",
            "UTF-8",
            "大小限制",
            "已添加此文件",
        ] {
            assert!(notice.contains(reason), "{notice}");
        }
        let active = desk.chat().unwrap();
        assert_eq!(desk.active.as_ref(), Some(&second));
        assert!(active.input.focus_handle(cx).is_focused(w));
        assert_eq!(active.input.read(cx).value().as_str(), "另一个草稿");
        assert!(active.files.is_empty() && active.history.notice.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn mixed_drop_only_sends_kept_content_after_manual_submit(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"已收到附件"})]);
    let host = Fixture::open(cx, Some(&model));
    let doc = host.root.join("需求 说明.md");
    let image = host.root.join("示例 图.PNG");
    let removed = host.root.join("应移除.txt");
    let png = ImageInput::from_rgba(2, 1, &[7, 123, 250, 255, 100, 12, 45, 255]).unwrap();
    fs::write(&image, png.decode_bytes().unwrap()).unwrap();
    fs::write(&doc, "合成附件正文 7352").unwrap();
    fs::write(&removed, "禁止传输 8173").unwrap();
    host.window(cx, |w, cx| {
        w.input("请对照图片", cx);
        w.focus(&host.view.read(cx).ui.focus.clone(), cx);
        drop_at(
            w,
            cx,
            point(px(480.), px(250.)),
            &[doc.clone(), image, removed.clone()],
        );
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.focus_handle(cx).is_focused(w));
    });
    host.until(cx, |desk| !desk.chat().unwrap().attaching);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.busy() && chat.history.lines.is_empty());
        assert!(chat.handle.snapshot().additional_directories.is_empty());
        assert_eq!(chat.files.len(), 3, "{:?}", chat.history.notice);
        assert!(w.find(("draft-image", 1usize)).visible());
        assert_eq!(chat.input.read(cx).value().as_str(), "请对照图片");
        w.click(("remove", 2usize), cx);
        assert_eq!(host.view.read(cx).chat().unwrap().files.len(), 2);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.source_rows.len() == 2
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.files.is_empty() && chat.input.read(cx).value().is_empty());
        assert!(chat.handle.snapshot().additional_directories.is_empty());
        let messages = SharedString::from(format!("messages-{}", chat.handle.id()));
        let position = w.find(messages).bounds().center();
        drop_at(w, cx, position, &[removed]);
    });
    host.until(cx, |desk| !desk.chat().unwrap().attaching);
    host.window(cx, |_, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files[0].name, "应移除.txt");
        assert!(!chat.busy());
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let message = requests[0]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["role"], "user");
    let parts = message["content"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.contains("需求 说明.md") && text.contains("合成附件正文 7352"));
    assert!(!text.contains(doc.to_string_lossy().as_ref()));
    assert_eq!(
        parts[1]["image_url"]["url"],
        format!("data:image/png;base64,{}", png.base64_data())
    );
    assert_eq!(parts[2]["text"], "请对照图片");
    assert!(!message.to_string().contains("应移除"));
    assert!(!message.to_string().contains("禁止传输"));
}

#[gpui_kit::test]
fn text_only_model_keeps_and_sends_the_file_snapshot(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![json!({"role":"assistant","content":"收到文档"})]);
    let host = Fixture::open(cx, Some(&model));
    let image = host.root.join("配图.png");
    let doc = host.root.join("版本.txt");
    let png = ImageInput::from_rgba(1, 1, &[30, 45, 90, 255]).unwrap();
    fs::write(&image, png.decode_bytes().unwrap()).unwrap();
    fs::write(&doc, "拖入时的正文").unwrap();
    host.window(cx, |_, cx| {
        host.view.update(cx, |desk, cx| {
            let text_only = desk
                .engine
                .catalog()
                .models
                .into_iter()
                .find(|entry| entry.provider == "DeepSeek" && !entry.supports_images)
                .unwrap();
            desk.request(cx, move |handle| async move {
                handle.set_model(text_only.id).await?;
                Ok(None)
            });
        });
    });
    host.until(cx, |desk| !desk.chat().unwrap().changing);
    host.window(cx, |w, cx| {
        let position = w.find("composer-input").bounds().center();
        drop_at(w, cx, position, &[image, doc.clone()]);
    });
    host.until(cx, |desk| !desk.chat().unwrap().attaching);
    fs::write(doc, "替换后的正文").unwrap();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), 1);
        assert_eq!(chat.files[0].name, "版本.txt");
        let notice = chat.history.notice.as_deref().unwrap();
        assert!(notice.contains("配图.png") && notice.contains("切换视觉模型"));
        assert!(chat.input.read(cx).value().is_empty() && chat.history.lines.is_empty());
        w.press("enter", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && !chat.history.source_rows.is_empty()
    });
    host.close(cx);
    let requests = model.requests();
    let user = requests[0]["messages"].as_array().unwrap().last().unwrap();
    let text = user["content"].as_str().unwrap();
    assert!(text.contains("版本.txt") && text.contains("拖入时的正文"));
    assert!(!text.contains("替换后的正文"));
}

#[gpui_kit::test]
fn drops_append_to_picker_files_and_respect_remaining_capacity(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let paths: Vec<_> = (0..=MAX_ATTACHMENTS)
        .map(|i| {
            let path = host.root.join(format!("文件 {i}.txt"));
            fs::write(&path, format!("内容 {i}")).unwrap();
            path
        })
        .collect();
    host.window(cx, |_, cx| {
        host.view.update(cx, |desk, cx| desk.pick_files(cx))
    });
    cx.simulate_path_prompt_response(|_| Some(vec![paths[0].clone()]));
    host.until(cx, |desk| desk.chat().unwrap().files.len() == 1);
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let position = w.find("composer-input").bounds().center();
        drop_at(w, cx, position, &paths);
    });
    host.until(cx, |desk| !desk.chat().unwrap().attaching);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), MAX_ATTACHMENTS);
        assert_eq!(chat.files[1].name, "文件 1.txt");
        let notice = chat.history.notice.as_deref().unwrap();
        assert!(notice.contains("已添加") && notice.contains("最多选择"));
        assert!(w.find("send").bounds().bottom() <= px(500.));
        assert!(w.find("composer-input").visible());
        let last = ("remove", MAX_ATTACHMENTS - 1);
        w.scroll(
            ("remove", 0usize),
            ScrollDelta::Pixels(point(px(0.), px(-600.))),
            cx,
        );
        assert!(w.find(last).visible());
        w.click(last, cx);
        assert_eq!(
            host.view.read(cx).chat().unwrap().files.len(),
            MAX_ATTACHMENTS - 1
        );
    });
    host.close(cx);
}
