#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod activity;
mod archive;
mod attachments;
mod automations;
mod composer;
mod conversation;
mod editor;
mod git_coordinator;
mod image_preview;
mod interaction;
mod mermaid;
mod navigation;
mod notifications;
mod overlay;
mod permissions;
mod preferences;
mod projects;
mod pty;
mod restore;
mod review;
mod settings;
mod sources;
mod splitter;
mod startup;
mod style;
mod suggestions;
mod summary;
mod terminal;
mod thread;
mod timeline;
mod ui_state;
#[cfg(test)]
mod ui_tests;
#[cfg(all(windows, target_arch = "x86_64"))]
mod update;
mod workers;
mod workspace;
mod worktree;

use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
};

use goldbot_core::{CoreConfig, CoreEngine, McpPolicy, SessionHandle};
use gpui_kit::{
    component::TitleBar,
    component::{
        Theme, ThemeMode,
        input::{InputEvent, InputState, TextareaState},
    },
    prelude::FluentBuilder,
    *,
};

use preferences::Preferences;
use startup::Launch;
use style::*;

struct Chat {
    handle: SessionHandle,
    input: Entity<TextareaState>,
    placeholder: SharedString,
    recall: Option<composer::Recall>,
    drafts: composer::Drafts,
    slot: restore::Slot,
    scroll: ListState,
    history: timeline::Timeline,
    find: Option<conversation::find::Find>,
    files: Vec<attachments::Attachment>,
    attaching: bool,
    answer: Option<interaction::AnswerForm>,
    undo_files: Vec<(PathBuf, bool)>,
    stale: bool,
    changing: bool,
    review: Option<Entity<review::Review>>,
    show_review: bool,
    summary: summary::Summary,
    terminal: Option<Entity<terminal::Terminal>>,
    show_terminal: bool,
    trees: Option<Result<std::sync::Arc<goldbot_core::git::Worktrees>, String>>,
    planned_tree: Option<worktree::Plan>,
    checking_git: bool,
    activity: activity::Activity,
    progress_tick: Option<Task<()>>,
    _events: Task<()>,
}

impl Chat {
    fn busy(&self) -> bool {
        self.updating() || self.handle.snapshot().running
    }

    fn updating(&self) -> bool {
        self.changing || self.history.submitting || self.summary.writing
    }

    fn report(&mut self, error: goldbot_core::SessionError) {
        if matches!(error, goldbot_core::SessionError::Stale) {
            self.stale = true;
            self.history.followup = None;
        }
        self.history.notice = Some(error.to_string());
    }

    pub(crate) fn worktree_root(&self) -> Option<&Path> {
        match &self.trees {
            Some(Ok(trees)) => Some(trees.root()),
            _ => self.summary.repo_root(),
        }
    }

    // 主动命名会保存会话，尚未发送消息时也不能作为空白草稿复用。
    fn has_conversation(&self) -> bool {
        !self.history.lines.is_empty() || self.handle.snapshot().title.is_some()
    }

    pub(crate) fn is_blank_reusable(&self, path: &Path, sources: &[PathBuf], cx: &App) -> bool {
        let snapshot = self.handle.snapshot();
        self.handle.cwd() == path
            // 新对话不能沿用另一空白草稿的工作区外访问权限。
            && snapshot.settings.mode == goldbot_core::types::AssistMode::Off
            && !self.stale
            && self.planned_tree.is_none()
            && !self.has_conversation()
            && self.drafts.returned.is_empty()
            && self.files.is_empty()
            && !self.attaching
            && !self.busy()
            && self.input.read(cx).value().is_empty()
            && snapshot.additional_directories == sources
    }

    pub(crate) fn can_delete(&self, cx: &App) -> Result<(), &'static str> {
        if self.stale {
            return Err("会话已更新，请重新加载后再删除。");
        }
        if let Some(reason) = self.close_blocker(cx) {
            return Err(reason);
        }
        if !self.has_conversation() {
            return Err("当前会话还没有历史记录，无需删除。");
        }
        Ok(())
    }
}

struct Goldesk {
    engine: CoreEngine,
    mcp: McpPolicy,
    workspace: workspace::WorkspaceState,
    preferences_saved: Option<async_channel::Receiver<()>>,
    restore: restore::Restore,
    permissions: permissions::Access,
    _conversation_watch: Task<()>,
    git: git_coordinator::GitCoordinator,
    chats: HashMap<String, Chat>,
    active: Option<String>,
    ui: ui_state::UiState,
    automations: automations::Automations,
    #[cfg(all(windows, target_arch = "x86_64"))]
    update: update::Status,
}

