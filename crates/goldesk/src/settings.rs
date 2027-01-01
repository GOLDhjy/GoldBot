//! 只在设置页面的生命周期内持有输入字段。已保存的密钥永不回填。
mod memory;
mod models;
mod plugins;
mod project;
pub(crate) mod servers;
mod skills;
mod usage;
mod worktree;

use goldbot_core::{ManagedSkill, ProviderSettings, ServerSetting};
use gpui_kit::{
    component::{
        Theme,
        input::{InputState, TextareaState},
    },
    prelude::FluentBuilder,
    *,
};

use crate::{Goldesk, style::*};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    General,
    Models,
    Usage,
    Memory,
    Servers,
    Skills,
    Keys,
    Notifications,
}

// 两处侧栏使用同一个入口，MCP 与技能只在插件页内切换。
pub(super) const PLUGINS_ENTRY: (Page, &str, &str) = (Page::Servers, "blocks", "插件");

const PAGES: &[(Page, &str, &str)] = &[
    (Page::General, "sliders-horizontal", "通用"),
    (Page::Models, "box", "模型与凭据"),
    (Page::Usage, "chart-column", "Token 用量"),
    (Page::Memory, "brain", "项目记忆"),
    PLUGINS_ENTRY,
    (Page::Keys, "keyboard", "快捷键"),
    (Page::Notifications, "bell", "通知"),
];

pub struct Settings {
    page: Page,
    usage: Option<Entity<usage::Panel>>,
    name: Entity<InputState>,
    value: Entity<InputState>,
    secret: Entity<InputState>,
    body: Entity<TextareaState>,
    providers: Vec<ProviderSettings>,
    provider: usize,
    mcp: servers::Panel,
    notes: Vec<goldbot_core::MemoryEntry>,
    memory_draft: Option<memory::Draft>,
    servers: Vec<ServerSetting>,
    codex_servers: Vec<goldbot_core::CodexServerInfo>,
    skills: Vec<ManagedSkill>,
    library: Option<skills::Library>,
    add_menu: bool,
    catalog: bool,
    skill_error: Option<String>,
    busy: bool,
    notice: Option<String>,
    confirm: Option<Confirmation>,
}

enum Confirmation {
    Endpoint(String),
    Memory(usize),
    ReplaceMemory(
        goldbot_core::MemoryEntry,
        String,
        Option<goldbot_core::MemorySource>,
    ),
    RemoveServer(ServerSetting),
}

fn rail_width(w: &Window) -> Pixels {
    px(if w.viewport_size().width < px(850.) {
        164.
    } else {
        240.
    })
}

fn card(p: Palette) -> Div {
    col()
        .w_full()
        .border_1()
        .border_color(p.line)
        .rounded(px(14.))
        .p_4()
        .gap_3()
        .flex_shrink_0()
}

fn hint(text: impl Into<SharedString>, p: Palette) -> Div {
    div()
        .text_color(p.muted)
        .text_size(px(13.))
        .line_height(px(21.))
        .child(text.into())
}

fn entry(label: &'static str, description: impl Into<SharedString>, p: Palette) -> Div {
    row().w_full().gap_4().child(
        col()
            .flex_1()
            .gap_1()
            .child(div().font_weight(FontWeight::MEDIUM).child(label))
            .child(hint(description, p)),
    )
}

impl Settings {
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn blocks_update(&self) -> bool {
        self.busy
            || !matches!(
                self.page,
                Page::General | Page::Usage | Page::Keys | Page::Notifications
            )
    }

    pub fn blocks_navigation(&self, cx: &App) -> bool {
        self.busy
            || self.confirm.is_some()
            || self.memory_draft.is_some()
            || !self.mcp.browsing()
            || self.page == Page::Models
            || (self.page == Page::Memory && !self.name.read(cx).value().is_empty())
    }

    #[cfg(test)]
    pub fn memory_input(&self, cx: &App) -> String {
        self.name.read(cx).value().to_string()
    }

