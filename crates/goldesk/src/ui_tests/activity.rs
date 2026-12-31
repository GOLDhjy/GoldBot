#[cfg(windows)]
mod native;
mod preview;

use std::path::PathBuf;

use goldbot_core::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, QuestionId, QuestionRequest,
    ToolCallRecord, ToolOrigin, ToolStatus,
    types::{AssistMode, Question, ToolCategory},
};
use gpui_kit::{SystemNotificationResponse, WindowVisibility};

use super::*;

fn second_project(host: &Fixture, cx: &mut TestAppContext) -> String {
    let project = host.root.join("第二个项目");
    fs::create_dir(&project).unwrap();
    host.window(cx, |w, cx| {
        host.view
            .update(cx, |desk, cx| desk.open(project, None, w, cx));
    });
    host.ready(cx);
    cx.read(|cx| host.view.read(cx).active.clone().unwrap())
}

fn start() -> CoreEvent {
    CoreEvent::TurnStarted { input: vec![] }
}

fn finish(status: TurnStatus) -> CoreEvent {
    CoreEvent::TurnFinished {
        final_reply: None,
        status,
        duration_ms: None,
    }
}

fn completed(reply: &str) -> CoreEvent {
    CoreEvent::TurnFinished {
        status: TurnStatus::Completed,
        final_reply: Some(reply.to_owned()),
        duration_ms: None,
    }
}

fn approval() -> ApprovalRequest {
    ApprovalRequest {
        id: ApprovalId(uuid::Uuid::new_v4()),
        kind: ApprovalKind::ShellCommand {
            command: "cargo test -p desktop".into(),
            cwd: Some(PathBuf::from("demo")),
            once_only: true,
        },
        worker_id: None,
        tool_call: ToolCallRecord {
            id: "tests".into(),
            name: Some("shell".into()),
            title: "运行桌面端测试".into(),
            category: Some(ToolCategory::Execute),
            origin: ToolOrigin::Builtin,
            status: ToolStatus::InProgress,
            input: Some(json!({"command":"cargo test -p desktop"})),
            locations: vec![],
            outputs: vec![],
        },
    }
}

fn question() -> QuestionRequest {
    QuestionRequest {
        id: QuestionId(uuid::Uuid::new_v4()),
        question: Question {
            text: "导出报告时使用哪种格式？".into(),
            options: vec!["Markdown".into(), "纯文本".into()],
            recommended: true,
            allow_custom: true,
        },
    }
}

fn emit(host: &Fixture, cx: &mut TestAppContext, id: &str, batch: Vec<CoreEvent>) {
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            desk.receive(id, batch, cx);
            desk.sync_question(id, w, cx);
            desk.sync_activity(w, cx);
        });
        w.render_frame(cx);
    });
}

fn open_row(id: &str) -> SharedString {
    SharedString::from(format!("activity-open-{id}"))
}

#[gpui_kit::test]
fn project_verification_displays_core_approval_scope(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    for (cwd, once_only, count) in [
        (Some(PathBuf::from("demo")), true, 2usize),
        (Some(PathBuf::from("demo")), false, 4),
        (None, false, 1),
        (Some(PathBuf::new()), false, 1),
    ] {
        let mut req = approval();
        req.kind = ApprovalKind::VerificationCommand {
            command: "cargo check".into(),
            cwd,
            once_only,
        };
        // 即使 tool_call.input 不含审批键或与强类型字段相反，前端也只按强类型字段决策。
        req.tool_call.input = Some(json!({"command":"cargo check"}));
        emit(
            &host,
            cx,
            &id,
            vec![start(), CoreEvent::ApprovalRequested(req.clone())],
        );
        host.window(cx, |w, _| {
            let detail = w.find("command-detail");
            let label = detail.label().unwrap();
            assert!(label.contains("项目验证命令") && label.contains("cargo check"));
            assert_eq!(label.contains(req.kind.session_scope_label()), count == 4);
            assert_eq!(label.contains("无法批准"), count == 1);
            assert!(w.find(("decision", count - 1)).visible());
            assert!(w.try_find(("decision", count)).is_none());
        });
        emit(
            &host,
            cx,
            &id,
            vec![
                CoreEvent::ApprovalCancelled { id: req.id },
                finish(TurnStatus::Cancelled),
            ],
        );
    }
    host.close(cx);
}

