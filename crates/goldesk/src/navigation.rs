//! 会话导航、异步打开/挂载与全局快捷键分发。
//! 侧栏/标题栏渲染拆至 `navigation/sidebar.rs`，纯状态机编排收敛至 `workspace.rs`。
mod sidebar;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use goldbot_core::{CoreEngine, SessionError, SessionHandle, workspace};
use gpui_kit::{
    component::{
        TitleBar,
        input::{InputEvent, TextareaState},
    },
    *,
};

use crate::{
    Chat, Goldesk,
    overlay::{self, Overlay},
    preferences::Project,
    settings::Page,
    style::*,
};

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

impl Chat {
    fn can_sync(&self, cx: &App) -> bool {
        !self.busy()
            && !self.attaching
            && self.planned_tree.is_none()
            && self.find.is_none()
            && self.custom_answer().is_none_or(|input| {
                let answer = input.read(cx);
                answer.value().is_empty() && !answer.is_composing()
            })
            && self.history.started.is_none()
            && !self.history.needs_attention()
    }
}

impl Goldesk {
    pub(super) fn watch_conversations(
        engine: CoreEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        // 本地操作或弹窗结束后继续处理积压的通知，空闲时无需定时器。
        cx.observe_in(&cx.entity(), window, |desk, _, w, cx| {
            desk.sync_pending(w, cx)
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
                                .pending_sync
                                .extend(desk.chats.keys().cloned());
                        } else {
                            desk.workspace.pending_sync.extend(ids);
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

    fn sync_blocked(&self) -> bool {
        self.restarting()
            || self.workspace.loading
            || self.ui.has_modal()
            || self.ui.settings.is_some()
    }

    fn sync_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.pending_sync.is_empty() || self.sync_blocked() {
            return;
        }
        for id in std::mem::take(&mut self.workspace.pending_sync) {
            let Some(chat) = self.chats.get(&id) else {
                continue;
            };
            if !chat.can_sync(cx) {
                self.workspace.pending_sync.insert(id);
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
                    if desk.sync_blocked() || !chat.can_sync(cx) {
                        desk.workspace.pending_sync.insert(id);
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
        let automatic = matches!(target, Target::Sync(_));
        if !automatic && self.permissions.policy.pending() {
            self.permissions.prompt =
                Some(crate::permissions::Prompt::Open(path, Box::new(target)));
            window.focus(&self.ui.focus, cx);
            cx.notify();
            return;
        }
        let mut resume = None;
        let mut memory = None;
        let (id, replace, project) = match target {
            Target::Resume(key) => {
                let id = (!key.fresh).then(|| key.id.clone());
                resume = Some(key);
                (id, None, None)
            }
            Target::Memory(source) => {
                let id = source.session_id.clone();
                memory = Some(source);
                (Some(id), None, None)
            }
            Target::Conversation(id) => (id, None, None),
            Target::Reload(handle) | Target::Sync(handle) => {
                (Some(handle.id().to_owned()), Some(handle), None)
            }
            Target::Project(project) => (None, None, Some(project)),
        };
        let sources = project
            .as_ref()
            .map(|p| p.additional_directories.as_slice())
            .unwrap_or_else(|| self.workspace.prefs.additional_directories(&path));
        if id.is_none()
            && resume.is_none()
            && !self.permissions.saving()
            && self.permissions.policy.default == goldbot_core::types::AssistMode::Off
            && let Some(key) = self.chats.iter().find_map(|(id, c)| {
                (c.is_blank_reusable(&path, sources, cx)
                    && !self.permissions.policy.has_choice(c.handle.cwd(), id))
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
                self.ui.notice = Some("项目路径无效".into());
                cx.notify();
                return;
            }
        };
        self.workspace.loading = true;
        if !automatic {
            self.ui.notice = None;
        }
        cx.notify();
        let engine = self
            .engine
            .clone()
            .with_disabled_mcp_servers(self.workspace.prefs.disabled_mcp_servers.clone());
        let mcp = self.mcp.clone();
        let home = self
            .workspace
            .prefs
            .worktree_projects
            .get(&absolute)
            .cloned();
        let fixed_root = resume.is_some()
            || home.is_some()
            || project.is_some()
            || self
                .workspace
                .prefs
                .project_settings
                .contains_key(&absolute);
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
        let reader = (!self.workspace.prefs.disable_restore
            && replace.is_none()
            && (id.is_some() || resume.is_some()))
        .then(|| self.restore.reader());
        let fallback = resume.as_ref().filter(|k| !k.fresh).map(|k| k.cwd.clone());
        let pending_permissions = self.permissions.pending_save();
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
                        desk.workspace.loading = false;
                        match preview {
                            Ok(view) => {
                                overlay::show(desk, Overlay::WorktreeHistory(Box::new(view)), w, cx)
                            }
                            Err(e) => desk.ui.notice = Some(e),
                        }
                        desk.sync_activity(w, cx);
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
                            desk.workspace.prefs.additional_directories(&cwd).to_vec()
                        })
                        .map_err(|_| SessionError::Invalid("桌面窗口已关闭"))?,
                };
                let key = id
                    .as_deref()
                    .or_else(|| resume.as_ref().map(|k| k.id.as_str()));
                let base = engine.data_dir().to_owned();
                let loaded_policy = cx
                    .background_spawn(async move {
                        if let Some(pending) = pending_permissions {
                            let _ = pending.recv().await;
                        }
                        crate::permissions::load_policy(&base)
                    })
                    .await;
                let mut req = this
                    .update(cx, |desk, _| {
                        desk.permissions
                            .request_with(loaded_policy, &cwd, key, &sources)
                    })
                    .map_err(|_| SessionError::Invalid("桌面窗口已关闭"))?;
                req.policy.mcp = mcp;
                let opened = match (id, &replace) {
                    (Some(key), Some(previous)) => {
                        // 其他入口可能已开始下一轮。预检成功前保留原句柄，激活时核心再核对版本。
                        let prepared = engine.prepare_open_session(key, req).await?;
                        previous.close().await?;
                        engine.activate_prepared(prepared).await?
                    }
                    (Some(key), None) => engine.open_session(key, req).await?,
                    (None, _) => engine.create_session(req).await?,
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
                let key = resume.unwrap_or_else(|| crate::restore::Target {
                    cwd: cwd.clone(),
                    id: opened.handle.id().to_owned(),
                    fresh: false,
                });
                let (history, page) = cx
                    .background_spawn(async move {
                        let history = crate::timeline::Timeline::replay(turns);
                        let page = match reader {
                            Some(reader) => Some(reader.load(key, &history).await),
                            None => None,
                        };
                        (history, page)
                    })
                    .await;
                if let Some(source) = &memory
                    && history.memory_line(source).is_none()
                {
                    let _ = opened.handle.close().await;
                    return Err(SessionError::Invalid("来源消息已变化，无法定位"));
                }
                for old in retire {
                    if let Err(error) = old.close().await {
                        let _ = opened.handle.close().await;
                        return Err(error);
                    }
                    closed.push(old.id().to_owned());
                }
                Ok::<_, goldbot_core::SessionError>((opened, history, page))
            }
            .await;
            let _ = this.update_in(cx, |desk, window, cx| {
                desk.workspace.loading = false;
                for id in closed {
                    desk.forget_chat(&id, cx);
                }
                let (opened, history, page) = match loaded {
                    Ok(ready) => ready,
                    Err(SessionError::NotFound) if fallback.is_some() => {
                        desk.open(fallback.unwrap(), None, window, cx);
                        return;
                    }
                    Err(SessionError::Busy | SessionError::Stale | SessionError::NotFound)
                        if automatic =>
                    {
                        // 仍在写入时由下次提交通知唤醒。已归档或删除时保留草稿，禁止旧句柄写入。
                        if let Some(previous) = &replace
                            && let Some(chat) = desk.chats.get_mut(previous.id())
                        {
                            chat.stale = true;
                        }
                        desk.refresh(cx);
                        desk.sync_activity(window, cx);
                        cx.notify();
                        return;
                    }
                    Err(e) => {
                        if project.is_some()
                            && let Some(form) = desk
                                .ui
                                .overlay
                                .as_mut()
                                .and_then(Overlay::project_editor_mut)
                        {
                            form.error = Some(format!("项目打开失败，请检查源文件夹。{e}"));
                        } else if let Some(previous) = &replace
                            && let Some(chat) = desk.chats.get_mut(previous.id())
                        {
                            chat.stale = true;
                            chat.history.notice = Some(format!("重新加载失败，草稿已保留。{e}"));
                            if automatic {
                                desk.refresh(cx);
                            }
                        } else {
                            desk.ui.notice = Some(e.to_string());
                        }
                        desk.sync_activity(window, cx);
                        cx.notify();
                        return;
                    }
                };
                let key = desk.mount_chat(opened, history, project, window, cx);
                if let Some(problem) = desk.permissions.error {
                    desk.ui.notice = Some(problem.into());
                }
                if let Some(page) = page {
                    desk.restore_page(&key, page, window, cx);
                }
                if automatic {
                    // 后台更新不能切换对话、抢走输入焦点或改写导航历史。
                    if let Some(chat) = desk.chats.get_mut(&key) {
                        chat.activity.touch();
                        chat.activity.unread = desk.active.as_ref() != Some(&key);
                    }
                    desk.sync_activity(window, cx);
                    cx.notify();
                } else {
                    desk.select(key, true, window, cx);
                    if let Some(source) = memory {
                        desk.reveal_memory_source(&source, cx);
                    }
                }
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
        if !desk.chats.contains_key(&key) {
            desk.remember_project(&path, project);
        }
        let input = if let Some(existing) = desk.chats.get(&key) {
            let reused = existing.input.clone();
            reused.update(cx, |state, cx| {
                state.set_placeholder(crate::composer::DEFAULT_COMPOSER_PLACEHOLDER, window, cx);
            });
            reused
        } else {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(1, 8)
                    .submit_on_enter(!desk.workspace.prefs.ctrl_enter)
                    .placeholder(crate::composer::DEFAULT_COMPOSER_PLACEHOLDER)
            });
            // set_value 不触发 InputEvent::Change。观察编辑框才能覆盖受理、排队和命令清空。
            // Rope 快照共享未变的片段，光标和焦点变化不会写盘。
            let watched = key.clone();
            cx.observe(&input, move |desk, _, cx| {
                desk.page_changed(&watched, true, cx)
            })
            .detach();
            let input_key = key.clone();
            cx.subscribe_in(&input, window, move |desk, _, ev: &InputEvent, w, cx| {
                if matches!(ev, InputEvent::Change)
                    && let Some(chat) = desk.chats.get_mut(&input_key)
                {
                    chat.drafts.revision += 1;
                }
                if desk.active.as_ref() != Some(&input_key) {
                    return;
                }
                if matches!(ev, InputEvent::Change) {
                    if desk.ui.menu.is_some_and(crate::composer::Menu::picker) {
                        desk.ui.menu = None;
                    }
                    desk.suggest(cx);
                }
                if let InputEvent::PressEnter {
                    shift: false,
                    secondary,
                } = ev
                    && (!desk.workspace.prefs.ctrl_enter || *secondary)
                {
                    if desk.ui.menu.is_some_and(crate::composer::Menu::picker) {
                        desk.picker_key("enter", w, cx);
                    } else if matches!(
                        desk.ui.menu,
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
                        desk.ui.foreground = crate::activity::foreground(w);
                        desk.receive(&event_key, batch, cx);
                        desk.sync_question(&event_key, w, cx);
                        desk.sync_followup_placeholder(&event_key, w, cx);
                        desk.sync_activity(w, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        // 末尾保留一行运行状态，滚回历史时暂停自动跟随。
        let scroll = ListState::new(history.rows.len() + 1, ListAlignment::Top, px(360.));
        scroll.set_follow_mode(FollowMode::Tail);
        let view = cx.weak_entity();
        let mut following = true;
        scroll.set_scroll_handler(move |event, _, cx| {
            if following != event.is_following_tail {
                following = event.is_following_tail;
                let _ = view.update(cx, |_, cx| cx.notify());
            }
        });
        let updated = desk
            .workspace
            .sessions
            .iter()
            .find(|s| s.id == key)
            .map(|s| s.updated_at.as_str());
        let activity = crate::activity::Activity::restored(&history, updated);
        let mut next = Chat {
            handle: opened.handle,
            input,
            placeholder: SharedString::from(crate::composer::DEFAULT_COMPOSER_PLACEHOLDER),
            recall: None,
            drafts: Default::default(),
            slot: Default::default(),
            answer: None,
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
            find: None,
            trees: None,
            planned_tree: None,
            checking_git: false,
            scroll,
            activity,
            progress_tick: None,
            _events: receiver,
        };
        if let Some(old) = desk.chats.remove(&key) {
            // 保留本窗口的编辑框、附件和人工开启的终端。授权和撤销只属于原句柄。
            if !old.scroll.is_following_tail() {
                next.scroll.scroll_to(old.scroll.logical_scroll_top());
            }
            next.files = old.files;
            next.drafts = old.drafts;
            next.slot = old.slot;
            next.terminal = old.terminal;
            next.show_terminal = old.show_terminal;
            next.review = old.review;
            next.show_review = old.show_review;
            next.summary = old.summary;
            desk.refresh(cx);
        }
        desk.chats.insert(key.clone(), next);
        desk.dismiss_expired(cx);
        desk.sync_question(&key, window, cx);
        desk.query_worktrees(key.clone(), cx);
        key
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
