//! 从真实对话入口注入模型错误。预检、配置页、模型切换和压缩均走正式路径。
#[cfg(windows)]
mod native;

use goldbot_core::LlmError;
use gpui_kit::{MouseButton, VisualTestContext};

use super::*;
use crate::{
    composer::Menu,
    timeline::{FailureDisplay, Line},
};

fn failed(text: &str, error: LlmError) -> Vec<CoreEvent> {
    vec![
        CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText { text: text.into() }],
        },
        CoreEvent::Failed {
            message: "不应显示原始请求".into(),
            llm_error: Some(error),
        },
        CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::Failed,
            duration_ms: None,
        },
    ]
}

fn unavailable() -> LlmError {
    LlmError::UnknownModel {
        provider: "DeepSeek".into(),
        model: "deepseek-flash".into(),
        detail: String::new(),
    }
}

fn limited(seconds: Option<u64>) -> LlmError {
    LlmError::RateLimited {
        retry_after: seconds.map(Duration::from_secs),
        request_id: None,
        detail: String::new(),
    }
}

fn emit(host: &Fixture, events: Vec<CoreEvent>, w: &mut Window, cx: &mut App) {
    host.view.update(cx, |desk, cx| {
        let id = desk.active.clone().unwrap();
        desk.receive(&id, events, cx);
    });
    w.render_frame(cx);
}

fn latest(desk: &Goldesk) -> &FailureDisplay {
    desk.chat()
        .unwrap()
        .history
        .lines
        .iter()
        .rev()
        .find_map(|line| match line {
            Line::Error(error) => Some(error),
            _ => None,
        })
        .unwrap()
}

// 只读取模型 ID，不接触设置页的密钥字段。
fn selected_model(w: &mut Window, cx: &mut App) -> String {
    w.click("model-id", cx);
    w.press("secondary-a", cx);
    w.press("secondary-c", cx);
    cx.read_from_clipboard().unwrap().text().unwrap()
}

#[gpui_kit::test]
fn missing_key_preflight_keeps_text_and_image(cx: &mut TestAppContext) {
    // Core 的运行期密钥覆盖表是进程级的。子进程只运行本例，避免受回环模型注册顺序影响。
    const CHILD: &str = "GOLDESK_TEST_MISSING_KEY";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ui_tests::recovery::missing_key_preflight_keeps_text_and_image",
            ])
            .env(CHILD, "1")
            .env("LLM_PROVIDER", "deepseek")
            .env("DEEPSEEK_MODEL", "deepseek-flash")
            .env("DEEPSEEK_BASE_URL", "http://127.0.0.1:1")
            .env_remove("DEEPSEEK_API_KEY")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && out.contains("1 passed"),
            "{out}{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let host = Fixture::start(cx);
    paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        let settings = host
            .view
            .read(cx)
            .chat()
            .unwrap()
            .handle
            .snapshot()
            .settings;
        assert!(!settings.is_configured());
        assert_eq!(settings.model_id(), "deepseek/deepseek-flash");
        w.input("检查这张图", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.recovery.is_some()
    });
    host.window(cx, |w, cx| {
        assert!(w.find("model-recovery").visible());
        w.press("alt-r", cx);
        assert_eq!(selected_model(w, cx), "deepseek-flash");
        w.press("escape", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "检查这张图");
        assert_eq!(chat.files.len(), 1);
        assert!(chat.drafts.returned.is_empty());
        assert!(chat.history.notice.is_none());
        assert!(chat.history.started.is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn rejected_key_opens_its_provider_and_hides_the_response(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        let desk = host.view.read(cx);
        let settings = desk.chat().unwrap().handle.snapshot().settings;
        assert_eq!(settings.backend.backend_label(), "DeepSeek");
        let glm = desk
            .engine
            .provider_settings()
            .into_iter()
            .find(|p| p.name == "GLM")
            .unwrap();
        w.input("保留新草稿", cx);
        let error = LlmError::InvalidCredential {
            provider: "GLM".into(),
            detail: "Authorization: Bearer synthetic-secret".into(),
        };
        emit(&host, failed("检查发布说明", error), w, cx);
        let failure = latest(host.view.read(cx));
        assert!(!failure.message.contains("原始请求"));
        assert!(!failure.message.contains("synthetic-secret"));
        w.click("model-recovery", cx);
        assert_eq!(selected_model(w, cx), glm.model);
        w.press("escape", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "保留新草稿");
        assert_eq!(chat.handle.snapshot().settings, settings);
    });
    host.close(cx);
    assert!(model.requests().is_empty());
}

#[gpui_kit::test]
fn model_picker_switches_only_the_failed_chat(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![]);
    let host = Fixture::open(cx, Some(&model));
    let first = host.window(cx, |w, cx| {
        w.input("第一份草稿", cx);
        emit(&host, failed("检查发布说明", unavailable()), w, cx);
        let id = host.view.read(cx).active.clone().unwrap();
        w.click("new", cx);
        id
    });
    host.ready(cx);
    let second = host.window(cx, |w, cx| {
        let id = host.view.read(cx).active.clone().unwrap();
        assert_ne!(first, id);
        w.input("第二份草稿", cx);
        w.press("alt-r", cx);
        assert!(host.view.read(cx).ui.menu.is_none());
        assert!(w.try_find("model-recovery").is_none());
        w.click("back", cx);
        id
    });
    let mut window = VisualTestContext::from_window(host.handle.into(), cx);
    let button = window.update(|w, _| w.find("model-recovery").bounds().center());
    window.simulate_mouse_down(button, MouseButton::Left, Default::default());
    window.update(|w, cx| {
        host.view
            .update(cx, |desk, cx| desk.select(second.clone(), true, w, cx));
        w.render_frame(cx);
    });
    window.simulate_mouse_up(button, MouseButton::Left, Default::default());
    host.window(cx, |w, cx| {
        assert!(host.view.read(cx).ui.menu.is_none());
        w.click("back", cx);
        assert_eq!(host.view.read(cx).active.as_ref(), Some(&first));
        w.press("alt-r", cx);
        assert_eq!(host.view.read(cx).ui.menu, Some(Menu::Model));
        w.press("down", cx);
        w.press("enter", cx);
    });
    host.until(cx, |desk| !desk.chats[&first].busy());
    cx.read(|cx| {
        let desk = host.view.read(cx);
        let a = &desk.chats[&first];
        let b = &desk.chats[&second];
        assert_eq!(
            a.handle.snapshot().settings.model_id(),
            "deepseek/deepseek-v4-pro"
        );
        assert_eq!(
            b.handle.snapshot().settings.model_id(),
            "deepseek/deepseek-flash"
        );
        assert_eq!(a.input.read(cx).value().as_str(), "第一份草稿");
        assert_eq!(b.input.read(cx).value().as_str(), "第二份草稿");
        assert!(b.history.lines.is_empty());
    });
    host.close(cx);
    assert!(model.requests().is_empty());
}

