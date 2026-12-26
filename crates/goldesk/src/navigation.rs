use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use goldbot_core::{
    OpenSessionRequest, SessionError, SessionHandle, session::workspace, types::AssistMode,
};
use gpui_kit::{
    component::{
        Theme, TitleBar,
        input::{Input, InputEvent, InputState, TextareaState},
    },
    prelude::FluentBuilder,
    *,
};

use crate::{
    Chat, Goldesk,
    preferences::{AutoApproval, Project},
    projects::Popup,
    settings::Page,
    style::*,
};

enum Target {
    Conversation(Option<String>),
    Reload(SessionHandle),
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
        if self.refreshing {
            self.refresh_again = true;
            return;
        }
        self.refreshing = true;
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let result = engine.list_conversations().await;
            let _ = this.update(cx, |desk, cx| {
                desk.refreshing = false;
                if std::mem::take(&mut desk.refresh_again) {
                    desk.refresh(cx);
                    return;
                }
                match result {
                    Ok(mut sessions) => {
                        // 其他窗口可能已归档或删除会话。保留本地草稿，旧句柄须重新加载。
                        let listed: HashSet<_> = sessions.iter().map(|s| s.id.as_str()).collect();
                        for old in &desk.sessions {
                            if !listed.contains(old.id.as_str())
                                && let Some(chat) = desk.chats.get_mut(&old.id)
                                && !chat.busy()
                            {
                                chat.stale = true;
                            }
                        }
                        // 从其他入口发现的工作区只登记一次，置顶或更新会话不应移动项目。
                        if desk.prefs.include_history_projects(
                            engine.data_dir(),
                            sessions.iter().map(|s| s.cwd.as_path()),
                        ) {
                            desk.save_preferences();
                        }
                        sessions.sort_by_key(|item| !desk.prefs.pinned.contains(&item.id));
                        desk.sessions = sessions;
                    }
                    Err(e) => desk.notice = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn new_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat() {
            let root = self.prefs.project_root(chat.handle.cwd()).to_owned();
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
        self.automations.visible = false;
        self.collapsed
            .remove(self.prefs.project_root(chat.handle.cwd()));
        chat.unread = false;
        chat.focus_composer(window, cx);
        if record
            && let Some(previous) = self.active.take()
            && previous != id
        {
            self.back.push(previous);
            self.forward.clear();
        }
        self.active = Some(id);
        self.image_preview = None;
        self.suggestions = Default::default();
        self.notice = None;
        self.searching = false;
        self.menu = None;
        cx.notify();
    }

    fn travel(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        if self.showing_plugins() {
            self.hide_settings(window, cx);
            return;
        }
        let (from, to) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        while let Some(id) = from.pop() {
            if self.chats.contains_key(&id) {
                if let Some(active) = self.active.take() {
                    to.push(active);
                }
                self.select(id, false, window, cx);
                break;
            }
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
        if self.loading || self.settings.is_some() {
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
        if let Some(project) = project {
            self.prefs.project_settings.insert(path.to_owned(), project);
            self.project_popup = None;
        }
        self.prefs.remember(path);
        self.collapsed.remove(self.prefs.project_root(path));
        self.save_preferences();
    }

    pub fn reload_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let Some(chat) = self.chat() else { return };
        if chat.busy() || chat.attaching || chat.history.lines.is_empty() {
            return;
        }
        let handle = chat.handle.clone();
        self.menu = None;
        self.load_chat(handle.cwd().to_owned(), Target::Reload(handle), window, cx);
    }

    fn load_chat(
        &mut self,
        path: PathBuf,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, replace, project) = match target {
            Target::Conversation(id) => (id, None, None),
            Target::Reload(handle) => (Some(handle.id().to_owned()), Some(handle), None),
            Target::Project(project) => (None, None, Some(project)),
        };
        let sources = project
            .as_ref()
            .map(|p| p.additional_directories.as_slice())
            .unwrap_or_else(|| self.prefs.additional_directories(&path));
        if id.is_none()
            && let Some(key) = self.chats.iter().find_map(|(id, c)| {
                (c.handle.cwd() == path
                    && !c.stale
                    && c.planned_tree.is_none()
                    && c.history.lines.is_empty()
                    && c.files.is_empty()
                    && !c.attaching
                    && !c.busy()
                    && c.input.read(cx).value().is_empty()
                    && c.handle.snapshot().additional_directories == sources)
                    .then(|| id.clone())
            })
        {
            if project.is_some() {
                self.remember_project(&path, project);
            }
            self.select(key, true, window, cx);
            return;
        }
        let absolute = match std::path::absolute(path) {
            Ok(path) => path,
            Err(_) => {
                self.notice = Some("项目路径无效".into());
                cx.notify();
                return;
            }
        };
        self.loading = true;
        self.notice = None;
        cx.notify();
        let engine = self
            .engine
            .clone()
            .with_disabled_mcp_servers(self.prefs.disabled_mcp_servers.clone());
        let mcp = self.mcp.clone();
        let home = self.prefs.worktree_projects.get(&absolute).cloned();
        let fixed_root = home.is_some()
            || project.is_some()
            || self.prefs.project_settings.contains_key(&absolute);
        // 修改源文件夹时，表单已确认旧句柄均空闲。新项目打开成功后再回收旧授权。
        let retire = self
            .chats
            .values()
            .filter(|chat| {
                project.as_ref().is_some_and(|config| {
                    chat.handle.cwd() == absolute
                        && chat.handle.snapshot().additional_directories
                            != config.additional_directories
                })
            })
            .map(|chat| chat.handle.clone())
            .collect::<Vec<_>>();
        cx.spawn_in(window, async move |this, cx| {
            // 工作树可能只剩空目录，甚至目录也已删除。先校验，再决定是否创建可执行的会话。
            if let Some(home) = home {
                let path = absolute.clone();
                let expected = home.clone();
                let valid = cx
                    .background_spawn(async move {
                        crate::worktree::inspect(&path, Some(&expected)).is_ok()
                    })
                    .await;
                if !valid {
                    let preview = if let Some(key) = id.as_ref().filter(|_| replace.is_none()) {
                        match engine.read_saved_history(absolute, key.clone()).await {
                            Ok(turns) => {
                                let history = cx
                                    .background_spawn(async move {
                                        crate::timeline::Timeline::replay(turns)
                                    })
                                    .await;
                                Ok(crate::worktree::WorktreeHistory::new(
                                    key.clone(),
                                    history,
                                    home,
                                ))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    } else {
                        Err("工作树不可用，请从左下角返回主项目。".to_owned())
                    };
                    let _ = this.update_in(cx, |desk, w, cx| {
                        desk.loading = false;
                        match preview {
                            Ok(view) => desk.show_project_popup(
                                Popup::WorktreeHistory(Box::new(view)),
                                w,
                                cx,
                            ),
                            Err(e) => desk.notice = Some(e),
                        }
                        cx.notify();
                    });
                    return;
                }
            }
            let mut closed = Vec::new();
            let loaded = async {
                // 命令行相对路径和系统选择器返回的路径需要匹配同一个桌面项目。
                let cwd = cx
                    .background_spawn(async move {
                        let cwd = workspace(&absolute)?;
                        if fixed_root && cwd != absolute {
                            return Err(SessionError::Invalid(
                                "主目录指向已改变，请重新选择项目。",
                            ));
                        }
                        Ok(cwd)
                    })
                    .await?;
                let sources = match &project {
                    Some(project) => project.additional_directories.clone(),
                    None => this
                        .update(cx, |desk, _| {
                            desk.prefs.additional_directories(&cwd).to_vec()
                        })
                        .map_err(|_| SessionError::Invalid("桌面窗口已关闭"))?,
                };
                let mut req =
                    OpenSessionRequest::desktop(&cwd).with_additional_directories(sources.clone());
                req.policy.mcp = mcp;
                if let Some(id) = id.clone() {
                    let base = engine.data_dir().to_owned();
                    let root = cwd.clone();
                    let dirs = sources.clone();
                    // 核心在后台读完最新版本才调用覆盖函数。不能覆盖其他入口后来设置的只读模式。
                    req = req.with_settings_override(Arc::new(move |settings| {
                        if settings.mode == AssistMode::Off
                            && AutoApproval::matches(&base, &id, &root, &dirs)
                        {
                            settings.mode = AssistMode::Yolo;
                        }
                    }));
                }
                if let Some(previous) = &replace {
                    previous.close().await?;
                }
                let opened = match id {
                    Some(key) => engine.open_session(key, req).await?,
                    None => engine.create_session(req).await?,
                };
                // 保存的是用户选中的真实路径，防止重开时将已替换的目录链接授权给其他位置。
                if opened.handle.cwd() != cwd
                    || opened.handle.snapshot().additional_directories != sources
                {
                    let _ = opened.handle.close().await;
                    return Err(SessionError::Invalid(
                        "源文件夹指向已改变，请在「编辑项目」中重新添加。",
                    ));
                }
                let turns = match opened.handle.history().await {
                    Err(e) => {
                        let _ = opened.handle.close().await;
                        return Err(e);
                    }
                    Ok(turns) => turns,
                };
                let history = cx
                    .background_spawn(async move { crate::timeline::Timeline::replay(turns) })
                    .await;
                for old in retire {
                    if let Err(error) = old.close().await {
                        let _ = opened.handle.close().await;
                        return Err(error);
                    }
                    closed.push(old.id().to_owned());
                }
                Ok::<_, goldbot_core::SessionError>((opened, history))
            }
            .await;
            let _ = this.update_in(cx, |desk, window, cx| {
                desk.loading = false;
                for id in closed {
                    desk.forget_chat(&id);
                }
                let (opened, history) = match loaded {
                    Ok(ready) => ready,
                    Err(e) => {
                        if project.is_some()
                            && let Some(Popup::Editor(form)) = &mut desk.project_popup
                        {
                            form.error = Some(format!("项目打开失败，请检查源文件夹。{e}"));
                        } else if let Some(previous) = &replace
                            && let Some(chat) = desk.chats.get_mut(previous.id())
                        {
                            chat.stale = true;
                            chat.history.notice = Some(format!("重新加载失败，草稿已保留。{e}"));
                        } else {
                            desk.notice = Some(e.to_string());
                        }
                        cx.notify();
                        return;
                    }
                };
                let key = desk.mount_chat(opened, history, project, window, cx);
                desk.select(key, true, window, cx);
            });
        })
        .detach();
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
        let desk = self;
        let key = opened.handle.id().to_owned();
        let path = opened.handle.cwd().to_path_buf();
        desk.remember_project(&path, project);
        let input = if let Some(existing) = desk.chats.get(&key) {
            existing.input.clone()
        } else {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(1, 8)
                    .submit_on_enter(!desk.prefs.ctrl_enter)
                    .placeholder("向 Goldesk 提问，输入 @ 添加内容、/ 使用命令、$ 选择技能")
            });
            let input_key = key.clone();
            cx.subscribe_in(&input, window, move |desk, _, ev: &InputEvent, w, cx| {
                if desk.active.as_ref() != Some(&input_key) {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    if desk.menu.is_some_and(crate::composer::Menu::picker) {
                        desk.menu = None;
                    }
                    desk.suggest(cx);
                }
                if let InputEvent::PressEnter {
                    shift: false,
                    secondary,
                } = ev
                    && (!desk.prefs.ctrl_enter || *secondary)
                {
                    if desk.menu.is_some_and(crate::composer::Menu::picker) {
                        desk.picker_key("enter", w, cx);
                    } else if matches!(
                        desk.menu,
                        Some(crate::composer::Menu::Files | crate::composer::Menu::Commands)
                    ) && !secondary
                    {
                        desk.accept_suggestion(None, w, cx);
                    } else {
                        desk.submit(w, cx);
                    }
                }
                cx.notify();
            })
            .detach();
            input
        };
        let rename = cx.new(|cx| InputState::new(window, cx).placeholder("输入新的会话标题"));
        cx.subscribe_in(&rename, window, |desk, _, ev: &InputEvent, _, cx| {
            if matches!(ev, InputEvent::PressEnter { .. })
                && desk.menu == Some(crate::composer::Menu::Rename)
            {
                desk.rename_chat(cx);
            }
        })
        .detach();
        let event_key = key.clone();
        let mut events = opened.events;
        let receiver = cx.spawn_in(window, async move |this, cx| {
            while let Some(first) = events.recv().await {
                let mut batch = vec![first];
                while batch.len() < 128 {
                    let Ok(event) = events.try_recv() else { break };
                    batch.push(event);
                }
                if this
                    .update_in(cx, |desk, w, cx| {
                        desk.receive(&event_key, batch, cx);
                        desk.sync_question(&event_key, w, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // 末尾保留一行运行状态，滚回历史时暂停自动跟随。
        let scroll = ListState::new(history.lines.len() + 1, ListAlignment::Top, px(360.));
        scroll.set_follow_mode(FollowMode::Tail);
        let view = cx.weak_entity();
        let mut following = true;
        scroll.set_scroll_handler(move |event, _, cx| {
            if following != event.is_following_tail {
                following = event.is_following_tail;
                let _ = view.update(cx, |_, cx| cx.notify());
            }
        });
        let mut next = Chat {
            handle: opened.handle,
            input,
            recall: None,
            answer: None,
            rename,
            undo_files: vec![],
            stale: false,
            changing: false,
            review: None,
            show_review: false,
            summary: Default::default(),
            terminal: None,
            show_terminal: false,
            attaching: false,
            files: vec![],
            history,
            trees: None,
            planned_tree: None,
            checking_git: false,
            scroll,
            unread: false,
            progress_tick: None,
            _events: receiver,
        };
        if let Some(old) = desk.chats.remove(&key) {
            // 保留本窗口的编辑框、附件和人工开启的终端。授权和撤销只属于原句柄。
            next.files = old.files;
            next.terminal = old.terminal;
            next.show_terminal = old.show_terminal;
            next.review = old.review;
            next.show_review = old.show_review;
            next.summary = old.summary;
            desk.refresh(cx);
        }
        desk.chats.insert(key.clone(), next);
        desk.query_worktrees(key.clone(), cx);
        key
    }

    fn toggle_rail(&mut self, cx: &mut Context<Self>) {
        self.prefs.hide_sidebar = !self.prefs.hide_sidebar;
        self.save_preferences();
        cx.notify();
    }

    pub(crate) fn search_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.searching = !self.searching;
        if self.searching {
            self.prefs.hide_sidebar = false;
            self.search.update(cx, |s, cx| s.focus(window, cx));
            self.refresh(cx);
        }
        cx.notify();
    }

    pub fn focus_content(&self, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat()
            && !self.automations.visible
            && !chat.show_review
        {
            chat.focus_composer(w, cx);
        } else {
            w.focus(&self.focus, cx);
        }
    }

    pub fn key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.image_preview.is_some() {
            if ev.keystroke.key == "escape" {
                self.close_image_preview(w, cx);
            }
            w.prevent_default();
            cx.stop_propagation();
            return;
        }
        if self.project_popup.is_some() {
            if ev.keystroke.key == "escape" {
                self.dismiss_project_popup(w, cx);
                cx.stop_propagation();
            } else if !matches!(self.project_popup, Some(Popup::Editor(_))) {
                cx.stop_propagation();
            }
            return;
        }
        let m = ev.keystroke.modifiers;
        if self.settings.is_some() {
            if ev.keystroke.key == "escape" {
                if self
                    .settings
                    .as_mut()
                    .is_some_and(|s| s.cancel_confirmation())
                {
                    cx.notify();
                } else if !self.cancel_server_view(w, cx) && !self.cancel_skill_view(w, cx) {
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
        if self.automations.visible && ev.keystroke.key == "escape" {
            self.automations.visible = false;
            self.focus_content(w, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if m.control || m.platform {
            match ev.keystroke.key.as_str() {
                "," => self.show_settings(Page::General, w, cx),
                "n" => self.new_thread(w, cx),
                "o" => self.pick_project(w, cx),
                "b" => self.toggle_rail(cx),
                "j" if !self.automations.visible => self.toggle_review(w, cx),
                "`" if !self.automations.visible => self.toggle_terminal(w, cx),
                "k" => self.search_threads(w, cx),
                _ => return,
            }
            cx.stop_propagation();
        } else if ev.keystroke.key == "escape" {
            if self.close_git_menu(cx) {
                cx.stop_propagation();
            } else if self.menu.take().is_some() {
                self.suggestions = Default::default();
                cx.notify();
            } else if self.searching {
                self.search_threads(w, cx);
            } else {
                self.stop_sending(cx);
            }
        }
    }

    pub fn title_bar(&self, p: Palette, cx: &mut Context<Self>) -> TitleBar {
        let dark = Theme::global(cx).is_dark();
        if self.settings.is_some() && !self.showing_plugins() {
            return TitleBar::new()
                .bg(p.bg)
                .border_color(p.bg)
                .h(px(40.))
                .child(div().pl_3().text_color(p.muted).child("Goldesk"));
        }
        let mut bar = row()
            .flex_1()
            .gap_1()
            .text_color(p.muted)
            .child(
                button("toggle", "panel-left", "切换侧边栏  Ctrl+B", p)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_rail(cx)))
                    .test_support(),
            )
            .child(
                button("back", "arrow-left", "后退", p)
                    .when(self.back.is_empty() && !self.showing_plugins(), |b| {
                        b.opacity(0.35)
                    })
                    .on_click(cx.listener(|this, _, w, cx| this.travel(false, w, cx)))
                    .test_support(),
            )
            .child(
                button("forward", "arrow-right", "前进", p)
                    .when(self.forward.is_empty(), |b| b.opacity(0.35))
                    .on_click(cx.listener(|this, _, w, cx| this.travel(true, w, cx))),
            );
        if self.prefs.hide_sidebar {
            bar = bar.child(
                button("quick-new", "square-pen", "新建对话", p)
                    .on_click(cx.listener(|this, _, w, cx| this.new_thread(w, cx))),
            );
        }
        bar = bar.child(div().flex_1()).child(
            button("theme", if dark { "sun" } else { "moon" }, "切换主题", p)
                .on_click(cx.listener(|this, _, window, cx| this.switch_theme(window, cx)))
                .test_support(),
        );
        TitleBar::new()
            .bg(p.rail)
            .border_color(p.rail)
            .h(px(36.))
            .child(bar)
    }

    fn thread_row(
        &self,
        path: PathBuf,
        id: String,
        title: String,
        when: Option<String>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = !self.showing_plugins()
            && !self.automations.visible
            && self.active.as_ref() == Some(&id);
        let live = self.chats.get(&id);
        let busy = live.is_some_and(Chat::busy);
        let unread = live.is_some_and(|c| c.unread);
        let pending = live.is_some_and(|c| c.history.needs_attention());
        let pinned = self.prefs.pinned.contains(&id);
        let worktree = self.prefs.project_root(&path) != path;
        let actions = when.is_some() && !self.loading;
        let status = row()
            .gap_1()
            .text_size(px(11.))
            .text_color(p.muted)
            .when(pinned, |el| el.child(icon("pin", 12.)))
            .when(busy || unread || pending, |el| {
                el.child(div().size(px(7.)).rounded_full().bg(if pending {
                    p.warn
                } else {
                    p.accent
                }))
            })
            .when(!busy && !unread && !pending, |el| {
                el.child(when.unwrap_or_default())
            })
            .when(actions, |el| el.group_hover("thread", |s| s.invisible()));
        control(SharedString::from(format!("thread-{id}")), p)
            .group("thread")
            .w_full()
            .h(px(34.))
            .pl(px(30.))
            .pr_1()
            .gap_1()
            .when(selected, |el| el.bg(p.selected))
            .when(worktree, |el| {
                el.child(icon("git-branch", 13.).text_color(p.muted))
            })
            .child(div().min_w_0().flex_1().truncate().child(title))
            .child(
                row()
                    .relative()
                    .flex_shrink_0()
                    .justify_end()
                    .h(px(28.))
                    .pr_1()
                    .child(status)
                    .when(actions, |el| {
                        el.w(px(56.)).child(self.thread_actions(&id, pinned, p, cx))
                    }),
            )
            .on_click(
                cx.listener(move |this, _, w, cx| this.open(path.clone(), Some(id.clone()), w, cx)),
            )
    }

    fn thread_actions(&self, id: &str, pinned: bool, p: Palette, cx: &mut Context<Self>) -> Div {
        let pin = id.to_owned();
        let archive = id.to_owned();
        let colors = Palette {
            hover: p.text.opacity(0.09),
            ..p
        };
        let action = |key: &str, name, label| {
            button(
                SharedString::from(format!("{key}-{id}")),
                name,
                label,
                colors,
            )
            .size(px(28.))
            .text_color(p.muted)
        };
        row()
            .absolute()
            .inset_0()
            .invisible()
            .group_hover("thread", |s| s.visible())
            .child(
                action(
                    "pin",
                    if pinned { "pin-off" } else { "pin" },
                    if pinned {
                        "取消置顶"
                    } else {
                        "置顶会话"
                    },
                )
                .when(pinned, |el| el.text_color(p.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.toggle_pin(&pin, cx);
                }))
                .test_support(),
            )
            .child(
                action("archive", "archive", "归档会话")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        cx.stop_propagation();
                        this.prompt_archive(&archive, w, cx);
                    }))
                    .test_support(),
            )
    }

    pub fn rail(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let query = if self.searching {
            self.search.read(cx).value().to_lowercase()
        } else {
            String::new()
        };
        let mut rail = col()
            .h_full()
            .w(px(SIDEBAR_WIDTH))
            .flex_shrink_0()
            .bg(p.rail)
            .pt_1()
            .px(px(10.))
            .gap(px(2.))
            .text_size(px(13.))
            .child(
                row()
                    .h(px(40.))
                    .pl_2()
                    .pr_1()
                    .mb_1()
                    .gap_2()
                    .child(mark(22.))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Goldesk"),
                    )
                    .child(div().flex_1())
                    .child(
                        button("search", "search", "搜索项目和会话  Ctrl+K", p)
                            .text_color(p.muted)
                            .when(self.searching, |el| el.bg(p.selected))
                            .on_click(cx.listener(|this, _, w, cx| this.search_threads(w, cx)))
                            .test_support(),
                    ),
            )
            .child(
                control("new", p)
                    .h(px(34.))
                    .gap_3()
                    .child(icon("square-pen", 17.))
                    .child("新建对话")
                    .on_click(cx.listener(|this, _, w, cx| this.new_thread(w, cx)))
                    .test_support(),
            );
        let (plugins_page, plugins_icon, plugins_label) = crate::settings::PLUGINS_ENTRY;
        rail = rail
            .child(
                control("automations", p)
                    .h(px(34.))
                    .gap_3()
                    .child(icon("clock", 17.))
                    .child("自动化")
                    .when(self.automations.visible, |el| el.bg(p.selected))
                    .when(
                        self.automations.unread || self.automations.running.is_some(),
                        |el| el.child(div().size(px(6.)).rounded_full().bg(p.accent)),
                    )
                    .on_click(cx.listener(|this, _, w, cx| this.show_automations(w, cx)))
                    .test_support(),
            )
            .child(
                control("plugins-link", p)
                    .h(px(34.))
                    .gap_3()
                    .child(icon(plugins_icon, 17.))
                    .child(plugins_label)
                    .when(self.showing_plugins(), |el| el.bg(p.selected))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if !this.showing_plugins() {
                            this.show_settings(plugins_page, w, cx);
                        }
                    }))
                    .test_support(),
            );
        if self.searching {
            rail = rail.child(div().py_1().child(Input::new(&self.search).cleanable(true)));
        }
        rail = rail.child(
            row()
                .mt(px(21.))
                .pl_2()
                .text_size(px(12.))
                .text_color(p.muted)
                .child("项目")
                .child(div().flex_1())
                .when(!self.prefs.removed_projects.is_empty(), |el| {
                    el.child(self.restore_projects_button(p, cx))
                })
                .child(
                    button("refresh", "refresh-cw", "刷新会话", p)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                        .test_support(),
                )
                .child(
                    button("add-project", "folder-plus", "创建项目  Ctrl+O", p)
                        .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx)))
                        .test_support(),
                ),
        );
        let mut list = col()
            .id("projects")
            .flex_1()
            .overflow_y_scroll()
            .gap_1()
            .pb_4();
        let mut grouped = HashMap::<&Path, Vec<_>>::new();
        let mut ids = HashSet::new();
        for item in &self.sessions {
            if let Some(root) = self.prefs.visible_project_root(&item.cwd) {
                grouped.entry(root).or_default().push(item);
            }
            ids.insert(item.id.as_str());
        }
        let mut drafts = HashMap::<&Path, Vec<_>>::new();
        for (id, chat) in &self.chats {
            if !ids.contains(id.as_str())
                && (!chat.stale || chat.close_blocker(cx).is_some())
                && let Some(root) = self.prefs.visible_project_root(chat.handle.cwd())
            {
                drafts.entry(root).or_default().push((id, chat));
            }
        }
        let paths = self.visible_projects();
        let mut names = HashMap::new();
        for path in &paths {
            *names.entry(self.prefs.project_name(path)).or_insert(0) += 1;
        }
        for (i, path) in paths.into_iter().enumerate() {
            let name = self.prefs.project_name(path);
            let show_all = query.is_empty()
                || name.to_lowercase().contains(&query)
                || path.to_string_lossy().to_lowercase().contains(&query)
                || self
                    .prefs
                    .additional_directories(path)
                    .iter()
                    .any(|dir| dir.to_string_lossy().to_lowercase().contains(&query));
            let mut rows = vec![];
            let matches = |cwd: &Path, title: &str, id: &str| {
                show_all
                    || title.to_lowercase().contains(&query)
                    || id.contains(&query)
                    || (cwd != path && cwd.to_string_lossy().to_lowercase().contains(&query))
            };
            let limit = self.shown.get(path).copied().unwrap_or(8);
            let folded = self.collapsed.contains(path) && query.is_empty();
            let mut more = 0;
            for (id, c) in drafts.remove(path).into_iter().flatten() {
                if folded {
                    break;
                }
                let title = c.handle.snapshot().title.unwrap_or_else(|| "新对话".into());
                if matches(c.handle.cwd(), &title, id) {
                    rows.push(self.thread_row(
                        c.handle.cwd().to_owned(),
                        id.clone(),
                        title,
                        None,
                        p,
                        cx,
                    ));
                }
            }
            for item in grouped.remove(path).into_iter().flatten() {
                if folded {
                    break;
                }
                let title = item.title.as_deref().unwrap_or("未命名对话");
                if matches(&item.cwd, title, &item.id) {
                    if rows.len() >= limit
                        && !self.chats.contains_key(&item.id)
                        && !self.prefs.pinned.contains(&item.id)
                    {
                        more += 1;
                    } else {
                        rows.push(self.thread_row(
                            item.cwd.clone(),
                            item.id.clone(),
                            title.into(),
                            Some(elapsed(&item.updated_at)),
                            p,
                            cx,
                        ));
                    }
                }
            }
            if !show_all && rows.is_empty() {
                continue;
            }
            if more > 0 || limit > 8 {
                let target = path.to_owned();
                let caption = if more > 0 {
                    format!("显示更多（还有 {more} 条）")
                } else {
                    "收起".into()
                };
                rows.push(
                    control(("more", i), p)
                        .pl(px(30.))
                        .text_color(p.muted)
                        .text_size(px(12.))
                        .child(caption)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if more > 0 {
                                this.shown.insert(target.clone(), limit + 24);
                            } else {
                                this.shown.remove(&target);
                            }
                            cx.notify();
                        })),
                );
            }
            let group = self.project_group(i, path, folded, names[&name] > 1, p, cx);
            list = list.child(group.when(!folded, |group| {
                group.children(rows.into_iter().map(|row| row.test_support()))
            }));
        }
        rail.child(list)
            .child(
                control("archived-sessions", p)
                    .h(px(34.))
                    .gap_3()
                    .child(icon("archive", 17.))
                    .child("已归档")
                    .on_click(cx.listener(|this, _, w, cx| this.show_archived(w, cx)))
                    .test_support(),
            )
            .child(
                row()
                    .mb_2()
                    .pt_1()
                    .border_t_1()
                    .border_color(p.line)
                    .gap_1()
                    .map(|row| {
                        #[cfg(all(windows, target_arch = "x86_64"))]
                        let row = row.children(self.update_button(p, cx));
                        row
                    })
                    .child(
                        control("settings", p)
                            .flex_1()
                            .h(px(36.))
                            .gap_3()
                            .child(icon("settings", 17.))
                            .child("设置")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.show_settings(Page::General, w, cx)
                            }))
                            .test_support(),
                    )
                    .child(
                        button("rail-open", "folder-plus", "创建项目", p)
                            .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                    ),
            )
    }
}
