//! 隔离的桌面窗口和会话。通过正式的列表、按键、点击及事件批次驱动查找。
#[cfg(windows)]
mod native;

use goldbot_core::{ToolCallRecord, ToolOrigin, ToolOutputPart, ToolStatus, ToolUpdateRecord};
use gpui_kit::Focusable;

use super::*;
use crate::timeline::Line;

fn start(text: &str) -> CoreEvent {
    CoreEvent::TurnStarted {
        input: vec![HistoryItem::UserText { text: text.into() }],
    }
}

fn assistant(text: &str) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::AssistantText { text: text.into() })
}

fn finish() -> CoreEvent {
    CoreEvent::TurnFinished {
        final_reply: None,
        duration_ms: None,
        status: TurnStatus::Completed,
    }
}

fn call() -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::ToolCall(ToolCallRecord {
        id: "隐藏编号".into(),
        name: Some("shell".into()),
        title: "inspect-headers".into(),
        category: None,
        origin: ToolOrigin::Builtin,
        status: ToolStatus::InProgress,
        input: Some(json!({"text":"隐藏参数"})),
        locations: vec!["隐藏路径".into()],
        outputs: vec![],
    }))
}

fn receipt(text: &str) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(ToolUpdateRecord {
        id: "隐藏编号".into(),
        status: Some(ToolStatus::Completed),
        outputs: vec![ToolOutputPart::Text(text.into())],
        exit_code: Some(0),
        timing: None,
        raw_output: Some(json!("隐藏输出")),
    }))
}

fn receive(host: &Fixture, batch: Vec<CoreEvent>, w: &mut Window, cx: &mut App) {
    host.view.update(cx, |desk, cx| {
        let id = desk.active.clone().unwrap();
        desk.receive(&id, batch, cx);
    });
    w.render_frame(cx);
}

fn label(host: &Fixture, cx: &App) -> String {
    host.view
        .read(cx)
        .chat()
        .unwrap()
        .find
        .as_ref()
        .unwrap()
        .label()
}

#[gpui_kit::test]
fn long_chat_navigation_and_streaming(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let mut batch = Vec::new();
        for i in 0..5000 {
            batch.extend([
                start(if i == 8 {
                    "定位中文，再次定位"
                } else {
                    "普通问题"
                }),
                assistant(if i == 3800 {
                    "回答中的定位"
                } else {
                    "普通回答"
                }),
                finish(),
            ]);
        }
        receive(&host, batch, w, cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(scroll.item_count(), 10001);
        assert!(scroll.logical_scroll_top().item_ix > 9900);
        w.input("保留草稿", cx);
        w.press("secondary-f", cx);
        assert!(w.find("chat-find").visible());
        assert_eq!(label(&host, cx), "");
        w.input("定位", cx);
        let find = host.view.read(cx).chat().unwrap().find.as_ref().unwrap();
        assert!(find.input.focus_handle(cx).is_focused(w));
        assert_eq!(find.input.read(cx).value().as_str(), "定位");
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(label(&host, cx), "1 / 3");
        assert!(w.find(("copy-user", 16usize)).visible());
        assert!(!scroll.is_following_tail());
        w.press("enter", cx);
        assert_eq!(label(&host, cx), "2 / 3");
        w.press("enter", cx);
        assert_eq!(label(&host, cx), "3 / 3");
        assert!(w.find(("copy", 7601usize)).visible());
        w.press("enter", cx);
        assert_eq!(label(&host, cx), "1 / 3");
        w.press("shift-enter", cx);
        assert_eq!(label(&host, cx), "3 / 3");
        assert!(w.find(("copy", 7601usize)).visible());
        w.click("find-prev", cx);
        assert_eq!(label(&host, cx), "2 / 3");
        w.click("find-next", cx);
        assert_eq!(label(&host, cx), "3 / 3");
        let before = scroll.logical_scroll_top().item_ix;
        receive(&host, vec![start("新增"), assistant("定")], w, cx);
        receive(&host, vec![assistant("位，定位")], w, cx);
        assert_eq!(label(&host, cx), "3 / 5");
        assert_eq!(scroll.logical_scroll_top().item_ix, before);
        assert!(!scroll.is_following_tail());
        w.press("escape", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.find.is_none());
        assert!(chat.history.started.is_some());
        assert!(chat.input.focus_handle(cx).is_focused(w));
        assert_eq!(chat.input.read(cx).value().as_str(), "保留草稿");
        assert_eq!(scroll.logical_scroll_top().item_ix, before);
        w.click("to-end", cx);
        assert!(scroll.is_following_tail());
        receive(&host, vec![finish()], w, cx);
    });
    host.close(cx);
}

