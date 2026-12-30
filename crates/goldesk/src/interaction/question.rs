//! 问题的草稿、键盘位置和校验提示只属于本次请求。
use goldbot_core::{
    HistoryEvent, QuestionId,
    types::{Question, QuestionReply},
};
use gpui_kit::{
    base::input::{Enter, IndentInline, MoveDown, MoveUp, OutdentInline},
    component::input::{Input, InputEvent, InputState},
    prelude::FluentBuilder,
    *,
};

use crate::{Chat, Goldesk, style::*, timeline::Line};

#[derive(Clone, PartialEq, Eq)]
enum QuestionSource {
    Live(QuestionId),
    Saved(Question),
}

pub(crate) struct AnswerForm {
    id: QuestionId,
    source: QuestionSource,
    owner: String,
    input: Option<Entity<InputState>>,
    cursor: usize,
    scroll: ScrollHandle,
    invalid: bool,
}

impl AnswerForm {
    pub(crate) fn id(&self) -> QuestionId {
        self.id
    }

    pub(crate) fn matches_live(&self, id: QuestionId) -> bool {
        self.id == id && self.source == QuestionSource::Live(id)
    }

    pub(crate) fn matches_saved(&self, question: &Question) -> bool {
        matches!(&self.source, QuestionSource::Saved(saved) if saved == question)
    }

    fn is_saved(&self) -> bool {
        matches!(self.source, QuestionSource::Saved(_))
    }
}

fn valid_answer(question: &Question, text: &str) -> bool {
    Question::valid_answer(text)
        && (question.allow_custom || question.options.iter().any(|option| option == text))
}

impl Chat {
    /// 返回仅存在于已提交快照中的跨轮待答问题（无在线回执通道）。
    pub(crate) fn saved_pending_question(&self) -> Option<Question> {
        (self.history.started.is_none() && self.history.question.is_none())
            .then(|| self.handle.snapshot().pending_question)
            .flatten()
    }

    pub(crate) fn has_pending_question(&self) -> bool {
        self.history.question.is_some() || self.saved_pending_question().is_some()
    }
    pub(crate) fn custom_answer(&self) -> Option<&Entity<InputState>> {
        self.answer.as_ref()?.input.as_ref()
    }

    pub(crate) fn focus_composer(&self, w: &mut Window, cx: &mut App) {
        // 返回待答会话时，保留自填草稿的输入焦点，防止回车误选预设。
        if let Some(input) = self.custom_answer()
            && !input.read(cx).value().is_empty()
        {
            input.update(cx, |s, cx| s.focus(w, cx));
        } else {
            self.input.update(cx, |s, cx| s.focus(w, cx));
        }
    }

    pub(crate) fn can_use_question_keys(&self, has_modal: bool, cx: &App) -> Option<QuestionId> {
        let id = self.history.question.as_ref()?.id;
        let input = self.input.read(cx);
        (!has_modal
            && self.history.approvals.is_empty()
            && input.value().is_empty()
            && !input.is_composing()
            && self.files.is_empty()
            && !self.attaching)
            .then_some(id)
    }

    /// 校验并提交问题回复；返回 `true` 表示问题已结束需要同步表单。
    pub(crate) fn respond_question(&mut self, id: QuestionId, reply: QuestionReply) -> bool {
        let Some(pending) = self
            .history
            .question
            .as_ref()
            .filter(|q| !self.stale && q.id == id)
        else {
            return false;
        };
        let summary = if let QuestionReply::Answer(text) = &reply {
            if !valid_answer(&pending.question, text) {
                if let Some(form) = &mut self.answer {
                    form.invalid = true;
                }
                return false;
            }
            Some((pending.question.text.clone(), text.clone()))
        } else {
            None
        };
        match self.handle.respond_question(id, reply) {
            Ok(()) => {
                // 核心在回放时提供完整问答，同轮不会回显；这里只补当前列表。
                if let Some((text, answer)) = summary {
                    let row = self.history.rows.len();
                    self.history.push(Line::Note(text));
                    self.history.push(Line::User(answer));
                    self.scroll.splice(row..row, 2);
                    if let Some(find) = &mut self.find {
                        find.refresh(&mut self.history, &self.scroll, Default::default());
                    }
                }
            }
            Err(e) => self.history.notice = Some(e.to_string()),
        }
        self.history.question = None;
        self.activity.touch();
        true
    }
}

