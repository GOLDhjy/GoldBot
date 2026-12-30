//! 排队顺序和执行完全交给 Core。桌面只保存本窗口中尚未取回的草稿。
use goldbot_core::{NoticeKind, QueuedMessage, SessionError, SessionResult};
use gpui_kit::{component::tooltip::Tooltip, *};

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
            self.history.notice = Some("队列只支持纯文本。请移除附件，或按发送键补充本轮。".into());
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
                // 预检失败已通过核心事件定位到服务商，不在输入框上重复显示旧的重启提示。
                if !matches!(err, goldbot_core::SessionError::NotReady(_)) {
                    self.report(err);
                }
            }
        }
    }

    fn restore_draft(&mut self, index: usize, w: &mut Window, cx: &mut App) {
        if self.history.submitting || index >= self.drafts.returned.len() {
            return;
        }
        if !self.draft_empty(cx) {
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

pub(super) fn key(
    desk: &mut Goldesk,
    ev: &KeyDownEvent,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let m = ev.keystroke.modifiers;
    if !m.alt || m.shift || m.control || m.platform || desk.ui.has_modal() {
        return;
    }
    let Some(chat) = desk.chat() else { return };
    if chat.input.read(cx).is_composing() {
        return;
    }
    match ev.keystroke.key.as_str() {
        "enter" if chat.history.started.is_some() => desk.submit_draft(true, w, cx),
        "up" if !chat.drafts.returned.is_empty() => take_back(desk, 0, w, cx),
        _ => return,
    }
    w.prevent_default();
    cx.stop_propagation();
}

fn take_back(desk: &mut Goldesk, index: usize, w: &mut Window, cx: &mut Context<Goldesk>) {
    if desk.workspace.loading {
        return;
    }
    desk.ui.dismiss_menu();
    if let Some(chat) = desk.active_chat_mut() {
        chat.restore_draft(index, w, cx);
        cx.notify();
    }
}

fn send_now(
    chat: &Chat,
    item: &QueuedMessage,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> impl IntoElement + use<> {
    let session = chat.handle.id().to_owned();
    let turn = chat.activity.turn;
    let item = item.clone();
    hit(item.request)
        .role(Role::Button)
        .aria_label("立即发送")
        .size(px(26.))
        .rounded_full()
        .p_0()
        .justify_center()
        .bg(p.accent.opacity(0.09))
        .text_color(p.accent)
        .hover(move |el| el.bg(p.accent.opacity(0.18)))
        .child(icon("arrow-up", 16.))
        .tooltip(|w, cx| Tooltip::new("立即发送").build(w, cx))
        .on_click(cx.listener(move |desk, ev: &ClickEvent, _, cx| {
            // 受理后下一条可能移到原按钮的位置。双击的第二下不能发送它。
            let Some(chat) = desk.chat() else { return };
            if ev.click_count() > 1
                || chat.handle.id() != session
                || chat.activity.turn != turn
                || chat.history.started.is_none()
                || desk.workspace.loading
                || desk.ui.has_modal()
                || chat.stale
            {
                return;
            }
            if chat.updating() || desk.git_writing(chat.handle.cwd()) {
                desk.ui.notice = Some("当前操作尚未结束，请稍后再试。".into());
            } else if let Err(error) = chat.handle.send_queued_now(&item) {
                desk.ui.notice = Some(match error {
                    SessionError::Busy => "正在处理其他消息，请稍后再试。".into(),
                    _ => error.to_string(),
                });
            }
            cx.notify();
        }))
        .test_support()
}

pub(super) fn panel(
    desk: &Goldesk,
    queued: &[QueuedMessage],
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Option<Stateful<Div>> {
    let chat = desk.chat()?;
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
    for (i, item) in queued.iter().enumerate() {
        let line = message_row(&item.text).id(("queued", i));
        let status = row().flex_shrink_0().gap_2().text_color(p.muted);
        let status = if item.sending {
            status.child("发送中").child(
                hit(item.id)
                    .size(px(26.))
                    .p_0()
                    .cursor_default()
                    .justify_center()
                    .child(icon("clock", 15.)),
            )
        } else {
            status
                .child(format!("排队中 · {}", i + 1))
                .child(send_now(chat, item, p, cx))
        };
        panel = panel.child(line.child(status).test_support());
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
                                take_back(this, i, w, cx);
                            }
                        }))
                        .test_support(),
                ),
        );
    }
    Some(panel)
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
