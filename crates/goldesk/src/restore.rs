//! 仅限 Goldesk 的工作现场。核心句柄、附件、执行状态和队列都不参与序列化。
mod position;
mod store;

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use gpui_kit::*;
use serde::{Deserialize, Serialize};

use self::{position::Anchor, store::Writer};
use crate::{Chat, Goldesk, Launch, timeline::Timeline};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    pub cwd: PathBuf,
    pub id: String,
    pub fresh: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Page {
    text: String,
    anchor: Option<Anchor>,
}

pub(crate) struct Restore {
    writer: Writer,
    pub drafts: Vec<Target>,
    pub generation: u64,
    cleared: bool,
}

impl Restore {
    pub fn new(base: &Path) -> Self {
        Self {
            writer: Writer::new(base.join("goldesk-restore")),
            drafts: Vec::new(),
            generation: 0,
            cleared: false,
        }
    }

    pub fn remove(&mut self, matches: impl Fn(&Target) -> bool + Send + 'static) {
        self.drafts.retain(|key| !matches(key));
        self.writer.write(move |store| store.remove(matches));
    }

    pub fn reader(&self) -> Reader {
        Reader {
            generation: self.generation,
            writer: self.writer.clone(),
        }
    }
}

pub(crate) struct Reader {
    generation: u64,
    writer: Writer,
}

pub(crate) struct Loaded {
    generation: u64,
    key: Target,
    text: String,
    offset: Option<ListOffset>,
}

impl Reader {
    pub async fn load(self, key: Target, history: &Timeline) -> Loaded {
        let lookup = key.clone();
        let page = self
            .writer
            .request(move |store| store.read(&lookup))
            .recv()
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        Loaded {
            generation: self.generation,
            key,
            text: page.text,
            offset: page.anchor.and_then(|anchor| anchor.locate(history)),
        }
    }
}

// 旧草稿首次打开时，核心生成新的临时会话 ID。在首次提交前仍沿用原草稿键。
#[derive(Default)]
pub(crate) struct Slot {
    key: Option<Target>,
    pending: Option<Task<()>>,
    include_text: bool,
    text: gpui_kit::base::input::Rope,
    observed: Rc<Cell<Option<ListOffset>>>,
}

impl Chat {
    pub(crate) fn target(&self) -> Target {
        self.slot.key.clone().unwrap_or_else(|| Target {
            cwd: self.handle.cwd().to_owned(),
            id: self.handle.id().to_owned(),
            fresh: !self.has_conversation(),
        })
    }

    fn install_page(&mut self, page: Loaded, w: &mut Window, cx: &mut App) {
        self.slot.key = Some(page.key);
        if let Some(top) = page.offset {
            self.scroll.set_follow_mode(FollowMode::Normal);
            self.scroll.scroll_to(top);
            self.slot.observed.set(Some(top));
        }
        if !page.text.is_empty() {
            self.slot.include_text = true;
            self.input.update(cx, |input, cx| {
                let end = page.text.len();
                input.set_value(page.text, w, cx);
                input.set_selected_range(end..end, cx);
            });
            self.slot.text = self.input.read(cx).text().clone();
        }
    }

    fn changed_text(&mut self, cx: &App) -> bool {
        let input = self.input.read(cx);
        if input.is_composing() || input.text() == &self.slot.text {
            return false;
        }
        self.slot.text = input.text().clone();
        self.slot.include_text = true;
        true
    }

    fn save_page(&mut self, writer: &Writer) {
        self.slot.pending = None;
        let old = self.target();
        let mut key = old.clone();
        if old.fresh && self.history.started.is_none() && self.has_conversation() {
            key.fresh = false;
            key.id = self.handle.id().to_owned();
        }
        self.slot.key = Some(key.clone());
        let text = self.slot.include_text.then(|| self.slot.text.clone());
        let anchor = (!key.fresh)
            .then(|| Anchor::capture(&self.history, &self.scroll))
            .flatten();
        writer.write(move |store| {
            store.save(
                old,
                key,
                Page {
                    text: text.map(|s| s.to_string()).unwrap_or_default(),
                    anchor,
                },
            )
        });
    }

    // 列表预绘后再观察实际位置，同时覆盖滚轮、拖动、查找和跳至末尾。
    pub(crate) fn observe_position(
        &self,
        generation: u64,
        cx: &Context<Goldesk>,
    ) -> impl Fn(&ListState, &mut Window, &mut App) + use<> {
        let previous = self.slot.observed.clone();
        let view = cx.weak_entity();
        let id = self.handle.id().to_owned();
        move |list, window, cx| {
            let top = (!list.is_following_tail()).then(|| list.logical_scroll_top());
            if previous.replace(top) != top {
                let view = view.clone();
                let id = id.clone();
                window.defer(cx, move |_, cx| {
                    let _ = view.update(cx, |desk, cx| {
                        if generation == desk.restore.generation {
                            desk.page_changed(&id, false, cx);
                        }
                    });
                });
            }
        }
    }
}

