//! 除明确注入事件的边界测试外，消息都通过正式会话句柄和回环模型。
#[cfg(windows)]
mod native;

use goldbot_core::types::QuestionReply;
use gpui_kit::{ElementInputHandler, Focusable, MouseButton, VisualTestContext, test::TestInput};

use super::{project_and_tools::awaiting_write, *};
use crate::timeline::Line;

fn question() -> Value {
    tool(
        "question",
        json!({"text":"使用哪个方案？","options":["方案甲","方案乙"],"allow_custom":true}),
    )
}

fn waiting(cx: &mut TestAppContext, model: &TestModel) -> Fixture {
    let host = Fixture::open(cx, Some(model));
    host.window(cx, |w, cx| {
        w.input("先确认方案", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        chat.history.question.is_some() && !chat.history.submitting
    });
    host
}

fn queue_two(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| {
        w.input("核对修改", cx);
        w.press("shift-enter", cx);
        w.input("列出风险", cx);
        w.press("alt-enter", cx);
        let input = host.view.read(cx).chat().unwrap().input.clone();
        assert!(input.read(cx).value().is_empty());
        w.input("补充测试", cx);
        w.press("alt-enter", cx);
        assert!(input.read(cx).value().is_empty());
        w.render_frame(cx);
        assert!(w.find("stop").visible() && w.try_find("send").is_none());
        assert!(w.try_find("enqueue").is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(
            chat.handle.snapshot().queued_messages,
            ["核对修改\n列出风险", "补充测试"]
        );
        assert!(!chat.history.submitting);
        assert!(
            w.find(("queued", 0usize)).bounds().bottom()
                <= w.find(("queued", 1usize)).bounds().top()
        );
        assert!(
            w.find(("queued", 1usize)).bounds().bottom() < w.find("composer-input").bounds().top()
        );
        assert!(
            !chat
                .history
                .lines
                .iter()
                .any(|line| matches!(line, Line::User(s) if s == "补充测试"))
        );
    });
}

#[gpui_kit::test]
fn running_button_tracks_clear_queue_guidance_and_stop_in_one_window(cx: &mut TestAppContext) {
    let (host, model, handle) = awaiting_write(cx, Some(question()));
    let draft = "请先与我确认方案";
    let button = host.window(cx, |w, cx| {
        let button = w.find("stop").bounds();
        assert!(w.try_find("send").is_none() && w.try_find("enqueue").is_none());
        w.input("   ", cx);
        w.render_frame(cx);
        assert!(w.try_find("stop").is_none());
        w.click("send", cx);
        assert!(
            handle.snapshot().running && !host.view.read(cx).chat().unwrap().history.submitting
        );
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        w.render_frame(cx);
        assert_eq!(w.find("stop").bounds(), button);

        w.input("稍后再检查", cx);
        w.press("alt-enter", cx);
        w.render_frame(cx);
        assert_eq!(handle.snapshot().queued_messages, ["稍后再检查"]);
        assert_eq!(w.find("stop").bounds(), button);
        assert!(w.try_find("send").is_none());
        w.input(draft, cx);
        w.render_frame(cx);
        assert_eq!(w.find("send").bounds(), button);
        assert!(w.try_find("stop").is_none() && w.try_find("enqueue").is_none());
        w.click("send", cx);
        button
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| w.click(("decision", 2usize), cx));
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        chat.history.question.is_some() && !chat.history.submitting
    });
    host.window(cx, |w, cx| {
        assert!(handle.snapshot().running);
        assert_eq!(handle.snapshot().queued_messages, ["稍后再检查"]);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .is_empty()
        );
        assert_eq!(w.find("stop").bounds(), button);
        assert!(w.try_find("send").is_none());
        w.click("stop", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.started.is_none() && chat.drafts.returned.len() == 1
    });
    host.window(cx, |w, _| {
        assert!(w.find("send").visible() && w.try_find("stop").is_none());
        assert!(w.find(("take-back", 0usize)).visible());
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"].as_str().unwrap().contains(draft));
    assert!(!requests[1].to_string().contains("稍后再检查"));
}

#[gpui_kit::test]
fn switching_sessions_and_answering_runs_each_followup_once_in_order(cx: &mut TestAppContext) {
    let done = json!({"role":"assistant","content":"完成"});
    let model = TestModel::new(vec![question(), done.clone(), done.clone(), done]);
    let host = waiting(cx, &model);
    queue_two(&host, cx);
    let handle = host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.question.is_some());
        let handle = chat.handle.clone();
        w.click("new", cx);
        handle
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert_ne!(host.view.read(cx).active.as_deref(), Some(handle.id()));
        assert!(w.try_find(("queued", 0usize)).is_none());
        assert!(w.try_find("enqueue").is_none() && w.try_find("stop").is_none());
        w.input("新会话草稿", cx);
        w.click("back", cx);
        assert_eq!(host.view.read(cx).active.as_deref(), Some(handle.id()));
        assert!(w.find(("queued", 1usize)).visible());
        w.click("answer-input", cx);
        w.input("独立回答", cx);
        w.press("enter", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.started.is_none()
    });
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        assert!(w.try_find(("queued", 0usize)).is_none());
        assert!(
            desk.chats
                .values()
                .any(|chat| chat.input.read(cx).value().as_str() == "新会话草稿")
        );
        assert!(desk.chat().unwrap().drafts.returned.is_empty());
    });
    let turns = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.history())
        .unwrap();
    assert_eq!(turns.len(), 3);
    assert!(
        turns
            .iter()
            .all(|turn| turn.status == TurnStatus::Completed)
    );
    for (turn, text) in turns[1..].iter().zip(["核对修改\n列出风险", "补充测试"]) {
        assert!(matches!(&turn.items[0], HistoryItem::UserText { text: sent } if sent == text));
    }
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(!requests[1].to_string().contains("核对修改"));
    assert!(!requests[2].to_string().contains("补充测试"));
    for (req, text) in
        requests[1..]
            .iter()
            .zip(["[回答]: 独立回答", "核对修改\n列出风险", "补充测试"])
    {
        let last = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], text);
    }
}

