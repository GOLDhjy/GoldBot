//! 会话异步打开、工作树校验、恢复现场加载与结果挂载编排。

use std::path::PathBuf;

use goldbot_core::{CoreEngine, McpPolicy, OpenedSession, SessionError, SessionHandle, workspace};
use gpui_kit::{
    component::input::{InputEvent, TextareaState},
    *,
};

use super::Target;
use crate::{
    Chat, Goldesk,
    overlay::{self, Overlay},
    preferences::Project,
    restore::{Loaded as RestoredPage, Reader, Target as RestoreTarget},
    timeline::Timeline,
    worktree::WorktreeHistory,
};

struct LoadSpec {
    automatic: bool,
    id: Option<String>,
    replace: Option<SessionHandle>,
    project: Option<Project>,
    resume: Option<RestoreTarget>,
    memory: Option<goldbot_core::MemorySource>,
    fallback: Option<PathBuf>,
}

impl LoadSpec {
    fn from_target(target: Target) -> Self {
        let automatic = matches!(target, Target::Sync(_));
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
        let fallback = resume.as_ref().filter(|k| !k.fresh).map(|k| k.cwd.clone());
        Self {
            automatic,
            id,
            replace,
            project,
            resume,
            memory,
            fallback,
        }
    }
}

struct LoadParams {
    engine: CoreEngine,
    mcp: McpPolicy,
    absolute: PathBuf,
    fixed_root: bool,
    retire: Vec<SessionHandle>,
    reader: Option<Reader>,
    pending_permissions: Option<async_channel::Receiver<()>>,
}

struct LoadedChat {
    opened: OpenedSession,
    history: Timeline,
    page: Option<RestoredPage>,
}

