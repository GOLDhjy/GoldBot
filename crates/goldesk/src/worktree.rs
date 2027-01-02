//! 新对话只记录基础版本与本地更改选项。首轮校验通过后才创建工作树，并为新路径单独打开会话。
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use goldbot_core::{
    HistoryEvent, SessionError, TurnInput,
    git::{self, Worktrees},
    paths::display_path,
};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{
    Chat, Goldesk,
    composer::Menu,
    overlay::{self, Overlay},
    settings::Page,
    style::*,
    timeline::Timeline,
};

// 已注销或被替换的目录可能仍然能读到上级仓库。共享同一份归属检查。
pub(crate) fn inspect(cwd: &Path, home: Option<&Path>) -> Result<Arc<Worktrees>, String> {
    let trees = git::worktrees(cwd).map_err(|e| e.to_string())?;
    if let Some(home) = home
        && (trees.main_project() != home || !trees.paths.iter().any(|p| p == cwd) || cwd == home)
    {
        return Err("工作树已移除或所属项目发生变化，请返回主项目。".into());
    }
    Ok(Arc::new(trees))
}

/// 失效的工作区只读已提交的历史，不打开执行句柄，也不借用主项目的授权。
pub(crate) struct WorktreeHistory {
    pub id: String,
    pub history: Timeline,
    pub scroll: ListState,
    home: PathBuf,
}

impl WorktreeHistory {
    pub fn new(id: String, history: Timeline, home: PathBuf) -> Self {
        let scroll = ListState::new(history.rows.len(), ListAlignment::Top, px(360.));
        Self {
            id,
            history,
            scroll,
            home,
        }
    }
}

/// 新工作树首发的多阶段生命周期状态，清晰表达创建、取消与失败重试边界。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorktreeStage {
    /// 已配置基础分支与携带变更选项，尚未在磁盘上创建工作树。
    Configured,
    /// 正在后台检出/校验工作树并创建目标会话。
    Preparing { created: Option<PathBuf> },
    /// 用户请求取消，等待后台 Git 操作自然结束后保留工作树与草稿。
    Cancelling { created: Option<PathBuf> },
    /// 工作树已创建但尚未完成首发，重试时直接复用该目录。
    Created(PathBuf),
}

impl WorktreeStage {
    fn created_path(&self) -> Option<&Path> {
        match self {
            Self::Configured => None,
            Self::Preparing { created } | Self::Cancelling { created } => created.as_deref(),
            Self::Created(path) => Some(path.as_path()),
        }
    }

    fn begin_prepare(&mut self) {
        let created = self.created_path().map(Path::to_path_buf);
        *self = Self::Preparing { created };
    }

    fn record_created(&mut self, path: PathBuf) -> bool {
        match self {
            Self::Cancelling { .. } => {
                *self = Self::Created(path);
                false
            }
            _ => {
                *self = Self::Preparing {
                    created: Some(path),
                };
                true
            }
        }
    }

    fn request_cancel(&mut self) -> bool {
        match self {
            Self::Preparing { created } => {
                *self = Self::Cancelling {
                    created: created.clone(),
                };
                true
            }
            Self::Cancelling { .. } => true,
            _ => false,
        }
    }

    fn is_cancelling(&self) -> bool {
        matches!(self, Self::Cancelling { .. })
    }

    fn settle_interrupted(&mut self) {
        *self = match self.created_path().map(Path::to_path_buf) {
            Some(path) => Self::Created(path),
            None => Self::Configured,
        };
    }
}

#[derive(Clone)]
pub(crate) struct Plan {
    source: Arc<Worktrees>,
    branch: Option<String>,
    // 只对当前检出生效。临时改选其他分支时保留用户在本次草稿中的选择。
    carry: bool,
    stage: WorktreeStage,
}

impl Plan {
    fn new(source: Arc<Worktrees>, branch: Option<String>, carry: bool) -> Self {
        Self {
            source,
            branch,
            carry,
            stage: WorktreeStage::Configured,
        }
    }

    pub fn name(&self) -> &str {
        self.branch.as_deref().unwrap_or(&self.source.current)
    }

    fn carry_changes(&self) -> bool {
        self.branch.is_none() && self.carry
    }

    fn created_path(&self) -> Option<&Path> {
        self.stage.created_path()
    }