pub(super) fn sync_question(
    desk: &mut Goldesk,
    key: &str,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let is_active = !desk.ui.activity && desk.active.as_deref() == Some(key);
    let Some(chat) = desk.chats.get_mut(key) else {
        return;
    };
    let target = if let Some(request) = &chat.history.question {
        Some((
            QuestionSource::Live(request.id),
            request.id,
            request.question.allow_custom,
        ))
    } else if let Some(saved) = chat.saved_pending_question() {
        let allow_custom = saved.allow_custom || saved.options.is_empty();
        Some((
            QuestionSource::Saved(saved),
            QuestionId(uuid::Uuid::new_v4()),
            allow_custom,
        ))
    } else {
        None
    };
    if target.as_ref().map(|(source, _, _)| source) == chat.answer.as_ref().map(|a| &a.source) {
        return;
    }
    if let Some(input) = chat.answer.take().and_then(|a| a.input)
        && input.focus_handle(cx).is_focused(w)
    {
        if is_active {
            chat.input.update(cx, |s, cx| s.focus(w, cx));
        } else {
            w.focus(&desk.ui.focus, cx);
        }
    }
    let Some((source, id, allow_custom)) = target else {
        return;
    };
    let input = allow_custom.then(|| {
        let input = cx.new(|cx| InputState::new(w, cx).placeholder("自定义回答"));
        let owner = key.to_owned();
        cx.subscribe_in(
            &input,
            w,
            move |desk, _, event: &InputEvent, w, cx| match event {
                InputEvent::PressEnter { shift: false, .. } => {
                    submit_custom(desk, &owner, id, w, cx)
                }
                InputEvent::Change => {
                    if let Some(form) = desk
                        .chats
                        .get_mut(&owner)
                        .and_then(|chat| chat.answer.as_mut())
                        .filter(|form| form.id == id)
                    {
                        form.invalid = false;
                    }
                    cx.notify();
                }
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                _ => {}
            },
        )
        .detach();
        input
    });
    chat.answer = Some(AnswerForm {
        id,
        source,
        owner: key.to_owned(),
        input,
        cursor: 0,
        scroll: ScrollHandle::new(),
        invalid: false,
    });
}

fn submit_custom(
    desk: &mut Goldesk,
    key: &str,
    id: QuestionId,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let Some(input) = desk.chats.get(key).and_then(Chat::custom_answer) else {
        return;
    };
    if !input.read(cx).is_composing() {
        let text = input.read(cx).value().to_string();
        answer(desk, key, id, QuestionReply::Answer(text), w, cx);
    }
}

fn answer(
    desk: &mut Goldesk,
    key: &str,
    id: QuestionId,
    reply: QuestionReply,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if !desk.can_interact(key) {
        return;
    }
    let Some(chat) = desk.chats.get_mut(key) else {
        return;
    };
    let Some(form) = chat.answer.as_mut().filter(|form| form.id == id) else {
        return;
    };
    if let QuestionSource::Saved(expected) = form.source.clone() {
        let QuestionReply::Answer(text) = reply else {
            return;
        };
        if !valid_answer(&expected, &text) {
            form.invalid = true;
            cx.notify();
            return;
        }
        if chat.busy() || desk.workspace.loading {
            return;
        }
        let cwd = chat.handle.cwd().to_owned();
        if desk.git_writing(&cwd) {
            desk.ui.notice = Some("此工作树正在执行 Git 操作，请稍后再回答。".into());
            cx.notify();
            return;
        }
        let validated = desk.validate_events(&cwd, vec![HistoryEvent::user(text)], cx);
        desk.request_for(key, cx, move |handle| async move {
            let input = validated.await?;
            if handle.snapshot().pending_question.as_ref() != Some(&expected) {
                return Err(goldbot_core::SessionError::Stale);
            }
            handle.submit_turn_with_recovery(input).await?;
            Ok(None)
        });
    } else if chat.respond_question(id, reply) {
        sync_question(desk, key, w, cx);
        desk.dismiss_expired(cx);
    }
    cx.notify();
}

// 主输入框已有草稿、附件或正在选词时，仍按普通插话处理。
pub(super) fn question_keys(desk: &Goldesk, cx: &App) -> Option<QuestionId> {
    if desk.ui.activity || desk.ui.settings.is_some() || desk.automations.visible {
        return None;
    }
    desk.chat()?.can_use_question_keys(desk.ui.has_modal(), cx)
}

pub(super) fn question_field(id: QuestionId, field: Div, cx: &mut Context<Goldesk>) -> Div {
    field
        .capture_action(
            cx.listener(move |this, _: &MoveUp, w, cx| question_key(this, id, "up", w, cx)),
        )
        .capture_action(
            cx.listener(move |this, _: &MoveDown, w, cx| question_key(this, id, "down", w, cx)),
        )
        .capture_action(
            cx.listener(move |this, _: &IndentInline, w, cx| question_key(this, id, "tab", w, cx)),
        )
        .capture_action(cx.listener(move |this, event: &Enter, w, cx| {
            if !event.shift {
                question_key(this, id, "enter", w, cx)
            }
        }))
}

