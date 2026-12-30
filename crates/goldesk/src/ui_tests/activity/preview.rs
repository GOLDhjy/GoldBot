use super::*;

fn hidden(host: &Fixture, cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
}

fn assistant(text: &str) -> CoreEvent {
    CoreEvent::HistoryAppended(HistoryItem::AssistantText { text: text.into() })
}

#[gpui_kit::test]
fn model_reply_reaches_only_its_background_chat_and_click(cx: &mut TestAppContext) {
    use goldbot_core::types::QuestionReply;

    let mut ask = tool(
        "question",
        json!({"text":"需要继续吗？","options":["继续","停止"]}),
    );
    ask["content"] = json!("准备进行检查");
    let model = TestModel::new(vec![
        ask,
        json!({"role":"assistant","content":"已**修复**导出问题。\n\n[三项测试](https://private.invalid)通过。"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let first = host.window(cx, |w, cx| {
        w.activate_window();
        w.input("合成测试任务", cx);
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    host.until(cx, |desk| desk.chats[&first].history.question.is_some());
    let other = second_project(&host, cx);
    hidden(&host, cx);
    cx.read(|cx| {
        let chat = &host.view.read(cx).chats[&first];
        chat.handle
            .respond_question(
                chat.history.question.as_ref().unwrap().id,
                QuestionReply::Answer("继续".into()),
            )
            .unwrap();
    });
    host.until(cx, |desk| desk.chats[&first].activity.unread);
    assert_eq!(cx.read(|cx| host.view.read(cx).active.clone()), Some(other));
    let notices = cx.shown_system_notifications();
    assert_eq!(notices.len(), 1);
    let notice = &notices[0];
    assert_eq!(notice.title.as_ref(), "任务已完成");
    assert_eq!(notice.body.as_ref(), "已修复导出问题。 三项测试通过。");
    assert!(notice.actions.is_empty() && !notice.tag.contains(&first));
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: notice.tag.clone(),
        action_id: None,
    });
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| host.view.read(cx).active.clone()), Some(first));
    host.close(cx);
    assert_eq!(model.requests().len(), 2);
}

#[gpui_kit::test]
fn batch_keeps_only_the_live_turn_and_never_guesses_from_history(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    hidden(&host, cx);
    emit(
        &host,
        cx,
        &id,
        vec![
            start(),
            assistant("上轮正文"),
            completed("上轮正文"),
            start(),
            CoreEvent::ThoughtSummary("思考摘要".into()),
            CoreEvent::WorkerProgress("子任务".into()),
            assistant("工具前言"),
            assistant("仅取"),
            assistant("最终回复"),
            CoreEvent::ShellOutput {
                id: "cmd".into(),
                text: "命令日志".into(),
            },
            CoreEvent::FollowUpSuggestion(Some("追问建议".into())),
            completed("仅取最终回复"),
            completed("重复结束"),
        ],
    );
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].body.as_ref(), "仅取最终回复");
    emit(
        &host,
        cx,
        &id,
        vec![start(), completed("不能保留"), start()],
    );
    assert!(cx.delivered_system_notifications().is_empty());
    assert_eq!(cx.shown_system_notifications().len(), 1);
    emit(
        &host,
        cx,
        &id,
        vec![assistant("仅有进度"), finish(TurnStatus::Completed)],
    );
    for text in ["  ", "~~~\n隐藏代码\n~~~", "密钥：sk-synthetic123"] {
        emit(&host, cx, &id, vec![start(), completed(text)]);
    }
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 5);
    for notice in &shown[1..] {
        assert_eq!(notice.title.as_ref(), "Goldesk");
        assert_eq!(notice.body.as_ref(), "任务已完成");
    }
    host.close(cx);
}

#[gpui_kit::test]
fn settings_can_remove_live_previews_without_disabling_completions(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 5usize), cx);
        assert!(w.find("notify-preview").visible());
    });
    hidden(&host, cx);
    let long = format!("{}👩🏽‍💻后文", "测".repeat(79));
    emit(&host, cx, &id, vec![start(), completed(&long)]);
    assert_eq!(
        cx.shown_system_notifications()[0].body.to_string(),
        format!("{}👩🏽‍💻…", "测".repeat(79))
    );
    host.window(cx, |w, cx| {
        w.click("notify-preview", cx);
        assert!(!host.view.read(cx).workspace.prefs.notifications.preview);
        w.click("notify-completed", cx);
        assert!(w.try_find("notify-preview").is_none());
        w.click("notify-completed", cx);
        assert!(!host.view.read(cx).workspace.prefs.notifications.preview);
    });
    assert!(cx.delivered_system_notifications().is_empty());
    emit(&host, cx, &id, vec![start(), completed("不可显示")]);
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[1].title.as_ref(), "Goldesk");
    assert_eq!(shown[1].body.as_ref(), "任务已完成");
    host.until(cx, |_| {
        !crate::preferences::Preferences::load(&host.root.join("data"))
            .notifications
            .preview
    });
    host.close(cx);
}

#[gpui_kit::test]
fn non_completed_turns_never_show_text(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    hidden(&host, cx);
    for status in [
        TurnStatus::Failed,
        TurnStatus::Cancelled,
        TurnStatus::LimitReached,
        TurnStatus::WaitingForAnswer,
        TurnStatus::ContextCleared,
    ] {
        emit(
            &host,
            cx,
            &id,
            vec![
                start(),
                assistant("不可显示的进度"),
                CoreEvent::TurnFinished {
                    status,
                    duration_ms: None,
                    final_reply: Some("错误传入的正文".into()),
                },
            ],
        );
    }
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 3);
    assert_eq!(shown[0].body.as_ref(), "任务未能完成");
    assert_eq!(shown[1].body.as_ref(), "任务未能完成");
    assert_eq!(shown[2].body.as_ref(), "有一个问题等待回答");
    assert!(
        shown
            .iter()
            .all(|notice| notice.title.as_ref() == "Goldesk")
    );
    host.close(cx);
}