    pub fn busy(&self) -> bool {
        self.busy
    }
    pub fn is_plugins(&self) -> bool {
        self.library.is_some()
    }
    pub fn saving_provider(&self) -> bool {
        self.page == Page::Models && self.busy
    }
    pub fn cancel_confirmation(&mut self) -> bool {
        std::mem::take(&mut self.add_menu)
            || self.confirm.take().is_some()
            || std::mem::take(&mut self.catalog)
    }
}
impl Goldesk {
    pub fn setup_model(&mut self, name: &str, w: &mut Window, cx: &mut Context<Self>) {
        models::setup_model(self, name, w, cx);
    }

    pub fn plugins_page(
        &self,
        s: &Settings,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        plugins::plugins_page(self, s, w, p, cx)
    }

    pub fn show_settings(&mut self, page: Page, w: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading || self.ui.settings.as_ref().is_some_and(Settings::busy) {
            return;
        }
        let plugins = matches!(page, Page::Skills | Page::Servers);
        if plugins {
            self.ui.activity = false;
            self.automations.visible = false;
        }
        self.ui.dismiss_menu();
        self.ui.searching = false;
        let providers = self.engine.provider_settings();
        let active = self
            .chat()
            .map(|c| c.handle.snapshot().settings.backend.backend_label());
        let provider = providers
            .iter()
            .position(|v| Some(v.name) == active)
            .or_else(|| providers.iter().position(|v| v.is_default))
            .unwrap_or(0);
        let (name, value) = match page {
            Page::Models => ("模型 ID", "https://example.com/v1"),
            Page::Servers => ("MCP 服务器名称", "例如 npx 或可执行文件路径"),
            Page::Skills => ("技能名，例如 review-code", "一句话说明用途"),
            Page::Memory => ("要记住的内容，最多 120 个字符", ""),
            _ => ("", ""),
        };
        let mut state = Settings {
            page,
            usage: (page == Page::Usage).then(|| cx.new(|cx| usage::Panel::new(self, w, cx))),
            providers,
            provider,
            name: cx.new(|cx| InputState::new(w, cx).placeholder(name)),
            value: cx.new(|cx| InputState::new(w, cx).placeholder(value)),
            secret: cx.new(|cx| {
                InputState::new(w, cx)
                    .masked(true)
                    .placeholder("留空保留现有密钥")
            }),
            body: cx.new(|cx| {
                TextareaState::new(w, cx)
                    .rows(7)
                    .placeholder("输入技能说明或编辑 SKILL.md")
            }),
            mcp: servers::Panel::new(plugins, w, cx),
            notes: vec![],
            memory_draft: None,
            servers: vec![],
            codex_servers: vec![],
            skills: vec![],
            library: plugins.then(|| skills::Library::new(w, cx)),
            add_menu: false,
            catalog: false,
            skill_error: None,
            busy: false,
            notice: None,
            confirm: None,
        };
        if page == Page::Models {
            state.pick_provider(provider, w, cx);
        }
        if let Some(panel) = &state.usage {
            w.focus(&panel.read(cx).focus.clone(), cx);
        } else {
            w.focus(&self.ui.focus, cx);
        }
        self.ui.settings = Some(state);
        if matches!(page, Page::Memory | Page::Servers | Page::Skills) {
            project::run_job(self, project::Job::Load, w, cx);
        }
        self.follow_notification(w, cx);
        cx.notify();
    }

    pub fn hide_settings(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.ui.settings.as_ref().is_some_and(Settings::busy) {
            return;
        }
        self.ui.settings = None;
        self.focus_content(w, cx);
        self.sync_activity(w, cx);
        cx.notify();
    }

    pub fn settings_page(
        &self,
        s: &Settings,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut rail = col()
            .h_full()
            .w(rail_width(w))
            .flex_shrink_0()
            .bg(p.rail)
            .p_3()
            .gap_1()
            .text_size(px(14.))
            .child(
                control("back-settings", p)
                    .gap_2()
                    .mb_4()
                    .child(icon("arrow-left", 16.))
                    .child("返回对话")
                    .test_support()
                    .on_click(cx.listener(|this, _, w, cx| this.hide_settings(w, cx))),
            );
        let mut heading = "";
        for (i, &(page, glyph, label)) in PAGES.iter().enumerate() {
            if page == s.page {
                heading = label;
            }
            rail = rail.child(
                control(("setting", i), p)
                    .h(px(36.))
                    .gap_3()
                    .child(icon(glyph, 17.))
                    .child(label)
                    .when(page == s.page, |el| el.bg(p.selected))
                    .on_click(cx.listener(move |this, _, w, cx| this.show_settings(page, w, cx)))
                    .test_support(),
            );
        }
        rail = rail
            .child(div().flex_1())
            .child(hint(concat!("Goldesk  ", env!("CARGO_PKG_VERSION")), p));
        #[cfg(all(windows, target_arch = "x86_64"))]
        if s.page == Page::General {
            rail = rail.children(crate::update::button(self, p, cx));
        }
        let mut area = self.preferences_content(s, heading, p, cx);
        if let Some(action) = &s.confirm {
            area = area.child(self.settings_confirmation(s, action, p, cx));
        }
        row()
            .items_stretch()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(rail)
            .child(area)
    }