fn question_key(
    desk: &mut Goldesk,
    id: QuestionId,
    key: &str,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if question_keys(desk, cx) != Some(id) {
        return;
    }
    let Some(chat) = desk.active_chat_mut() else {
        return;
    };
    let (Some(request), Some(form)) = (&chat.history.question, &mut chat.answer) else {
        return;
    };
    let options = &request.question.options;
    match key {
        "up" | "down" => {
            form.cursor = if key == "up" {
                (form.cursor + options.len() - 1) % options.len()
            } else {
                (form.cursor + 1) % options.len()
            };
            form.scroll.scroll_to_item(form.cursor);
        }
        "tab" => {
            let Some(input) = &form.input else { return };
            input.update(cx, |s, cx| s.focus(w, cx));
        }
        "enter" => {
            let choice = options[form.cursor].clone();
            let owner = form.owner.clone();
            answer(desk, &owner, id, QuestionReply::Answer(choice), w, cx);
        }
        _ => return,
    }
    w.prevent_default();
    cx.stop_propagation();
    cx.notify();
}

pub(super) fn render_card(
    desk: &Goldesk,
    question: &Question,
    form: &AnswerForm,
    card: Div,
    w: &Window,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    let id = form.id;
    let focused = question_keys(desk, cx) == Some(id)
        && desk
            .chat()
            .is_some_and(|chat| chat.input.focus_handle(cx).is_focused(w));
    let mut choices = col()
        .id("question-choices")
        .track_scroll(&form.scroll)
        .overflow_y_scroll()
        .max_h(px(144.));
    for (i, value) in question.options.iter().enumerate() {
        let selected = focused && form.cursor == i;
        let recommended = question.is_recommended(i);
        let value = value.clone();
        let owner = form.owner.clone();
        choices = choices.child(
            control(("answer", i), p)
                .w_full()
                .h_auto()
                .py_1()
                .when(selected, |el| el.bg(p.hover))
                .child(
                    div()
                        .min_w(px(17.))
                        .text_color(p.muted)
                        .child(format!("{}.", i + 1)),
                )
                .child(div().flex_1().min_w_0().child(value.clone()))
                .when(recommended, |el| {
                    el.child(
                        div()
                            .id(("answer-recommended", i))
                            .flex_shrink_0()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(6.))
                            .bg(p.accent.opacity(0.12))
                            .text_size(px(11.))
                            .line_height(px(16.))
                            .text_color(p.accent)
                            .child("推荐")
                            .test_support(),
                    )
                })
                .when(selected, |el| {
                    el.child(icon("corner-down-left", 14.).text_color(p.muted))
                })
                .on_click(cx.listener(move |this, _, w, cx| {
                    answer(
                        this,
                        &owner,
                        id,
                        QuestionReply::Answer(value.clone()),
                        w,
                        cx,
                    )
                }))
                .test_support(),
        );
    }
    let owner = form.owner.clone();
    let mut footer = row().gap_2().when(!form.is_saved(), |el| {
        el.child(
            control("decline", p)
                .text_color(p.muted)
                .child("跳过")
                .on_click(cx.listener(move |this, _, w, cx| {
                    answer(this, &owner, id, QuestionReply::Declined, w, cx)
                }))
                .test_support(),
        )
    });
    if let Some(input) = &form.input {
        let owner = form.owner.clone();
        footer = footer
            .child(
                div()
                    .id("answer-input")
                    .flex_1()
                    .min_w_0()
                    .capture_action(cx.listener(move |this, _: &OutdentInline, w, cx| {
                        if !this.ui.activity
                            && let Some(chat) = this.chat()
                            && chat.answer.as_ref().is_some_and(|form| form.id == id)
                        {
                            chat.input.update(cx, |s, cx| s.focus(w, cx));
                            w.prevent_default();
                            cx.stop_propagation();
                        }
                    }))
                    .child(Input::new(input).aria_label("自定义回答"))
                    .test_support(),
            )
            .child(
                primary("custom-answer", "提交回答", p)
                    .on_click(
                        cx.listener(move |this, _, w, cx| submit_custom(this, &owner, id, w, cx)),
                    )
                    .test_support(),
            );
    }
    let hint = if form.input.is_some() {
        "↑↓ 选择   Enter 确认   Tab 自填"
    } else {
        "↑↓ 选择   Enter 确认"
    };
    card.flex_shrink_0()
        .child(
            row()
                .gap_2()
                .child(icon("circle-question-mark", 16.).text_color(p.muted))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(14.))
                        .child(question.text.clone()),
                )
                .when(focused && w.viewport_size().width > px(860.), |el| {
                    el.child(div().text_size(px(12.)).text_color(p.muted).child(hint))
                }),
        )
        .child(choices)
        .child(footer)
        .when(form.invalid, |el| {
            el.child(
                div()
                    .id("answer-error")
                    .text_size(px(12.))
                    .text_color(p.bad)
                    .child(format!(
                        "请填写有效回答，最多 {} 个字符",
                        Question::MAX_ANSWER_CHARS
                    ))
                    .test_support(),
            )
        })
}
