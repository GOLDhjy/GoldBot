//! Windows Toast 仅在完成时允许展示回复预览。随机标签与会话、请求和窗口的映射只保留在原进程。
mod preview;

use std::collections::HashMap;

use gpui_kit::*;
use serde::{Deserialize, Serialize};

use crate::{Chat, Goldesk, activity::Signal};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Preferences {
    pub enabled: bool,
    pub approvals: bool,
    pub questions: bool,
    pub completed: bool,
    pub preview: bool,
    pub failed: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: true,
            approvals: true,
            questions: true,
            completed: true,
            preview: true,
            failed: true,
        }
    }
}

impl Preferences {
    fn allows(&self, signal: Signal) -> bool {
        self.enabled
            && match signal {
                Signal::Approval(_) | Signal::Consent(_) => self.approvals,
                Signal::Question(_) | Signal::Waiting => self.questions,
                Signal::Completed => self.completed,
                Signal::Failed => self.failed,
            }
    }
}

struct Target {
    key: String,
    turn: uuid::Uuid,
    signal: Signal,
    previewed: bool,
}

impl Target {
    fn valid(&self, chats: &HashMap<String, Chat>, prefs: &Preferences) -> bool {
        prefs.allows(self.signal)
            && (!self.previewed || prefs.preview)
            && chats.get(&self.key).is_some_and(|c| {
                (matches!(self.signal, Signal::Consent(_)) || c.activity.turn == self.turn)
                    && c.current_signal(self.signal)
            })
    }
}

#[derive(Default)]
pub(crate) struct Notifications {
    routes: HashMap<SharedString, Target>,
    pending: Option<Target>,
}

impl Notifications {
    #[cfg(all(windows, test))]
    pub(crate) fn test_tag(&self, id: &str) -> Option<SharedString> {
        self.routes
            .iter()
            .find(|(_, target)| target.key == id)
            .map(|(tag, _)| tag.clone())
    }

    pub fn show(
        &mut self,
        chat: &Chat,
        signal: Signal,
        final_reply: Option<&str>,
        foreground: bool,
        prefs: &Preferences,
        cx: &App,
    ) {
        if !cfg!(any(windows, test))
            || foreground
            || !prefs.allows(signal)
            || !chat.current_signal(signal)
        {
            return;
        }
        let preview = final_reply
            .filter(|_| signal == Signal::Completed && prefs.preview)
            .and_then(preview::text);
        let (title, body) = match signal {
            Signal::Completed => match preview.as_deref() {
                Some(reply) => ("任务已完成", reply),
                None => ("Goldesk", "任务已完成"),
            },
            Signal::Approval(_) | Signal::Consent(_) => ("Goldesk", "有一项权限请求等待审批"),
            Signal::Question(_) | Signal::Waiting => ("Goldesk", "有一个问题等待回答"),
            Signal::Failed => ("Goldesk", "任务未能完成"),
        };
        let tag = SharedString::from(uuid::Uuid::new_v4().to_string());
        self.routes.insert(
            tag.clone(),
            Target {
                key: chat.handle.id().to_owned(),
                turn: chat.activity.turn,
                signal,
                previewed: preview.is_some(),
            },
        );
        cx.show_system_notification(SystemNotification {
            tag,
            title: title.into(),
            body: body.to_owned().into(),
            actions: Vec::new(),
        });
    }
}

impl Goldesk {
    pub(crate) fn listen_for_notifications(&self, w: &Window, cx: &mut Context<Self>) {
        if !cfg!(any(windows, test)) {
            return;
        }
        let window = w.window_handle();
        let view = cx.weak_entity();
        cx.on_system_notification_response(move |response, cx| {
            if response.action_id.is_some() {
                return;
            }
            let _ = window.update(cx, |_, w, cx| {
                let _ = view.update(cx, |desk, cx| {
                    desk.activate_notification(&response.tag, w, cx);
                });
            });
        });
        cx.on_app_quit(|desk, cx| {
            let dismissals = desk
                .ui
                .notifications
                .routes
                .drain()
                .map(|(tag, _)| cx.dismiss_system_notification(&tag))
                .collect::<Vec<_>>();
            async move {
                for task in dismissals {
                    task.await;
                }
            }
        })
        .detach();
    }

    pub(crate) fn activate_notification(
        &mut self,
        tag: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.ui.notifications.routes.remove(tag) else {
            return;
        };
        cx.dismiss_system_notification(tag).detach();
        if !target.valid(&self.chats, &self.workspace.prefs.notifications) {
            return;
        }
        self.ui.notifications.pending = Some(target);
        w.activate_window();
        self.follow_notification(w, cx);
        cx.notify();
    }

    pub(crate) fn dismiss_expired(&mut self, cx: &App) {
        self.ui.notifications.routes.retain(|tag, target| {
            let valid = target.valid(&self.chats, &self.workspace.prefs.notifications);
            if !valid {
                cx.dismiss_system_notification(tag).detach();
            }
            valid
        });
    }

    pub(crate) fn follow_notification(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        // 切换/保存尚未完成时等到下一次界面更新，不能丢掉项目编辑草稿。
        if self.ui.notifications.pending.is_none()
            || self.workspace.loading
            || self
                .ui
                .settings
                .as_ref()
                .is_some_and(|s| s.blocks_navigation(cx))
            || self.editing_skill()
            || self.ui.overlay.is_some()
        {
            return;
        }
        let Some(target) = self.ui.notifications.pending.take() else {
            return;
        };
        if !target.valid(&self.chats, &self.workspace.prefs.notifications) {
            return;
        }
        self.ui.settings = None;
        self.open_activity_chat(&target.key, w, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::Signal;

    #[test]
    fn old_settings_default_on_and_notification_categories_round_trip() {
        let mut prefs: crate::preferences::Preferences = serde_json::from_str("{}").unwrap();
        let signals = [
            Signal::Approval(goldbot_core::ApprovalId(uuid::Uuid::new_v4())),
            Signal::Question(goldbot_core::QuestionId(uuid::Uuid::new_v4())),
            Signal::Completed,
            Signal::Failed,
        ];
        assert!(signals.iter().all(|s| prefs.notifications.allows(*s)));
        assert!(prefs.notifications.preview);
        let legacy: crate::preferences::Preferences =
            serde_json::from_str(r#"{"notifications":{"completed":false}}"#).unwrap();
        assert!(legacy.notifications.preview);
        assert!(!legacy.notifications.allows(Signal::Completed));
        prefs.notifications.preview = false;
        prefs.notifications.approvals = false;
        prefs.notifications.failed = false;
        let mut saved: crate::preferences::Preferences =
            serde_json::from_value(serde_json::to_value(prefs).unwrap()).unwrap();
        assert_eq!(
            signals.map(|s| saved.notifications.allows(s)),
            [false, true, true, false]
        );
        assert!(!saved.notifications.preview);
        saved.notifications.enabled = false;
        assert!(signals.iter().all(|s| !saved.notifications.allows(*s)));
    }
}