#[gpui_kit::test]
fn background_question_and_approval_share_real_handles_and_preserve_drafts(
    cx: &mut TestAppContext,
) {
    let finish = json!({"role":"assistant","content":"已经处理"});
    let model = TestModel::new(vec![
        tool(
            "question",
            json!({"text":"采用哪个方案？","options":["甲","乙"],"allow_custom":true}),
        ),
        tool("write", json!({"path":"result.txt","content":"approved"})),
        finish.clone(),
        finish,
    ]);
    let host = Fixture::open(cx, Some(&model));
    let first = host.window(cx, |w, cx| {
        w.input("比较方案", cx);
        w.click("send", cx);
        host.view.read(cx).active.clone().unwrap()
    });
    host.until(cx, |d| d.chats[&first].history.question.is_some());
    host.window(cx, |w, cx| w.input("第一份草稿", cx));
    let second = second_project(&host, cx);
    let handle = cx.read(|cx| host.view.read(cx).chats[&second].handle.clone());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.set_mode(AssistMode::Off))
        .unwrap();
    host.window(cx, |w, cx| {
        w.input("写入结果", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| !d.chats[&second].history.approvals.is_empty());
    host.window(cx, |w, _| w.activate_window());
    cx.run_until_parked();
    let file = handle.cwd().join("result.txt");
    host.window(cx, |w, cx| {
        w.input("第二份草稿", cx);
        w.click("activity", cx);
        assert_eq!(
            crate::activity::view::attention_count(host.view.read(cx)),
            2
        );
        assert!(w.find(open_row(&second)).bounds().top() < w.find(open_row(&first)).bounds().top());
        assert!(!file.exists());
        w.click("answer-input", cx);
        w.press("enter", cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find("answer-error").visible());
        w.input("自定丙方案", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| d.chats[&first].activity.unread);
    host.window(cx, |w, cx| {
        let d = host.view.read(cx);
        assert_eq!(d.active.as_ref(), Some(&second));
        assert_eq!(
            d.chats[&first].input.read(cx).value().as_str(),
            "第一份草稿"
        );
        assert_eq!(
            d.chats[&second].input.read(cx).value().as_str(),
            "第二份草稿"
        );
        assert_eq!(d.chats[&first].pending_count(), 0);
        assert!(!file.exists());
        w.click(("decision", 3usize), cx);
    });
    host.until(cx, |d| d.chats[&second].activity.unread);
    assert_eq!(fs::read_to_string(file).unwrap(), "approved");
    host.window(cx, |w, cx| {
        w.click(open_row(&first), cx);
        let d = host.view.read(cx);
        assert_eq!(d.active.as_ref(), Some(&first));
        assert_eq!(crate::activity::view::attention_count(d), 1);
        assert!(d.chats[&second].activity.unread);
        assert!(!d.ui.activity);
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].to_string().contains("自定丙方案"));
    assert!(!requests.iter().any(|v| v.to_string().contains("份草稿")));
}

#[gpui_kit::test]
fn reject_and_choose_an_option_in_activity(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        tool("write", json!({"path":"denied.txt","content":"never"})),
        tool(
            "question",
            json!({"text":"改用哪一个？","options":["红色","蓝色"],"allow_custom":false}),
        ),
        json!({"role":"assistant","content":"采用蓝色"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let handle = cx.read(|cx| host.view.read(cx).chat().unwrap().handle.clone());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(handle.set_mode(AssistMode::Off))
        .unwrap();
    host.window(cx, |w, cx| {
        w.input("准备文件", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().history.approvals.is_empty());
    let _ = second_project(&host, cx);
    host.window(cx, |w, cx| {
        w.click("activity", cx);
        w.click(("decision", 2usize), cx);
    });
    host.until(cx, |d| d.chats[handle.id()].history.question.is_some());
    host.window(cx, |w, cx| {
        assert!(w.try_find("answer-input").is_none());
        w.click(("answer", 1usize), cx);
    });
    host.until(cx, |d| d.chats[handle.id()].activity.unread);
    assert!(!handle.cwd().join("denied.txt").exists());
    host.close(cx);
    assert!(model.requests()[2].to_string().contains("[回答]: 蓝色"));
}

#[gpui_kit::test]
fn hidden_notifications_are_private_deduplicated_and_route_only_live_requests(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    let first = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let second = second_project(&host, cx);
    host.window(cx, |w, cx| {
        w.click("activity", cx);
        assert!(w.find("activity-empty").visible());
    });
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
    let req = approval();
    let q = question();
    let request = CoreEvent::ApprovalRequested(req.clone());
    emit(
        &host,
        cx,
        &first,
        vec![start(), request.clone(), request.clone()],
    );
    emit(
        &host,
        cx,
        &first,
        vec![CoreEvent::ModelProgress(Some("私密流".into())), request],
    );
    emit(
        &host,
        cx,
        &second,
        vec![start(), CoreEvent::QuestionRequested(q.clone())],
    );
    let shown = cx.shown_system_notifications();
    assert_eq!(shown.len(), 2);
    assert!(shown.iter().all(|n| n.actions.is_empty()
        && !n.body.contains("cargo")
        && !n.body.contains("格式")
        && !n.tag.contains(&first)));
    let click = |cx: &TestAppContext, i: usize| {
        cx.simulate_system_notification_response(SystemNotificationResponse {
            tag: shown[i].tag.clone(),
            action_id: None,
        })
    };
    emit(
        &host,
        cx,
        &second,
        vec![
            CoreEvent::QuestionCancelled { id: q.id },
            finish(TurnStatus::Cancelled),
        ],
    );
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    click(cx, 1);
    assert!(cx.read(|cx| host.view.read(cx).ui.activity));
    click(cx, 0);
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Visible);
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&first));
        assert_eq!(crate::activity::view::attention_count(desk), 1);
        assert_eq!(desk.chats[&first].history.approvals.len(), 1);
        assert!(w.find(("decision", 1usize)).visible());
        assert!(w.try_find(("decision", 2usize)).is_none());
    });
    emit(
        &host,
        cx,
        &first,
        vec![
            CoreEvent::ApprovalCancelled { id: req.id },
            finish(TurnStatus::Cancelled),
        ],
    );
    host.window(cx, |w, cx| {
        host.view.update(cx, |d, _| {
            assert!(
                !d.chats
                    .get_mut(&first)
                    .unwrap()
                    .respond_approval(req.id, ApprovalDecision::AllowOnce)
            );
        });
        w.click("activity", cx);
        assert!(w.find("activity-empty").visible());
    });
    assert_eq!(cx.shown_system_notifications().len(), 2);
    host.close(cx);
}

#[gpui_kit::test]
fn focus_unread_completion_failure_and_settings(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    host.window(cx, |w, cx| {
        w.activate_window();
        w.click("activity", cx);
    });
    cx.run_until_parked();
    let done = finish(TurnStatus::Completed);
    emit(&host, cx, &id, vec![start(), done.clone()]);
    assert_eq!(
        cx.read(|cx| crate::activity::view::attention_count(host.view.read(cx))),
        1
    );
    assert!(cx.shown_system_notifications().is_empty());
    host.window(cx, |w, cx| {
        w.click("settings", cx);
        w.click(("setting", 6usize), cx);
        w.click("notify-completed", cx);
        w.click("notifications", cx);
        assert!(w.try_find("notify-completed").is_none());
        w.click("notifications", cx);
        assert!(!host.view.read(cx).workspace.prefs.notifications.completed);
        w.press("escape", cx);
        assert_eq!(
            crate::activity::view::attention_count(host.view.read(cx)),
            1
        );
        w.press("escape", cx);
        assert_eq!(
            crate::activity::view::attention_count(host.view.read(cx)),
            0
        );
    });
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
    emit(&host, cx, &id, vec![start(), done.clone()]);
    assert!(cx.shown_system_notifications().is_empty());
    let failed = finish(TurnStatus::Failed);
    emit(
        &host,
        cx,
        &id,
        vec![
            start(),
            CoreEvent::Failed {
                message: "私密错误".into(),
                llm_error: None,
            },
            failed.clone(),
            failed,
        ],
    );
    assert_eq!(cx.shown_system_notifications().len(), 1);
    assert_eq!(
        cx.read(|cx| crate::activity::view::attention_count(host.view.read(cx))),
        1
    );
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Visible);
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert_eq!(
            crate::activity::view::attention_count(host.view.read(cx)),
            0
        );
        w.click("activity", cx);
        assert!(w.find(open_row(&id)).visible());
    });
    assert!(cx.delivered_system_notifications().is_empty());
    assert_eq!(cx.shown_system_notifications().len(), 1);
    host.close(cx);
}