    fn can_toggle_carry(&self) -> bool {
        self.branch.is_none() && self.created_path().is_none()
    }

    pub(crate) fn begin_prepare(&mut self) {
        self.stage.begin_prepare();
    }

    /// 后台工作树创建/校验完成后记录路径；返回 `true` 表示继续打开会话，
    /// 返回 `false` 表示用户已取消（此时回退到 `Created` 状态并保留工作树）。
    fn record_created(&mut self, path: PathBuf) -> bool {
        self.stage.record_created(path)
    }

    /// 尝试标记取消；仅在准备阶段有效。
    fn request_cancel(&mut self) -> bool {
        self.stage.request_cancel()
    }

    fn is_cancelling(&self) -> bool {
        self.stage.is_cancelling()
    }

    fn settle_interrupted(&mut self) {
        self.stage.settle_interrupted();
    }
}

impl Chat {
    pub(crate) fn tree_choices(&self) -> impl Iterator<Item = &str> {
        self.trees
            .iter()
            .filter_map(|r| r.as_ref().ok())
            .flat_map(|trees| {
                trees
                    .has_commit()
                    .then_some(trees.current.as_str())
                    .into_iter()
                    .chain(trees.branches().filter(|&s| s != trees.current))
            })
    }

    fn can_plan(&self) -> bool {
        self.history.lines.is_empty() && !self.stale && !self.busy()
    }

    pub(crate) fn plan_branch(&mut self, index: Option<usize>) -> bool {
        if !self.can_plan() {
            return false;
        }
        if let Some(index) = index {
            let Some(Ok(trees)) = &self.trees else {
                return false;
            };
            let Some(name) = self.tree_choices().nth(index) else {
                return false;
            };
            let branch = (name != trees.current).then(|| name.to_owned());
            let carry = self.planned_tree.as_ref().is_none_or(|plan| plan.carry);
            self.planned_tree = Some(Plan::new(trees.clone(), branch, carry));
        } else {
            self.planned_tree = None;
        }
        true
    }

    pub(crate) fn toggle_tree_changes(&mut self) -> bool {
        if self.can_plan()
            && let Some(plan) = &mut self.planned_tree
            && plan.can_toggle_carry()
        {
            plan.carry = !plan.carry;
            return true;
        }
        false
    }

    pub(crate) fn stop_sending(&mut self) -> bool {
        if self.history.submitting
            && let Some(plan) = self.planned_tree.as_mut()
            && plan.request_cancel()
        {
            // 已交给 Git 的检出让它正常结束，避免留下损坏的工作树。
            self.history.notice = Some("已取消发送，正在等待 Git 完成。".into());
            return true;
        }
        if self.handle.snapshot().running || self.history.submitting {
            self.drafts.cancelled = true;
            self.handle.cancel_turn();
        }
        false
    }
}

impl Goldesk {
    // 从工作树列表进入已有检出时也按主项目归组，包括未绑定分支的检出。
    pub(crate) fn open_worktree(
        &mut self,
        path: &Path,
        home: &Path,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace.register_worktree(path, home);
        self.open(path.to_owned(), None, w, cx);
    }

