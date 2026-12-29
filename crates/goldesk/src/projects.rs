//! 项目移除只改变桌面导航。按工作区完整路径区分同名目录，不删除会话或文件。
use std::{
    cell::Cell,
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
};

use goldbot_core::{SessionHandle, SessionInfo, paths::display_path};
use gpui_kit::{base::ElementExt, component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Goldesk, style::*};

mod editor;

pub enum Popup {
    Editor(editor::ProjectEditor),
    Actions(PathBuf, Point<Pixels>),
    ThreadActions(String, Point<Pixels>),
    Rename(crate::thread::Rename),
    Confirm(PathBuf),
    Removing(PathBuf),
    Restore(Point<Pixels>),
    Archive(String),
    DeleteSession(SessionHandle),
    Archived(Option<Vec<SessionInfo>>),
    WorktreeHistory(Box<crate::worktree::WorktreeHistory>),
}

fn display(path: &Path) -> String {
    display_path(path).display().to_string()
}

struct ProjectDrag {
    path: PathBuf,
    index: usize,
}

struct ProjectPreview(String);

impl Render for ProjectPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::get(cx);
        row()
            .w(px(180.))
            .h(px(30.))
            .gap_2()
            .px_2()
            .rounded_lg()
            .border_1()
            .border_color(p.accent)
            .bg(p.field.opacity(0.9))
            .text_color(p.text)
            .text_size(px(13.))
            .shadow_sm()
            .child(icon("folder", 16.).text_color(p.accent))
            .child(div().min_w_0().truncate().child(self.0.clone()))
    }
}

impl Goldesk {
    pub fn pick_project(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        editor::open_editor(self, None, w, cx);
    }

    pub fn show_project_popup(&mut self, popup: Popup, w: &mut Window, cx: &mut Context<Self>) {
        self.ui.menu = None;
        self.ui.project_popup = Some(popup);
        w.focus(&self.ui.focus, cx);
        cx.notify();
    }