#[gpui_kit::test]
fn focus_changes_replay_and_expired_targets_never_reissue_a_notification(cx: &mut TestAppContext) {
    use gpui_kit::VisualTestContext;
    let host = Fixture::start(cx);
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let other = second_project(&host, cx);
    host.window(cx, |w, _| w.activate_window());
    cx.run_until_parked();
    let mut win = VisualTestContext::from_window(host.handle.into(), cx);
    win.deactivate_window();
    cx.run_until_parked();
    assert!(!cx.read(|cx| host.view.read(cx).ui.foreground));
    let req = approval();
    emit(
        &host,
        cx,
        &id,
        vec![
            start(),
            CoreEvent::ApprovalRequested(req.clone()),
            CoreEvent::ApprovalCancelled { id: req.id },
            finish(TurnStatus::Cancelled),
        ],
    );
    assert!(cx.shown_system_notifications().is_empty());
    for reply in ["第一次完成", "第二次完成"] {
        emit(&host, cx, &id, vec![start(), completed(reply)]);
    }
    let notices = cx.shown_system_notifications();
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].body.as_ref(), "第一次完成");
    assert_eq!(notices[1].body.as_ref(), "第二次完成");
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    let click = |i: usize| {
        cx.simulate_system_notification_response(SystemNotificationResponse {
            tag: notices[i].tag.clone(),
            action_id: None,
        })
    };
    click(0);
    assert_eq!(
        cx.read(|cx| host.view.read(cx).active.clone()),
        Some(other.clone())
    );
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            desk.forget_chat(&id, cx);
            cx.notify();
        });
        w.render_frame(cx);
    });
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag: notices[1].tag.clone(),
        action_id: None,
    });
    host.window(cx, |w, _| w.activate_window());
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| host.view.read(cx).active.clone()), Some(other));
    assert_eq!(cx.shown_system_notifications().len(), 2);
    assert!(cx.delivered_system_notifications().is_empty());
    let replay = crate::timeline::Timeline::replay(vec![goldbot_core::TurnHistory {
        items: vec![],
        status: TurnStatus::Completed,
        duration_ms: None,
    }]);
    let state = crate::activity::Activity::restored(&replay, None);
    assert!(!state.unread);
    host.close(cx);
}

