//! 排队顺序和执行完全交给 Core。桌面只保存本窗口中尚未取回的草稿。
use goldbot_core::{NoticeKind, SessionResult};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Chat, Goldesk, attachments::Attachment, style::*};

#[derive(Default)]
pub(crate) struct Drafts {
    pub returned: Vec<Unsent>,
    // 同样的文字可能是用户重新输入的，回执只能清理原稿。
    pub revision: u64,
    pub cancelled: bool,
}

pub(crate) struct Unsent {
    pub text: String,
    files: Vec<Attachment>,
}

impl Drafts {
    pub fn return_messages(&mut self, messages: Vec<String>) {
        self.returned
            .extend(messages.into_iter().map(|text| Unsent {
                text,
                files: vec![],
            }));
    }
}

impl Chat {
    pub(super) fn enqueue(&mut self, text: String, w: &mut Window, cx: &mut App) {
        if !self.files.is_empty() {
            self.history.notice_kind = NoticeKind::General;
            self.history.notice = Some("队列只支持纯文本。请移除附件，或选择「立即指导」。".into());
            return;
        }
        match self.handle.enqueue_followup(text) {
            Ok(_) => {
                self.history.notice = None;
                self.recall = None;
                self.input.update(cx, |input, cx| {
                    input.set_value("", w, cx);
                    input.focus(w, cx);
                });
            }
            Err(err) => self.report(err),
        }
    }

    pub(super) fn finish_submission(
        &mut self,
        text: String,
        revision: u64,
        result: SessionResult<()>,
        w: &mut Window,
        cx: &mut App,
    ) {
        self.history.submitting = false;
        let input = self.input.read(cx);
        let unchanged = self.drafts.revision == revision
            && !input.is_composing()
            && input.value().as_str() == text;
        // 提交期间禁止增删附件，因此这里的附件仍属于提交时的原稿。
        match result {
            Ok(()) => {
                self.files.clear();
                if unchanged {
                    self.input
                        .update(cx, |input, cx| input.set_value("", w, cx));
                }
            }
            Err(err) => {
                if !unchanged {
                    self.drafts.returned.push(Unsent {
                        text,
                        files: std::mem::take(&mut self.files),
                    });
                }
                self.report(err);
            }
        }
    }

    fn restore_draft(&mut self, index: usize, w: &mut Window, cx: &mut App) {
        if self.history.submitting || index >= self.drafts.returned.len() {
            return;
        }
        let input = self.input.read(cx);
        if input.is_composing()
            || !input.value().is_empty()
            || !self.files.is_empty()
            || self.attaching
        {
            self.history.notice_kind = NoticeKind::General;
            self.history.notice = Some("请先发送或清空当前草稿和附件，再取回消息。".into());
            return;
        }
        let draft = self.drafts.returned.remove(index);
        self.files = draft.files;
        self.recall = None;
        self.history.notice = None;
        self.input.update(cx, |input, cx| {
            let caret = draft.text.len();
            input.set_value(draft.text, w, cx);
            input.set_selected_range(caret..caret, cx);
            input.focus(w, cx);
        });
    }
}

