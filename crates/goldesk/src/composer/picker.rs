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

pub(crate) const MODES: [AssistMode; 3] = [AssistMode::Plan, AssistMode::Off, AssistMode::Yolo];

pub fn mode_info(mode: AssistMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        AssistMode::Plan => (
            "list-checks",
            "计划模式",
            "可读取工作区内外文件，禁止写入和 Shell",
        ),
        AssistMode::Off => (
            "shield-check",
            "需要审批",
            "编辑及访问外部文件前询问，命令逐次审批",
        ),
        AssistMode::Yolo => (
            "shield-alert",
            "完全访问",
            "以当前用户权限读写内外文件、执行命令",
        ),
    }
}

impl Menu {
    pub fn picker(self) -> bool {
        matches!(
            self,
            Self::Mode | Self::Thinking | Self::Model | Self::TreeBranch | Self::Mcp
        )
    }
}

fn picker_position(desk: &Goldesk, menu: Menu) -> Option<(usize, usize)> {
    let settings = desk.chat()?.handle.snapshot().settings;
    let (index, count) = match menu {
        Menu::TreeBranch => {
            let chat = desk.chat()?;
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
            let models = &desk.ui.picker.models;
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

pub(super) fn start(desk: &mut Goldesk, menu: Menu) {
    if desk.ui.menu != Some(menu) {
        desk.ui.picker.cursor = None;
    }
    desk.ui.picker.scroll = ScrollHandle::default();
    if menu == Menu::Model {
        desk.ui.picker.set_models(desk.engine.catalog().models);
    }
    if let Some((active, _)) = picker_position(desk, menu) {
        desk.ui
            .picker
            .scroll
            .scroll_to_item(desk.ui.picker.cursor.unwrap_or(active));
    }
}

pub(super) fn handle_key(desk: &mut Goldesk, key: &str, w: &mut Window, cx: &mut Context<Goldesk>) {
    let Some(menu) = desk.ui.menu.filter(|m| m.picker()) else {
        return;
    };
    if desk
        .chat()
        .is_none_or(|chat| chat.input.read(cx).is_composing())
    {
        return;
    }
    match key {
        "escape" => desk.ui.menu = (menu == Menu::TreeBranch).then_some(Menu::Workspace),
        "enter" => {
            if let Some(index) = desk.ui.picker.cursor {
                pick_option(desk, menu, index, w, cx);
            } else {
                desk.ui.menu = None;
            }
        }
        "up" | "down" => {
            let Some((selected, len)) = picker_position(desk, menu) else {
                return;
            };
            let base = desk.ui.picker.cursor.unwrap_or(selected);
            let next = if key == "down" {
                (base + 1) % len
            } else {
                (base + len - 1) % len
            };
            desk.ui.picker.cursor = Some(next);
            desk.ui.picker.scroll.scroll_to_item(next);
        }
        _ => return,
    }
    w.prevent_default();
    cx.stop_propagation();
    cx.notify();
}

fn pick_option(
    desk: &mut Goldesk,
    menu: Menu,
    index: usize,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if desk.ui.menu != Some(menu) {
        return;
    }
    let Some(chat) = desk.chat() else { return };
    match menu {
        Menu::TreeBranch => desk.plan_branch(Some(index), cx),
        Menu::Mode => {
            let Some(&mode) = MODES.get(index) else {
                return;
            };
            desk.choose_mode(mode, cx);
        }
        Menu::Thinking => {
            let levels = chat.handle.snapshot().settings.backend.thought_levels();
            let Some(&level) = levels.get(index) else {
                return;
            };
            desk.request(cx, move |handle| async move {
                handle.set_thought_level(level).await?;
                Ok(None)
            });
        }
        Menu::Model => {
            let Some(item) = desk.ui.picker.models.get(index) else {
                return;
            };
            if !item.configured {
                desk.setup_model(item.provider, w, cx);
            } else {
                let id = item.id.clone();
                desk.request(cx, move |handle| async move {
                    handle.set_model(id).await?;
                    Ok(None)
                });
            }
        }
        _ => {}
    }
}

fn model_option_label(item: &ModelEntry) -> String {
    let name = item.display_name();
    if item.is_deprecated() {
        format!("{name} (已废弃)")
    } else {
        name.to_owned()
    }
}

pub(super) fn render_items(
    desk: &Goldesk,
    menu: Menu,
    items: Stateful<Div>,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Stateful<Div> {
    let settings = desk.chat().unwrap().handle.snapshot().settings;
    let mut items = items.track_scroll(&desk.ui.picker.scroll);
    let option = |i: usize| {
        let models = desk.ui.picker.models.clone();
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
        .when(desk.ui.picker.cursor == Some(i), |el| el.bg(p.hover))
        .on_click(cx.listener(move |this, _, w, cx| {
            // 刷新期间按下的旧选项不能用它的下标选中新列表里的模型。
            if menu != Menu::Model || Rc::ptr_eq(&models, &this.ui.picker.models) {
                pick_option(this, menu, i, w, cx);
            }
        }))
        .test_support()
    };
    let label = |text: String| div().min_w_0().flex_1().truncate().child(text);
    let check = |selected: bool| icon("check", 15.).when(!selected, |el| el.opacity(0.));
    match menu {
        Menu::TreeBranch => {
            let chat = desk.chat().unwrap();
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
                        .h(px(55.))
                        .aria_label(format!("{name}，{description}"))
                        .child(icon(glyph, 17.).text_color(if mode == AssistMode::Yolo {
                            p.warn
                        } else {
                            p.muted
                        }))
                        .child(
                            col()
                                .flex_1()
                                .gap(px(2.))
                                .child(div().font_weight(FontWeight::MEDIUM).child(name))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.muted)
                                        .child(description),
                                ),
                        )
                        .child(check(settings.mode == mode))
                        .tooltip(move |w, cx| {
                            Tooltip::new(match mode {
                                AssistMode::Plan => "切换模式会清除外部目录授权。计划模式不执行 Shell 或项目验证命令。",
                                AssistMode::Off => "Shell 和项目验证命令每次都须单独批准，可能以当前账户权限读写项目外文件。",
                                AssistMode::Yolo => "可读写项目内外文件、执行命令。仅用于可信任务，可在通用设置管理权限记忆。",
                            })
                            .build(w, cx)
                        }),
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
            for (i, item) in desk.ui.picker.models.iter().enumerate() {
                items = items.child(
                    option(i)
                        .child(label(model_option_label(item)))
                        .child(
                            div()
                                .text_color(p.muted)
                                .text_size(px(12.))
                                .child(item.provider),
                        )
                        .when(!item.configured, |el| {
                            el.child(icon("settings", 13.).text_color(p.muted))
                                .tooltip(|w, cx| {
                                    Tooltip::new("尚未配置，点击设置凭据").build(w, cx)
                                })
                        })
                        .child(check(item.id == settings.model_id())),
                );
            }
        }
        _ => {}
    }
    items
}

#[cfg(test)]
mod tests {
    use super::{ModelEntry, Picker, model_option_label};

    fn entry(id: &str, model: &str, deprecated: bool) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            provider: "demo",
            model: model.into(),
            required_key_name: "DEMO_API_KEY",
            thought_levels: &[],
            default_thought_level: None,
            supports_images: false,
            configured: true,
            deprecated,
        }
    }

    #[test]
    fn refreshing_models_preserves_keyboard_target_by_id_or_clears_it() {
        let mut picker = Picker::default();
        picker.set_models(vec![
            entry("demo/a", "demo/a", false),
            entry("demo/b", "demo/b", false),
        ]);
        picker.cursor = Some(1);
        picker.set_models(vec![
            entry("demo/b", "demo/b", false),
            entry("demo/c", "demo/c", false),
        ]);
        assert_eq!(picker.cursor, Some(0));
        picker.set_models(vec![entry("demo/c", "demo/c", false)]);
        assert_eq!(picker.cursor, None);
    }

    #[test]
    fn deprecated_models_stay_visible_and_carry_label_while_active_models_do_not() {
        let legacy = entry("demo/old", "demo-old", true);
        let active = entry("demo/new", "demo-new", false);
        let mut picker = Picker::default();
        picker.set_models(vec![legacy.clone(), active.clone()]);
        assert_eq!(picker.models.len(), 2, "已废弃模型只标注不隐藏");
        assert_eq!(picker.models[0].id, "demo/old");
        assert!(picker.models[0].is_deprecated());
        assert_eq!(model_option_label(&legacy), "demo-old (已废弃)");
        assert_eq!(model_option_label(&active), "demo-new");
        assert!(!model_option_label(&active).contains("已废弃"));
    }
}