#[gpui_kit::test]
fn too_little_to_compact_retains_messages_files_and_returned_queue(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![]);
    let host = Fixture::open(cx, Some(&model));
    paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.input("未发送的补充", cx);
        let mut events = failed(
            "原有消息",
            LlmError::ContextWindowExceeded {
                detail: String::new(),
            },
        );
        events.push(CoreEvent::QueuedMessagesReturned(vec!["下一项".into()]));
        emit(&host, events, w, cx);
        w.click("model-recovery", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && chat
                .history
                .notice
                .as_deref()
                .is_some_and(|m| m.contains("无法压缩"))
    });
    cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(matches!(chat.history.lines.first(), Some(Line::User(text)) if text == "原有消息"));
        assert_eq!(chat.input.read(cx).value().as_str(), "未发送的补充");
        assert_eq!(chat.files.len(), 1);
        assert_eq!(chat.drafts.returned[0].text, "下一项");
    });
    host.close(cx);
    assert!(model.requests().is_empty());
}

#[gpui_kit::test]
fn rate_limit_uses_only_server_time_and_never_submits(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        w.input("暂存", cx);
        emit(&host, failed("等待", limited(Some(90))), w, cx);
        let error = latest(host.view.read(cx));
        let meta = error.metadata_line().unwrap();
        assert!(meta.contains("重试") && meta.contains(':'), "{meta}");
    });
    cx.executor().advance_clock(Duration::from_secs(91));
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(!chat.busy() && chat.history.last_failed());
        assert_eq!(chat.input.read(cx).value().as_str(), "暂存");
        emit(&host, failed("稍后处理", limited(None)), w, cx);
        let error = latest(host.view.read(cx));
        let text = format!(
            "{} {}",
            error.message,
            error.metadata_line().unwrap_or_default()
        );
        assert!(text.contains("稍后重试"), "{text}");
        assert!(!text.contains('秒') && !text.contains(':'), "{text}");
    });
    host.close(cx);
}

#[gpui_kit::test]
fn later_plain_failure_expires_the_old_action_without_matching_words(cx: &mut TestAppContext) {
    let host = Fixture::start(cx);
    host.window(cx, |w, cx| {
        emit(&host, failed("第一次", unavailable()), w, cx);
        assert!(w.find("model-recovery").visible());
        let message = "模型不可用，请切换模型";
        let mut events = failed("第二次", unavailable());
        events[1] = CoreEvent::Failed {
            message: message.into(),
            llm_error: None,
        };
        emit(&host, events, w, cx);
        w.press("alt-r", cx);
        let desk = host.view.read(cx);
        assert!(desk.ui.menu.is_none() && desk.ui.settings.is_none());
        assert_eq!(latest(desk).message, message);
        assert!(w.try_find("model-recovery").is_none());
    });
    host.close(cx);
}