#[gpui_kit::test]
fn queued_arrow_sends_only_the_middle_item_and_keeps_the_composer(cx: &mut TestAppContext) {
    let done = json!({"role":"assistant","content":"完成"});
    let model = TestModel::new(vec![question(), done.clone(), done.clone(), done]);
    let host = waiting(cx, &model);
    let selected = format!("请先核对这条很长的消息\n{}保留结尾", "检查项目".repeat(42));
    let handle = host.window(cx, |w, cx| {
        for text in ["排在前面", selected.as_str(), "排在后面"] {
            w.input(text, cx);
            w.press("alt-enter", cx);
        }
        host.view.read(cx).chat().unwrap().handle.clone()
    });
    let image = paste_bitmap(&host, cx);
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(760.)));
    host.window(cx, |w, cx| {
        w.input("保留草稿", cx);
        w.render_frame(cx);
        let input = host.view.read(cx).chat().unwrap().input.clone();
        let cursor = input.read(cx).selected_range();
        let queue = handle.snapshot().queued_followups;
        assert_eq!(queue.len(), 3);
        for (i, item) in queue.iter().enumerate() {
            let action = w.find(item.request);
            assert!(action.visible() && action.bounds().right() <= px(620.));
            assert!(
                w.find(("queued", i))
                    .bounds()
                    .contains(&action.bounds().center())
            );
        }
        assert!(input.focus_handle(cx).is_focused(w));
        w.double_click(queue[1].request, cx);
        w.render_frame(cx);
        let pending = handle.snapshot().queued_followups;
        assert!(!pending[0].sending && pending[1].sending && !pending[2].sending);
        assert!(w.try_find(queue[1].request).is_none());
        assert!(w.find(queue[0].request).visible() && w.find(queue[2].request).visible());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.history.question.is_some() && !chat.history.submitting);
        assert!(input.focus_handle(cx).is_focused(w));
        assert_eq!(input.read(cx).selected_range(), cursor);
        assert_eq!(input.read(cx).value().as_str(), "保留草稿");
        assert_eq!(chat.files.len(), 1);
        w.click(("answer", 0usize), cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.started.is_none()
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "保留草稿");
        assert_eq!(chat.files.len(), 1);
        assert!(chat.drafts.returned.is_empty());
        assert!(w.try_find(("queued", 0usize)).is_none());
    });
    let turns = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.history())
        .unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(
        turns[0]
            .items
            .iter()
            .filter(|item| matches!(item, HistoryItem::UserText { text } if text == &selected))
            .count(),
        1
    );
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    for (req, text) in requests[1..]
        .iter()
        .zip([selected.as_str(), "排在前面", "排在后面"])
    {
        let last = req["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"], text);
        assert!(!req.to_string().contains("保留草稿") && !req.to_string().contains(&image));
    }
}

