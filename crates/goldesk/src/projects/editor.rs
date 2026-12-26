//! 项目以主目录关联历史。创建和编辑共用草稿，确认后才把整组目录交给核心。
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use goldbot_core::session::workspace;
use gpui_kit::{
    component::{
        input::{Input, InputEvent, InputState},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};

use super::{Popup, display};
use crate::{
    Goldesk,
    preferences::{Preferences, Project},
    style::*,
};

pub struct ProjectEditor {
    name: Entity<InputState>,
    folders: Vec<PathBuf>,
    // 自动带入的目录只属于原项目，切换主目录时只保留明确选择的文件夹。
    inherited: HashSet<PathBuf>,
    editing: bool,
    picking: bool,
    pub error: Option<String>,
}

impl ProjectEditor {
    fn extend(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            self.inherited.remove(&path);
            if !self.folders.contains(&path) {
                self.folders.push(path);
            }
        }
    }

    // 重新选中已有主目录时，展示原有配置，避免只选一次目录就清空其他源文件夹。
    fn main_changed(
        &mut self,
        old: Option<&Path>,
        prefs: &Preferences,
        w: &mut Window,
        cx: &mut App,
    ) {
        let name = self.name.read(cx).value();
        let use_default = name.trim().is_empty()
            || old.is_some_and(|path| prefs.project_name(path) == name.as_str());
        self.folders.retain(|path| !self.inherited.contains(path));
        self.inherited.clear();
        let next = self.folders.first();
        if use_default {
            let label = next.map(|dir| prefs.project_name(dir)).unwrap_or_default();
            self.name.update(cx, |s, cx| s.set_value(label, w, cx));
        }
        if let Some(root) = next {
            for path in prefs.additional_directories(root) {
                if !self.folders.contains(path) {
                    self.inherited.insert(path.clone());
                    self.folders.push(path.clone());
                }
            }
        }
    }
}

impl Goldesk {
    pub fn pick_project(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.project_editor(None, w, cx);
    }

    pub(super) fn project_editor(
        &mut self,
        root: Option<&Path>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loading {
            return;
        }
        let name = cx.new(|cx| InputState::new(w, cx).placeholder("项目名称"));
        let mut form = ProjectEditor {
            name: name.clone(),
            folders: root.into_iter().map(Path::to_owned).collect(),
            inherited: HashSet::new(),
            editing: root.is_some(),
            picking: false,
            error: None,
        };
        form.main_changed(None, &self.prefs, w, cx);
        cx.subscribe_in(&name, w, |desk, _, event: &InputEvent, w, cx| match event {
            InputEvent::PressEnter { .. } => desk.confirm_project(w, cx),
            InputEvent::Focus | InputEvent::Blur => cx.notify(),
            _ => {}
        })
        .detach();
        self.show_project_popup(Popup::Editor(form), w, cx);
        name.update(cx, |s, cx| s.focus(w, cx));
    }