impl Goldesk {
    pub(super) fn queue_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        if !m.alt || m.shift || m.control || m.platform || self.ui.has_modal() {
            return;
        }
        let Some(chat) = self.chat() else { return };
        if chat.input.read(cx).is_composing() {
            return;
        }
        match ev.keystroke.key.as_str() {
            "enter" if chat.history.started.is_some() => self.submit_draft(true, w, cx),
            "up" if !chat.drafts.returned.is_empty() => self.take_back(0, w, cx),
            _ => return,
        }
        w.prevent_default();
        cx.stop_propagation();
    }

    fn take_back(&mut self, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        self.ui.dismiss_menu();
        if let Some(chat) = self.active_chat_mut() {
            chat.restore_draft(index, w, cx);
            cx.notify();
        }
    }

    pub(super) fn queue_panel(
        &self,
        queued: &[String],
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let chat = self.chat()?;
        let returned = &chat.drafts.returned;
        if queued.is_empty() && returned.is_empty() {
            return None;
        }
        let mut panel = col()
            .id(SharedString::from(format!("queue-{}", chat.handle.id())))
            .w_full()
            .max_h(px(108.))
            .overflow_y_scroll()
            .flex_shrink_0()
            .bg(p.field)
            .border_1()
            .border_color(p.line)
            .rounded(px(14.))
            .px_3()
            .py_1()
            .text_color(p.text);
        for (i, text) in queued.iter().enumerate() {
            panel = panel.child(
                message_row(text)
                    .id(("queued", i))
                    .child(
                        div()
                            .text_color(p.muted)
                            .child(format!("排队中 · {}", i + 1)),
                    )
                    .test_support(),
            );
        }
        for (i, draft) in returned.iter().enumerate() {
            let id = chat.handle.id().to_owned();
            let text = if draft.files.is_empty() {
                draft.text.clone()
            } else {
                format!("[{} 个附件] {}", draft.files.len(), draft.text)
            };
            panel = panel.child(
                message_row(&text)
                    .child(div().text_color(p.warn).child("未发送"))
                    .child(
                        control(("take-back", i), p)
                            .text_color(p.accent)
                            .h(px(25.))
                            .child("取回")
                            .tooltip(|w, cx| {
                                Tooltip::new("取回到空输入框，Alt+↑ 取回第一条").build(w, cx)
                            })
                            .on_click(cx.listener(move |this, _, w, cx| {
                                if this.active.as_ref() == Some(&id) {
                                    this.take_back(i, w, cx);
                                }
                            }))
                            .test_support(),
                    ),
            );
        }
        Some(panel)
    }

    pub(super) fn turn_actions(&self, ready: bool, p: Palette, cx: &mut Context<Self>) -> Div {
        let chat = self.chat().unwrap();
        let id = chat.handle.id().to_owned();
        let turn = chat.activity.turn;
        let queue_hint = if !chat.files.is_empty() {
            "队列只支持纯文本，请移除附件或选择「立即指导」"
        } else {
            "本轮成功后按顺序发送  Alt+Enter"
        };
        let guide_hint = if self.workspace.prefs.ctrl_enter {
            if cfg!(target_os = "macos") {
                "补充本轮任务  ⌘Enter"
            } else {
                "补充本轮任务  Ctrl+Enter"
            }
        } else {
            "补充本轮任务  Enter"
        };
        let can_queue = ready && chat.files.is_empty();
        row()
            .gap(px(6.))
            .flex_shrink_0()
            .child(
                hit("enqueue")
                    .rounded_full()
                    .px_3()
                    .border_1()
                    .border_color(p.line)
                    .text_color(if can_queue { p.text } else { p.muted })
                    .when(ready, |el| el.hover(move |el| el.bg(p.hover)))
                    .when(!ready, |el| el.cursor_default())
                    .child("加入队列")
                    .tooltip(move |w, cx| Tooltip::new(queue_hint).build(w, cx))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this.active.as_ref() == Some(&id) {
                            this.submit_draft(true, w, cx);
                        }
                    }))
                    .test_support(),
            )
            .child(
                hit("send")
                    .rounded_full()
                    .px_3()
                    .text_color(p.bg)
                    .bg(p.accent)
                    .when(ready, |el| {
                        el.hover(move |el| el.bg(p.accent.opacity(0.86)))
                    })
                    .when(!ready, |el| {
                        el.bg(p.hover).text_color(p.muted).cursor_default()
                    })
                    .child("立即指导")
                    .tooltip(move |w, cx| Tooltip::new(guide_hint).build(w, cx))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if this
                            .chat()
                            .is_some_and(|c| c.activity.turn == turn && c.history.started.is_some())
                        {
                            this.submit(w, cx);
                        }
                    }))
                    .test_support(),
            )
            .child(self.stop_button(p, cx))
    }

    pub(super) fn stop_button(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = self.active.clone();
        hit("stop")
            .size(px(32.))
            .rounded_full()
            .p_0()
            .justify_center()
            .bg(p.text)
            .child(div().size(px(11.)).rounded(px(2.)).bg(p.bg))
            .hover(move |el| el.bg(p.text.opacity(0.86)))
            .tooltip(|w, cx| Tooltip::new("停止任务  Esc").build(w, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.active == id {
                    this.stop_sending(cx);
                }
            }))
            .test_support()
    }
}

fn message_row(text: &str) -> Div {
    row()
        .w_full()
        .h(px(32.))
        .flex_shrink_0()
        .gap_2()
        .text_size(px(12.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .child(text.replace(['\n', '\r'], " ")),
        )
}
