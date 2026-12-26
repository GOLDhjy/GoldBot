#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod archive;
mod attachments;
mod automations;
mod composer;
mod conversation;
mod editor;
mod image_preview;
mod interaction;
mod navigation;
mod preferences;
mod projects;
mod pty;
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
#[cfg(test)]
mod ui_tests;
#[cfg(all(windows, target_arch = "x86_64"))]
mod update;
mod workers;
mod worktree;

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::mpsc::Sender,
};

use goldbot_core::{CoreConfig, CoreEngine, McpPolicy, SessionHandle, SessionInfo};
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
    recall: Option<composer::Recall>,
    scroll: ListState,
    history: timeline::Timeline,
    files: Vec<attachments::Attachment>,
    attaching: bool,
    answer: Option<interaction::AnswerForm>,
    rename: Entity<InputState>,
    undo_files: Vec<(PathBuf, bool)>,
    stale: bool,
    changing: bool,
    review: Option<Entity<review::Review>>,
    show_review: bool,
    summary: summary::Summary,
    terminal: Option<Entity<terminal::Terminal>>,
    show_terminal: bool,
    trees: Option<Result<std::sync::Arc<goldbot_core::tools::git::Worktrees>, String>>,
    planned_tree: Option<worktree::Plan>,
    checking_git: bool,
    unread: bool,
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
        }
        self.history.notice = Some(error.to_string());
    }
}

struct Goldesk {
    engine: CoreEngine,
    mcp: McpPolicy,
    prefs: Preferences,
    save: Option<Sender<Preferences>>,
    sessions: Vec<SessionInfo>,
    refreshing: bool,
    refresh_again: bool,
    chats: HashMap<String, Chat>,
    active: Option<String>,
    loading: bool,
    review_drag: Option<Pixels>,
    focus: FocusHandle,
    search: Entity<InputState>,
    searching: bool,
    collapsed: HashSet<PathBuf>,
    shown: HashMap<PathBuf, usize>,
    project_popup: Option<projects::Popup>,
    image_preview: Option<image_preview::ImagePreview>,
    notice: Option<String>,
    back: Vec<String>,
    forward: Vec<String>,
    menu: Option<composer::Menu>,
    picker: composer::Picker,
    suggestions: suggestions::Suggestions,
    settings: Option<settings::Settings>,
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
        // 断开偏好队列后等待最后一次写入，关闭窗口时也要保留刚更改的置顶和主题。
        cx.on_app_quit(move |desk, _| {
            desk.save.take();
            let finished = finished.clone();
            async move {
                let _ = finished.recv().await;
            }
        })
        .detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut desk = Self {
            focus,
            engine,
            mcp,
            prefs,
            save: Some(save),
            sessions: Vec::new(),
            refreshing: false,
            refresh_again: false,
            chats: HashMap::new(),
            active: None,
            loading: false,
            review_drag: None,
            search,
            searching: false,
            collapsed: HashSet::new(),
            shown: HashMap::new(),
            project_popup: None,
            image_preview: None,
            notice: None,
            back: vec![],
            forward: vec![],
            menu: None,
            picker: Default::default(),
            suggestions: Default::default(),
            settings: None,
            automations: automations::Automations::new(window, cx),
            #[cfg(all(windows, target_arch = "x86_64"))]
            update: update::Status::Idle,
        };
        desk.start_scheduler(cx);
        desk.refresh(cx);
        if let Some(path) = launch
            .project
            .or_else(|| desk.prefs.projects.first().cloned())
        {
            desk.open(path, launch.session, window, cx);
        }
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

    fn save_preferences(&self) {
        if let Some(save) = &self.save {
            let _ = save.send(self.prefs.clone());
        }
    }

    fn switch_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dark = !Theme::global(cx).is_dark();
        self.prefs.dark = Some(dark);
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
        let show_rail = !self.prefs.hide_sidebar;
        let mut root = col()
            .track_focus(&self.focus)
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
        if let Some(settings) = &self.settings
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
        if let Some(msg) = update_notice.as_ref().or(self.notice.as_ref()) {
            main = main.child(
                row()
                    .p_2()
                    .mx_4()
                    .mt_2()
                    .rounded_lg()
                    .bg(p.warn.opacity(0.1))
                    .child(div().min_w_0().flex_1().child(msg.clone()))
                    .child(button("dismiss", "x", "关闭", p).on_click(cx.listener(
                        |this, _, _, cx| {
                            #[cfg(all(windows, target_arch = "x86_64"))]
                            match &mut this.update {
                                update::Status::RolledBack => this.update = update::Status::Idle,
                                update::Status::Available(_, err) if err.is_some() => *err = None,
                                _ => this.notice = None,
                            }
                            #[cfg(not(all(windows, target_arch = "x86_64")))]
                            {
                                this.notice = None;
                            }
                            cx.notify();
                        },
                    ))),
            );
        }
        main = if let Some(settings) = &self.settings {
            main.child(self.plugins_page(settings, window, p, cx))
        } else if self.automations.visible {
            main.child(self.automation_page(p, cx))
        } else {
            main.child(self.work_area(window, p, cx))
                .children(self.terminal_area(window, p, cx))
        };
        #[cfg(all(windows, target_arch = "x86_64"))]
        if !show_rail && let Some(update) = self.update_button(p, cx) {
            main = main.child(row().flex_shrink_0().pl_2().pb_1().child(update));
        }
        root = root
            .relative()
            .child(content.child(main))
            .children(self.project_overlay(window, p, cx))
            .children(self.image_overlay(p, cx));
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
            window.on_window_should_close(cx, move |_, cx| {
                if !closing.replace(true) {
                    let engine = on_close.clone();
                    cx.spawn(async move |cx| {
                        engine.shutdown().await;
                        cx.update(|cx| cx.quit());
                    })
                    .detach();
                }
                false
            });
            cx.new(|cx| {
                let desk = Goldesk::new(engine, launch, McpPolicy::Local, window, cx);
                #[cfg(all(windows, target_arch = "x86_64"))]
                let desk = desk.start_updates(restarted, cx);
                desk
            })
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    Ok(())
}
