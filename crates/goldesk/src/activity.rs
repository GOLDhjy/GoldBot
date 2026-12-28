//! 只消费原会话的实时事件。回放不会制造未读、重发请求或弹出通知。
mod view;

use std::collections::HashSet;

use chrono::{DateTime, Local};
use goldbot_core::{ApprovalId, CoreEvent, McpConsentId, QuestionId, QuestionRequest, TurnStatus};
use gpui_kit::*;

use crate::{Chat, Goldesk};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Signal {
    Approval(ApprovalId),
    Consent(McpConsentId),
    Question(QuestionId),
    Waiting,
    Completed,
    Failed,
}

#[derive(Default)]
pub(crate) struct Activity {
    at: Option<DateTime<Local>>,
    pub unread: bool,
    // 重挂同一会话时也换代，避免旧通知指向新轮次。
    pub turn: uuid::Uuid,
    result: Option<Signal>,
    seen: HashSet<Signal>,
    pub saved: Option<QuestionRequest>,
}

impl Activity {
    pub fn restored(history: &crate::timeline::Timeline, updated_at: Option<&str>) -> Self {
        Self {
            at: updated_at
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Local)),
            result: history.last_failed().then_some(Signal::Failed),
            ..Default::default()
        }
    }

    pub fn reset(&mut self) {
        self.turn = uuid::Uuid::new_v4();
        self.result = None;
        self.saved = None;
        self.unread = false;
        self.seen.retain(|s| matches!(s, Signal::Consent(_)));
    }

    // 先按请求去重，再交给 Timeline，防止旧事件把已处理的卡片重新插入列表。
    pub fn record(
        &mut self,
        event: &CoreEvent,
        history: &crate::timeline::Timeline,
        alerts: &mut Vec<Signal>,
    ) -> bool {
        use Signal::*;
        let running = history.started.is_some();
        let signal = match event {
            CoreEvent::TurnStarted { .. } => {
                self.reset();
                alerts.retain(|s| matches!(s, Consent(_)));
                None
            }
            CoreEvent::ApprovalRequested(_) | CoreEvent::QuestionRequested(_) if !running => {
                return false;
            }
            CoreEvent::ApprovalRequested(req) => Some(Approval(req.id)),
            CoreEvent::McpConsentRequested(req) => Some(Consent(req.id)),
            CoreEvent::QuestionRequested(req) => Some(Question(req.id)),
            CoreEvent::TurnFinished { status, .. } => {
                if !running {
                    return false;
                }
                self.result = match status {
                    TurnStatus::Completed => Some(Completed),
                    TurnStatus::Failed | TurnStatus::LimitReached => Some(Failed),
                    // 在线问题转为跨轮待答，保留原通知路由，不能重复提醒。
                    TurnStatus::WaitingForAnswer => Some(
                        history
                            .question
                            .as_ref()
                            .map_or(Waiting, |q| Question(q.id)),
                    ),
                    TurnStatus::Cancelled | TurnStatus::ContextCleared => None,
                };
                self.unread = matches!(self.result, Some(Completed | Failed));
                self.result.filter(|s| !matches!(s, Question(_)))
            }
            CoreEvent::ApprovalCancelled { .. } | CoreEvent::QuestionCancelled { .. } => None,
            CoreEvent::ModelStarted
            | CoreEvent::HistoryAppended(goldbot_core::HistoryItem::ToolCall(_))
                if running =>
            {
                None
            }
            _ => return true,
        };
        if let Some(signal) = signal {
            if !self.seen.insert(signal) {
                return false;
            }
            alerts.push(signal);
        }
        self.touch();
        true
    }

    pub fn touch(&mut self) {
        self.at = Some(Local::now());
    }
}

impl Chat {
    pub(crate) fn pending_count(&self) -> usize {
        if self.stale {
            return 0;
        }
        self.history.approvals.len()
            + usize::from(self.history.consent.is_some())
            + usize::from(self.history.question.is_some() || self.activity.saved.is_some())
    }

    pub(crate) fn current_signal(&self, signal: Signal) -> bool {
        use Signal::*;
        if self.stale {
            return false;
        }
        match signal {
            Approval(id) => self.history.approvals.iter().any(|r| r.id == id),
            Consent(id) => self.history.consent.as_ref().is_some_and(|r| r.id == id),
            Question(id) => {
                self.history.question.as_ref().is_some_and(|r| r.id == id)
                    || self.activity.result == Some(signal)
            }
            Waiting => self.activity.result == Some(Waiting),
            Completed | Failed => self.activity.unread && self.activity.result == Some(signal),
        }
    }
}

pub(crate) fn foreground(w: &Window) -> bool {
    w.is_window_active() && w.is_visible()
}

impl Goldesk {
    pub(crate) fn observe_activity(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.foreground = foreground(w);
        cx.observe_window_activation(w, |desk, w, cx| {
            desk.ui.foreground = foreground(w);
            cx.notify();
        })
        .detach();
        cx.observe_window_visibility(w, |desk, _, w, cx| {
            desk.ui.foreground = foreground(w);
            cx.notify();
        })
        .detach();
        self.listen_for_notifications(w, cx);
    }

    pub(crate) fn update_activity(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.foreground = foreground(w);
        self.follow_notification(w, cx);
        if self.ui.foreground
            && !self.ui.activity
            && !self.automations.visible
            && self.ui.settings.is_none()
            && self.ui.project_popup.is_none()
            && self.ui.image_preview.is_none()
            && self.conversation_visible(w)
            && let Some(chat) = self.active_chat_mut()
        {
            chat.activity.unread = false;
        }
        self.dismiss_expired(cx);
    }

    pub(crate) fn conversation_visible(&self, w: &Window) -> bool {
        crate::splitter::work_width(&self.workspace.prefs, w) >= px(890.)
            || self
                .chat()
                .is_none_or(|c| !c.show_review || c.summary.automatic)
    }

    pub(crate) fn show_activity(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.showing_plugins() {
            self.hide_settings(w, cx);
        }
        if self.workspace.loading || self.ui.settings.is_some() {
            return;
        }
        self.ui.dismiss_menu();
        self.ui.searching = false;
        self.automations.visible = false;
        self.ui.activity = true;
        w.focus(&self.ui.focus, cx);
        cx.notify();
    }

    pub(crate) fn hide_activity(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.activity = false;
        self.focus_content(w, cx);
        cx.notify();
    }

    pub(crate) fn open_activity_chat(&mut self, id: &str, w: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading || self.chats.get(id).is_none_or(|c| c.stale) {
            return;
        }
        self.select(id.to_owned(), true, w, cx);
        if !self.conversation_visible(w)
            && let Some(chat) = self.active_chat_mut()
        {
            chat.show_review = false;
        }
    }
}
