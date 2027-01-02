//! 跨端外部会话自动同步协调器与文件监听任务。

use std::collections::HashSet;

use goldbot_core::{CoreEngine, SessionError};
use gpui_kit::*;

use super::Target;
use crate::{Chat, Goldesk};

/// 管理共享会话目录的文件监听生命周期与待同步会话集合。
#[derive(Default)]
pub(crate) struct ConversationSync {
    pending: HashSet<String>,
    _watch: Option<Task<()>>,
}

impl ConversationSync {
    pub(crate) fn attach_watcher(&mut self, task: Task<()>) {
        self._watch = Some(task);
    }

    pub(crate) fn mark_pending(&mut self, id: String) {
        self.pending.insert(id);
    }

    pub(crate) fn extend_pending(&mut self, ids: impl IntoIterator<Item = String>) {
        self.pending.extend(ids);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub(crate) fn take_pending(&mut self) -> HashSet<String> {
        std::mem::take(&mut self.pending)
    }
}

fn can_sync_chat(chat: &Chat, cx: &App) -> bool {
    !chat.busy()
        && !chat.attaching
        && chat.planned_tree.is_none()
        && chat.find.is_none()
        && chat.custom_answer().is_none_or(|input| {
            let answer = input.read(cx);
            answer.value().is_empty() && !answer.is_composing()
        })
        && chat.history.started.is_none()
        && !chat.history.needs_attention()
}

fn sync_blocked(desk: &Goldesk) -> bool {
    desk.restarting() || desk.workspace.loading || desk.ui.has_modal() || desk.ui.settings.is_some()
}

pub(crate) fn start_watch(
    engine: CoreEngine,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) -> Task<()> {
    // 本地操作或弹窗结束后继续处理积压的通知，空闲时无需定时器。
    cx.observe_in(&cx.entity(), window, |desk, _, w, cx| {
        sync_pending(desk, w, cx)
    })
    .detach();
    cx.spawn(async move |this, cx| {
        let Ok(mut watcher) = engine.watch_conversations().await else {
            let _ = this.update(cx, |desk, cx| {
                desk.ui.notice = Some("无法监听会话变化，可在会话菜单中手动重新加载。".into());
                cx.notify();
            });
            return;
        };
        while let Some(ids) = watcher.recv().await {
            if this
                .update(cx, |desk, cx| {
                    if ids.is_empty() || ids.iter().any(|id| !desk.chats.contains_key(id)) {
                        desk.refresh(cx);
                    }
                    if ids.is_empty() {
                        desk.workspace
                            .sync
                            .extend_pending(desk.chats.keys().cloned());
                    } else {
                        desk.workspace.sync.extend_pending(ids);
                    }
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        }
    })
}

fn sync_pending(desk: &mut Goldesk, window: &mut Window, cx: &mut Context<Goldesk>) {
    if desk.workspace.sync.is_empty() || sync_blocked(desk) {
        return;
    }
    for id in desk.workspace.sync.take_pending() {
        let Some(chat) = desk.chats.get(&id) else {
            continue;
        };
        if !can_sync_chat(chat, cx) {
            desk.workspace.sync.mark_pending(id);
            continue;
        }
        let handle = chat.handle.clone();
        cx.spawn_in(window, async move |this, cx| {
            let changed = handle.has_external_changes().await;
            if matches!(changed, Ok(false)) {
                return;
            }
            let _ = this.update_in(cx, |desk, w, cx| {
                let Some(chat) = desk.chats.get(&id) else {
                    return;
                };
                if !chat.handle.same_handle(&handle) {
                    return;
                }
                if sync_blocked(desk) || !can_sync_chat(chat, cx) {
                    desk.workspace.sync.mark_pending(id);
                    return;
                }
                match changed {
                    Ok(true) => {
                        desk.load_chat(handle.cwd().to_owned(), Target::Sync(handle), w, cx)
                    }
                    Err(SessionError::NotFound) => desk.refresh(cx),
                    Err(error) => {
                        desk.chats.get_mut(&id).unwrap().report(error);
                        cx.notify();
                    }
                    Ok(false) => {}
                }
            });
        })
        .detach();
    }
}
