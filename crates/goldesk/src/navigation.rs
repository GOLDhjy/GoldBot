//! 会话导航、挂载与全局快捷键分发。
//! 侧栏渲染、外部同步与异步加载编排分别拆至 `navigation/{sidebar,sync,loader}.rs`，
//! 纯状态机编排收敛至 `workspace.rs`。
mod loader;
mod sidebar;
pub(crate) mod sync;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use goldbot_core::SessionHandle;
use gpui_kit::{component::TitleBar, *};

use crate::{Goldesk, overlay, preferences::Project, settings::Page, style::*};

pub(crate) enum Target {
    Conversation(Option<String>),
    Resume(crate::restore::Target),
    Memory(goldbot_core::MemorySource),
    Reload(SessionHandle),
    Sync(SessionHandle),
    Project(Project),
}

pub(crate) fn elapsed(date: &str) -> String {
    let Ok(t) = DateTime::parse_from_rfc3339(date) else {
        return String::new();
    };
    let minutes = Utc::now().signed_duration_since(t).num_minutes();
    match minutes {
        ..=0 => "刚刚".into(),
        1..=59 => format!("{minutes}分"),
        60..=1439 => format!("{}时", minutes / 60),
        1440..=10079 => format!("{}天", minutes / 1440),
        _ => t.format("%m/%d").to_string(),
    }
}

impl Goldesk {
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.workspace.begin_refresh() {
            return;
        }
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let result = engine.list_conversations().await;
            let _ = this.update(cx, |desk, cx| {
                if desk.workspace.finish_refresh() {
                    desk.refresh(cx);
                    return;
                }
                match result {
                    Ok(sessions) => {
                        // 其他窗口可能已归档或删除会话。保留本地草稿，旧句柄须重新加载。
                        let disappeared =
                            desk.workspace.apply_sessions(engine.data_dir(), sessions);
                        let mut staled = false;
                        for id in disappeared {
                            if let Some(chat) = desk.chats.get_mut(&id)
                                && !chat.busy()
                            {
                                chat.stale = true;
                                staled = true;
                            }
                        }
                        if staled {
                            desk.dismiss_expired(cx);
                        }
                    }
                    Err(e) => desk.ui.notice = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn new_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat() {
            let root = self
                .workspace
                .prefs
                .project_root(chat.handle.cwd())
                .to_owned();
            self.open(root, None, window, cx);
        } else {
            self.pick_project(window, cx)
        }
    }

    pub(crate) fn select(
        &mut self,
        id: String,
        record: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        let cwd = chat.handle.cwd().to_owned();
        chat.focus_composer(window, cx);
        if let Some(previous) = self.active_chat_mut() {
            previous.dismiss_find();
            previous.history.memory_highlight = None;
        }
        self.automations.visible = false;
        let previous = self.active.take();
        if let Some(key) = &previous {
            self.flush_page(key, cx);
        }
        self.workspace.record_selection(&cwd, previous, &id, record);
        self.active = Some(id);
        self.remember_selection();
        self.ui.clear_for_chat_switch();
        self.sync_activity(window, cx);
        cx.notify();
    }

    fn travel(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        if self.showing_plugins() {
            self.hide_settings(window, cx);
            return;
        }
        if self.ui.activity {
            self.hide_activity(window, cx);
            return;
        }
        let current = self.active.clone();
        let chats = &self.chats;
        if let Some(id) = self
            .workspace
            .pop_travel(forward, current.as_deref(), |id| chats.contains_key(id))
        {
            self.select(id, false, window, cx);
        }
    }

    pub fn open(
        &mut self,
        path: PathBuf,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.showing_plugins() {
            self.hide_settings(window, cx);
        }
        if self.workspace.loading || self.ui.settings.is_some() {
            return;
        }
        if let Some(key) = &id
            && self.chats.contains_key(key)
        {
            self.select(key.clone(), true, window, cx);
            return;
        }
        self.load_chat(path, Target::Conversation(id), window, cx);
    }

    pub(crate) fn resume_chat(
        &mut self,
        target: crate::restore::Target,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.workspace.loading {
            self.load_chat(target.cwd.clone(), Target::Resume(target), w, cx);
        }
    }

    pub(crate) fn open_memory_source(
        &mut self,
        path: PathBuf,
        source: goldbot_core::MemorySource,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.loading || self.chat().is_none_or(|chat| chat.handle.cwd() != path) {
            return;
        }
        if let Some(chat) = self.chats.get(&source.session_id) {
            if chat.handle.cwd() != path || chat.history.memory_line(&source).is_none() {
                self.ui.notice = Some("当前会话中的来源不可用，请刷新后重试".into());
                self.hide_settings(w, cx);
                return;
            }
            self.hide_settings(w, cx);
            self.select(source.session_id.clone(), true, w, cx);
            self.reveal_memory_source(&source, cx);
        } else {
            self.hide_settings(w, cx);
            self.load_chat(path, Target::Memory(source), w, cx);
        }
    }

    fn reveal_memory_source(
        &mut self,
        source: &goldbot_core::MemorySource,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self
            .active_chat_mut()
            .filter(|c| c.handle.id() == source.session_id)
        else {
            return;
        };
        if let Some(i) = chat.history.memory_line(source)
            && let Some(row) = chat.history.row_for_line(i)
        {
            chat.history.memory_highlight = Some(i);
            chat.scroll.set_follow_mode(FollowMode::Normal);
            chat.scroll.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        } else {
            chat.history.notice = Some("来源消息不可用，已停止定位".into());
        }
        cx.notify();
    }

    pub(crate) fn open_project(
        &mut self,
        path: PathBuf,
        project: Project,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_chat(path, Target::Project(project), w, cx);
    }

    fn remember_project(&mut self, path: &Path, project: Option<Project>) {
        if project.is_some() {
            self.ui.overlay = None;
        }
        self.workspace.remember_project(path, project);
    }

    pub fn reload_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let Some(chat) = self.chat() else { return };
        if chat.busy()
            || chat.history.started.is_some()
            || chat.attaching
            || !chat.has_conversation()
        {
            return;
        }
        let handle = chat.handle.clone();
        self.ui.menu = None;
        self.load_chat(handle.cwd().to_owned(), Target::Reload(handle), window, cx);
    }

    pub(crate) fn load_chat(
        &mut self,
        path: PathBuf,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        loader::load_chat(self, path, target, window, cx);
    }

    /// 工作树首发也必须先挂接事件接收器，再向新句柄提交消息。
    pub(crate) fn mount_chat(
        &mut self,
        opened: goldbot_core::OpenedSession,
        history: crate::timeline::Timeline,
        project: Option<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        loader::mount_chat(self, opened, history, project, window, cx)
    }

    fn toggle_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.toggle_sidebar();
        self.sync_activity(window, cx);
        cx.notify();
    }

