//! 问题的草稿、键盘位置和校验提示只属于本次请求。
use goldbot_core::{
    QuestionId, QuestionRequest,
    types::{Question, QuestionReply},
};
use gpui_kit::{
    base::input::{Enter, IndentInline, MoveDown, MoveUp, OutdentInline},
    component::input::{Input, InputEvent, InputState},
    prelude::FluentBuilder,
    *,
};

use crate::{Chat, Goldesk, style::*, timeline::Line};

pub(crate) struct AnswerForm {
    id: QuestionId,
    input: Option<Entity<InputState>>,
    cursor: usize,
    scroll: ScrollHandle,
    invalid: bool,
}

impl Chat {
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
}

impl Goldesk {
    pub(crate) fn sync_question(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(key) else {
            return;
        };
        let request = chat.history.question.as_ref();
        if request.map(|q| q.id) == chat.answer.as_ref().map(|a| a.id) {
            return;
        }
        if let Some(input) = chat.answer.take().and_then(|a| a.input)
            && self.active.as_deref() == Some(key)
            && input.focus_handle(cx).is_focused(w)
        {
            chat.input.update(cx, |s, cx| s.focus(w, cx));
        }
        let Some(request) = request else { return };
        let id = request.id;
        let input = request.question.allow_custom.then(|| {
            let input = cx.new(|cx| InputState::new(w, cx).placeholder("自定义回答"));
            cx.subscribe_in(
                &input,
                w,
                move |desk, _, event: &InputEvent, w, cx| match event {
                    InputEvent::PressEnter { shift: false, .. } => desk.submit_custom(id, w, cx),
                    InputEvent::Change => {
                        if let Some(form) = desk
                            .active
                            .as_ref()
                            .and_then(|key| desk.chats.get_mut(key))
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
            input,
            cursor: 0,
            scroll: ScrollHandle::new(),
            invalid: false,
        });
    }

    fn submit_custom(&mut self, id: QuestionId, w: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.chat().and_then(Chat::custom_answer) else {
            return;
        };
        if !input.read(cx).is_composing() {
            let text = input.read(cx).value().to_string();
            self.answer(id, QuestionReply::Answer(text), w, cx);
        }
    }

    fn answer(
        &mut self,
        id: QuestionId,
        reply: QuestionReply,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.active.clone() else {
            return;
        };
        let Some(chat) = self.chats.get_mut(&key) else {
            return;
        };
        let Some(pending) = chat.history.question.as_ref().filter(|q| q.id == id) else {
            return;
        };
        let summary = if let QuestionReply::Answer(text) = &reply {
            if !Question::valid_answer(text)
                || (!pending.question.allow_custom && !pending.question.options.contains(text))
            {
                if let Some(form) = &mut chat.answer {
                    form.invalid = true;
                }
                cx.notify();
                return;
            }
            Some((pending.question.text.clone(), text.clone()))
        } else {
            None
        };
        match chat.handle.respond_question(id, reply) {
            Ok(()) => {
                // 核心在回放时提供完整问答，同轮不会回显；这里只补当前列表。
                if let Some((text, answer)) = summary {
                    let row = chat.history.lines.len();
                    chat.history
                        .lines
                        .extend([Line::Note(text), Line::User(answer)]);
                    chat.scroll.splice(row..row, 2);
                }
            }
            Err(e) => chat.history.notice = Some(e.to_string()),
        }
        chat.history.question = None;
        self.sync_question(&key, w, cx);
        cx.notify();
    }

    // 主输入框已有草稿、附件或正在选词时，仍按普通插话处理。
    pub(crate) fn question_keys(&self, cx: &App) -> Option<QuestionId> {
        let chat = self.chat()?;
        let id = chat.history.question.as_ref()?.id;
        let input = chat.input.read(cx);
        (self.menu.is_none()
            && self.project_popup.is_none()
            && self.image_preview.is_none()
            && chat.history.approvals.is_empty()
            && input.value().is_empty()
            && !input.is_composing()
            && chat.files.is_empty()
            && !chat.attaching)
            .then_some(id)
    }

    pub(crate) fn question_field(&self, id: QuestionId, field: Div, cx: &mut Context<Self>) -> Div {
        field
            .capture_action(
                cx.listener(move |this, _: &MoveUp, w, cx| this.question_key(id, "up", w, cx)),
            )
            .capture_action(
                cx.listener(move |this, _: &MoveDown, w, cx| this.question_key(id, "down", w, cx)),
            )
            .capture_action(
                cx.listener(move |this, _: &IndentInline, w, cx| {
                    this.question_key(id, "tab", w, cx)
                }),
            )
            .capture_action(cx.listener(move |this, event: &Enter, w, cx| {
                if !event.shift {
                    this.question_key(id, "enter", w, cx)
                }
            }))
    }

    fn question_key(&mut self, id: QuestionId, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        if self.question_keys(cx) != Some(id) {
            return;
        }
        let Some(chat) = self.active.as_ref().and_then(|key| self.chats.get_mut(key)) else {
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
                self.answer(id, QuestionReply::Answer(choice), w, cx);
            }
            _ => return,
        }
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn question_card(
        &self,
        request: &QuestionRequest,
        form: &AnswerForm,
        card: Div,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = request.id;
        let focused = self.question_keys(cx) == Some(id)
            && self
                .chat()
                .is_some_and(|chat| chat.input.focus_handle(cx).is_focused(w));
        let mut choices = col()
            .id("question-choices")
            .track_scroll(&form.scroll)
            .overflow_y_scroll()
            .max_h(px(144.));
        for (i, value) in request.question.options.iter().enumerate() {
            let selected = focused && form.cursor == i;
            let value = value.clone();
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
                    .when(selected, |el| {
                        el.child(icon("corner-down-left", 14.).text_color(p.muted))
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.answer(id, QuestionReply::Answer(value.clone()), w, cx)
                    }))
                    .test_support(),
            );
        }
        let mut footer = row().gap_2().child(
            control("decline", p)
                .text_color(p.muted)
                .child("跳过")
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.answer(id, QuestionReply::Declined, w, cx)
                }))
                .test_support(),
        );
        if let Some(input) = &form.input {
            footer = footer
                .child(
                    div()
                        .id("answer-input")
                        .flex_1()
                        .min_w_0()
                        .capture_action(cx.listener(move |this, _: &OutdentInline, w, cx| {
                            if let Some(chat) = this.chat()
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
                        .on_click(cx.listener(move |this, _, w, cx| this.submit_custom(id, w, cx)))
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
                            .child(request.question.text.clone()),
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
}
