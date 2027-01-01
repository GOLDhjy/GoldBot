//! 桌面端标题栏与左侧导航栏视图渲染，与会话加载/刷新状态机解耦。

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use gpui_kit::{
    component::{Theme, TitleBar, input::Input},
    prelude::FluentBuilder,
    *,
};

use super::elapsed;
use crate::{
    Chat, Goldesk,
    overlay::{self, Overlay, ThreadOverlay},
    settings::Page,
    style::*,
};

pub(super) fn title_bar(desk: &Goldesk, p: Palette, cx: &mut Context<Goldesk>) -> TitleBar {
    let dark = Theme::global(cx).is_dark();
    if desk.ui.settings.is_some() && !desk.showing_plugins() {
        return TitleBar::new()
            .bg(p.bg)
            .border_color(p.bg)
            .h(px(40.))
            .child(div().pl_3().text_color(p.muted).child("Goldesk"));
    }
    let mut bar = row()
        .flex_1()
        .gap_1()
        .text_color(p.muted)
        .child(
            button("toggle", "panel-left", "切换侧边栏  Ctrl+B", p)
                .on_click(cx.listener(|this, _, w, cx| this.toggle_rail(w, cx)))
                .test_support(),
        )
        .child(
            button("back", "arrow-left", "后退", p)
                .when(
                    desk.workspace.back.is_empty() && !desk.showing_plugins() && !desk.ui.activity,
                    |b| b.opacity(0.35),
                )
                .on_click(cx.listener(|this, _, w, cx| this.travel(false, w, cx)))
                .test_support(),
        )
        .child(
            button("forward", "arrow-right", "前进", p)
                .when(desk.workspace.forward.is_empty(), |b| b.opacity(0.35))
                .on_click(cx.listener(|this, _, w, cx| this.travel(true, w, cx))),
        );
    if desk.workspace.prefs.hide_sidebar {
        bar = bar.child(
            button("quick-new", "square-pen", "新建对话", p)
                .on_click(cx.listener(|this, _, w, cx| this.new_thread(w, cx))),
        );
    }
    bar = bar.child(div().flex_1()).child(
        button("theme", if dark { "sun" } else { "moon" }, "切换主题", p)
            .on_click(cx.listener(|this, _, window, cx| this.switch_theme(window, cx)))
            .test_support(),
    );
    TitleBar::new()
        .bg(p.rail)
        .border_color(p.rail)
        .h(px(36.))
        .child(bar)
}

fn thread_row(
    desk: &Goldesk,
    path: PathBuf,
    id: String,
    title: String,
    when: Option<String>,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Stateful<Div> {
    let selected = !desk.showing_plugins()
        && !desk.ui.activity
        && !desk.automations.visible
        && desk.active.as_ref() == Some(&id);
    let live = desk.chats.get(&id);
    let busy = live.is_some_and(Chat::busy);
    let unread = live.is_some_and(|c| c.activity.unread);
    let pending = live.is_some_and(|c| c.pending_count() > 0);
    let pinned = desk.workspace.prefs.pinned.contains(&id);
    let worktree = desk.workspace.prefs.project_root(&path) != path;
    let actions = when.is_some() && !desk.workspace.loading;
    let target = id.clone();
    let status = row()
        .gap_1()
        .text_size(px(11.))
        .text_color(p.muted)
        .when(pinned, |el| el.child(icon("pin", 12.)))
        .when(busy || unread || pending, |el| {
            el.child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(if pending { p.warn } else { p.accent }),
            )
        })
        .when(!busy && !unread && !pending, |el| {
            el.child(when.unwrap_or_default())
        })
        .when(actions, |el| el.group_hover("thread", |s| s.invisible()));
    control(SharedString::from(format!("thread-{id}")), p)
        .group("thread")
        .w_full()
        .h(px(34.))
        .pl(px(30.))
        .pr_1()
        .gap_1()
        .when(selected, |el| el.bg(p.selected))
        .when(worktree, |el| {
            el.child(icon("git-branch", 13.).text_color(p.muted))
        })
        .child(div().min_w_0().flex_1().truncate().child(title))
        .child(
            row()
                .relative()
                .flex_shrink_0()
                .justify_end()
                .h(px(28.))
                .pr_1()
                .child(status)
                .when(actions, |el| {
                    el.w(px(56.)).child(thread_actions(&id, pinned, p, cx))
                }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                if !this.workspace.loading {
                    overlay::show(
                        this,
                        Overlay::Thread(ThreadOverlay::Actions(target.clone(), ev.position)),
                        w,
                        cx,
                    );
                }
                w.prevent_default();
                cx.stop_propagation();
            }),
        )
        .on_click(
            cx.listener(move |this, _, w, cx| this.open(path.clone(), Some(id.clone()), w, cx)),
        )
}