#[gpui_kit::test]
fn queued_arrow_does_not_cross_sessions_or_bypass_approval(cx: &mut TestAppContext) {
    let (host, model, handle) =
        awaiting_write(cx, Some(json!({"role":"assistant","content":"收到"})));
    host.window(cx, |w, cx| {
        w.input("不要写入", cx);
        w.press("alt-enter", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    let other = host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        w.input("另一会话的内容", cx);
        w.click("back", cx);
        id
    });
    let request = handle.snapshot().queued_followups[0].request;
    let mut win = VisualTestContext::from_window(host.handle.into(), cx);
    let point = win.update(|w, _| w.find(request).bounds().center());
    win.simulate_mouse_down(point, MouseButton::Left, Default::default());
    win.update(|w, cx| {
        host.view
            .update(cx, |desk, cx| desk.select(other.clone(), true, w, cx));
        w.render_frame(cx);
    });
    win.simulate_mouse_up(point, MouseButton::Left, Default::default());
    host.window(cx, |w, cx| {
        assert!(!handle.snapshot().queued_followups[0].sending);
        assert!(w.try_find(request).is_none());
        w.click("back", cx);
        w.click(request, cx);
        assert!(handle.snapshot().queued_followups[0].sending);
        assert_eq!(
            host.view.read(cx).chat().unwrap().history.approvals.len(),
            1
        );
        assert!(w.find("stop").visible());
        w.click(("decision", 2usize), cx);
    });
    host.until(cx, |desk| !desk.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = &host.view.read(cx).chats[&other];
        assert_eq!(chat.input.read(cx).value().as_str(), "另一会话的内容");
        assert!(chat.history.lines.is_empty());
    });
    assert!(!handle.cwd().join("pending.txt").exists());
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]["messages"].as_array().unwrap().last().unwrap()["content"],
        "不要写入"
    );
}

#[gpui_kit::test]
fn escape_with_a_draft_returns_each_message_without_overwriting(cx: &mut TestAppContext) {
    let (host, model, handle) = awaiting_write(cx, None);
    queue_two(&host, cx);
    host.window(cx, |w, cx| {
        w.click(handle.snapshot().queued_followups[1].request, cx);
        assert!(handle.snapshot().queued_followups[1].sending);
    });
    let draft = "新草稿\n下一行\n保留内容\n四\n五\n六\n七\n八";
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| w.input(draft, cx));
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let send = w.find("send").bounds();
        assert!(
            send.bottom() <= px(500.) && send.right() <= px(620.),
            "{send:?}"
        );
        assert!(w.try_find("stop").is_none() && w.try_find("enqueue").is_none());
        w.press("escape", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.started.is_none() && chat.drafts.returned.len() == 2
    });
    host.window(cx, |w, cx| {
        assert!(handle.snapshot().queued_messages.is_empty());
        assert!(w.try_find(("queued", 0usize)).is_none());
        w.click(("take-back", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        let input = chat.input.clone();
        assert_eq!(input.read(cx).value().as_str(), draft);
        assert_eq!(chat.drafts.returned.len(), 2);
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .close_blocker(cx)
                .is_some()
        );
        w.click(("take-back", 1usize), cx);
        assert_eq!(input.read(cx).value().as_str(), "补充测试");
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        w.press("alt-up", cx);
        assert_eq!(input.read(cx).value().as_str(), "核对修改\n列出风险");
        assert_eq!(input.read(cx).cursor(), input.read(cx).value().len());
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .drafts
                .returned
                .is_empty()
        );
    });
    assert!(!handle.cwd().join("pending.txt").exists());
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn failed_model_returns_the_queue_without_a_followup_request(cx: &mut TestAppContext) {
    // 模型连续返回缺少消息的响应，耗尽核心的两次纠错重试。
    let model = TestModel::new(vec![question(), Value::Null, Value::Null, Value::Null]);
    let host = waiting(cx, &model);
    queue_two(&host, cx);
    host.window(cx, |w, cx| {
        w.input("本轮的补充", cx);
        w.press("alt-enter", cx);
        let handle = host.view.read(cx).chat().unwrap().handle.clone();
        w.click(handle.snapshot().queued_followups[2].request, cx);
        assert!(handle.snapshot().queued_followups[2].sending);
        w.click(("answer", 0usize), cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        chat.history.last_failed() && chat.drafts.returned.len() == 2
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.handle.snapshot().queued_messages.is_empty());
        assert_eq!(chat.drafts.returned[0].text, "核对修改\n列出风险");
        assert_eq!(chat.drafts.returned[1].text, "补充测试");
        assert!(w.find(("take-back", 1usize)).visible());
    });
    host.close(cx);
    let requests = model.requests();
    assert!(requests[1].to_string().contains("本轮的补充"));
    assert!(
        requests
            .iter()
            .all(|req| !req.to_string().contains("核对修改"))
    );
}