    pub fn dismiss_project_popup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.ui.project_popup, Some(Popup::Removing(_)))
            || (self.workspace.loading
                && matches!(
                    self.ui.project_popup,
                    Some(
                        Popup::Archive(_)
                            | Popup::Rename(_)
                            | Popup::DeleteSession(_)
                            | Popup::Archived(_)
                            | Popup::Editor(_)
                    )
                ))
        {
            return;
        }
        self.ui.project_popup = None;
        if self.ui.searching {
            self.ui.search.update(cx, |s, cx| s.focus(w, cx));
        } else if self.ui.settings.is_none() {
            self.focus_content(w, cx);
        }
        self.sync_activity(w, cx);
        cx.notify();
    }

    pub fn project_group(
        &self,
        i: usize,
        path: &Path,
        folded: bool,
        duplicate: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let right_click = path.to_owned();
        let toggle = path.to_owned();
        let menu = path.to_owned();
        let new = path.to_owned();
        let target = path.to_owned();
        let drag = ProjectDrag {
            path: path.to_owned(),
            index: i,
        };
        let name = self.workspace.prefs.project_name(path);
        let full = display(path);
        let extra = self.workspace.prefs.additional_directories(path);
        let tooltip = std::iter::once(full.clone())
            .chain(extra.iter().map(|dir| display(dir)))
            .chain(std::iter::once("拖动项目名调整顺序".to_owned()))
            .collect::<Vec<_>>()
            .join("\n");
        let label = col()
            .flex_1()
            .child(div().truncate().child(name.clone()))
            .when(duplicate, |el| {
                el.child(
                    div()
                        .text_size(px(11.))
                        .line_height(px(15.))
                        .text_color(p.muted)
                        .truncate()
                        .child(full.clone()),
                )
            });
        let header = row()
            .w_full()
            .flex_shrink_0()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                    this.show_project_popup(
                        Popup::Actions(right_click.clone(), ev.position),
                        w,
                        cx,
                    );
                    w.prevent_default();
                    cx.stop_propagation();
                }),
            )
            .child(
                control(("project", i), p)
                    .cursor_grab()
                    .flex_1()
                    .min_w_0()
                    .gap_3()
                    .when(duplicate, |el| el.h(px(45.)))
                    .child(
                        icon(
                            if folded {
                                "chevron-right"
                            } else if extra.is_empty() {
                                "folder"
                            } else {
                                "folders"
                            },
                            16.,
                        )
                        .text_color(p.muted),
                    )
                    .child(label)
                    .on_drag(drag, move |_, _, _, cx| {
                        cx.new(|_| ProjectPreview(name.clone()))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.workspace.collapsed.remove(&toggle) {
                            this.workspace.collapsed.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
                    .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx))
                    .test_support(),
            )
            .child(
                button(("project-options", i), "ellipsis", "项目选项", p)
                    .text_color(p.muted)
                    .on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| {
                        this.show_project_popup(Popup::Actions(menu.clone(), ev.position()), w, cx);
                    }))
                    .test_support(),
            )
            .child(
                button(("new-thread", i), "square-pen", "在此项目新建对话", p)
                    .text_color(p.muted)
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.open(new.clone(), None, w, cx)),
                    )
                    .test_support(),
            );
        // 标题可拖起，整组都可以接收拖放，展开的会话随项目一起移动。
        col()
            .w_full()
            .flex_shrink_0()
            .gap_1()
            .child(header)
            .drag_over::<ProjectDrag>(move |style, drag, _, _| {
                if drag.index == i {
                    return style;
                }
                let style = style.bg(p.accent.opacity(0.08)).border_color(p.accent);
                if drag.index > i {
                    style.border_t_2()
                } else {
                    style.border_b_2()
                }
            })
            .on_drop(cx.listener(move |desk, drag: &ProjectDrag, _, cx| {
                if desk.workspace.prefs.move_project(&drag.path, &target) {
                    desk.save_preferences();
                    cx.notify();
                }
            }))
    }

    pub fn restore_projects_button(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let origin = Rc::new(Cell::new(Point::default()));
        let anchor = origin.clone();
        control("removed-projects", p)
            .gap_1()
            .child(icon("folder-clock", 16.))
            .child("已移除")
            .tooltip(|w, cx| Tooltip::new("查看和恢复已移除的项目").build(w, cx))
            .on_prepaint(move |bounds, _, _| {
                anchor.set(point(bounds.left(), bounds.bottom() + px(5.)));
            })
            .on_click(cx.listener(move |this, _, w, cx| {
                this.show_project_popup(Popup::Restore(origin.get()), w, cx);
            }))
            .test_support()
    }

    fn restore_project(&mut self, path: &Path, w: &mut Window, cx: &mut Context<Self>) {
        self.workspace.remember_project(path, None);
        self.ui.searching = false;
        self.dismiss_project_popup(w, cx);
        self.refresh(cx);
    }

    pub(super) fn project_close_blocker(&self, path: &Path, cx: &App) -> Option<&'static str> {
        // 调整源文件夹只影响使用同一实际工作区的句柄。
        self.close_blocker_for(cx, |cwd| cwd == path)
    }

    fn removal_blocker(&self, path: &Path, cx: &App) -> Option<&'static str> {
        self.close_blocker_for(cx, |cwd| self.workspace.prefs.project_root(cwd) == path)
    }

    fn close_blocker_for(
        &self,
        cx: &App,
        affected: impl Fn(&Path) -> bool,
    ) -> Option<&'static str> {
        if self.workspace.loading {
            return Some("请等待会话加载完成。");
        }
        if self.chat().is_some_and(|c| affected(c.handle.cwd())) {
            if self.ui.settings.as_ref().is_some_and(|s| s.busy()) {
                return Some("请等待项目设置加载完成。");
            }
            if self.editing_skill() {
                return Some("请先保存或取消正在编辑的技能。");
            }
        }
        self.chats
            .values()
            .filter(|chat| affected(chat.handle.cwd()))
            .find_map(|chat| chat.close_blocker(cx))
    }

    fn remove_project(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Popup::Confirm(path)) = &self.ui.project_popup else {
            return;
        };
        if self.removal_blocker(path, cx).is_some() {
            return;
        }
        let path = path.clone();
        let handles: Vec<_> = self
            .chats
            .values()
            .filter(|c| self.workspace.prefs.project_root(c.handle.cwd()) == path)
            .map(|c| c.handle.clone())
            .collect();
        self.ui.project_popup = Some(Popup::Removing(path.clone()));
        self.workspace.loading = true;
        cx.notify();
        cx.spawn_in(w, async move |this, cx| {
            // 先回收本窗口的闲置句柄。异常时仅清理由本次操作关闭的句柄，保留项目入口。
            let mut closed = HashSet::new();
            let mut error = None;
            for handle in handles {
                closed.insert(handle.id().to_owned());
                if let Err(e) = handle.close().await {
                    error = Some(e);
                    break;
                }
            }
            let _ = this.update_in(cx, |desk, w, cx| {
                desk.workspace.loading = false;
                desk.ui.project_popup = None;
                desk.chats.retain(|id, _| !closed.contains(id));
                for id in &closed {
                    desk.git.end_write(id);
                }
                desk.workspace.back.retain(|id| !closed.contains(id));
                desk.workspace.forward.retain(|id| !closed.contains(id));
                if desk.active.as_ref().is_some_and(|id| closed.contains(id)) {
                    desk.active = None;
                    desk.ui.settings = None;
                    desk.ui.clear_for_chat_switch();
                    let next = desk
                        .workspace
                        .back
                        .iter()
                        .rev()
                        .find(|id| desk.chats.contains_key(*id))
                        .cloned()
                        .or_else(|| desk.chats.keys().next().cloned());
                    if let Some(id) = next {
                        desk.workspace.back.retain(|key| key != &id);
                        desk.select(id, false, w, cx);
                    }
                }
                if let Some(error) = error {
                    desk.ui.notice = Some(format!("未能移除项目，关闭会话失败。{error}"));
                } else {
                    desk.workspace.prefs.remove_project(&path);
                    desk.workspace.collapsed.remove(&path);
                    desk.workspace.shown.remove(&path);
                    desk.save_preferences();
                }
                desk.dismiss_project_popup(w, cx);
                desk.refresh(cx);
            });
        })
        .detach();
    }

    fn project_actions(&self, path: &Path, p: Palette, cx: &mut Context<Self>) -> Div {
        let copy = display(path);
        let edit = path.to_owned();
        let reveal = path.to_owned();
        let remove = path.to_owned();
        col()
            .w(px(245.))
            .p(px(5.))
            .gap(px(1.))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_color(p.muted)
                    .text_size(px(12.))
                    .truncate()
                    .child(copy.clone()),
            )
            .child(
                control("edit-project", p)
                    .child(icon("folder-pen", 15.))
                    .child("编辑项目")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        editor::open_editor(this, Some(&edit), w, cx)
                    }))
                    .test_support(),
            )
            .child(
                control("reveal-project", p)
                    .child(icon("folder-open", 15.))
                    .child("打开项目文件夹")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.dismiss_project_popup(w, cx);
                        cx.open_with_system(&reveal);
                    })),
            )
            .child(
                control("copy-project-path", p)
                    .child(icon("copy", 15.))
                    .child("复制项目路径")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.dismiss_project_popup(w, cx);
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    }))
                    .test_support(),
            )
            .child(div().my_1().h(px(1.)).bg(p.line))
            .child(
                hit("remove-project")
                    .text_color(p.bad)
                    .hover(move |el| el.bg(p.bad.opacity(0.08)))
                    .child(icon("folder-minus", 15.))
                    .child("从侧栏移除项目")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.show_project_popup(Popup::Confirm(remove.clone()), w, cx)
                    }))
                    .test_support(),
            )
    }

    fn removed_list(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut list = col().id("removed-list").overflow_y_scroll().max_h(px(280.));
        for (i, path) in self.workspace.prefs.removed_projects.iter().enumerate() {
            let restore = path.clone();
            let full = display(path);
            list = list.child(
                control(("restore-project", i), p)
                    .h(px(53.))
                    .w_full()
                    .child(
                        col()
                            .flex_1()
                            .child(
                                div()
                                    .truncate()
                                    .child(self.workspace.prefs.project_name(path)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(full.clone()),
                            ),
                    )
                    .child(div().flex_shrink_0().text_color(p.accent).child("恢复"))
                    .on_click(
                        cx.listener(move |this, _, w, cx| this.restore_project(&restore, w, cx)),
                    )
                    .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx))
                    .test_support(),
            );
        }
        col()
            .w(px(346.))
            .p_2()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_color(p.muted)
                    .child("已移除的项目"),
            )
            .child(list)
    }

    fn removal_prompt(
        &self,
        path: &Path,
        removing: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let blocker = self.removal_blocker(path, cx);
        let mut buttons = row().justify_end().gap_2();
        let mut card = col()
            .id("remove-project-dialog")
            .w(px(410.))
            .gap_3()
            .p_5()
            .bg(p.field)
            .rounded(px(17.))
            .border_1()
            .border_color(p.line)
            .shadow_lg()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("从侧栏移除项目？"),
            )
            .child(
                div()
                    .bg(p.rail)
                    .p_2()
                    .rounded_lg()
                    .text_size(px(13.))
                    .max_h(px(85.))
                    .id("removal-path")
                    .overflow_y_scroll()
                    .child(display(path)),
            )
            .child(
                div().text_color(p.muted).child(
                    "将关闭本窗口中该项目的会话，保留项目文件和对话历史。可从项目栏的「已移除」中恢复，或重新打开文件夹。",
                ),
            );
        if removing {
            card = card.child(div().text_color(p.muted).child("正在关闭会话…"));
        } else {
            buttons = buttons.child(
                control("cancel-remove", p)
                    .px_3()
                    .child("取消")
                    .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)))
                    .test_support(),
            );
            if let Some(reason) = blocker {
                card = card.child(div().text_color(p.warn).text_size(px(13.)).child(reason));
            } else {
                buttons = buttons.child(
                    primary("confirm-remove", "移除项目", p)
                        .on_click(cx.listener(|this, _, w, cx| this.remove_project(w, cx)))
                        .test_support(),
                );
            }
        }
        card.child(buttons)
    }

    pub fn project_overlay(
        &self,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let popup = self.ui.project_popup.as_ref()?;
        let layer = div()
            .id("project-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)));
        let dialog = |card: Stateful<Div>| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(black().opacity(0.23))
                .child(card.test_support())
        };
        let layer = match popup {
            Popup::Editor(form) => layer.child(dialog(editor::render_dialog(self, form, w, p, cx))),
            Popup::Actions(_, point) | Popup::ThreadActions(_, point) | Popup::Restore(point) => {
                let panel = match popup {
                    Popup::Actions(path, _) => self.project_actions(path, p, cx),
                    Popup::ThreadActions(id, _) => self.sidebar_thread_menu(id, p, cx),
                    _ => self.removed_list(p, cx),
                };
                layer.child(
                    anchored()
                        .position(*point)
                        .snap_to_window_with_margin(px(8.))
                        .child(
                            panel
                                .id("project-actions")
                                .occlude()
                                .rounded(px(13.))
                                .bg(p.field)
                                .border_1()
                                .border_color(p.line)
                                .shadow_md()
                                .text_size(px(13.))
                                .on_click(|_, _, cx| cx.stop_propagation())
                                .test_support(),
                        ),
                )
            }
            Popup::Confirm(path) | Popup::Removing(path) => layer.child(dialog(
                self.removal_prompt(path, matches!(popup, Popup::Removing(_)), p, cx),
            )),
            Popup::Rename(form) => layer.child(dialog(self.rename_prompt(form, p, cx))),
            Popup::Archive(id) => layer.child(dialog(self.archive_prompt(id, p, cx))),
            Popup::DeleteSession(handle) => {
                layer.child(dialog(self.delete_session_prompt(handle.id(), p, cx)))
            }
            Popup::Archived(sessions) => {
                layer.child(dialog(self.archived_list(sessions.as_deref(), p, cx)))
            }
            Popup::WorktreeHistory(view) => layer.child(dialog(self.worktree_history(view, p, cx))),
        };
        Some(deferred(layer).with_priority(5))
    }
}