fn thread_actions(id: &str, pinned: bool, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let pin = id.to_owned();
    let archive = id.to_owned();
    let colors = Palette {
        hover: p.text.opacity(0.09),
        ..p
    };
    let action = |key: &str, name, label| {
        button(
            SharedString::from(format!("{key}-{id}")),
            name,
            label,
            colors,
        )
        .size(px(28.))
        .text_color(p.muted)
    };
    row()
        .absolute()
        .inset_0()
        .invisible()
        .group_hover("thread", |s| s.visible())
        .child(
            action(
                "pin",
                if pinned { "pin-off" } else { "pin" },
                if pinned {
                    "取消置顶"
                } else {
                    "置顶会话"
                },
            )
            .when(pinned, |el| el.text_color(p.accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_pin(&pin, cx);
            }))
            .test_support(),
        )
        .child(
            action("archive", "archive", "归档会话")
                .on_click(cx.listener(move |this, _, w, cx| {
                    cx.stop_propagation();
                    this.prompt_archive(&archive, w, cx);
                }))
                .test_support(),
        )
}

pub(super) fn rail(desk: &Goldesk, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let search_hint = if cfg!(target_os = "macos") {
        "搜索项目和会话  ⌘K"
    } else {
        "搜索项目和会话  Ctrl+K"
    };
    let query = if desk.ui.searching {
        desk.ui.search.read(cx).value().to_lowercase()
    } else {
        String::new()
    };
    let mut rail = col()
        .h_full()
        .w(px(SIDEBAR_WIDTH))
        .flex_shrink_0()
        .bg(p.rail)
        .pt_1()
        .px(px(10.))
        .gap(px(2.))
        .text_size(px(13.))
        .child(
            row()
                .h(px(40.))
                .pl_2()
                .pr_1()
                .mb_1()
                .gap_2()
                .child(mark(22.))
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Goldesk"),
                )
                .child(div().flex_1())
                .child(
                    button("search", "search", search_hint, p)
                        .text_color(p.muted)
                        .when(desk.ui.searching, |el| el.bg(p.selected))
                        .on_click(cx.listener(|this, _, w, cx| this.search_threads(w, cx)))
                        .test_support(),
                ),
        )
        .child(
            control("new", p)
                .h(px(34.))
                .gap_3()
                .child(icon("square-pen", 17.))
                .child("新建对话")
                .on_click(cx.listener(|this, _, w, cx| this.new_thread(w, cx)))
                .test_support(),
        );
    let (plugins_page, plugins_icon, plugins_label) = crate::settings::PLUGINS_ENTRY;
    rail = rail
        .child(crate::activity::view::button(desk, p, cx))
        .child(
            control("automations", p)
                .h(px(34.))
                .gap_3()
                .child(icon("clock", 17.))
                .child("自动化")
                .when(desk.automations.visible, |el| el.bg(p.selected))
                .when(
                    desk.automations.unread || desk.automations.running.is_some(),
                    |el| el.child(div().size(px(6.)).rounded_full().bg(p.accent)),
                )
                .on_click(cx.listener(|this, _, w, cx| this.show_automations(w, cx)))
                .test_support(),
        )
        .child(
            control("plugins-link", p)
                .h(px(34.))
                .gap_3()
                .child(icon(plugins_icon, 17.))
                .child(plugins_label)
                .when(desk.showing_plugins(), |el| el.bg(p.selected))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if !this.showing_plugins() {
                        this.show_settings(plugins_page, w, cx);
                    }
                }))
                .test_support(),
        );
    if desk.ui.searching {
        rail = rail.child(
            div()
                .py_1()
                .child(Input::new(&desk.ui.search).cleanable(true)),
        );
    }
    rail = rail.child(
        row()
            .mt(px(21.))
            .pl_2()
            .text_size(px(12.))
            .text_color(p.muted)
            .child("项目")
            .child(div().flex_1())
            .when(!desk.workspace.prefs.removed_projects.is_empty(), |el| {
                el.child(desk.restore_projects_button(p, cx))
            })
            .child(
                button("refresh", "refresh-cw", "刷新会话", p)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                    .test_support(),
            )
            .child(
                button("add-project", "folder-plus", "创建项目  Ctrl+O", p)
                    .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx)))
                    .test_support(),
            ),
    );
    let mut list = col()
        .id("projects")
        .flex_1()
        .overflow_y_scroll()
        .gap_1()
        .pb_4();
    let mut grouped = HashMap::<&Path, Vec<_>>::new();
    let mut ids = HashSet::new();
    for item in &desk.workspace.sessions {
        if let Some(root) = desk.workspace.prefs.visible_project_root(&item.cwd) {
            grouped.entry(root).or_default().push(item);
        }
        ids.insert(item.id.as_str());
    }
    let mut drafts = HashMap::<&Path, Vec<_>>::new();
    for (id, chat) in &desk.chats {
        if !ids.contains(id.as_str())
            && (!chat.stale || chat.close_blocker(cx).is_some())
            && let Some(root) = desk.workspace.prefs.visible_project_root(chat.handle.cwd())
        {
            drafts.entry(root).or_default().push((id, chat));
        }
    }
    let paths = desk.visible_projects();
    let mut names = HashMap::new();
    for path in &paths {
        *names
            .entry(desk.workspace.prefs.project_name(path))
            .or_insert(0) += 1;
    }
    for (i, path) in paths.into_iter().enumerate() {
        let name = desk.workspace.prefs.project_name(path);
        let show_all = query.is_empty()
            || name.to_lowercase().contains(&query)
            || path.to_string_lossy().to_lowercase().contains(&query)
            || desk
                .workspace
                .prefs
                .additional_directories(path)
                .iter()
                .any(|dir| dir.to_string_lossy().to_lowercase().contains(&query));
        let mut rows = vec![];
        let matches = |cwd: &Path, title: &str, id: &str| {
            show_all
                || title.to_lowercase().contains(&query)
                || id.contains(&query)
                || (cwd != path && cwd.to_string_lossy().to_lowercase().contains(&query))
        };
        let limit = desk.workspace.shown.get(path).copied().unwrap_or(8);
        let folded = desk.workspace.collapsed.contains(path) && query.is_empty();
        let mut more = 0;
        if !folded {
            for (i, draft) in desk
                .restore
                .drafts
                .iter()
                .filter(|d| desk.workspace.prefs.visible_project_root(&d.cwd) == Some(path))
                .enumerate()
            {
                let title = format!("未发送草稿 {}", i + 1);
                if matches(&draft.cwd, &title, &draft.id) {
                    let draft = draft.clone();
                    rows.push(
                        control(SharedString::from(format!("draft-{}", draft.id)), p)
                            .w_full()
                            .h(px(34.))
                            .pl(px(30.))
                            .gap_1()
                            .child(icon("pencil", 13.).text_color(p.muted))
                            .child(title)
                            .on_click(cx.listener(move |desk, _, w, cx| {
                                desk.resume_chat(draft.clone(), w, cx)
                            })),
                    );
                }
            }
        }
        for (id, c) in drafts.remove(path).into_iter().flatten() {
            if folded {
                break;
            }
            let title = c.handle.snapshot().title.unwrap_or_else(|| "新对话".into());
            if matches(c.handle.cwd(), &title, id) {
                rows.push(thread_row(
                    desk,
                    c.handle.cwd().to_owned(),
                    id.clone(),
                    title,
                    None,
                    p,
                    cx,
                ));
            }
        }
        for item in grouped.remove(path).into_iter().flatten() {
            if folded {
                break;
            }
            let title = item.title.as_deref().unwrap_or("未命名对话");
            if matches(&item.cwd, title, &item.id) {
                if rows.len() >= limit
                    && !desk.chats.contains_key(&item.id)
                    && !desk.workspace.prefs.pinned.contains(&item.id)
                {
                    more += 1;
                } else {
                    rows.push(thread_row(
                        desk,
                        item.cwd.clone(),
                        item.id.clone(),
                        title.into(),
                        Some(elapsed(&item.updated_at)),
                        p,
                        cx,
                    ));
                }
            }
        }
        if !show_all && rows.is_empty() {
            continue;
        }
        if more > 0 || limit > 8 {
            let target = path.to_owned();
            let caption = if more > 0 {
                format!("显示更多（还有 {more} 条）")
            } else {
                "收起".into()
            };
            rows.push(
                control(("more", i), p)
                    .pl(px(30.))
                    .text_color(p.muted)
                    .text_size(px(12.))
                    .child(caption)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if more > 0 {
                            this.workspace.shown.insert(target.clone(), limit + 24);
                        } else {
                            this.workspace.shown.remove(&target);
                        }
                        cx.notify();
                    })),
            );
        }
        let group = desk.project_group(i, path, folded, names[&name] > 1, p, cx);
        list = list.child(group.when(!folded, |group| {
            group.children(rows.into_iter().map(|row| row.test_support()))
        }));
    }
    rail.child(list)
        .child(
            control("archived-sessions", p)
                .h(px(34.))
                .gap_3()
                .child(icon("archive", 17.))
                .child("已归档")
                .on_click(cx.listener(|this, _, w, cx| this.show_archived(w, cx)))
                .test_support(),
        )
        .child(
            row()
                .mb_2()
                .pt_1()
                .border_t_1()
                .border_color(p.line)
                .gap_1()
                .map(|row| {
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    let row = row.children(crate::update::button(desk, p, cx));
                    row
                })
                .child(
                    control("settings", p)
                        .flex_1()
                        .h(px(36.))
                        .gap_3()
                        .child(icon("settings", 17.))
                        .child("设置")
                        .on_click(
                            cx.listener(|this, _, w, cx| this.show_settings(Page::General, w, cx)),
                        )
                        .test_support(),
                )
                .child(
                    button("rail-open", "folder-plus", "创建项目", p)
                        .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                ),
        )
}