    pub(crate) fn search_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ui.searching = !self.ui.searching;
        if self.ui.searching {
            self.workspace.prefs.hide_sidebar = false;
            self.ui.search.update(cx, |s, cx| s.focus(window, cx));
            self.refresh(cx);
        }
        cx.notify();
    }

    pub fn focus_content(&self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat()
            && !self.ui.activity
            && !self.automations.visible
            && !chat.show_review
        {
            chat.focus_composer(w, cx);
        } else {
            w.focus(&self.ui.focus, cx);
        }
    }

    pub fn key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.permissions.prompt.is_some() {
            if ev.keystroke.key == "escape" {
                self.answer_permission(false, w, cx);
            }
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.ui.image_preview.is_some() {
            if ev.keystroke.key == "escape" {
                crate::image_preview::close(self, w, cx);
            }
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if overlay::handle_key(self, ev, w, cx) {
            return;
        }
        let m = ev.keystroke.modifiers;
        if m.alt
            && !ev.is_held
            && !ev.prefer_character_input
            && !m.shift
            && !m.control
            && !m.platform
            && ev.keystroke.key == "r"
            && self.recovery_key(w, cx)
        {
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.ui.settings.is_some() {
            if ev.keystroke.key == "escape" {
                if self
                    .ui
                    .settings
                    .as_mut()
                    .is_some_and(|s| s.cancel_confirmation())
                {
                    self.follow_notification(w, cx);
                    cx.notify();
                } else if !crate::settings::servers::cancel_view(self, w, cx)
                    && !self.cancel_skill_view(w, cx)
                {
                    self.hide_settings(w, cx);
                }
                cx.stop_propagation();
            }
            if !self.showing_plugins()
                || !(m.control || m.platform)
                || !matches!(ev.keystroke.key.as_str(), "n" | "b" | "o" | "k" | ",")
            {
                return;
            }
        }
        if self.ui.activity && ev.keystroke.key == "escape" {
            self.hide_activity(w, cx);
            cx.stop_propagation();
            return;
        }
        if self.automations.visible && ev.keystroke.key == "escape" {
            self.automations.visible = false;
            self.focus_content(w, cx);
            self.sync_activity(w, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if m.control || m.platform {
            match ev.keystroke.key.as_str() {
                "," => self.show_settings(Page::General, w, cx),
                "n" => self.new_thread(w, cx),
                "o" => self.pick_project(w, cx),
                "b" => self.toggle_rail(w, cx),
                "j" if !self.ui.activity && !self.automations.visible => self.toggle_review(w, cx),
                "`" if !self.ui.activity && !self.automations.visible => {
                    self.toggle_terminal(w, cx)
                }
                "k" => self.search_threads(w, cx),
                "f" if !m.alt && !m.shift && self.can_find(w, cx) => self.open_find(w, cx),
                _ => return,
            }
            cx.stop_propagation();
        } else if ev.keystroke.key == "escape" {
            if self.close_git_menu(cx) {
                cx.stop_propagation();
            } else if self.ui.menu.take().is_some() {
                self.ui.suggestions = Default::default();
                cx.notify();
            } else if self.ui.searching {
                self.search_threads(w, cx);
            } else if self.chat().is_some_and(|chat| chat.find.is_some()) {
                self.close_find(w, cx);
            } else {
                self.stop_sending(cx);
            }
        }
    }

    pub fn title_bar(&self, p: Palette, cx: &mut Context<Self>) -> TitleBar {
        sidebar::title_bar(self, p, cx)
    }

    pub fn rail(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        sidebar::rail(self, p, cx)
    }
}
