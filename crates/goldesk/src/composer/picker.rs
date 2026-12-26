//! 鼠标和键盘共享同一组选项。方向键只移动高亮，确认前不修改会话。
use std::rc::Rc;

use goldbot_core::{ModelEntry, types::AssistMode};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use super::Menu;
use crate::{Goldesk, style::*};

#[derive(Default)]
pub struct Picker {
    cursor: Option<usize>,
    scroll: ScrollHandle,
    models: Rc<[ModelEntry]>,
    pub(super) refreshable: Vec<&'static str>,
    pub(crate) refreshing: Option<(&'static str, Task<()>)>,
}

impl Picker {
    fn set_models(&mut self, models: Vec<ModelEntry>) {
        // 刷新期间仍可移动高亮。原模型已不在列表时，回车不再选中任何项。
        self.cursor = self.cursor.and_then(|i| {
            let id = &self.models.get(i)?.id;
            models.iter().position(|item| &item.id == id)
        });
        self.models = models.into();
    }
}

pub fn effort_label(raw: &'static str) -> &'static str {
    match raw {
        "off" => "关闭思考",
        "on" => "深度思考",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "max" => "最高",
        other => other,
    }
}

const MODES: [AssistMode; 3] = [AssistMode::Plan, AssistMode::Off, AssistMode::Yolo];

pub fn mode_info(mode: AssistMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        AssistMode::Plan => ("list-checks", "计划模式", "仅读取和分析项目"),
        AssistMode::Off => ("shield-check", "需要审批", "编辑和执行前请求审批"),
        AssistMode::Yolo => (
            "shield-alert",
            "自动批准",
            "仅用于可信项目。手动选择后，Goldesk 会为本会话记住此模式",
        ),
    }
}

impl Menu {
    pub fn picker(self) -> bool {
        matches!(
            self,
            Self::Mode | Self::Thinking | Self::Model | Self::TreeBranch
        )
    }
}

impl Goldesk {
    fn picker_position(&self, menu: Menu) -> Option<(usize, usize)> {
        let settings = self.chat()?.handle.snapshot().settings;
        let (index, count) = match menu {
            Menu::TreeBranch => {
                let chat = self.chat()?;
                let base = chat.planned_tree.as_ref()?.name();
                (
                    chat.tree_choices().position(|b| b == base),
                    chat.tree_choices().count(),
                )
            }
            Menu::Mode => (MODES.iter().position(|m| *m == settings.mode), MODES.len()),
            Menu::Thinking => {
                let levels = settings.backend.thought_levels();
                (
                    levels
                        .iter()
                        .position(|level| Some(*level) == settings.backend.thought_level()),
                    levels.len(),
                )
            }
            Menu::Model => {
                let models = &self.picker.models;
                (
                    models
                        .iter()
                        .position(|model| model.id == settings.model_id()),
                    models.len(),
                )
            }
            _ => return None,
        };
        (count > 0).then_some((index.unwrap_or(0), count))
    }

    pub(crate) fn start_picker(&mut self, menu: Menu) {
        if self.menu != Some(menu) {
            self.picker.cursor = None;
        }
        self.picker.scroll = ScrollHandle::default();
        if menu == Menu::Model {
            self.picker.set_models(self.engine.catalog().models);
            self.picker.refreshable = self
                .engine
                .provider_settings()
                .into_iter()
                .filter(|v| v.can_refresh && v.configured)
                .map(|v| v.name)
                .collect();
        }
        if let Some((active, _)) = self.picker_position(menu) {
            self.picker
                .scroll
                .scroll_to_item(self.picker.cursor.unwrap_or(active));
        }
    }