#[gpui_kit::test]
fn background_question_cancellation_keeps_new_request_and_discards_old_form(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let _ = second_project(&host, cx);
    let old = question();
    let next = question();
    emit(
        &host,
        cx,
        &id,
        vec![start(), CoreEvent::QuestionRequested(old.clone())],
    );
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        w.click("activity", cx);
        w.click("answer-input", cx);
        w.input("旧回答", cx);
        assert!(w.find("custom-answer").bounds().right() <= px(620.));
    });
    emit(
        &host,
        cx,
        &id,
        vec![
            CoreEvent::QuestionCancelled { id: old.id },
            CoreEvent::QuestionRequested(next.clone()),
            CoreEvent::QuestionCancelled { id: old.id },
            CoreEvent::QuestionRequested(old.clone()),
        ],
    );
    host.window(cx, |w, cx| {
        host.view.update(cx, |d, _| {
            let chat = d.chats.get_mut(&id).unwrap();
            assert!(!chat.respond_question(old.id, goldbot_core::types::QuestionReply::Declined));
            assert_eq!(chat.history.question.as_ref().unwrap().id, next.id);
        });
        assert!(
            host.view.read(cx).chats[&id]
                .custom_answer()
                .unwrap()
                .read(cx)
                .value()
                .is_empty()
        );
        w.press("escape", cx);
        assert_eq!(
            crate::activity::view::attention_count(host.view.read(cx)),
            1
        );
    });
    host.close(cx);
}

#[gpui_kit::test]
fn saved_question_keeps_one_alert_and_can_be_answered_after_reload(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![
        tool(
            "question",
            json!({"text":"选择方案","options":["甲","乙"],"allow_custom":true,"recommended":true}),
        ),
        json!({"role":"assistant","content":"收到"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    host.window(cx, |w, cx| w.input("需要比较", cx));
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
    host.window(cx, |w, cx| w.click("send", cx));
    host.until(cx, |d| d.chat().unwrap().history.question.is_some());
    // 模拟原宿主延后回答，再从已提交的快照重开。
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let id = chat.history.question.as_ref().unwrap().id;
        chat.handle
            .respond_question(id, goldbot_core::types::QuestionReply::AwaitText)
            .unwrap();
    });
    host.until(cx, |d| {
        let chat = d.chat().unwrap();
        !chat.busy() && chat.saved_pending_question().is_some() && chat.answer.is_some()
    });
    assert_eq!(cx.shown_system_notifications().len(), 1);
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    let old = host.window(cx, |w, cx| {
        let old = host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .answer
            .as_ref()
            .unwrap()
            .id();
        host.view.update(cx, |desk, cx| desk.reload_chat(w, cx));
        old
    });
    host.ready(cx);
    assert_eq!(cx.shown_system_notifications().len(), 1);
    assert!(cx.delivered_system_notifications().is_empty());
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Visible);
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        let saved = chat.saved_pending_question().unwrap();
        assert!(saved.recommended && saved.allow_custom);
        assert_ne!(chat.answer.as_ref().unwrap().id(), old);
        assert_eq!(chat.pending_count(), 1);
        assert!(w.find(("answer-recommended", 0usize)).visible());
        w.input("另外的草稿", cx);
        w.click("activity", cx);
        assert!(w.find(("answer-recommended", 0usize)).visible());
        w.click(("answer", 1usize), cx);
    });
    host.until(cx, |d| d.chat().unwrap().activity.unread);
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.pending_count(), 0);
        assert_eq!(chat.input.read(cx).value().as_str(), "另外的草稿");
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].to_string().contains("[回答]: 乙"));
}