    pub(crate) fn worktree_history(
        &self,
        view: &WorktreeHistory,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let home = view.home.clone();
        let title = self
            .workspace
            .sessions
            .iter()
            .find(|s| s.id == view.id)
            .and_then(|s| s.title.clone())
            .unwrap_or_else(|| "工作树对话".into());
        let messages = list(
            view.scroll.clone(),
            cx.processor(move |desk, i, w, cx| {
                let Some(view) = desk.ui.overlay.as_ref().and_then(Overlay::worktree_history)
                else {
                    return div().into_any_element();
                };
                desk.playback_line(&view.id, &view.history, i, p, w, cx)
                    .into_any_element()
            }),
        )
        .size_full();
        col()
            .id("worktree-history")
            .w(px(752.))
            .max_w(relative(0.92))
            .h(relative(0.8))
            .p_4()
            .gap_3()
            .bg(p.field)
            .border_1()
            .border_color(p.line)
            .rounded(px(17.))
            .shadow_lg()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                row()
                    .gap_2()
                    .child(icon("git-branch", 17.))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        button("dismiss-history", "x", "关闭", p)
                            .on_click(cx.listener(|desk, _, w, cx| overlay::dismiss(desk, w, cx))),
                    ),
            )
            .child(
                div()
                    .text_color(p.muted)
                    .text_size(px(13.))
                    .child("原工作树不可用，仅显示已保存的对话记录。"),
            )
            .child(div().flex_1().min_h_0().w_full().child(messages))
            .child(
                row().justify_end().child(
                    primary(
                        "history-home",
                        format!("返回主项目 · {}", self.workspace.prefs.project_name(&home)),
                        p,
                    )
                    .on_click(cx.listener(move |desk, _, w, cx| {
                        overlay::dismiss(desk, w, cx);
                        desk.open(home.clone(), None, w, cx);
                    }))
                    .test_support(),
                ),
            )
    }

    pub fn query_worktrees(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        if chat.checking_git {
            return;
        }
        chat.checking_git = true;
        let cwd = chat.handle.cwd().to_owned();
        let home = self.workspace.prefs.worktree_projects.get(&cwd).cloned();
        let task = cx.background_spawn(async move { inspect(&cwd, home.as_deref()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |desk, cx| {
                let Some(chat) = desk.chats.get_mut(&id) else {
                    return;
                };
                chat.trees = Some(result);
                chat.checking_git = false;
                let path = chat.handle.cwd();
                if let Some(Ok(trees)) = &chat.trees
                    && (trees.can_handoff() || trees.current.starts_with("goldesk/"))
                    && trees.main_project() != desk.workspace.prefs.project_root(path)
                    && trees.main_project() != path
                {
                    desk.workspace
                        .prefs
                        .worktree_projects
                        .insert(path.to_owned(), trees.main_project());
                    desk.workspace.prefs.include_projects(std::iter::empty());
                    desk.save_preferences();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn workspace_menu(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.ui.menu,
            Some(Menu::TreeBranch | Menu::Environment | Menu::WorkspaceProjects)
        ) {
            self.ui.menu = None;
            cx.notify();
            return;
        }
        self.toggle_menu(Menu::Workspace, cx);
        if self.ui.menu.is_some()
            && let Some(id) = self.active.clone()
        {
            self.query_worktrees(id, cx);
        }
    }

    pub(crate) fn local_environment(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let cwd = chat.handle.cwd().to_owned();
        let action = |id: &'static str, glyph: &'static str, label: &'static str| {
            control(id, p)
                .h(px(34.))
                .w_full()
                .child(icon(glyph, 16.))
                .child(label)
        };
        col()
            .flex_shrink_0()
            .child(
                div()
                    .p_2()
                    .text_color(p.muted)
                    .child(display_path(&cwd).display().to_string()),
            )
            .child(
                action("env-folder", "folder-open", "打开项目文件夹").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.ui.menu = None;
                        this.close_git_menu(cx);
                        cx.open_with_system(&cwd);
                        cx.notify();
                    },
                )),
            )
            .child(
                action("env-terminal", "square-terminal", "切换项目终端").on_click(cx.listener(
                    |this, _, w, cx| {
                        this.ui.menu = None;
                        this.close_git_menu(cx);
                        this.toggle_terminal(w, cx);
                    },
                )),
            )
            .child(
                action("env-plugins", "blocks", "管理项目 MCP 服务").on_click(cx.listener(
                    |this, _, w, cx| {
                        this.ui.menu = None;
                        this.close_git_menu(cx);
                        this.show_settings(Page::Servers, w, cx);
                    },
                )),
            )
    }

    pub(crate) fn plan_branch(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        if chat.plan_branch(index) {
            self.ui.menu = Some(Menu::Workspace);
            cx.notify();
        }
    }

    fn toggle_tree_changes(&mut self, cx: &mut Context<Self>) {
        if !self.workspace.loading
            && let Some(chat) = self.active_chat_mut()
            && chat.toggle_tree_changes()
        {
            cx.notify();
        }
    }

    pub fn worktree_menu(
        &self,
        mut items: Stateful<Div>,
        chat: &Chat,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let trees = chat.trees.as_ref().and_then(|r| r.as_ref().ok());
        let enabled = chat.planned_tree.is_some();
        let hint = |text: String| {
            div()
                .flex_shrink_0()
                .px_2()
                .py_1()
                .text_size(px(12.))
                .line_height(px(18.))
                .text_color(p.muted)
                .child(text)
        };
        // 即使 Git 无法读取当前目录，也能回到主项目或另选项目。原会话保持原工作区。
        let home = self
            .workspace
            .prefs
            .worktree_projects
            .get(chat.handle.cwd());
        if let Some(home) = home {
            let home = home.clone();
            let label = self.workspace.prefs.project_name(&home);
            items = items.child(
                control("worktree-home", p)
                    .w_full()
                    .h(px(35.))
                    .child(icon("arrow-left", 16.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(format!("返回主项目 · {label}")),
                    )
                    .on_click(cx.listener(move |desk, _, w, cx| {
                        desk.ui.menu = None;
                        desk.open(home.clone(), None, w, cx);
                    }))
                    .test_support(),
            );
            if let Some(trees) = trees {
                items = items.child(hint(if trees.can_handoff() {
                    "返回时更改留在工作树。要带回文件，请在右侧「摘要」中选「将更改带回主项目」。"
                        .into()
                } else {
                    "返回时更改留在工作树。".into()
                }));
            }
        }
        items = items.child(
            control("worktree-projects", p)
                .w_full()
                .h(px(35.))
                .child(icon("folder-open", 16.))
                .child(div().flex_1().child("切换项目"))
                .child(icon("chevron-right", 14.).text_color(p.muted))
                .on_click(
                    cx.listener(|desk, _, _, cx| desk.toggle_menu(Menu::WorkspaceProjects, cx)),
                )
                .test_support(),
        );
        if home.is_some() && matches!(chat.trees, Some(Err(_))) {
            return items.child(hint(
                "工作树已移除或不可用。返回主项目会打开新对话，当前记录会保留。".into(),
            ));
        }
        if chat.history.lines.is_empty() {
            let available = (enabled || chat.tree_choices().next().is_some())
                && chat.can_plan()
                && !self.workspace.loading;
            items = items.child(
                control("new-tree", p)
                    .w_full()
                    .h(px(35.))
                    .child(icon("git-branch-plus", 16.))
                    .child(div().flex_1().child("新建工作树"))
                    .child(switch_track(enabled, p))
                    .when(!available, |el| el.opacity(0.45).cursor_default())
                    .when(available, |el| {
                        el.on_click(cx.listener(move |this, _, _, cx| {
                            this.plan_branch((!enabled).then_some(0), cx)
                        }))
                    })
                    .test_support(),
            );
            if let Some(plan) = &chat.planned_tree {
                if let Some(path) = plan.created_path() {
                    items = items.child(hint(format!(
                        "已创建，重新发送时使用 {}",
                        display_path(path).display()
                    )));
                } else {
                    let current = plan.branch.is_none();
                    let directory = self
                        .workspace
                        .prefs
                        .worktree_dir
                        .clone()
                        .unwrap_or_else(|| plan.source.default_dir());
                    let directory = display_path(&directory).display().to_string();
                    let label = if current && !plan.source.is_detached() {
                        format!("{}（当前分支）", plan.name())
                    } else {
                        plan.name().to_owned()
                    };
                    items = items
                        .child(
                            control("tree-base", p)
                                .w_full()
                                .h(px(35.))
                                .child(icon("git-branch", 16.))
                                .child("基础版本")
                                .child(div().flex_1())
                                .child(div().min_w_0().truncate().text_color(p.muted).child(label))
                                .child(icon("chevron-right", 14.).text_color(p.muted))
                                .when(available && trees.is_some(), |el| {
                                    el.on_click(cx.listener(|this, _, w, cx| {
                                        if let Some(chat) = this.chat() {
                                            chat.input.update(cx, |s, cx| s.focus(w, cx));
                                        }
                                        this.toggle_menu(Menu::TreeBranch, cx)
                                    }))
                                })
                                .test_support(),
                        )
                        .when(current, |items| {
                            items.child(
                                control("tree-carry", p)
                                    .w_full()
                                    .h(px(35.))
                                    .child(icon("copy", 16.))
                                    .child(div().flex_1().child("携带本地更改"))
                                    .child(switch_track(plan.carry, p))
                                    .when(!available, |el| el.opacity(0.45).cursor_default())
                                    .when(available, |el| {
                                        el.on_click(cx.listener(|desk, _, _, cx| {
                                            desk.toggle_tree_changes(cx)
                                        }))
                                    })
                                    .test_support(),
                            )
                        })
                        .child(
                            row()
                                .id("tree-location")
                                .w_full()
                                .flex_shrink_0()
                                .px_2()
                                .gap_2()
                                .text_size(px(12.))
                                .text_color(p.muted)
                                .child(icon("folder", 14.))
                                .child(div().min_w_0().truncate().child(directory.clone()))
                                .tooltip(move |w, cx| Tooltip::new(directory.clone()).build(w, cx))
                                .test_support(),
                        )
                        .child(hint(if plan.carry_changes() {
                            "发送首条消息时分离检出，不新建分支。复制未提交的修改和未忽略的新文件。"
                                .into()
                        } else {
                            "发送首条消息时分离检出所选提交，不新建分支，也不复制本地更改。".into()
                        }));
                }
            }
            items = items.child(
                control("tree-environment", p)
                    .w_full()
                    .h(px(35.))
                    .child(icon("box", 16.))
                    .child("环境")
                    .child(div().flex_1())
                    .child(div().text_color(p.muted).child("此计算机"))
                    .child(icon("chevron-right", 14.).text_color(p.muted))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Environment, cx)))
                    .test_support(),
            );
        }
        let Some(trees) = trees else {
            return items.child(hint(match &chat.trees {
                Some(Err(e)) => e.clone(),
                _ => "正在读取 Git 工作树…".to_owned(),
            }));
        };
        if chat.tree_choices().next().is_none() {
            items = items.child(hint("仓库还没有提交，请先创建首次提交。".into()));
        }
        if trees.paths.len() > 1 || !chat.history.lines.is_empty() {
            items = items.child(hint("选择工作树".into()));
            for (i, path) in trees.paths.iter().enumerate() {
                if home == Some(path) {
                    continue;
                }
                let selected = chat.handle.cwd() == path;
                let cwd = path.clone();
                let project = trees.main_project();
                let full = display_path(path).display().to_string();
                items = items.child(
                    control(("worktree", i), p)
                        .gap_2()
                        .w_full()
                        .child(icon("folder-git-2", 15.))
                        .child(div().min_w_0().flex_1().truncate().child(full.clone()))
                        .when(selected, |el| el.child(icon("check", 15.)))
                        .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.ui.menu = None;
                            if !selected {
                                this.open_worktree(&cwd, &project, w, cx);
                            }
                            cx.notify();
                        }))
                        .test_support(),
                );
            }
        }
        items
    }

    pub(crate) fn stop_sending(&mut self, cx: &mut Context<Self>) {
        if let Some(chat) = self.active_chat_mut()
            && chat.stop_sending()
        {
            cx.notify();
        }
    }

    pub(crate) fn prepare_worktree(
        &mut self,
        id: String,
        plan: Plan,
        text: String,
        events: Vec<HistoryEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = self
            .engine
            .clone()
            .with_disabled_mcp_servers(self.workspace.prefs.disabled_mcp_servers.clone());
        let directory = self.workspace.prefs.worktree_dir.clone();
        let project = plan.source.main_project();
        let snapshot = self.chats[&id].handle.snapshot();
        let mcp = self.workspace.mcp.clone();
        let pending_permissions = self.permissions.pending_save();
        let created_existing = plan.created_path().map(Path::to_path_buf);
        let task = cx.background_spawn(async move {
            let input = TurnInput::new(events)?;
            let path = match created_existing {
                Some(path) => {
                    plan.source
                        .verify_managed(&path, plan.branch.as_deref())
                        .map_err(|e| SessionError::Operation(e.to_string()))?;
                    path
                }
                None => plan
                    .source
                    .create_managed_with_changes(
                        directory.as_deref(),
                        plan.branch.as_deref(),
                        plan.carry_changes(),
                    )
                    .map_err(|e| SessionError::Operation(e.to_string()))?,
            };
            Ok::<_, SessionError>((path, input))
        });
        cx.spawn_in(window, async move |this, cx| {
            let prepared = async {
                let (path, input) = task.await?;
                let proceed = this
                    .update(cx, |desk, _| {
                        let plan = desk.chats.get_mut(&id)?.planned_tree.as_mut()?;
                        let proceed = plan.record_created(path.clone());
                        // 在首次挂接会话之前记住归属。停止后重试和重启也沿用原项目。
                        desk.workspace
                            .prefs
                            .worktree_projects
                            .insert(path.clone(), project);
                        desk.save_preferences();
                        Some(proceed)
                    })
                    .ok()
                    .flatten();
                if proceed != Some(true) {
                    return Ok(None);
                }
                // 新工作树不用源会话的完全访问，也不放宽用户当前设定的限制。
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
                            .request_with(loaded_policy, &path, None, &[])
                    })
                    .map_err(|_| SessionError::Invalid("桌面窗口已关闭"))?;
                if snapshot.settings.mode != goldbot_core::types::AssistMode::Yolo {
                    req.policy.reset_yolo_on_open = true;
                }
                req = req.with_initial_settings(snapshot.settings);
                req.policy.mcp = mcp;
                let opened = engine.create_session(req).await?;
                if opened.handle.cwd() != path {
                    let _ = opened.handle.close().await;
                    return Err(SessionError::Invalid("工作树路径已变化，请重新选择。"));
                }
                Ok(Some((opened, input)))
            }
            .await;
            let unused = this.update_in(cx, |desk, w, cx| {
                let source = desk.chats.get_mut(&id)?;
                source.history.submitting = false;
                cx.notify();
                let cancelled = source
                    .planned_tree
                    .as_ref()
                    .is_some_and(Plan::is_cancelling);
                let (opened, input) = match prepared {
                    Err(e) => {
                        if let Some(plan) = source.planned_tree.as_mut() {
                            plan.settle_interrupted();
                        }
                        source.history.notice = Some(format!("消息未发送，草稿已保留。{e}"));
                        return None;
                    }
                    Ok(ready) if cancelled => {
                        if let Some(plan) = source.planned_tree.as_mut() {
                            plan.settle_interrupted();
                        }
                        source.history.notice = Some("已取消发送，工作树和草稿已保留。".into());
                        return ready.map(|(opened, _)| opened.handle);
                    }
                    Ok(Some(ready)) => ready,
                    Ok(None) => {
                        source.history.notice = Some("已取消发送，工作树和草稿已保留。".into());
                        return None;
                    }
                };
                source.planned_tree = None;
                let files = std::mem::take(&mut source.files);
                if source.input.read(cx).value().as_ref() == text.as_str() {
                    source.input.update(cx, |s, cx| s.set_value("", w, cx));
                }
                let key = desk.mount_chat(opened, Default::default(), None, w, cx);
                let target = desk.chats.get_mut(&key)?;
                target.history.submitting = true;
                target.files = files;
                target
                    .input
                    .update(cx, |s, cx| s.set_value(text.clone(), w, cx));
                if desk.active.as_ref() == Some(&id)
                    && !desk.workspace.loading
                    && desk.ui.settings.is_none()
                    && !desk.automations.visible
                {
                    desk.select(key.clone(), true, w, cx);
                }
                desk.query_worktrees(id, cx);
                desk.send_prepared(key, text, std::future::ready(Ok(input)), w, cx);
                None
            });
            if let Ok(Some(handle)) = unused {
                let _ = handle.close().await;
            }
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::WorktreeStage;

    #[test]
    fn worktree_stage_transitions_cover_prepare_cancel_and_retry_reuse() {
        let mut stage = WorktreeStage::Configured;
        assert!(!stage.request_cancel());
        assert_eq!(stage.created_path(), None);

        // 首次准备过程中收到取消请求，后台检出结束后转为 Created 保留工作树。
        stage.begin_prepare();
        assert!(stage.request_cancel());
        assert!(stage.is_cancelling());
        let created_dir = PathBuf::from("/tmp/wt-1");
        assert!(!stage.record_created(created_dir.clone()));
        assert_eq!(stage, WorktreeStage::Created(created_dir.clone()));
        assert_eq!(stage.created_path(), Some(created_dir.as_path()));

        // 重试时复用已创建目录；若中途失败回落到 Created 而非退回 Configured。
        stage.begin_prepare();
        assert_eq!(
            stage,
            WorktreeStage::Preparing {
                created: Some(created_dir.clone())
            }
        );
        assert!(stage.record_created(created_dir.clone()));
        stage.settle_interrupted();
        assert_eq!(stage, WorktreeStage::Created(created_dir));
    }
}
