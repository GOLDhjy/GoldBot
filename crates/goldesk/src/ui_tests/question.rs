use gpui_kit::{ElementInputHandler, Focusable, test::TestInput};

use super::*;
use crate::timeline::Line;

fn question(custom: bool) -> Value {
    tool(
        "question",
        json!({"text":"采用哪种布局？","options":["双栏布局","单栏布局"],"allow_custom":custom}),
    )
}

fn finished() -> Value {
    json!({"role":"assistant","content":"继续整理页面"})
}

fn ask(host: &Fixture, cx: &mut TestAppContext) {
    host.window(cx, |w, cx| {
        w.input("先问布局", cx);
        w.click("send", cx);
    });
    host.until(cx, |d| d.chat().unwrap().history.question.is_some());
}

fn check_reply(request: &Value, text: &str) {
    let messages = request["messages"].as_array().unwrap();
    let receipt = &messages[messages.len() - 2];
    assert_eq!(receipt["role"], "tool");
    assert_eq!(receipt["tool_call_id"], "call_question");
    assert_eq!(receipt["content"], "[question shown]");
    let reply = messages.last().unwrap();
    assert_eq!(reply["role"], "user");
    assert_eq!(reply["content"], format!("[回答]: {text}"));
}

#[gpui_kit::test]
fn question_keyboard_choice_resumes_once_and_shows_the_answer(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![question(false), finished()]);
    let host = Fixture::open(cx, Some(&model));
    ask(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.try_find("answer-input").is_none());
        w.press("down", cx);
        w.press("enter", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.window(cx, |w, cx| {
        assert!(w.try_find(("answer", 1usize)).is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(matches!(&chat.history.lines[..],
            [Line::User(_),Line::Note(q),Line::User(a),Line::Assistant(done)]
            if q=="采用哪种布局？" && a=="单栏布局" && done=="继续整理页面"));
        assert!(chat.input.focus_handle(cx).is_focused(w));
    });
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    check_reply(&requests[1], "单栏布局");
}

#[gpui_kit::test]
fn question_custom_input_validates_and_stays_with_its_session(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![question(true), question(true), finished()]);
    let host = Fixture::open(cx, Some(&model));
    ask(&host, cx);
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        w.press("enter", cx);
    });
    cx.run_until_parked();
    host.window(cx, |w, cx| {
        w.render_frame(cx);
        assert!(w.find("answer-error").visible());
        let chat = host.view.read(cx).chat().unwrap();
        let input = chat.custom_answer().unwrap().clone();
        assert!(input.focus_handle(cx).is_focused(w));
        let bounds = w.find("answer-input").bounds();
        let mut ime = TestInput::new(ElementInputHandler::new(bounds, input.clone()), w);
        ime.compose_text(None, "yulan", Some(5..5), cx);
        w.press("down", cx);
        assert!(input.read(cx).is_composing());
        TestInput::new(ElementInputHandler::new(bounds, input), w)
            .commit_text("左侧目录，右侧预览", cx);
        w.click("new", cx);
    });
    host.ready(cx);
    ask(&host, cx);
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.custom_answer().unwrap().read(cx).value().is_empty());
        w.click("decline", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.window(cx, |w, cx| {
        w.click("back", cx);
        assert!(w.try_find("answer-error").is_none());
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.custom_answer().unwrap().focus_handle(cx).is_focused(w));
        w.press("enter", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.input.focus_handle(cx).is_focused(w));
        assert!(chat.input.read(cx).value().is_empty());
        assert!(matches!(chat.history.lines.last(),Some(Line::Assistant(t)) if t=="继续整理页面"));
    });
    host.close(cx);
    check_reply(&model.requests()[2], "左侧目录，右侧预览");
}