#[gpui_kit::test]
fn streaming_does_not_pull_a_nearby_match_off_screen(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        receive(&host, vec![start("靠近底部"), assistant("命中开头")], w, cx);
    });
    query(&host, cx, "命中");
    host.window(cx, |w, cx| {
        receive(&host, vec![assistant(&"\n\n新增内容".repeat(62))], w, cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let scroll = host.view.read(cx).chat().unwrap().scroll.clone();
        assert_eq!(label(&host, cx), "1 / 1");
        assert!(w.find(("copy-user", 0usize)).visible());
        assert!(!scroll.is_following_tail());
        w.click("to-end", cx);
        assert!(scroll.is_following_tail());
        receive(&host, vec![assistant("继续"), finish()], w, cx);
        assert!(scroll.is_following_tail());
        w.press("escape", cx);
        assert!(scroll.is_following_tail());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn tall_markdown_match_survives_turn_folding(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let text = format!(
            "{}**末尾命中**",
            "一条长消息的中间段落，包含中文和 Rust。\n\n".repeat(110)
        );
        receive(
            &host,
            vec![
                start("检查结果"),
                assistant(&text),
                call(),
                receipt("完成"),
                assistant(&"最终回答\n\n".repeat(45)),
            ],
            w,
            cx,
        );
    });
    query(&host, cx, "末尾命中");
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.render_frame(cx);
        assert_eq!(label(&host, cx), "1 / 1");
        let chat = host.view.read(cx).chat().unwrap();
        let scroll = chat.scroll.clone();
        let before = scroll.logical_scroll_top();
        assert_eq!(before.item_ix, 1);
        assert!(before.offset_in_item > px(1000.), "{before:?}");
        receive(&host, vec![finish()], w, cx);
        let row = host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .history
            .row_for_line(1)
            .unwrap();
        assert_eq!(scroll.logical_scroll_top().item_ix, row);
        assert_eq!(
            scroll.logical_scroll_top().offset_in_item,
            before.offset_in_item
        );
    });
    host.close(cx);
}

fn query(host: &Fixture, cx: &mut TestAppContext, text: &str) {
    host.window(cx, |w, cx| {
        w.press("secondary-f", cx);
        if text.is_empty() {
            w.press("backspace", cx);
        } else {
            w.input(text, cx);
        }
    });
    host.until(cx, |desk| {
        let find = desk.chat().unwrap().find.as_ref().unwrap();
        find.label() != "查找中…"
    });
}

#[gpui_kit::test]
fn folded_tool_receipts_and_visible_markdown_only(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        let mut batch = vec![
            start("检查构建"),
            assistant("先看**报告**"),
            call(),
            receipt(&format!("报告开始\n{}报告末尾", "编译中\n".repeat(150))),
            assistant("这里是[报告](https://example.invalid/隐藏链接)"),
            finish(),
        ];
        for _ in 0..5000 {
            batch.extend([start("普通问题"), assistant("普通**回答**"), finish()]);
        }
        receive(&host, batch, w, cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.row_for_line(2).is_none());
        assert!(chat.scroll.logical_scroll_top().item_ix > 9900);
    });
    query(&host, cx, "先看报告");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "1 / 1");
        assert!(w.find(("copy", 1usize)).visible());
    });
    query(&host, cx, "报告");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "1 / 4");
        w.press("enter", cx);
        assert_eq!(label(&host, cx), "2 / 4");
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.scroll.item_count(), chat.history.rows.len() + 1);
        assert_eq!(chat.history.row_for_line(2), Some(3));
        assert!(chat.history.expanded.contains(&2));
        assert!(matches!(&chat.history.lines[2], Line::Tools(steps) if steps[0].expanded));
        assert!(w.find("tool-output-2-0").visible());
        w.press("enter", cx);
        w.render_frame(cx);
        assert_eq!(label(&host, cx), "3 / 4");
        let chat = host.view.read(cx).chat().unwrap();
        let inner = chat
            .find
            .as_ref()
            .unwrap()
            .marks(2)
            .step(0)
            .scroll()
            .unwrap();
        assert!(inner.max_offset().y > px(1000.));
        assert!(inner.offset().y < px(-1000.), "{:?}", inner.offset());
        w.press("shift-enter", cx);
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        let inner = chat
            .find
            .as_ref()
            .unwrap()
            .marks(2)
            .step(0)
            .scroll()
            .unwrap();
        assert_eq!(inner.offset().y, px(0.));
    });
    query(&host, cx, "inspect-headers");
    host.window(cx, |_, cx| assert_eq!(label(&host, cx), "1 / 1"));
    query(&host, cx, "隐藏");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "无结果");
        w.press("enter", cx);
        w.press("shift-enter", cx);
        assert_eq!(label(&host, cx), "无结果");
    });
    query(&host, cx, "");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "");
        w.click("find-close", cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .focus_handle(cx)
                .is_focused(w)
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn late_receipt_keeps_selection_and_ignores_transient_text(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        receive(
            &host,
            vec![
                start("测试"),
                call(),
                CoreEvent::ThoughtSummary("隐藏进度".into()),
                CoreEvent::ShellOutput {
                    id: "隐藏编号".into(),
                    text: "隐藏预览".into(),
                },
                assistant("正文 abc "),
            ],
            w,
            cx,
        );
    });
    query(&host, cx, "隐藏");
    host.window(cx, |_, cx| assert_eq!(label(&host, cx), "无结果"));
    query(&host, cx, "ABC");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "1 / 1");
        receive(&host, vec![receipt("ABC"), assistant("abc")], w, cx);
        assert_eq!(label(&host, cx), "2 / 3");
        w.press("shift-enter", cx);
        assert!(w.find("tool-output-1-0").visible());
        receive(&host, vec![finish()], w, cx);
        assert!(w.find("tool-output-1-0").visible());
        receive(
            &host,
            vec![CoreEvent::Failed {
                message: "ABC 失败".into(),
                llm_error: None,
            }],
            w,
            cx,
        );
        assert_eq!(label(&host, cx), "1 / 4");
        w.press("shift-enter", cx);
        assert_eq!(label(&host, cx), "4 / 4");
    });
    host.close(cx);
}