#[gpui_kit::test]
fn deferred_answer_keeps_returned_messages_after_reload(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![question()]);
    let host = waiting(cx, &model);
    queue_two(&host, cx);
    let source = host.window(cx, |w, cx| {
        let key = host.view.read(cx).active.clone().unwrap();
        let handle = host.view.read(cx).chat().unwrap().handle.clone();
        w.click(handle.snapshot().queued_followups[0].request, cx);
        assert!(handle.snapshot().queued_followups[0].sending);
        w.click("new", cx);
        key
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        w.input("另一个会话", cx);
        let chat = &host.view.read(cx).chats[&source];
        let id = chat.history.question.as_ref().unwrap().id;
        chat.handle
            .respond_question(id, QuestionReply::AwaitText)
            .unwrap();
    });
    host.until(cx, |d| {
        let chat = &d.chats[&source];
        !chat.busy() && chat.saved_pending_question().is_some() && chat.drafts.returned.len() == 2
    });
    host.window(cx, |w, cx| {
        assert!(w.try_find(("take-back", 0usize)).is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "另一个会话");
        w.click("back", cx);
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&source));
        host.view.update(cx, |desk, cx| desk.reload_chat(w, cx));
    });
    host.ready(cx);
    host.window(cx, |w, cx| {
        assert!(w.try_find("enqueue").is_none());
        assert!(w.find(("take-back", 1usize)).visible());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.saved_pending_question().is_some());
        assert_eq!(chat.drafts.returned[0].text, "核对修改\n列出风险");
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn ime_and_attachment_cannot_enqueue_but_configured_guidance_still_works(cx: &mut TestAppContext) {
    let (host, model, handle) =
        awaiting_write(cx, Some(json!({"role":"assistant","content":"收到"})));
    let image = paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        let input = host.view.read(cx).chat().unwrap().input.clone();
        host.view.update(cx, |desk, cx| {
            desk.workspace.prefs.ctrl_enter = true;
            input.update(cx, |state, cx| state.set_submit_on_enter(false, cx));
        });
        let bounds = w.find("composer-input").bounds();
        TestInput::new(ElementInputHandler::new(bounds, input.clone()), w).compose_text(
            None,
            "kan",
            Some(3..3),
            cx,
        );
        w.press("alt-enter", cx);
        w.render_frame(cx);
        assert!(w.try_find("enqueue").is_none() && w.try_find("stop").is_none());
        w.click("send", cx);
        assert!(input.read(cx).is_composing());
        assert!(!host.view.read(cx).chat().unwrap().history.submitting);
        TestInput::new(ElementInputHandler::new(bounds, input.clone()), w).commit_text("看", cx);
        w.press("enter", cx);
        w.input("这张截图", cx);
        w.press("alt-enter", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.files.len(), 1);
        assert_eq!(input.read(cx).value().as_str(), "看\n这张截图");
        assert!(chat.history.notice.as_deref().unwrap().contains("纯文本"));
        assert!(handle.snapshot().queued_messages.is_empty());
        w.press("secondary-enter", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| {
        // 即便新草稿恰好与已提交文字相同，回执也不能把它清掉。
        w.input("看\n这张截图", cx);
        w.click(("decision", 2usize), cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "看\n这张截图");
        assert!(chat.files.is_empty() && chat.drafts.returned.is_empty());
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let message = requests[1]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["content"][0]["image_url"]["url"], image);
    assert_eq!(message["content"][1]["text"], "看\n这张截图");
}

#[gpui_kit::test]
fn stopped_guidance_recovers_the_original_attachment_separately(cx: &mut TestAppContext) {
    let (host, model, _) = awaiting_write(cx, None);
    paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.input("未受理的指导", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.submitting);
    host.window(cx, |w, cx| {
        w.input("正在编辑", cx);
        w.press("escape", cx);
    });
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && !d.chat().unwrap().drafts.returned.is_empty()
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "正在编辑");
        assert!(chat.files.is_empty());
        w.press("secondary-a", cx);
        w.press("backspace", cx);
        w.click(("take-back", 0usize), cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "未受理的指导");
        assert_eq!(chat.files.len(), 1);
        assert!(chat.files[0].preview.is_some());
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 1);
}