#[gpui_kit::test]
fn question_stop_discards_input_before_the_next_request(cx: &mut TestAppContext) {
    let model = TestModel::new(vec![question(true), question(true), finished()]);
    let host = Fixture::open(cx, Some(&model));
    cx.simulate_window_resize(host.handle.into(), size(px(620.), px(500.)));
    ask(&host, cx);
    host.window(cx, |w, cx| {
        w.click("theme", cx);
        w.click("answer-input", cx);
        w.input("未提交的草稿", cx);
        w.click("stop", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.window(cx, |w, cx| {
        let chat = host.view.read(cx).chat().unwrap();
        assert!(chat.answer.is_none() && chat.history.waiting().is_none());
        assert!(chat.input.focus_handle(cx).is_focused(w));
        assert!(matches!(chat.history.lines.last(),Some(Line::Note(t)) if t.contains("取消")));
    });
    ask(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.find("custom-answer").bounds().right() <= px(620.));
        assert!(w.find("stop").bounds().bottom() <= px(500.));
        w.click("answer-input", cx);
        w.input("只显示正文", cx);
        w.click("custom-answer", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.close(cx);
    let requests = model.requests();
    assert!(
        !requests
            .iter()
            .any(|r| r.to_string().contains("未提交的草稿"))
    );
    check_reply(&requests[2], "只显示正文");
}

#[gpui_kit::test]
fn question_batch_keeps_separate_replies_and_continues_to_read(cx: &mut TestAppContext) {
    let mut batch = question(true);
    let calls = batch["tool_calls"].as_array_mut().unwrap();
    let options: Vec<_> = (1..=10).map(|n| format!("显示 {n} 条")).collect();
    let mut count = tool(
        "question",
        json!({"text":"列表显示多少条？","options":options}),
    );
    count["tool_calls"][0]["id"] = json!("call_count");
    calls.push(count["tool_calls"][0].take());
    calls.push(tool("read", json!({"path":"layout.txt"}))["tool_calls"][0].take());
    let model = TestModel::new(vec![batch, finished()]);
    let host = Fixture::open(cx, Some(&model));
    fs::write(host.root.join("测试工作区/layout.txt"), "layout-sample").unwrap();
    ask(&host, cx);
    host.window(cx, |w, cx| {
        w.press("tab", cx);
        w.input("仅限第一题", cx);
        w.press("shift-tab", cx);
        w.press("enter", cx);
    });
    host.until(cx, |d| {
        d.chat()
            .unwrap()
            .history
            .question
            .as_ref()
            .is_some_and(|r| r.question.text == "列表显示多少条？")
    });
    host.window(cx, |w, cx| {
        assert!(w.try_find("answer-input").is_none());
        w.press("up", cx);
        w.render_frame(cx);
        assert!(w.find(("answer", 9usize)).visible());
        w.press("enter", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.close(cx);
    let requests = model.requests();
    let messages = requests[1]["messages"].as_array().unwrap();
    let replies = &messages[messages.len() - 3..];
    assert_eq!(replies[0]["tool_call_id"], "call_question");
    assert_eq!(replies[0]["content"], "[回答]: 双栏布局");
    assert_eq!(replies[1]["tool_call_id"], "call_count");
    assert_eq!(replies[1]["content"], "[回答]: 显示 10 条");
    assert_eq!(replies[2]["tool_call_id"], "call_read");
    assert!(
        replies[2]["content"]
            .as_str()
            .unwrap()
            .contains("layout-sample")
    );
}

#[gpui_kit::test]
fn recommended_option_shows_badge_and_submits_clean_answer(cx: &mut TestAppContext) {
    let recommended = tool(
        "question",
        json!({
            "text":"采用哪种布局？",
            "options":["双栏布局","单栏布局"],
            "allow_custom":false,
            "recommended":true
        }),
    );
    let model = TestModel::new(vec![recommended, question(false), finished()]);
    let host = Fixture::open(cx, Some(&model));
    ask(&host, cx);
    host.window(cx, |w, cx| {
        assert!(w.find(("answer-recommended", 0usize)).visible());
        assert!(w.try_find(("answer-recommended", 1usize)).is_none());
        // 默认光标就在首项推荐选项，直接回车即可提交干净文本。
        w.press("enter", cx);
    });
    host.until(cx, |d| {
        d.chat()
            .unwrap()
            .history
            .question
            .as_ref()
            .is_some_and(|r| !r.question.recommended)
    });
    host.window(cx, |w, cx| {
        assert!(w.try_find(("answer-recommended", 0usize)).is_none());
        w.press("enter", cx);
    });
    host.until(cx, |d| !d.chat().unwrap().busy());
    host.close(cx);
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    check_reply(&requests[1], "双栏布局");
    check_reply(&requests[2], "双栏布局");
}