#[gpui_kit::test]
fn find_while_waiting_for_an_answer_does_not_submit_or_cancel(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        tool(
            "question",
            json!({"text":"选择格式","options":["正文","表格"],"allow_custom":true}),
        ),
        json!({"role":"assistant","content":"已经选定正文"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("请先询问", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| desk.chat().unwrap().history.question.is_some());
    query(&host, cx, "请先询问");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "1 / 1");
        w.press("enter", cx);
        w.press("escape", cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.find.is_none() && chat.handle.snapshot().running);
        assert!(chat.history.question.is_some());
        assert!(chat.input.focus_handle(cx).is_focused(w));
        w.click("answer-input", cx);
        w.press("secondary-f", cx);
        assert!(host.view.read(cx).chat().unwrap().find.is_none());
        w.click(("answer", 0usize), cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && chat.history.started.is_none()
            && matches!(chat.history.lines.last(), Some(Line::Assistant(s)) if s == "已经选定正文")
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 2);
}

#[gpui_kit::test]
fn shortcuts_and_session_isolation(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        receive(&host, vec![start("旧会话"), finish()], w, cx);
        // macOS 输入框会把 Ctrl+K 和 Ctrl+F 作为文本编辑命令处理。
        w.press("secondary-k", cx);
        assert!(host.view.read(cx).ui.searching);
        w.press("secondary-f", cx);
        assert!(host.view.read(cx).chat().unwrap().find.is_none());
        w.press("escape", cx);
        assert!(!host.view.read(cx).ui.searching);
        host.view.update(cx, |desk, cx| desk.toggle_terminal(w, cx));
        w.render_frame(cx);
        assert!(host.view.read(cx).chat().unwrap().show_terminal);
        w.press("secondary-f", cx);
        assert!(host.view.read(cx).chat().unwrap().find.is_none());
        w.press("secondary-`", cx);
        assert!(!host.view.read(cx).chat().unwrap().show_terminal);
        // 隐藏终端仍会保留 Shell，会话切换前显式回收该测试进程。
        host.view.update(cx, |desk, cx| {
            desk.active_chat_mut().unwrap().stop_terminal(w, cx);
        });
    });
    query(&host, cx, "旧会话");
    let first = host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "1 / 1");
        assert!(w.find("find-close").bounds().right() <= px(620.));
        let first = host.view.read(cx).active.clone().unwrap();
        w.click("new", cx);
        first
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert_ne!(host.view.read(cx).active.as_deref(), Some(first.as_str()));
        assert!(w.try_find("chat-find").is_none());
    });
    query(&host, cx, "旧会话");
    host.window(cx, |w, cx| {
        assert_eq!(label(&host, cx), "无结果");
        host.view
            .update(cx, |desk, cx| desk.select(first, true, w, cx));
        w.render_frame(cx);
        assert!(w.try_find("chat-find").is_none());
    });
    host.until(cx, |desk| {
        desk.chats.values().all(|chat| !chat.checking_git)
    });
    host.close(cx);
}