#[gpui_kit::test]
fn render_is_pure_and_event_boundaries_clear_unread_and_route_notifications(
    cx: &mut TestAppContext,
) {
    let host = Fixture::start(cx);
    cx.update(|cx| cx.set_app_identity("test.goldesk", "Goldesk"));
    let first = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let second = second_project(&host, cx);
    host.window(cx, |w, _| w.activate_window());
    cx.run_until_parked();

    // 隐藏窗口时在非活动会话完成任务：产生未读与系统通知，渲染帧本身不改写未读或撤回通知。
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
    emit(
        &host,
        cx,
        &first,
        vec![start(), finish(TurnStatus::Completed)],
    );
    assert_eq!(cx.shown_system_notifications().len(), 1);
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    assert!(cx.read(|cx| host.view.read(cx).chats[&first].activity.unread));

    // 打开项目弹窗阻塞导航时点击通知：通知进入 pending；仅渲染帧不会切走会话。
    let tag = cx.shown_system_notifications()[0].tag.clone();
    host.window(cx, |w, cx| {
        host.view.update(cx, |desk, cx| {
            crate::overlay::show(
                desk,
                crate::overlay::Overlay::Thread(crate::overlay::ThreadOverlay::Archived(Some(
                    vec![],
                ))),
                w,
                cx,
            );
        });
    });
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Visible);
    cx.run_until_parked();
    cx.simulate_system_notification_response(SystemNotificationResponse {
        tag,
        action_id: None,
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&second));
        assert!(desk.chats[&first].activity.unread);
        // 关闭弹窗这一显式事件边界立即完成通知路由并清除未读，无需依赖下一次 render()。
        host.view
            .update(cx, |desk, cx| crate::overlay::dismiss(desk, w, cx));
        let desk = host.view.read(cx);
        assert_eq!(desk.active.as_ref(), Some(&first));
        assert!(!desk.chats[&first].activity.unread);
    });
    assert!(cx.delivered_system_notifications().is_empty());

    // 隐藏窗口时当前活动会话完成任务，再恢复窗口可见：在任何 render_frame 之前即清除未读并撤回通知。
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Hidden);
    cx.run_until_parked();
    emit(
        &host,
        cx,
        &first,
        vec![start(), finish(TurnStatus::Completed)],
    );
    assert!(cx.read(|cx| host.view.read(cx).chats[&first].activity.unread));
    assert_eq!(cx.delivered_system_notifications().len(), 1);
    cx.simulate_window_visibility_change(host.handle.into(), WindowVisibility::Visible);
    cx.run_until_parked();
    assert!(!cx.read(|cx| host.view.read(cx).chats[&first].activity.unread));
    assert!(cx.delivered_system_notifications().is_empty());
    host.close(cx);
}

#[gpui_kit::test]
fn activity_never_swallows_events_entering_timeline(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    let id = cx.read(|cx| host.view.read(cx).active.clone().unwrap());
    let req = approval();
    // 即便 Activity 已观察过同一批请求，后续正文、失败与取消事件仍全部直达 Timeline。
    emit(
        &host,
        cx,
        &id,
        vec![
            start(),
            CoreEvent::ApprovalRequested(req.clone()),
            CoreEvent::ApprovalRequested(req.clone()),
            CoreEvent::HistoryAppended(goldbot_core::HistoryItem::AssistantText {
                text: "正文直达时间线".into(),
            }),
            CoreEvent::ApprovalCancelled { id: req.id },
            CoreEvent::Failed {
                message: "网络失败".into(),
                llm_error: None,
            },
            finish(TurnStatus::Failed),
        ],
    );
    cx.read(|cx| {
        let chat = &host.view.read(cx).chats[&id];
        assert!(chat.history.approvals.is_empty());
        assert!(chat.history.lines.iter().any(|line| {
            matches!(line, crate::timeline::Line::Assistant(text) if text == "正文直达时间线")
        }));
        assert!(chat.history.lines.iter().any(|line| {
            matches!(line, crate::timeline::Line::Error(err) if err.message == "网络失败")
        }));
    });
    host.close(cx);
}