impl Goldesk {
    fn new(
        engine: CoreEngine,
        launch: Launch,
        mcp: McpPolicy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Goldesk");
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索项目和会话"));
        cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        let prefs = Preferences::load(engine.data_dir());
        if let Some(dark) = prefs.dark {
            Theme::change(
                if dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                },
                Some(window),
                cx,
            );
        }
        let (save, finished) = Preferences::writer(engine.data_dir().to_owned());
        cx.on_app_quit(|desk, cx| {
            let saved = desk.finish_saving(cx);
            async move {
                if saved.await.is_err() {
                    eprintln!("Goldesk 保存线程提前退出，无法确认工作现场和偏好已保存。");
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut desk = Self {
            _conversation_watch: Self::watch_conversations(engine.clone(), window, cx),
            restore: restore::Restore::new(engine.data_dir()),
            permissions: permissions::Access::load(engine.data_dir()),
            engine,
            mcp,
            workspace: workspace::WorkspaceState::new(prefs, save),
            preferences_saved: Some(finished),
            git: git_coordinator::GitCoordinator::default(),
            chats: HashMap::new(),
            active: None,
            ui: ui_state::UiState::new(focus, search),
            automations: automations::Automations::new(window, cx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            update: update::Status::Idle,
        };
        desk.observe_activity(window, cx);
        desk.start_scheduler(cx);
        desk.refresh(cx);
        desk.start_workspace(launch, window, cx);
        desk
    }

    fn restarting(&self) -> bool {
        #[cfg(all(windows, target_arch = "x86_64"))]
        return matches!(self.update, update::Status::Restarting);
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        false
    }

    fn chat(&self) -> Option<&Chat> {
        self.active.as_ref().and_then(|id| self.chats.get(id))
    }

    fn active_chat_mut(&mut self) -> Option<&mut Chat> {
        let id = self.active.as_deref()?;
        self.chats.get_mut(id)
    }

    fn showing_plugins(&self) -> bool {
        self.ui.showing_plugins()
    }

    // 在视图仍然可读时提交防抖中的草稿，并断开偏好队列，等待所有落盘任务完成。
    fn finish_saving(
        &mut self,
        cx: &App,
    ) -> impl Future<Output = Result<(), async_channel::RecvError>> + use<> {
        let pages = self.flush_pages(cx);
        let permissions = self.permissions.pending_save();
        self.workspace.close_saver();
        let finished = self.preferences_saved.take();
        async move {
            let saved = pages.recv().await;
            if let Some(permissions) = permissions {
                let _ = permissions.recv().await;
            }
            if let Some(finished) = finished {
                finished.recv().await?;
            }
            saved
        }
    }

    fn save_preferences(&self) {
        self.workspace.save_preferences();
    }

    pub fn visible_projects(&self) -> Vec<&Path> {
        self.workspace
            .visible_projects(self.chats.values().map(|c| c.handle.cwd()))
    }

    pub fn editor(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        let dir = chat.handle.cwd().to_path_buf();
        let launch =
            cx.background_spawn(async move { editor::open_editor(editor::Target::Project(&dir)) });
        cx.spawn(async move |this, cx| {
            if let Err(message) = launch.await {
                let _ = this.update(cx, |desk, cx| {
                    desk.ui.notice = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.terminal_drag = None;
        if let Some(chat) = self.active_chat_mut() {
            chat.toggle_terminal(w, cx);
            cx.notify();
        }
    }

    fn switch_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !Theme::global(cx).is_dark();
        self.workspace.prefs.dark = Some(dark);
        Theme::change(
            if dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        self.save_preferences();
        cx.notify();
    }
}

impl Render for Goldesk {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::get(cx);
        if self.restarting() {
            return col()
                .size_full()
                .items_center()
                .justify_center()
                .bg(p.bg)
                .text_color(p.text)
                .child("正在重启 Goldesk…");
        }
        let show_rail = !self.workspace.prefs.hide_sidebar;
        let mut root = col()
            .track_focus(&self.ui.focus)
            .size_full()
            .bg(p.rail)
            .text_color(p.text)
            .map(|el| {
                if cfg!(windows) {
                    el.font_family("Microsoft YaHei UI")
                } else {
                    el
                }
            })
            .text_size(px(14.))
            .line_height(px(22.))
            .capture_key_down(|ev, w, cx| {
                // 拖动时 Esc 只取消拖放，避免同时中断当前会话。
                if ev.keystroke.key == "escape" && cx.stop_active_drag(w) {
                    w.prevent_default();
                    cx.stop_propagation();
                }
            })
            .on_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.key(ev, window, cx)),
            )
            .child(self.title_bar(p, cx));
        if self.permissions.prompt.is_some() {
            return root.bg(p.bg).child(self.permission_prompt(p, cx));
        }
        if let Some(settings) = &self.ui.settings
            && !settings.is_plugins()
        {
            return root
                .bg(p.bg)
                .child(self.settings_page(settings, window, p, cx));
        }
        let mut content = row().flex_1().min_h_0().w_full().items_stretch();
        if show_rail {
            content = content.child(self.rail(p, cx));
        }
        let mut main = col()
            .flex_1()
            .bg(p.bg)
            .when(show_rail, |el| el.rounded_tl(px(11.)))
            .overflow_hidden();
        #[cfg(all(windows, target_arch = "x86_64"))]
        let update_notice = matches!(
            self.update,
            update::Status::RolledBack | update::Status::Available(_, Some(_))
        )
        .then(|| self.update.description());
        #[cfg(not(all(windows, target_arch = "x86_64")))]
        let update_notice = None::<String>;
        if let Some(msg) = update_notice.as_ref().or(self.ui.notice.as_ref()) {
            let dismiss = button("dismiss", "x", "关闭", p).test_support();
            main = main.child(
                row()
                    .p_2()
                    .mx_4()
                    .mt_2()
                    .rounded_lg()
                    .bg(p.warn.opacity(0.1))
                    .child(div().min_w_0().flex_1().child(msg.clone()))
                    .child(dismiss.on_click(cx.listener(|this, _, _, cx| {
                        #[cfg(all(windows, target_arch = "x86_64"))]
                        match &mut this.update {
                            update::Status::RolledBack => this.update = update::Status::Idle,
                            update::Status::Available(_, err) if err.is_some() => *err = None,
                            _ => this.ui.clear_notice(),
                        }
                        #[cfg(not(all(windows, target_arch = "x86_64")))]
                        {
                            this.ui.clear_notice();
                        }
                        cx.notify();
                    }))),
            );
        }
        main = if let Some(settings) = &self.ui.settings {
            main.child(self.plugins_page(settings, window, p, cx))
        } else if self.ui.activity {
            main.child(activity::view::page(self, window, p, cx))
        } else if self.automations.visible {
            main.child(self.automation_page(p, cx))
        } else {
            main.child(review::render_work_area(self, window, p, cx))
                .children(terminal::render_pane(self, window, p, cx))
        };
        #[cfg(all(windows, target_arch = "x86_64"))]
        if !show_rail && let Some(update) = update::button(self, p, cx) {
            main = main.child(row().flex_shrink_0().pl_2().pb_1().child(update));
        }
        root = root
            .relative()
            .child(content.child(main))
            .children(overlay::render(self, window, p, cx))
            .children(image_preview::render_overlay(self, p, cx));
        root
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if matches!(args.as_slice(),[flag] if flag=="--version"||flag=="-V") {
        println!("Goldesk {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    let Some((args, restarted)) = update::startup(args)? else {
        return Ok(());
    };
    let launch = Launch::parse(args)?;
    let engine = CoreEngine::start(CoreConfig::default())?;
    application().with_assets(assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        #[cfg(windows)]
        cx.set_app_identity("com.goldbot.goldesk", "Goldesk");
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1260.), px(820.)), cx)),
            window_min_size: Some(size(px(620.), px(500.))),
            app_id: Some("com.goldbot.goldesk".into()),
            ..TitleBar::window_options()
        };
        let on_quit = engine.clone();
        cx.on_app_quit(move |_| {
            let engine = on_quit.clone();
            async move {
                engine.shutdown().await;
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        open_window(options, cx, move |window, cx| {
            // 主窗口关闭前等待工具回收和提交结束，避免依赖平台退出时的有限等待时间。
            let closing = Rc::new(Cell::new(false));
            let on_close = engine.clone();
            let desk = cx.new(|cx| {
                let desk = Goldesk::new(engine, launch, McpPolicy::Local, window, cx);
                #[cfg(all(windows, target_arch = "x86_64"))]
                let desk = update::start(desk, restarted, cx);
                desk
            });
            let view = desk.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                if !closing.replace(true) {
                    let engine = on_close.clone();
                    let pages = view.update(cx, |desk, cx| desk.flush_pages(cx));
                    cx.spawn(async move |cx| {
                        engine.shutdown().await;
                        if let Ok(pages) = pages {
                            let _ = pages.recv().await;
                        }
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                }
                false
            });
            desk
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
