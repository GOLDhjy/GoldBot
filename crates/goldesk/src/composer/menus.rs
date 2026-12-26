//! 按钮菜单和补全都浮在对话上方，不参与消息区或输入框的高度计算。
use std::{cell::Cell, rc::Rc};

use gpui_kit::{base::ElementExt, component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Goldesk, style::*};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Menu {
    Model,
    Open,
    Thinking,
    Mode,
    Project,
    More,
    Commands,
    Files,
    Workspace,
    WorkspaceProjects,
    Environment,
    TreeBranch,
    Thread,
    Rename,
    Clear,
    Undo,
    Reload,
}
impl Menu {
    fn width(self) -> f32 {
        match self {
            Self::Mode => 192.,
            Self::Thinking => 166.,
            Self::Model => 300.,
            Self::Open => 195.,
            Self::Project
            | Self::Workspace
            | Self::WorkspaceProjects
            | Self::Environment
            | Self::TreeBranch => 320.,
            Self::More => 216.,
            Self::Thread => 190.,
            _ => unreachable!("仅按钮下拉菜单需要固定宽度"),
        }
    }

    pub fn thread(self) -> bool {
        matches!(self, Self::Rename | Self::Clear | Self::Undo | Self::Reload)
    }
}

impl Goldesk {
    pub fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = if self.menu == Some(menu) {
            None
        } else {
            if menu.picker() {
                self.start_picker(menu);
            }
            Some(menu)
        };
        cx.notify();
    }

    pub fn menu_trigger(
        &self,
        menu: Menu,
        trigger: Stateful<Div>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let trigger = trigger
            .on_click(cx.listener(move |this, _, w, cx| {
                if menu.picker()
                    && let Some(chat) = this.chat()
                {
                    chat.input.update(cx, |s, cx| s.focus(w, cx));
                }
                if menu == Menu::Workspace {
                    this.workspace_menu(cx)
                } else {
                    this.toggle_menu(menu, cx)
                }
            }))
            .test_support();
        let menu = match (menu, self.menu) {
            (
                Menu::Workspace,
                Some(child @ (Menu::TreeBranch | Menu::Environment | Menu::WorkspaceProjects)),
            ) => child,
            _ => menu,
        };
        if self.menu != Some(menu) {
            return trigger;
        }

        // 记录按钮的实际范围，避免点击同一按钮时先触发外部关闭，再次把菜单打开。
        let rect = Rc::new(Cell::new(Bounds::default()));
        let origin = rect.clone();
        let right = matches!(menu, Menu::Model | Menu::Thinking | Menu::Open);
        let below = matches!(menu, Menu::Project | Menu::Thread | Menu::Open);
        let anchor = if below && right {
            Anchor::TopRight
        } else if below {
            Anchor::TopLeft
        } else if right {
            Anchor::BottomRight
        } else {
            Anchor::BottomLeft
        };
        let popup = self
            .menu_panel(menu, p, cx)
            .w(px(menu.width()))
            .flex_shrink_0()
            .id("popup")
            .occlude()
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if !origin.get().contains(&event.position) && this.menu == Some(menu) {
                    this.menu = None;
                    cx.notify();
                }
            }))
            .test_support();
        trigger
            .relative()
            .bg(p.hover)
            .on_prepaint(move |bounds, _, _| rect.set(bounds))
            .child(
                div()
                    .absolute()
                    .size_0()
                    .map(|el| if right { el.right_0() } else { el.left_0() })
                    .map(|el| if below { el.bottom_0() } else { el.top_0() })
                    .child(
                        deferred(
                            anchored()
                                .anchor(anchor)
                                .offset(point(px(0.), px(if below { 5. } else { -5. })))
                                .snap_to_window_with_margin(px(8.))
                                .child(popup),
                        )
                        .with_priority(2),
                    ),
            )
    }

    pub fn suggestions_popup(&self, p: Palette, cx: &mut Context<Self>) -> Option<Deferred> {
        let menu = self
            .menu
            .filter(|m| matches!(m, Menu::Commands | Menu::Files))?;
        let panel = self
            .menu_panel(menu, p, cx)
            .absolute()
            .left_0()
            .bottom(relative(1.))
            .mb(px(6.))
            .w_full()
            .id("suggestions")
            .occlude()
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                if this.menu == Some(menu) {
                    this.menu = None;
                    this.suggestions = Default::default();
                    cx.notify();
                }
            }))
            .test_support();
        Some(deferred(panel).with_priority(2))
    }

    fn menu_panel(&self, menu: Menu, p: Palette, cx: &mut Context<Self>) -> Div {
        let chat = self.chat().unwrap();
        let snapshot = chat.handle.snapshot();
        let mut items = col()
            .id(("options", menu as usize))
            .w_full()
            .overflow_y_scroll()
            .max_h(px(match menu {
                // 最小窗口的输入框展开到八行时，补全区仍可容纳五行和标题。
                Menu::Files => 155.,
                Menu::Commands => 248.,
                Menu::Model => 231.,
                _ => 256.,
            }));
        let choice = |i: usize, name: String, selected: bool| {
            control(("option", i), p)
                .h(px(32.))
                .w_full()
                .child(div().min_w_0().truncate().flex_1().child(name))
                .when(selected, |el| el.child(icon("check", 15.)))
                .test_support()
        };
        let heading = match menu {
            Menu::Open => {
                items = items
                    .child(
                        control("editor", p)
                            .child(icon("square-code", 15.))
                            .child("在编辑器中打开")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.menu = None;
                                this.editor(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        control("reveal", p)
                            .child(icon("folder-open", 15.))
                            .child("打开项目文件夹")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.menu = None;
                                if let Some(chat) = this.chat() {
                                    cx.open_with_system(chat.handle.cwd());
                                }
                                cx.notify();
                            })),
                    );
                ""
            }
            Menu::Model | Menu::Mode | Menu::Thinking | Menu::TreeBranch => {
                items = self.picker_items(menu, items, p, cx);
                match menu {
                    Menu::Model => "选择模型",
                    Menu::Thinking => "推理强度",
                    Menu::TreeBranch => "选择基础分支",
                    _ => "",
                }
            }
            Menu::Environment => {
                items = items
                    .child(
                        control("env-back", p)
                            .w_full()
                            .text_color(p.muted)
                            .child(icon("chevron-left", 15.))
                            .child("本地环境")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Workspace, cx)),
                            )
                            .test_support(),
                    )
                    .child(self.local_environment(chat, p, cx));
                ""
            }
            Menu::Workspace => {
                items = self.worktree_menu(items, chat, p, cx);
                if chat.history.lines.is_empty() {
                    "更多设置"
                } else {
                    "本地工作区"
                }
            }
            Menu::Project | Menu::WorkspaceProjects => {
                for (i, path) in self.visible_projects().into_iter().enumerate() {
                    let name = self.prefs.project_name(path);
                    let full = goldbot_core::paths::display_path(path)
                        .display()
                        .to_string();
                    let path = path.to_owned();
                    items = items.child(
                        control(("option", i), p)
                            .h(px(46.))
                            .w_full()
                            .child(
                                col().flex_1().child(div().truncate().child(name)).child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.))
                                        .text_color(p.muted)
                                        .child(full.clone()),
                                ),
                            )
                            .when(path == self.prefs.project_root(&snapshot.cwd), |el| {
                                el.child(icon("check", 15.))
                            })
                            .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.menu = None;
                                this.open(path.clone(), None, w, cx)
                            }))
                            .test_support(),
                    );
                }
                items = items.child(
                    control("add", p)
                        .child(icon("folder-plus", 16.))
                        .child("创建项目")
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.menu = None;
                            this.pick_project(w, cx)
                        })),
                );
                "新对话所在项目"
            }
            Menu::More => {
                items = items
                    .child(
                        control("attachment", p)
                            .child(icon("paperclip", 16.))
                            .child("添加图片或文本文件")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                    )
                    .child(
                        choice(0, "注入项目记忆".into(), snapshot.use_memory)
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_memory(cx))),
                    )
                    .child(
                        choice(1, "压缩上下文".into(), false)
                            .on_click(cx.listener(|this, _, _, cx| this.compact_context(cx))),
                    )
                    .child(
                        choice(2, "复制终端续聊命令".into(), false)
                            .on_click(cx.listener(|this, _, _, cx| this.copy_resume(cx))),
                    );
                ""
            }
            Menu::Thread | Menu::Rename | Menu::Undo | Menu::Clear | Menu::Reload => {
                return self.thread_panel(menu, p, cx);
            }
            Menu::Commands | Menu::Files => {
                items = self.suggestion_list(items, p, cx);
                if self.suggestions.adding() {
                    "添加"
                } else if menu == Menu::Files {
                    "文件和文件夹"
                } else if self.suggestions.skills() {
                    "选择技能"
                } else {
                    "快捷命令"
                }
            }
        };
        col()
            .bg(p.field)
            .p(px(5.))
            .rounded(px(13.))
            .border_1()
            .border_color(p.line.opacity(0.78))
            .shadow_md()
            .text_color(p.text)
            .text_size(px(13.))
            .line_height(px(19.))
            .font_weight(FontWeight::NORMAL)
            .when(!heading.is_empty(), |el| {
                el.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_size(px(12.))
                        .text_color(p.muted)
                        .child(heading),
                )
            })
            .child(items)
            .when(menu == Menu::Model, |el| {
                let mut footer = col().pt_1().mt_1().border_t_1().border_color(p.line);
                let refreshing = self.picker.refreshing.as_ref().map(|(name, _)| *name);
                for (i, &name) in self.picker.refreshable.iter().enumerate() {
                    footer = footer.child(Self::refresh_models_button(
                        i,
                        name,
                        refreshing == Some(name),
                        p,
                        cx,
                    ));
                }
                el.child(
                    footer.child(
                        control("configure-model", p)
                            .child(icon("settings", 14.))
                            .child("模型与凭据")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.show_settings(crate::settings::Page::Models, w, cx)
                            }))
                            .test_support(),
                    ),
                )
            })
    }
}