    pub fn picker_key(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.filter(|m| m.picker()) else {
            return;
        };
        if self
            .chat()
            .is_none_or(|chat| chat.input.read(cx).is_composing())
        {
            return;
        }
        match key {
            "escape" => self.menu = (menu == Menu::TreeBranch).then_some(Menu::Workspace),
            "enter" => {
                if let Some(index) = self.picker.cursor {
                    self.pick_option(menu, index, w, cx);
                } else {
                    self.menu = None;
                }
            }
            "up" | "down" => {
                let Some((selected, len)) = self.picker_position(menu) else {
                    return;
                };
                let base = self.picker.cursor.unwrap_or(selected);
                let next = if key == "down" {
                    (base + 1) % len
                } else {
                    (base + len - 1) % len
                };
                self.picker.cursor = Some(next);
                self.picker.scroll.scroll_to_item(next);
            }
            _ => return,
        }
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn pick_option(&mut self, menu: Menu, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        if self.menu != Some(menu) {
            return;
        }
        let Some(chat) = self.chat() else { return };
        match menu {
            Menu::TreeBranch => self.plan_branch(Some(index), cx),
            Menu::Mode => {
                let Some(&mode) = MODES.get(index) else {
                    return;
                };
                self.choose_mode(mode, cx);
            }
            Menu::Thinking => {
                let levels = chat.handle.snapshot().settings.backend.thought_levels();
                let Some(&level) = levels.get(index) else {
                    return;
                };
                self.request(cx, move |handle| async move {
                    handle.set_thought_level(level).await?;
                    Ok(None)
                });
            }
            Menu::Model => {
                let Some(item) = self.picker.models.get(index) else {
                    return;
                };
                if !item.configured {
                    self.setup_model(item.provider, w, cx);
                } else {
                    let id = item.id.clone();
                    self.request(cx, move |handle| async move {
                        handle.set_model(id).await?;
                        Ok(None)
                    });
                }
            }
            _ => {}
        }
    }

    pub(super) fn picker_items(
        &self,
        menu: Menu,
        items: Stateful<Div>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let settings = self.chat().unwrap().handle.snapshot().settings;
        let mut items = items.track_scroll(&self.picker.scroll);
        let option = |i: usize| {
            let models = self.picker.models.clone();
            control(
                (
                    if menu == Menu::TreeBranch {
                        "tree-branch"
                    } else {
                        "option"
                    },
                    i,
                ),
                p,
            )
            .h(px(33.))
            .w_full()
            .gap_2()
            .when(self.picker.cursor == Some(i), |el| el.bg(p.hover))
            .on_click(cx.listener(move |this, _, w, cx| {
                // 刷新期间按下的旧选项不能用它的下标选中新列表里的模型。
                if menu != Menu::Model || Rc::ptr_eq(&models, &this.picker.models) {
                    this.pick_option(menu, i, w, cx);
                }
            }))
            .test_support()
        };
        let label = |text: String| div().min_w_0().flex_1().truncate().child(text);
        let check = |selected: bool| icon("check", 15.).when(!selected, |el| el.opacity(0.));
        match menu {
            Menu::TreeBranch => {
                let chat = self.chat().unwrap();
                let selected = chat.planned_tree.as_ref().map(|plan| plan.name());
                let current = chat
                    .trees
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .map(|t| t.current.as_str());
                for (i, branch) in chat.tree_choices().enumerate() {
                    let full = branch.to_owned();
                    items = items.child(
                        option(i)
                            .child(icon("git-branch", 15.))
                            .child(label(full.clone()))
                            .when(Some(branch) == current, |el| {
                                el.child(div().text_color(p.muted).child("当前"))
                            })
                            .child(check(Some(branch) == selected))
                            .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx)),
                    );
                }
            }
            Menu::Mode => {
                for (i, mode) in MODES.into_iter().enumerate() {
                    let (glyph, name, description) = mode_info(mode);
                    items = items.child(
                        option(i)
                            .child(icon(glyph, 15.))
                            .child(label(name.into()))
                            .child(check(settings.mode == mode))
                            .tooltip(move |w, cx| Tooltip::new(description).build(w, cx)),
                    );
                }
            }
            Menu::Thinking => {
                for (i, &level) in settings.backend.thought_levels().iter().enumerate() {
                    items = items.child(
                        option(i)
                            .child(label(effort_label(level).into()))
                            .child(check(Some(level) == settings.backend.thought_level())),
                    );
                }
            }
            Menu::Model => {
                for (i, item) in self.picker.models.iter().enumerate() {
                    items = items.child(
                        option(i)
                            .child(label(item.display_name().to_owned()))
                            .child(
                                div()
                                    .text_color(p.muted)
                                    .text_size(px(12.))
                                    .child(item.provider),
                            )
                            .when(!item.configured, |el| {
                                el.child(icon("settings", 13.).text_color(p.muted)).tooltip(
                                    |w, cx| Tooltip::new("尚未配置，点击设置凭据").build(w, cx),
                                )
                            })
                            .child(check(item.id == settings.model_id())),
                    );
                }
            }
            _ => {}
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::{ModelEntry, Picker};

    #[test]
    fn refreshing_models_preserves_keyboard_target_by_id_or_clears_it() {
        let model = |id: &str| ModelEntry {
            id: id.into(),
            provider: "demo",
            model: id.into(),
            required_key_name: "DEMO_API_KEY",
            thought_levels: &[],
            supports_images: false,
            configured: true,
        };
        let mut picker = Picker::default();
        picker.set_models(vec![model("demo/a"), model("demo/b")]);
        picker.cursor = Some(1);
        picker.set_models(vec![model("demo/b"), model("demo/c")]);
        assert_eq!(picker.cursor, Some(0));
        picker.set_models(vec![model("demo/c")]);
        assert_eq!(picker.cursor, None);
    }
}