impl Goldesk {
    pub(crate) fn start_workspace(
        &mut self,
        launch: Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.prefs.disable_restore {
            if let Some(path) = launch.project {
                self.open(path, launch.session, window, cx);
            }
            return;
        }
        let initial = self.restore.writer.request(|store| store.start());
        let generation = self.restore.generation;
        self.workspace.loading = true;
        cx.spawn_in(window, async move |this, cx| {
            let (last, drafts) = initial.recv().await.unwrap_or_default();
            let _ = this.update_in(cx, |desk, w, cx| {
                desk.workspace.loading = false;
                let prefs = &desk.workspace.prefs;
                let known = |key: &Target| {
                    generation == desk.restore.generation
                        && key.cwd.is_absolute()
                        && prefs
                            .visible_project_root(&key.cwd)
                            .is_some_and(|root| prefs.project_order.iter().any(|p| p == root))
                };
                desk.restore.drafts = drafts.into_iter().filter(&known).collect();
                if let Some(path) = launch.project {
                    desk.open(path, launch.session, w, cx);
                } else if let Some(target) = last.filter(known) {
                    desk.resume_chat(target, w, cx);
                } else if !prefs.disable_restore
                    && let Some(path) = prefs.projects.first()
                {
                    desk.open(path.clone(), None, w, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn restore_page(&mut self, id: &str, page: Loaded, w: &mut Window, cx: &mut App) {
        if self.restore.generation == page.generation
            && !self.workspace.prefs.disable_restore
            && let Some(chat) = self.chats.get_mut(id)
        {
            self.restore.drafts.retain(|d| *d != page.key);
            chat.install_page(page, w, cx);
        }
    }

    pub(crate) fn remember_selection(&mut self) {
        if self.workspace.prefs.disable_restore {
            return;
        }
        self.restore.cleared = false;
        let target = self
            .active
            .as_ref()
            .and_then(|id| self.chats.get_mut(id))
            .map(|chat| {
                let key = chat.target();
                chat.slot.key = Some(key.clone());
                key
            });
        self.restore.writer.write(move |store| store.select(target));
    }

    pub(crate) fn page_changed(&mut self, id: &str, edited: bool, cx: &mut Context<Self>) {
        if self.workspace.prefs.disable_restore {
            return;
        }
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        if edited {
            if !chat.changed_text(cx) {
                return;
            }
            if self.restore.cleared && self.active.as_deref() == Some(id) {
                self.restore.cleared = false;
                let key = chat.target();
                self.restore
                    .writer
                    .write(move |store| store.select(Some(key)));
            }
            if chat.slot.text.len() == 0 {
                chat.save_page(&self.restore.writer);
                return;
            }
        }
        let id = id.to_owned();
        chat.slot.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |desk, _| {
                if let Some(chat) = desk.chats.get_mut(&id)
                    && chat.slot.pending.is_some()
                {
                    chat.save_page(&desk.restore.writer);
                }
            });
        }));
    }

    pub(crate) fn committed_page(&mut self, id: &str, cx: &App) {
        if !self.workspace.prefs.disable_restore
            && let Some(chat) = self.chats.get_mut(id)
            && chat.slot.key.as_ref().is_some_and(|k| k.fresh)
            && chat.history.started.is_none()
            && chat.has_conversation()
        {
            chat.changed_text(cx);
            chat.save_page(&self.restore.writer);
        }
    }

    pub(crate) fn flush_page(&mut self, id: &str, cx: &App) {
        if !self.workspace.prefs.disable_restore
            && let Some(chat) = self.chats.get_mut(id)
            && (chat.changed_text(cx) || chat.slot.pending.is_some())
        {
            chat.save_page(&self.restore.writer);
        }
    }

    pub(crate) fn flush_pages(&mut self, cx: &App) -> async_channel::Receiver<()> {
        for chat in self.chats.values_mut() {
            if !self.workspace.prefs.disable_restore
                && (chat.changed_text(cx) || chat.slot.pending.is_some())
            {
                chat.save_page(&self.restore.writer);
            }
        }
        self.restore.writer.request(|_| ())
    }

    pub(crate) fn toggle_restore(&mut self, cx: &mut Context<Self>) {
        self.workspace.prefs.disable_restore = !self.workspace.prefs.disable_restore;
        self.save_preferences();
        if self.workspace.prefs.disable_restore {
            self.clear_restore(cx);
        } else {
            // 关闭期间的输入不属于恢复记录，需再次编辑才保存。
            for chat in self.chats.values_mut() {
                chat.slot.text = chat.input.read(cx).text().clone();
            }
            self.remember_selection();
            cx.notify();
        }
    }

    pub(crate) fn clear_restore(&mut self, cx: &mut Context<Self>) {
        self.restore.generation += 1;
        self.restore.cleared = true;
        self.restore.drafts.clear();
        for chat in self.chats.values_mut() {
            chat.slot.pending = None;
            chat.slot.include_text = false;
            chat.slot.text = chat.input.read(cx).text().clone();
        }
        let done = self.restore.writer.request(|store| store.clear());
        cx.spawn(async move |this, cx| {
            if !matches!(done.recv().await, Ok(Ok(()))) {
                let _ = this.update(cx, |desk, cx| {
                    desk.ui.notice =
                        Some("未能完全清除工作现场，请检查本机数据目录的权限。".into());
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}