#[gpui_kit::test]
fn late_enqueue_is_rejected_and_limit_event_preserves_duplicate_returns(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        // 注入滞后的一帧。实际句柄空闲，排队应在核心被拒绝，不得降级为直接发送。
        let id = host.view.read(cx).active.clone().unwrap();
        host.view.update(cx, |desk, cx| {
            desk.receive(&id, vec![CoreEvent::TurnStarted { input: vec![] }], cx)
        });
        w.render_frame(cx);
        assert!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .close_blocker(cx)
                .is_some()
        );
        w.input("迟到的消息", cx);
        w.press("alt-enter", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "迟到的消息");
        assert!(chat.history.notice.is_some() && !chat.busy());
        assert!(chat.handle.snapshot().queued_messages.is_empty());
        host.view.update(cx, |desk, cx| {
            desk.receive(
                &id,
                vec![
                    CoreEvent::QueuedMessagesReturned(vec!["相同".into(), "相同".into()]),
                    CoreEvent::QueueChanged(vec![]),
                    CoreEvent::TurnFinished {
                        final_reply: None,
                        status: TurnStatus::LimitReached,
                        duration_ms: None,
                    },
                ],
                cx,
            );
        });
        w.render_frame(cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.drafts.returned.len(), 2);
        assert!(w.find(("take-back", 1usize)).visible());
        assert_eq!(chat.input.read(cx).value().as_str(), "迟到的消息");
    });
    host.close(cx);
}

#[gpui_kit::test]
fn immediate_guidance_during_worker_wait_keeps_the_member_and_the_queue(cx: &mut TestAppContext) {
    let mut dispatch = tool(
        "spawn_agent",
        json!({"description":"查证","prompt":"只读查证"}),
    );
    dispatch["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(tool("wait_agent", json!({}))["tool_calls"][0].take());
    let say = |text: &str| json!({"role":"assistant","content":text});
    let (hold, pending) = std::sync::mpsc::channel();
    let model = TestModel::start(
        vec![
            dispatch,
            Value::Null,
            say("先答用户"),
            say("补充答复"),
            say("汇报查证结果"),
            say("队列已处理"),
        ],
        Some((2, hold)),
    );
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("委派查证", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.active_workers() == 1);
    let member = pending.recv_timeout(Duration::from_secs(5)).unwrap();
    let handle = host.window(cx, |w, cx| {
        let handle = host.view.read(cx).chat().unwrap().handle.clone();
        w.input("下一轮再做", cx);
        w.press("alt-enter", cx);
        w.input("先答我", cx);
        w.press("alt-enter", cx);
        w.render_frame(cx);
        w.click(handle.snapshot().queued_followups[1].request, cx);
        handle
    });
    let received = |desk: &Goldesk, expected: &str| {
        let chat = desk.chat().unwrap();
        !chat.history.submitting
            && chat
                .history
                .lines
                .iter()
                .any(|l| matches!(l, Line::Assistant(t) if t.contains(expected)))
    };
    host.until(cx, |d| received(d, "先答用户"));
    host.window(cx, |w, cx| {
        assert_eq!(handle.snapshot().queued_messages, ["下一轮再做"]);
        w.input("还有一点", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| received(d, "补充答复"));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let history = &host.view.read(cx).chat().unwrap().history;
        assert_eq!(history.active_workers(), 1);
        let row = history.worker_rows[0];
        assert_eq!(history.live_worker_heads().collect::<Vec<_>>(), [row]);
        let link = ("worker-link", row);
        assert_eq!(w.find_all(link).len(), 1);
        assert!(w.find(link).visible());
    });
    TestModel::reply(member, say("成员证据"));
    host.until(cx, |d| {
        !d.chat().unwrap().busy() && received(d, "队列已处理")
    });
    assert!(cx.read(|cx| received(host.view.read(cx), "汇报查证结果")));
    host.close(cx);
    let requests = model.requests();
    let last = |i: usize| &requests[i]["messages"].as_array().unwrap().last().unwrap()["content"];
    assert_eq!(last(1), "只读查证");
    assert_eq!(last(2), "先答我");
    assert_eq!(last(3), "还有一点");
    assert!(last(4).as_str().unwrap().contains("成员证据"));
    assert_eq!(last(5), "下一轮再做");
}