#[gpui_kit::test]
fn retry_once_after_write_reuses_receipt_and_image_without_consuming_new_draft(
    cx: &mut TestAppContext,
) {
    let model = TestModel::new(vec![
        tool("write", json!({"path":"record.txt","content":"第一次写入"})),
        json!({"disconnect":true}),
        json!({"role":"assistant","content":"已核对写入结果"}),
    ]);
    let host = Fixture::open(cx, Some(&model));
    let image = paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.input("把图片结论写入文件", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().history.approvals.is_empty()
    });
    host.window(cx, |w, cx| w.click(("decision", 3usize), cx));
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        chat.history.last_failed() && !chat.busy()
    });
    let file = cx.read(|cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.handle.model_retry().unwrap().text_only());
        chat.handle.cwd().join("record.txt")
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "第一次写入");
    // 外部编辑后，任何一次重复写入都能被发现。
    fs::write(&file, "独立编辑").unwrap();
    paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        w.input("新草稿不能发送", cx);
        let desk = host.view.read(cx);
        let id = desk.active.clone().unwrap();
        let token = desk.chat().unwrap().history.recovery.as_ref().unwrap().id;
        w.click("model-recovery", cx);
        // 重放同一按钮的迟到回调，并在下一帧到达前按下快捷键。
        host.view
            .update(cx, |desk, cx| desk.recover(&id, token, w, cx));
        w.press("alt-r", cx);
    });
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && chat
                .history
                .lines
                .iter()
                .any(|line| matches!(line, Line::Assistant(text) if text == "已核对写入结果"))
    });
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "新草稿不能发送");
        assert_eq!(chat.files.len(), 1);
        assert!(chat.history.recovery.is_none());
        assert!(w.try_find("model-recovery").is_none());
        assert_eq!(
            chat.history
                .lines
                .iter()
                .filter(|l| matches!(l, Line::User(_)))
                .count(),
            1
        );
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "独立编辑");
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let retry = &requests[2];
    assert!(retry.get("tools").is_none());
    let wire = retry["messages"].to_string();
    assert!(wire.contains("call_write") && wire.contains(&image));
    assert!(!wire.contains("新草稿不能发送"));
}

#[gpui_kit::test]
fn unsafe_retry_returns_text_only_and_never_overwrites_drafts(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![]);
    let host = Fixture::open(cx, Some(&model));
    let interrupted = || {
        failed(
            "原任务",
            LlmError::StreamRead {
                message: "原始请求".into(),
            },
        )
    };
    host.window(cx, |w, cx| {
        emit(&host, interrupted(), w, cx);
        w.press("alt-r", cx);
        assert_eq!(
            host.view
                .read(cx)
                .chat()
                .unwrap()
                .input
                .read(cx)
                .value()
                .as_str(),
            "原任务"
        );
        w.press("secondary-a", cx);
        w.input("新草稿", cx);
    });
    paste_bitmap(&host, cx);
    host.window(cx, |w, cx| {
        let mut events = interrupted();
        events.push(CoreEvent::QueuedMessagesReturned(vec!["原队列".into()]));
        emit(&host, events, w, cx);
        w.click("model-recovery", cx);
        w.press("alt-r", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "新草稿");
        assert_eq!(chat.files.len(), 1);
        assert_eq!(
            chat.drafts
                .returned
                .iter()
                .map(|d| d.text.as_str())
                .collect::<Vec<_>>(),
            ["原队列", "原任务"]
        );
        assert!(chat.history.recovery.is_none());
    });
    host.close(cx);
    assert!(model.requests().is_empty());
}

#[gpui_kit::test]
fn rejected_tool_on_retry_can_only_restore_input(cx: &mut TestAppContext) {
    let write = tool("write", json!({"path":"once.txt","content":"只写一次"}));
    let model = TestModel::new(vec![write.clone(), json!({"disconnect":true}), write]);
    let host = Fixture::open(cx, Some(&model));
    host.window(cx, |w, cx| {
        w.input("写入文件", cx);
        w.click("send", cx);
    });
    host.until(cx, |desk| {
        !desk.chat().unwrap().history.approvals.is_empty()
    });
    host.window(cx, |w, cx| w.click(("decision", 3usize), cx));
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy() && chat.history.last_failed() && chat.handle.model_retry().is_some()
    });
    host.window(cx, |w, cx| w.press("alt-r", cx));
    host.until(cx, |desk| {
        let chat = desk.chat().unwrap();
        !chat.busy()
            && chat.history.last_failed()
            && chat.handle.model_retry().is_none()
            && chat.history.recovery.is_some()
    });
    host.window(cx, |w, cx| {
        w.click("model-recovery", cx);
        let chat = host.view.read(cx).chat().unwrap();
        assert_eq!(chat.input.read(cx).value().as_str(), "写入文件");
        assert!(!chat.busy());
        assert_eq!(
            chat.history
                .lines
                .iter()
                .filter(|l| matches!(l, Line::Tools(_)))
                .count(),
            1
        );
    });
    host.close(cx);
    assert_eq!(model.requests().len(), 3);
}
