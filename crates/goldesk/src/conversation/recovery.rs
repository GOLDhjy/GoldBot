//! 操作只绑定到原会话最后一次失败。对话历史、草稿和临时恢复许可各自独立。
use gpui_kit::*;
use uuid::Uuid;

use crate::{
    Goldesk,
    composer::Menu,
    style::*,
    timeline::{Line, Recovery, RecoveryAction},
};

impl Goldesk {
    fn current_recovery(&self, cx: &App) -> Option<&Recovery> {
        let chat = self.chat()?;
        let card = chat.history.recovery.as_ref()?;
        let snapshot = chat.handle.snapshot();
        if self.workspace.loading
            || self.ui.has_modal()
            || self.ui.settings.is_some()
            || self.ui.activity
            || self.ui.searching
            || self.automations.visible
            || chat.stale
            || chat.updating()
            || snapshot.running
            || chat.attaching
            || chat.history.started.is_some()
            || chat.history.needs_attention()
            || chat.input.read(cx).is_composing()
        {
            return None;
        }
        if matches!(
            card.action,
            RecoveryAction::Compact | RecoveryAction::Network(_)
        ) && (chat.answer.is_some()
            || snapshot.pending_question.is_some()
            || !snapshot.queued_messages.is_empty()
            || self.git_writing(chat.handle.cwd()))
        {
            return None;
        }
        if let RecoveryAction::Network(Some(token)) = card.action
            && snapshot.model_retry != Some(token)
        {
            return None;
        }
        Some(card)
    }

    pub(super) fn recovery_controls(
        &self,
        id: &str,
        card: &Recovery,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.active.as_deref() != Some(id) || self.current_recovery(cx)?.id != card.id {
            return None;
        }
        let (glyph, label, hint) = match &card.action {
            RecoveryAction::Configure(_) => ("settings", "配置 API Key", None),
            RecoveryAction::SelectModel => ("box", "切换模型", None),
            RecoveryAction::Compact => ("minimize-2", "压缩上下文", None),
            RecoveryAction::Network(Some(token)) => (
                "refresh-cw",
                "重试请求",
                token
                    .text_only()
                    .then_some("已保留执行进度。重试只获取文字答复，不再执行工具。"),
            ),
            RecoveryAction::Network(_) => (
                "arrow-up",
                "取回文本",
                Some("无法安全续跑。已有进度保留在上方，重新发送可能重复操作，请先核对。"),
            ),
        };
        let mut body = col().gap_1().items_start();
        if let Some(hint) = hint {
            body = body.child(div().text_color(p.text).text_size(px(13.)).child(hint));
        }
        if matches!(card.action, RecoveryAction::Network(None)) && card.input.is_none() {
            return Some(body);
        }
        let id = id.to_owned();
        let token = card.id;
        Some(
            body.child(
                control("model-recovery", p)
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .text_size(px(13.))
                    .text_color(p.text)
                    .child(icon(glyph, 14.))
                    .child(label)
                    .child(
                        div()
                            .ml_1()
                            .text_size(px(11.))
                            .text_color(p.muted)
                            .child("Alt+R"),
                    )
                    .on_click(cx.listener(move |desk, ev: &ClickEvent, w, cx| {
                        if ev.click_count() <= 1 {
                            desk.recover(&id, token, w, cx);
                        }
                    }))
                    .test_support(),
            ),
        )
    }

    pub(crate) fn recovery_key(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.active.clone() else {
            return false;
        };
        let Some(token) = self.current_recovery(cx).map(|card| card.id) else {
            return false;
        };
        self.recover(&id, token, w, cx);
        true
    }

    pub(crate) fn recover(
        &mut self,
        id: &str,
        token: Uuid,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active.as_deref() != Some(id) {
            return;
        }
        let Some(card) = self.current_recovery(cx).filter(|item| item.id == token) else {
            return;
        };
        let input = card.input;
        match card.action.clone() {
            RecoveryAction::Configure(provider) => self.setup_model(&provider, w, cx),
            RecoveryAction::SelectModel => {
                self.chats[id]
                    .input
                    .update(cx, |input, cx| input.focus(w, cx));
                self.toggle_menu(Menu::Model, cx);
            }
            RecoveryAction::Compact => {
                self.request_for(id, cx, |handle| async move {
                    let message = match handle.compact_for_recovery().await? {
                        Some((_, n)) => format!("已压缩 {n} 条记录，原消息仍可查看。"),
                        None => "可压缩的历史消息不足，无法压缩。请缩短输入或切换模型。".into(),
                    };
                    Ok(Some(message))
                });
            }
            RecoveryAction::Network(Some(retry)) => {
                // 先消费界面入口，再排异步任务。核心会再次校验单次许可和会话版本。
                self.chats.get_mut(id).unwrap().history.recovery = None;
                self.request_for(id, cx, move |handle| async move {
                    handle.retry_model(retry).await?;
                    Ok(None)
                });
            }
            RecoveryAction::Network(_) => {
                let chat = self.chats.get_mut(id).unwrap();
                let Some(Line::User(text)) = input.and_then(|i| chat.history.lines.get(i)) else {
                    return;
                };
                chat.history.recovery = None;
                if chat.input.read(cx).value().is_empty() && chat.files.is_empty() {
                    chat.recall = None;
                    chat.input.update(cx, |s, cx| {
                        s.set_value(text.clone(), w, cx);
                        s.set_selected_range(text.len()..text.len(), cx);
                        s.focus(w, cx);
                    });
                    chat.history.notice =
                        Some("已取回原文。请核对上方工具结果和附件，编辑确认后再发送。".into());
                } else {
                    chat.drafts.return_messages(vec![text.clone()]);
                    chat.history.notice =
                        Some("原文已放入未发送列表。请核对进度后再发送，避免重复操作。".into());
                }
                cx.notify();
            }
        }
    }
}