    fn preferences_content(
        &self,
        s: &Settings,
        heading: &'static str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut content = col()
            .w_full()
            .max_w(px(if s.page == Page::Usage {
                usage::WIDTH
            } else {
                700.
            }))
            .gap_4()
            .pt_6()
            .pb_8()
            .flex_shrink_0()
            .child(
                div()
                    .text_size(px(23.))
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(32.))
                    .mb_2()
                    .child(heading),
            );
        let project = s.page == Page::Memory;
        if project {
            if let Some(chat) = self.chat() {
                let cwd = goldbot_core::paths::display_path(chat.handle.cwd())
                    .display()
                    .to_string();
                content =
                    content.child(
                        row()
                            .gap_2()
                            .child(icon("folder", 16.))
                            .child(
                                col()
                                    .flex_1()
                                    .child(div().truncate().child(
                                        self.workspace.prefs.project_name(chat.handle.cwd()),
                                    ))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(12.))
                                            .text_color(p.muted)
                                            .child(cwd),
                                    ),
                            )
                            .child(
                                button("refresh-settings", "refresh-cw", "重新读取配置", p)
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        project::run_job(this, project::Job::Load, w, cx)
                                    })),
                            ),
                    );
            } else {
                content = content.child(hint("返回对话，先打开一个项目。", p));
            }
        }
        if s.busy {
            content = content.child(hint("处理中…", p));
        }
        if let Some(text) = &s.notice {
            content = content.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(p.accent.opacity(0.08))
                    .child(text.clone()),
            );
        }
        if !project || self.chat().is_some() {
            content = content.child(match s.page {
                Page::General => self.general(p, cx),
                Page::Models => s.models(p, cx),
                Page::Usage => col().child(s.usage.as_ref().unwrap().clone()),
                Page::Keys => self.keys(p, cx),
                Page::Notifications => self.notification_settings(p, cx),
                Page::Memory => memory::memory_form(self, s, p, cx),
                Page::Servers | Page::Skills => unreachable!(),
            });
        }
        col().flex_1().h_full().child(
            col()
                .id(("preferences", s.page as usize))
                .flex_1()
                .overflow_y_scroll()
                .px_6()
                .items_center()
                .child(content),
        )
    }

    fn settings_confirmation(
        &self,
        s: &Settings,
        action: &Confirmation,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = match action {
            Confirmation::Endpoint(url) => {
                format!("确认将此供应商的请求和密钥发送到 {url}？请核对地址与协议。")
            }
            Confirmation::Memory(i) => format!("从项目记忆中移除此条内容？\n{}", s.notes[*i].text),
            Confirmation::ReplaceMemory(old, text, _) => format!(
                "确认替换项目规则？旧条目将保留并失效，新条目按关联使用。\n原规则　{}\n新规则　{text}",
                old.text
            ),
            Confirmation::RemoveServer(server) => {
                format!("从项目配置中移除“{}”？当前会话不受影响。", server.name)
            }
        };
        col()
            .flex_shrink_0()
            .border_t_1()
            .border_color(p.line)
            .bg(p.field)
            .p_4()
            .gap_2()
            .child(
                div()
                    .id("settings-confirm")
                    .max_h(px(95.))
                    .overflow_y_scroll()
                    .child(label),
            )
            .child(
                row()
                    .gap_3()
                    .justify_end()
                    .child(
                        control("cancel-setting", p)
                            .test_support()
                            .child("取消")
                            .on_click(cx.listener(|this, _, w, cx| {
                                if let Some(s) = &mut this.ui.settings {
                                    s.confirm = None;
                                }
                                this.follow_notification(w, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        primary("confirm-setting", "确认", p)
                            .on_click(cx.listener(|this, _, w, cx| {
                                let Some(s) = &mut this.ui.settings else {
                                    return;
                                };
                                match s.confirm.take() {
                                    Some(Confirmation::Endpoint(url)) => {
                                        models::save_provider(this, Some(url), w, cx)
                                    }
                                    Some(Confirmation::Memory(i)) => {
                                        let note = s.notes[i].clone();
                                        project::run_job(
                                            this,
                                            project::Job::RemoveNote(note),
                                            w,
                                            cx,
                                        );
                                    }
                                    Some(Confirmation::ReplaceMemory(old, text, source)) => {
                                        project::run_job(
                                            this,
                                            project::Job::Replace(old, text, source),
                                            w,
                                            cx,
                                        );
                                    }
                                    Some(Confirmation::RemoveServer(spec)) => {
                                        project::run_job(
                                            this,
                                            project::Job::Server(spec, None),
                                            w,
                                            cx,
                                        );
                                    }
                                    None => {}
                                }
                                cx.notify();
                            }))
                            .test_support(),
                    ),
            )
    }

    fn notification_settings(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        use crate::notifications::Preferences;
        if !cfg!(any(windows, test)) {
            return card(p).child("桌面通知").child(hint(
                "此平台暂不支持桌面通知，可在 Activity 查看任务进展。",
                p,
            ));
        }
        let prefs = &self.workspace.prefs.notifications;
        let toggle = |id: &'static str,
                      label: &'static str,
                      value: bool,
                      field: fn(&mut Preferences) -> &mut bool,
                      cx: &mut Context<Self>| {
            hit(id)
                .role(Role::Switch)
                .aria_label(label)
                .aria_toggled(if value { Toggled::True } else { Toggled::False })
                .child(switch_track(value, p))
                .on_click(cx.listener(move |desk, _, _, cx| {
                    let enabled = field(&mut desk.workspace.prefs.notifications);
                    *enabled = !*enabled;
                    desk.save_preferences();
                    desk.dismiss_expired(cx);
                    cx.notify();
                }))
                .test_support()
        };
        let mut section = card(p).child(entry("桌面通知", "窗口失焦或最小化时提醒。", p).child(
            toggle(
                "notifications",
                "桌面通知",
                prefs.enabled,
                |s| &mut s.enabled,
                cx,
            ),
        ));
        if prefs.enabled {
            for (label, button) in [
                (
                    "待审批",
                    toggle(
                        "notify-approvals",
                        "待审批",
                        prefs.approvals,
                        |s| &mut s.approvals,
                        cx,
                    ),
                ),
                (
                    "待回答",
                    toggle(
                        "notify-questions",
                        "待回答",
                        prefs.questions,
                        |s| &mut s.questions,
                        cx,
                    ),
                ),
                (
                    "任务完成",
                    toggle(
                        "notify-completed",
                        "任务完成",
                        prefs.completed,
                        |s| &mut s.completed,
                        cx,
                    ),
                ),
                (
                    "任务失败",
                    toggle(
                        "notify-failed",
                        "任务失败",
                        prefs.failed,
                        |s| &mut s.failed,
                        cx,
                    ),
                ),
            ] {
                section = section.child(
                    row()
                        .pl_4()
                        .text_size(px(13.))
                        .child(label)
                        .child(div().flex_1())
                        .child(button),
                );
            }
            if prefs.completed {
                section = section.child(
                    entry(
                        "显示最终回复预览",
                        "任务完成时，系统通知可能显示回复的前 80 个字符。锁屏或共享屏幕时，其他人也可能看到。",
                        p,
                    )
                    .child(toggle(
                        "notify-preview",
                        "显示最终回复预览",
                        prefs.preview,
                        |s| &mut s.preview,
                        cx,
                    )),
                );
            }
        }
        section
    }

    fn general(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let dark = Theme::global(cx).is_dark();
        let mut size = row().gap_2();
        for n in [13u8, 15, 17, 19] {
            size = size.child(
                control(("font", n as usize), p)
                    .child(n.to_string())
                    .when(n as f32 == self.workspace.prefs.font(), |el| {
                        el.bg(p.selected)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.workspace.prefs.text_size = Some(n);
                        for chat in this.chats.values() {
                            chat.scroll.remeasure();
                        }
                        this.save_preferences();
                        cx.notify();
                    })),
            );
        }
        let mut panel = col().gap_4().child(
            card(p)
                .child(
                    entry("外观", "桌面主题会保存在本机。", p).child(
                        control("setting-theme", p)
                            .bg(p.rail)
                            .child(icon(if dark { "moon" } else { "sun" }, 16.))
                            .child(if dark { "深色" } else { "浅色" })
                            .on_click(cx.listener(|this, _, w, cx| this.switch_theme(w, cx))),
                    ),
                )
                .child(entry("对话字号", "调整正文和输入区。", p).child(size))
                .child(
                    div()
                        .rounded_lg()
                        .p_3()
                        .bg(p.rail)
                        .text_size(px(self.workspace.prefs.font()))
                        .child("在同一个项目里继续上次的工作。"),
                ),
        );
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            let enabled = !self.workspace.prefs.disable_update_checks;
            let mut check = control("check-update", p).bg(p.rail).child("检查更新");
            if self.update.busy() {
                check = check.opacity(0.5);
            } else {
                check =
                    check.on_click(cx.listener(|this, _, _, cx| crate::update::check(this, cx)));
            }
            panel = panel.child(
                card(p)
                    .child(
                        entry("启动时自动检查更新", "从 GitHub 检查 Windows 正式版。", p).child(
                            hit("auto-update")
                                .role(Role::Switch)
                                .aria_label("启动时自动检查更新")
                                .aria_toggled(if enabled {
                                    Toggled::True
                                } else {
                                    Toggled::False
                                })
                                .child(switch_track(enabled, p))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.workspace.prefs.disable_update_checks =
                                        !this.workspace.prefs.disable_update_checks;
                                    this.save_preferences();
                                    cx.notify();
                                }))
                                .test_support(),
                        ),
                    )
                    .child(
                        entry(
                            concat!("Goldesk ", env!("CARGO_PKG_VERSION")),
                            self.update.description(),
                            p,
                        )
                        .child(check.test_support()),
                    ),
            );
        }
        panel = panel.child(worktree::render_location(self, p, cx));
        if let Some(chat) = self.chat() {
            use crate::composer::{MODES, mode_info};
            let mode = chat.handle.snapshot().settings.mode;
            let mut options = row().gap_2().flex_wrap();
            for (i, value) in MODES.into_iter().enumerate() {
                let (glyph, name, _) = mode_info(value);
                options = options.child(
                    control(("mode", i), p)
                        .child(icon(glyph, 15.))
                        .child(name)
                        .when(mode == value, |el| el.bg(p.selected))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_mode(value, cx);
                        }))
                        .test_support(),
                );
            }
            panel = panel.child(card(p).child("当前会话权限").child(options)
                .child(hint("计划模式可只读访问工作区内外文件，禁止写入和执行命令。", p))
                .child(hint("需要审批时，编辑及访问工作区外文件前会询问。Shell 和项目验证命令每次都须单独批准，可能以当前账户权限读写项目外文件。", p))
                .child(hint("完全访问可按当前用户权限直接读写工作区内外文件、执行命令，仅用于可信任务。切换模式会清除外部目录授权。", p)));
        }
        let mut defaults = row().gap_2().flex_wrap();
        let remember = self.permissions.policy.remember;
        for (i, value) in crate::composer::MODES.into_iter().enumerate() {
            let (glyph, name, _) = crate::composer::mode_info(value);
            defaults = defaults.child(
                control(("default-mode", i), p)
                    .child(icon(glyph, 15.))
                    .child(name)
                    .when(self.permissions.policy.default == value, |el| {
                        el.bg(p.selected)
                    })
                    .on_click(cx.listener(move |desk, _, _, cx| desk.default_mode(value, cx)))
                    .test_support(),
            );
        }
        panel = panel.child(
            card(p)
                .child("本机默认权限")
                .child(defaults)
                .child(hint(
                    if self.permissions.policy.pending() {
                        "完全访问尚待确认。确认前保持需要审批。"
                    } else {
                        "用于新对话和没有单独选择权限的旧对话。更改默认值不影响已打开的会话。"
                    },
                    p,
                ))
                .child(
                    entry(
                        "记住每个会话的权限",
                        "关闭会清除单独记住的完全访问。重开后沿用默认值，保留明确降权和计划模式。",
                        p,
                    )
                    .child(
                        hit("remember-modes")
                            .role(Role::Switch)
                            .aria_label("记住每个会话的权限")
                            .aria_toggled(if remember {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .child(switch_track(remember, p))
                            .on_click(cx.listener(|desk, _, _, cx| desk.toggle_mode_memory(cx)))
                            .test_support(),
                    ),
                )
                .when_some(self.permissions.error, |el, error| {
                    el.child(hint(error, p).text_color(p.warn))
                }),
        );
        let restore = !self.workspace.prefs.disable_restore;
        panel = panel.child(
            card(p).child(
                entry(
                    "恢复工作现场",
                    "仅本机保存上次对话、输入框文字和阅读位置。关闭会清除记录。",
                    p,
                )
                .child(
                    row()
                        .gap_2()
                        .child(
                            control("clear-restore", p)
                                .bg(p.rail)
                                .child("清除记录")
                                .on_click(cx.listener(|desk, _, _, cx| desk.clear_restore(cx)))
                                .test_support(),
                        )
                        .child(
                            hit("toggle-restore")
                                .role(Role::Switch)
                                .aria_label("恢复工作现场")
                                .aria_toggled(if restore {
                                    Toggled::True
                                } else {
                                    Toggled::False
                                })
                                .child(switch_track(restore, p))
                                .on_click(cx.listener(|desk, _, _, cx| desk.toggle_restore(cx)))
                                .test_support(),
                        ),
                ),
            ),
        );
        panel.child(
            card(p)
                .child("共享数据目录")
                .child(hint(
                    goldbot_core::paths::display_path(self.engine.data_dir())
                        .display()
                        .to_string(),
                    p,
                ))
                .child(
                    row().child(
                        control("data-dir", p)
                            .child(icon("folder-open", 16.))
                            .child("打开文件夹")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.open_with_system(this.engine.data_dir())
                            })),
                    ),
                ),
        )
    }

    fn keys(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let modifier = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl"
        };
        let mut list = card(p).child(
            entry("发送消息", "切换发送快捷键，Shift + Enter 始终换行。", p).child(
                control("shortcut-send", p)
                    .bg(p.rail)
                    .child(if self.workspace.prefs.ctrl_enter {
                        format!("{modifier} + Enter")
                    } else {
                        "Enter".into()
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workspace.prefs.ctrl_enter = !this.workspace.prefs.ctrl_enter;
                        for c in this.chats.values() {
                            c.input.update(cx, |s, cx| {
                                s.set_submit_on_enter(!this.workspace.prefs.ctrl_enter, cx)
                            });
                        }
                        this.save_preferences();
                        cx.notify();
                    })),
            ),
        );
        for (title, key) in [
            ("引用文件和文件夹", "U"),
            ("复制选中的消息文字", "C"),
            ("新建对话", "N"),
            ("创建项目", "O"),
            ("搜索会话", "K"),
            ("切换侧栏", "B"),
            ("审查变更", "J"),
            ("显示终端", "`"),
            ("设置", ","),
        ] {
            list = list.child(
                row()
                    .justify_between()
                    .child(title)
                    .child(hint(format!("{modifier} + {key}"), p)),
            );
        }
        for (title, key) in [
            ("添加内容或搜索项目路径", "@"),
            ("打开快捷命令", "/"),
            ("选择技能", "$"),
            ("选择候选项", "↑ ↓"),
            ("使用当前对话最新的模型错误恢复操作", "Alt + R"),
            ("在输入框首行或末行翻看已发送的消息", "↑ ↓"),
            ("补全输入", "Tab"),
        ] {
            list = list.child(row().justify_between().child(title).child(hint(key, p)));
        }
        list.child(
            row()
                .justify_between()
                .child("关闭菜单或停止当前任务")
                .child(hint("Esc", p)),
        )
    }
}