    fn add_folders(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Popup::Editor(form)) = &mut self.project_popup else {
            return;
        };
        if form.picking || self.loading {
            return;
        }
        form.picking = true;
        form.error = None;
        let name = form.name.clone();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("添加文件夹".into()),
        });
        cx.notify();
        cx.spawn_in(w, async move |this, cx| {
            let result = match paths.await {
                Ok(Ok(Some(paths))) => {
                    cx.background_spawn(async move {
                        paths
                            .iter()
                            .map(|path| {
                                workspace(path)
                                    .ok()
                                    .filter(|dir| dir.to_str().is_some())
                                    .ok_or_else(|| {
                                        format!(
                                            "无法添加文件夹，请检查路径和访问权限。{}",
                                            display(path)
                                        )
                                    })
                            })
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .await
                }
                Ok(Ok(None)) => Ok(Vec::new()),
                _ => Err("无法打开目录选择器。".to_owned()),
            };
            let _ = this.update_in(cx, |desk, w, cx| {
                let Some(Popup::Editor(form)) = &mut desk.project_popup else {
                    return;
                };
                // 原弹窗已取消时，迟到的选择结果不能写到下一次创建中。
                if form.name != name {
                    return;
                }
                form.picking = false;
                match result {
                    Ok(paths) => {
                        let empty = form.folders.is_empty();
                        form.extend(paths);
                        if empty {
                            form.main_changed(None, &desk.prefs, w, cx);
                        }
                    }
                    Err(message) => form.error = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn change_folder(
        &mut self,
        index: usize,
        promote: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Popup::Editor(form)) = &mut self.project_popup else {
            return;
        };
        if self.loading
            || form.picking
            || index >= form.folders.len()
            || (form.editing && (index == 0 || promote))
        {
            return;
        }
        let old = form.folders[0].clone();
        let path = form.folders.remove(index);
        form.inherited.remove(&path);
        if promote {
            form.folders.insert(0, path);
        }
        if index == 0 || promote {
            form.main_changed(Some(&old), &self.prefs, w, cx);
        }
        form.error = None;
        cx.notify();
    }

    fn confirm_project(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Popup::Editor(form)) = &self.project_popup else {
            return;
        };
        if self.loading || form.picking {
            return;
        }
        let Some((root, extra)) = form.folders.split_first() else {
            self.add_folders(w, cx);
            return;
        };
        let root = root.clone();
        let name = form.name.read(cx).value();
        let project = Project {
            name: if name.trim().is_empty() {
                self.prefs.project_name(&root)
            } else {
                name.trim().to_owned()
            },
            additional_directories: extra.to_vec(),
        };
        let changed = extra != self.prefs.additional_directories(&root);
        if changed && let Some(reason) = self.project_close_blocker(&root, cx) {
            if let Some(Popup::Editor(form)) = &mut self.project_popup {
                form.error = Some(reason.into());
            }
            cx.notify();
            return;
        }
        if form.editing && !changed {
            self.prefs.project_settings.insert(root, project);
            self.save_preferences();
            self.dismiss_project_popup(w, cx);
            return;
        }
        if self.showing_plugins() {
            self.hide_settings(w, cx);
        }
        if self.settings.is_some() {
            return;
        }
        self.open_project(root, project, w, cx);
    }

    pub(super) fn project_dialog(
        &self,
        form: &ProjectEditor,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let empty = form.folders.is_empty();
        let busy = form.picking || self.loading;
        let focused = form.name.focus_handle(cx).is_focused(w);
        let existing = form
            .folders
            .first()
            .is_some_and(|path| self.prefs.project_settings.contains_key(path));
        let title = if form.editing {
            "编辑项目"
        } else {
            "创建项目"
        };
        let submit = if self.loading {
            "正在打开…"
        } else if form.editing {
            "保存更改"
        } else if existing {
            "更新并打开"
        } else {
            title
        };
        let add = hit("add-source-folder")
            .h(px(27.))
            .px_3()
            .gap_1()
            .rounded_full()
            .bg(p.hover)
            .hover(move |s| s.bg(p.selected))
            .child(icon("folder-plus", 15.))
            .child(if form.picking {
                "正在选择…"
            } else {
                "添加"
            })
            .on_click(cx.listener(|this, _, w, cx| this.add_folders(w, cx)))
            .test_support();
        let mut sources = col()
            .border_1()
            .border_color(p.line)
            .rounded(px(11.))
            .min_h(px(104.))
            .items_center()
            .justify_center()
            .gap_2()
            .py_2();
        if empty {
            sources = sources.child(div().text_color(p.muted).child("在此电脑上添加文件夹"));
        } else {
            let mut list = col()
                .id("source-folders")
                .w_full()
                .max_h(px(144.))
                .overflow_y_scroll();
            for (i, path) in form.folders.iter().enumerate() {
                let full = display(path);
                list = list.child(
                    row()
                        .id(("source-folder", i))
                        .px_3()
                        .h(px(36.))
                        .flex_shrink_0()
                        .gap_2()
                        .child(icon("folder", 16.).text_color(p.muted))
                        .child(div().flex_1().min_w_0().truncate().child(full.clone()))
                        .when(i == 0, |el| {
                            el.child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.accent)
                                    .child("主目录"),
                            )
                        })
                        .when(i > 0 && !form.editing, |el| {
                            el.child(
                                button(("promote-source", i), "arrow-up", "设为主目录", p)
                                    .text_color(p.muted)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.change_folder(i, true, w, cx)
                                    }))
                                    .test_support(),
                            )
                        })
                        .when(i > 0 || !form.editing, |el| {
                            el.child(
                                button(("remove-source", i), "x", "移除此文件夹", p)
                                    .text_color(p.muted)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.change_folder(i, false, w, cx)
                                    }))
                                    .test_support(),
                            )
                        })
                        .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx))
                        .test_support(),
                );
            }
            sources = sources.child(list);
        }
        let mut card = col()
            .id("project-dialog")
            .w(px(520.))
            .p_5()
            .gap(px(14.))
            .bg(p.field)
            .rounded(px(20.))
            .border_1()
            .border_color(p.line)
            .shadow_lg()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                row()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        button("close-project-dialog", "x", "关闭", p)
                            .text_color(p.muted)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)),
                            )
                            .test_support(),
                    ),
            )
            .child(
                row()
                    .id("project-name")
                    .h(px(40.))
                    .rounded(px(11.))
                    .border_1()
                    .border_color(if focused { p.accent } else { p.line })
                    .child(
                        Input::new(&form.name)
                            .appearance(false)
                            .aria_label("项目名称")
                            .prefix(icon("folder", 16.))
                            .disabled(self.loading),
                    )
                    .test_support(),
            )
            .child(
                col()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("源文件夹"))
                    .child(sources.child(add)),
            );
        if let Some(message) = &form.error {
            card = card.child(
                div()
                    .id("project-error")
                    .max_h(px(48.))
                    .overflow_y_scroll()
                    .text_size(px(13.))
                    .text_color(p.bad)
                    .child(message.clone())
                    .test_support(),
            );
        } else if !empty {
            let note = if existing && !form.editing {
                "主目录已有项目。确认后将更新该项目，保留对话历史。"
            } else if form.editing {
                "变更源文件夹将关闭此项目的空闲会话，保留对话历史。"
            } else {
                "对话历史、Git 和终端使用主目录。助手可访问所有源文件夹。"
            };
            card = card.child(div().text_size(px(13.)).text_color(p.muted).child(note));
        }
        card.child(
            row()
                .when(empty, |el| el.mt_4())
                .when(!empty, |el| el.mt_1())
                .justify_end()
                .gap_3()
                .child(
                    control("cancel-project", p)
                        .h(px(32.))
                        .px_3()
                        .text_color(p.muted)
                        .child("取消")
                        .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)))
                        .test_support(),
                )
                .child(
                    primary("confirm-project", submit, p)
                        .rounded(px(10.))
                        .h(px(32.))
                        .px_4()
                        .when(busy || empty, |el| el.opacity(0.45))
                        .when(!busy && !empty, |el| {
                            el.on_click(cx.listener(|this, _, w, cx| this.confirm_project(w, cx)))
                        })
                        .test_support(),
                ),
        )
    }
}
