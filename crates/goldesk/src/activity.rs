//! 只消费原会话的实时事件。回放不会制造未读、重发请求或弹出通知。
pub(crate) mod view;

use std::collections::HashSet;

use chrono::{DateTime, Local};
use goldbot_core::{ApprovalId, CoreEvent, McpConsentId, QuestionId, TurnStatus};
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Observation {
    TurnStarted,
    ApprovalRequested(ApprovalId),
    McpConsentRequested(McpConsentId),
    QuestionRequested(QuestionId),
    TurnFinished {
        status: TurnStatus,
        active_question: Option<QuestionId>,
    },
    InteractionCancelled,
    Progress,
}

impl Observation {
    pub(crate) fn from_event(
        event: &CoreEvent,
        was_running: bool,
        active_question: Option<QuestionId>,
    ) -> Option<Self> {
        match event {
            CoreEvent::TurnStarted { .. } => Some(Self::TurnStarted),
            CoreEvent::ApprovalRequested(req) if was_running => {
                Some(Self::ApprovalRequested(req.id))
            }
            CoreEvent::McpConsentRequested(req) => Some(Self::McpConsentRequested(req.id)),
            CoreEvent::QuestionRequested(req) if was_running => {
                Some(Self::QuestionRequested(req.id))
            }
            CoreEvent::TurnFinished { status, .. } if was_running => Some(Self::TurnFinished {
                status: *status,
                active_question,
            }),
            CoreEvent::ApprovalCancelled { .. } | CoreEvent::QuestionCancelled { .. } => {
                Some(Self::InteractionCancelled)
            }
            CoreEvent::ModelStarted
            | CoreEvent::HistoryAppended(goldbot_core::HistoryItem::ToolCall(_))
                if was_running =>
            {
                Some(Self::Progress)
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Activity {
    at: Option<DateTime<Local>>,
    pub unread: bool,
    // 重挂同一会话时也换代，避免旧通知指向新轮次。
    pub turn: uuid::Uuid,
    result: Option<Signal>,
    seen: HashSet<Signal>,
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
        self.unread = false;
        self.seen.retain(|s| matches!(s, Signal::Consent(_)));
    }

    /// 纯观察者：仅更新活动时间戳、未读标记与去重提醒，绝不拦截或改写主时间线事件流。
    pub fn observe(&mut self, event: Observation, alerts: &mut Vec<Signal>) {
        use Signal::*;
        let signal = match event {
            Observation::TurnStarted => {
                self.reset();
                alerts.retain(|s| matches!(s, Consent(_)));
                None
            }
            Observation::ApprovalRequested(id) => Some(Approval(id)),
            Observation::McpConsentRequested(id) => Some(Consent(id)),
            Observation::QuestionRequested(id) => Some(Question(id)),
            Observation::TurnFinished {
                status,
                active_question,
            } => {
                self.result = match status {
                    TurnStatus::Completed => Some(Completed),
                    TurnStatus::Failed | TurnStatus::LimitReached => Some(Failed),
                    // 在线问题转为跨轮待答，保留原通知路由，不能重复提醒。
                    TurnStatus::WaitingForAnswer => Some(active_question.map_or(Waiting, Question)),
                    TurnStatus::Cancelled | TurnStatus::ContextCleared => None,
                };
                self.unread = matches!(self.result, Some(Completed | Failed));
                self.result.filter(|s| !matches!(s, Question(_)))
            }
            Observation::InteractionCancelled | Observation::Progress => None,
        };
        if let Some(signal) = signal {
            if !self.seen.insert(signal) {
                return;
            }
            alerts.push(signal);
        }
        self.touch();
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
            + usize::from(self.has_pending_question())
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
            desk.sync_activity(w, cx);
            cx.notify();
        })
        .detach();
        cx.observe_window_visibility(w, |desk, _, w, cx| {
            desk.sync_activity(w, cx);
            cx.notify();
        })
        .detach();
        cx.observe_window_bounds(w, |desk, w, cx| {
            let had_unread = desk.chat().is_some_and(|c| c.activity.unread);
            desk.sync_activity(w, cx);
            if had_unread && desk.chat().is_some_and(|c| !c.activity.unread) {
                cx.notify();
            }
        })
        .detach();
        self.listen_for_notifications(w, cx);
    }

    /// 在显式事件边界同步前台状态、待路由通知、可见会话未读与过期系统通知。
    /// 严禁在 `Render::render()` 中调用。
    pub(crate) fn sync_activity(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.foreground = foreground(w);
        self.follow_notification(w, cx);
        if self.ui.foreground
            && !self.ui.activity
            && !self.automations.visible
            && self.ui.settings.is_none()
            && self.ui.overlay.is_none()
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
        self.sync_activity(w, cx);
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
        self.sync_activity(w, cx);
    }
}

#[cfg(test)]
mod tests {
    use goldbot_core::{ApprovalId, QuestionId, TurnStatus};

    use super::{Activity, Observation, Signal};

    #[test]
    fn activity_observer_deduplicates_alerts_without_gating_events() {
        let mut activity = Activity::default();
        let mut alerts = Vec::new();
        let approval_id = ApprovalId(uuid::Uuid::new_v4());

        activity.observe(Observation::TurnStarted, &mut alerts);
        activity.observe(Observation::ApprovalRequested(approval_id), &mut alerts);
        activity.observe(Observation::ApprovalRequested(approval_id), &mut alerts);
        assert_eq!(alerts, [Signal::Approval(approval_id)]);

        let question_id = QuestionId(uuid::Uuid::new_v4());
        activity.observe(Observation::QuestionRequested(question_id), &mut alerts);
        activity.observe(
            Observation::TurnFinished {
                status: TurnStatus::WaitingForAnswer,
                active_question: Some(question_id),
            },
            &mut alerts,
        );
        assert_eq!(
            alerts,
            [Signal::Approval(approval_id), Signal::Question(question_id)]
        );
        assert!(!activity.unread);
        assert_eq!(activity.result, Some(Signal::Question(question_id)));
    }
}