pub(super) fn load_chat(
    desk: &mut Goldesk,
    path: PathBuf,
    target: Target,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    let automatic = matches!(target, Target::Sync(_));
    if !automatic && desk.permissions.policy.pending() {
        desk.permissions.prompt = Some(crate::permissions::Prompt::Open(path, Box::new(target)));
        window.focus(&desk.ui.focus, cx);
        cx.notify();
        return;
    }
    let spec = LoadSpec::from_target(target);
    let sources = spec
        .project
        .as_ref()
        .map(|p| p.additional_directories.as_slice())
        .unwrap_or_else(|| desk.workspace.prefs.additional_directories(&path));
    if spec.id.is_none()
        && spec.resume.is_none()
        && !desk.permissions.saving()
        && desk.permissions.policy.default == goldbot_core::types::AssistMode::Off
        && let Some(key) = desk.chats.iter().find_map(|(id, c)| {
            (c.is_blank_reusable(&path, sources, cx)
                && !desk.permissions.policy.has_choice(c.handle.cwd(), id))
            .then(|| id.clone())
        })
    {
        if spec.project.is_some() {
            desk.remember_project(&path, spec.project);
        }
        desk.select(key, true, window, cx);
        return;
    }
    let absolute = match std::path::absolute(path) {
        Ok(path) => path,
        Err(_) => {
            desk.ui.notice = Some("项目路径无效".into());
            cx.notify();
            return;
        }
    };
    desk.workspace.loading = true;
    if !spec.automatic {
        desk.ui.notice = None;
    }
    cx.notify();

    let home = desk
        .workspace
        .prefs
        .worktree_projects
        .get(&absolute)
        .cloned();
    let params = prepare_params(desk, &spec, absolute, home.is_some());
    cx.spawn_in(window, async move |this, cx| {
        // 工作树可能只剩空目录，甚至目录也已删除。先校验，再决定是否创建可执行的会话。
        if let Some(home) = home
            && let Some(preview) = inspect_broken_worktree(&params, &spec, home, cx).await
        {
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
        let mut closed = Vec::new();
        let loaded = open_and_replay(&this, params, &spec, &mut closed, cx).await;
        let _ = this.update_in(cx, |desk, window, cx| {
            apply_loaded_chat(desk, spec, loaded, closed, window, cx);
        });
    })
    .detach();
}

fn prepare_params(
    desk: &Goldesk,
    spec: &LoadSpec,
    absolute: PathBuf,
    has_home: bool,
) -> LoadParams {
    let engine = desk
        .engine
        .clone()
        .with_disabled_mcp_servers(desk.workspace.prefs.disabled_mcp_servers.clone());
    let fixed_root = spec.resume.is_some()
        || has_home
        || spec.project.is_some()
        || desk
            .workspace
            .prefs
            .project_settings
            .contains_key(&absolute);
    // 修改源文件夹时，表单已确认旧句柄均空闲。新项目打开成功后再回收旧授权。
    let retire = desk
        .chats
        .values()
        .filter(|chat| {
            spec.project.as_ref().is_some_and(|config| {
                chat.handle.cwd() == absolute
                    && chat.handle.snapshot().additional_directories
                        != config.additional_directories
            })
        })
        .map(|chat| chat.handle.clone())
        .collect();
    let reader = (!desk.workspace.prefs.disable_restore
        && spec.replace.is_none()
        && (spec.id.is_some() || spec.resume.is_some()))
    .then(|| desk.restore.reader());
    LoadParams {
        engine,
        mcp: desk.workspace.mcp.clone(),
        absolute,
        fixed_root,
        retire,
        reader,
        pending_permissions: desk.permissions.pending_save(),
    }
}

async fn inspect_broken_worktree(
    params: &LoadParams,
    spec: &LoadSpec,
    home: PathBuf,
    cx: &mut AsyncWindowContext,
) -> Option<Result<WorktreeHistory, String>> {
    let path = params.absolute.clone();
    let expected = home.clone();
    let valid = cx
        .background_spawn(async move { crate::worktree::inspect(&path, Some(&expected)).is_ok() })
        .await;
    if valid {
        return None;
    }
    let preview = if let Some(key) = spec.id.as_ref().filter(|_| spec.replace.is_none()) {
        match params
            .engine
            .read_saved_history(params.absolute.clone(), key.clone())
            .await
        {
            Ok(turns) => {
                let history = cx
                    .background_spawn(async move { Timeline::replay(turns) })
                    .await;
                Ok(WorktreeHistory::new(key.clone(), history, home))
            }
            Err(e) => Err(e.to_string()),
        }
    } else {
        Err("工作树不可用，请从左下角返回主项目。".to_owned())
    };
    Some(preview)
}

async fn open_and_replay(
    this: &WeakEntity<Goldesk>,
    params: LoadParams,
    spec: &LoadSpec,
    closed: &mut Vec<String>,
    cx: &mut AsyncWindowContext,
) -> Result<LoadedChat, SessionError> {
    let LoadParams {
        engine,
        mcp,
        absolute,
        fixed_root,
        retire,
        reader,
        pending_permissions,
    } = params;
    // 命令行相对路径和系统选择器返回的路径需要匹配同一个桌面项目。
    let cwd = cx
        .background_spawn(async move {
            let cwd = workspace(&absolute)?;
            if fixed_root && cwd != absolute {
                return Err(SessionError::Invalid("主目录指向已改变，请重新选择项目。"));
            }
            Ok(cwd)
        })
        .await?;
    let sources = match &spec.project {
        Some(project) => project.additional_directories.clone(),
        None => this
            .update(cx, |desk, _| {
                desk.workspace.prefs.additional_directories(&cwd).to_vec()
            })
            .map_err(|_| SessionError::Invalid("桌面窗口已关闭"))?,
    };
    let key = spec
        .id
        .as_deref()
        .or_else(|| spec.resume.as_ref().map(|k| k.id.as_str()));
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
    let opened = match (spec.id.clone(), &spec.replace) {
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
    if opened.handle.cwd() != cwd || opened.handle.snapshot().additional_directories != sources {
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
    let restore_key = spec.resume.clone().unwrap_or_else(|| RestoreTarget {
        cwd: cwd.clone(),
        id: opened.handle.id().to_owned(),
        fresh: false,
    });
    let (history, page) = cx
        .background_spawn(async move {
            let history = Timeline::replay(turns);
            let page = match reader {
                Some(reader) => Some(reader.load(restore_key, &history).await),
                None => None,
            };
            (history, page)
        })
        .await;
    if let Some(source) = &spec.memory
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
    Ok(LoadedChat {
        opened,
        history,
        page,
    })
}

fn apply_loaded_chat(
    desk: &mut Goldesk,
    spec: LoadSpec,
    loaded: Result<LoadedChat, SessionError>,
    closed: Vec<String>,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    desk.workspace.loading = false;
    for id in closed {
        desk.forget_chat(&id, cx);
    }
    let LoadedChat {
        opened,
        history,
        page,
    } = match loaded {
        Ok(ready) => ready,
        Err(SessionError::NotFound) if spec.fallback.is_some() => {
            desk.open(spec.fallback.unwrap(), None, window, cx);
            return;
        }
        Err(SessionError::Busy | SessionError::Stale | SessionError::NotFound)
            if spec.automatic =>
        {
            // 仍在写入时由下次提交通知唤醒。已归档或删除时保留草稿，禁止旧句柄写入。
            if let Some(previous) = &spec.replace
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
            if spec.project.is_some()
                && let Some(form) = desk
                    .ui
                    .overlay
                    .as_mut()
                    .and_then(Overlay::project_editor_mut)
            {
                form.error = Some(format!("项目打开失败，请检查源文件夹。{e}"));
            } else if let Some(previous) = &spec.replace
                && let Some(chat) = desk.chats.get_mut(previous.id())
            {
                chat.stale = true;
                chat.history.notice = Some(format!("重新加载失败，草稿已保留。{e}"));
                if spec.automatic {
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
    let key = mount_chat(desk, opened, history, spec.project, window, cx);
    if let Some(problem) = desk.permissions.error {
        desk.ui.notice = Some(problem.into());
    }
    if let Some(page) = page {
        desk.restore_page(&key, page, window, cx);
    }
    if spec.automatic {
        // 后台更新不能切换对话、抢走输入焦点或改写导航历史。
        if let Some(chat) = desk.chats.get_mut(&key) {
            chat.activity.touch();
            chat.activity.unread = desk.active.as_ref() != Some(&key);
        }
        desk.sync_activity(window, cx);
        cx.notify();
    } else {
        desk.select(key, true, window, cx);
        if let Some(source) = spec.memory {
            desk.reveal_memory_source(&source, cx);
        }
    }
}

/// 工作树首发也必须先挂接事件接收器，再向新句柄提交消息。
pub(super) fn mount_chat(
    desk: &mut Goldesk,
    opened: OpenedSession,
    history: Timeline,
    project: Option<Project>,
    window: &mut Window,
    cx: &mut Context<Goldesk>,
) -> String {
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
