//! 会话主区外框 chrome（空项目引导、顶部工具栏、新对话欢迎区、快捷提示与底部状态栏）。
//! 全部采用接收 `&Goldesk` 与快照引用的无状态渲染函数，避免向 `Goldesk` 扩散额外 `impl` 块。

use goldbot_core::{ContextBreakdown, ContextUsage, SessionSnapshot};
use gpui_kit::{
    component::{Sizable, progress::ProgressCircle, tooltip::Tooltip},
    prelude::FluentBuilder,
    *,
};

use crate::{Chat, Goldesk, composer::Menu, style::*};

pub(super) fn empty_project_state(desk: &Goldesk, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    col()
        .flex_1()
        .w_full()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .gap_4()
        .child(mark(46.))
        .child(
            div()
                .text_size(px(28.))
                .line_height(px(36.))
                .font_weight(FontWeight::MEDIUM)
                .child("Goldesk"),
        )
        .child(if desk.workspace.loading {
            div().text_color(p.muted).child("正在打开项目…")
        } else {
            div().child(
                primary("open-project", "创建项目", p)
                    .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
            )
        })
}

pub(super) fn header(
    desk: &Goldesk,
    chat: &Chat,
    snapshot: &SessionSnapshot,
    fresh: bool,
    w: &Window,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    row()
        .w_full()
        .h(px(48.))
        .flex_shrink_0()
        .pl_5()
        .pr_3()
        .gap_1()
        .when(!fresh, |el| el.border_b_1().border_color(p.line))
        .when(!fresh, |el| {
            el.child(icon("folder", 15.).text_color(p.muted))
        })
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(snapshot.title.clone().unwrap_or_else(|| "新对话".into())),
        )
        .child(desk.menu_trigger(
            Menu::Thread,
            button("thread-settings", "ellipsis", "会话操作", p).text_color(p.muted),
            p,
            cx,
        ))
        .child(div().flex_1())
        .when(
            desk.workspace.loading || (chat.planned_tree.is_some() && chat.history.submitting),
            |el| {
                el.child(div().text_color(p.muted).child(
                    if chat.planned_tree.is_some() && chat.history.submitting {
                        "正在准备工作树…"
                    } else {
                        "正在打开…"
                    },
                ))
            },
        )
        .child(
            desk.menu_trigger(
                Menu::Open,
                control("open-in", p)
                    .rounded_full()
                    .text_size(px(13.))
                    .border_1()
                    .border_color(p.line)
                    .gap(px(5.))
                    .child(icon("square-code", 15.).text_color(p.accent))
                    .child("打开")
                    .child(icon("chevron-down", 12.).text_color(p.muted)),
                p,
                cx,
            ),
        )
        .child(
            button("terminal", "square-terminal", "切换终端  Ctrl+`", p)
                .when(chat.show_terminal, |el| el.bg(p.selected))
                .on_click(cx.listener(|this, _, w, cx| this.toggle_terminal(w, cx))),
        )
        .child(
            button("review", "panel-right", "摘要、变更与子智能体  Ctrl+J", p)
                .when(
                    chat.show_review
                        && !(chat.summary.automatic
                            && crate::splitter::work_width(&desk.workspace.prefs, w) < px(890.)),
                    |el| el.bg(p.selected),
                )
                .on_click(cx.listener(|this, _, w, cx| this.toggle_review(w, cx)))
                .test_support(),
        )
}

pub(super) fn welcome(
    desk: &Goldesk,
    chat: &Chat,
    snapshot: &SessionSnapshot,
    w: &Window,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    col()
        .flex_1()
        .w_full()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .px_5()
        .text_size(px(27.))
        .line_height(px(34.))
        .font_weight(FontWeight::MEDIUM)
        .when(
            !chat.show_terminal && w.viewport_size().height >= px(550.),
            |el| el.child(div().mb(px(15.)).child(mark(46.))),
        )
        .child("开始构建")
        .child(
            desk.menu_trigger(
                Menu::Project,
                control("pick-project", p)
                    .min_w_0()
                    .max_w_full()
                    .h(px(38.))
                    .text_color(p.muted)
                    .child(
                        div().min_w_0().truncate().child(
                            desk.workspace
                                .prefs
                                .project_name(desk.workspace.prefs.project_root(&snapshot.cwd)),
                        ),
                    )
                    .child(icon("chevron-down", 18.)),
                p,
                cx,
            ),
        )
}

pub(super) fn starter_hints(chat: &Chat, w: &Window, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let mut hints = row().w_full().justify_center().gap_2().flex_shrink_0();
    if chat.files.is_empty()
        && chat.input.read(cx).value().is_empty()
        && !chat.show_terminal
        && w.viewport_size().height > px(550.)
    {
        for (i, (glyph, label, prompt)) in [
            (
                "book-open",
                "了解项目",
                "请梳理这个项目的架构、主要入口和本地运行方式。",
            ),
            (
                "git-pull-request",
                "审查变更",
                "请审查当前工作区的变更，按严重程度列出潜在问题和测试缺口。",
            ),
            (
                "list-checks",
                "制定计划",
                "请先阅读相关代码，给出分步开发和验收计划。目标是",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            hints = hints.child(
                control(("starter", i), p)
                    .text_size(px(13.))
                    .text_color(p.muted)
                    .border_1()
                    .border_color(p.line)
                    .rounded_full()
                    .px_3()
                    .gap_2()
                    .child(icon(glyph, 14.))
                    .child(label)
                    .on_click(cx.listener(move |this, _, w, cx| {
                        if let Some(chat) = this.chat()
                            && chat.input.read(cx).value().is_empty()
                        {
                            chat.input.update(cx, |s, cx| {
                                s.replace(prompt, w, cx);
                                s.focus(w, cx);
                            });
                        }
                    }))
                    .test_support(),
            );
        }
    }
    hints
}

fn tokens(value: u32) -> String {
    let mut text = value.to_string();
    for i in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(i, ',');
    }
    text
}

fn usage_label(usage: ContextUsage) -> String {
    let pct = usage.used as f32 * 100. / usage.size.max(1) as f32;
    let window = if usage.fallback_window {
        "默认窗口"
    } else {
        "窗口"
    };
    format!(
        "上下文估算 {pct:.0}% · 已用 {} / {window} {}",
        tokens(usage.used),
        tokens(usage.size)
    )
}

fn budget_label(usage: ContextUsage) -> String {
    let mut text = format!(
        "预留 {} · 可用 {}",
        tokens(usage.reserved),
        tokens(usage.available)
    );
    if usage.input_limit < usage.size {
        text.push_str(&format!(" · 输入上限 {}", tokens(usage.input_limit)));
    }
    text
}

fn component_rows(p: ContextBreakdown) -> [(&'static str, u32); 9] {
    [
        ("系统提示", p.system),
        ("对话历史", p.conversation),
        ("压缩摘要", p.summaries),
        ("工具定义", p.tool_definitions),
        ("工具调用", p.tool_calls),
        ("工具结果", p.tool_results),
        ("附件", p.attachments),
        ("协议与回放", p.overhead),
        ("合计", p.total()),
    ]
}

fn context_details(usage: ContextUsage, p: Palette) -> impl IntoElement {
    let column = |text: String| div().w(px(96.)).text_right().child(text);
    let previous = usage.last_request.map(component_rows);
    let rows =
        component_rows(usage.breakdown)
            .into_iter()
            .enumerate()
            .map(|(i, (label, current))| {
                let last = previous.map_or_else(|| "—".to_owned(), |rows| tokens(rows[i].1));
                row()
                    .when(label == "合计", |el| {
                        el.mt_1()
                            .pt_1()
                            .border_t_1()
                            .border_color(p.line)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .child(div().flex_1().child(label))
                    .child(column(tokens(current)))
                    .child(column(last).text_color(p.muted))
            });
    col()
        .id("context-usage-details")
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(usage_label(usage)),
        )
        .child(div().mt_1().child(budget_label(usage)))
        .when(!usage.output_known, |el| {
            el.child(
                div()
                    .text_color(p.muted)
                    .child("输出上限未知，按安全余量预留"),
            )
        })
        .child(
            row()
                .mt_2()
                .mb_1()
                .text_color(p.muted)
                .child(div().flex_1().child("Token 估算"))
                .child(column("当前会话".into()))
                .child(column("上次请求".into())),
        )
        .children(rows)
        .child(
            div()
                .my_1()
                .text_color(p.muted)
                .child(if previous.is_some() {
                    "上次请求含当次临时内容 · 非计费用量"
                } else {
                    "暂无上次请求记录 · 非计费用量"
                }),
        )
        .test_support()
}

// 悬停时才读取当前会话的安全预览。切换会话或清空上下文后不沿用旧摘要。
fn context_tip(view: &WeakEntity<Goldesk>, cx: &App) -> Div {
    let Some(desk) = view.upgrade() else {
        return div();
    };
    let Some(chat) = desk.read(cx).chat() else {
        return div();
    };
    let p = Palette::get(cx);
    col()
        .w(px(316.))
        .text_size(px(12.))
        .line_height(px(18.))
        .py_1()
        .gap_1()
        .when_some(chat.handle.snapshot().context_usage, |el, usage| {
            el.child(context_details(usage, p))
        })
        .when_some(chat.history.compaction_status(), |el, label| {
            el.child(div().text_size(px(12.)).child(label.to_owned()))
        })
        .when_some(chat.handle.context_summary_preview(), |el, text| {
            el.child(
                div()
                    .id("context-summary-preview")
                    .child(format!("近期摘要 · {text}"))
                    .test_support(),
            )
        })
}

pub(super) fn status_bar(
    desk: &Goldesk,
    chat: &Chat,
    snapshot: &SessionSnapshot,
    body_width: Pixels,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    let in_worktree = desk
        .workspace
        .prefs
        .worktree_projects
        .contains_key(&snapshot.cwd);
    let mut status = row()
        .w_full()
        .max_w(px(740.))
        .text_size(px(12.))
        .text_color(p.muted)
        .mb_3()
        .gap_2()
        .child(
            desk.menu_trigger(
                Menu::Workspace,
                control("workspace", p)
                    .px_1()
                    .h(px(23.))
                    .when(chat.planned_tree.is_some(), |el| el.text_color(p.accent))
                    .child(icon(
                        if chat.planned_tree.is_some() {
                            "git-branch-plus"
                        } else if in_worktree {
                            "git-branch"
                        } else {
                            "monitor"
                        },
                        14.,
                    ))
                    .child(if chat.planned_tree.is_some() {
                        "新建工作树"
                    } else if in_worktree && matches!(chat.trees, Some(Err(_))) {
                        "工作树不可用"
                    } else if in_worktree {
                        "工作树"
                    } else {
                        "此计算机"
                    })
                    .when(body_width >= px(570.), |el| {
                        el.child(icon("folder", 14.)).child(
                            div().max_w(px(122.)).truncate().child(
                                desk.workspace
                                    .prefs
                                    .project_name(desk.workspace.prefs.project_root(&snapshot.cwd)),
                            ),
                        )
                    })
                    .child(icon("ellipsis", 14.)),
                p,
                cx,
            ),
        )
        .child(div().flex_1())
        .when_some(
            chat.trees.as_ref().and_then(|res| res.as_ref().ok()),
            |el, info| {
                el.child(
                    row()
                        .gap_1()
                        .min_w_0()
                        .child(icon("git-branch", 14.))
                        .child(div().min_w_0().max_w(px(190.)).truncate().child(
                            chat.planned_tree.as_ref().map_or_else(
                                || info.current.clone(),
                                |plan| format!("基于 {}", plan.name()),
                            ),
                        )),
                )
            },
        );
    if let Some(usage) = snapshot.context_usage {
        let pct = usage.used as f32 * 100. / usage.size.max(1) as f32;
        let view = cx.weak_entity();
        status = status.child(
            row()
                .id("context-status")
                .px_1()
                .h(px(23.))
                .flex_shrink_0()
                .child(
                    ProgressCircle::new("usage")
                        .with_size(px(15.))
                        .value(pct.min(100.))
                        .color(if usage.should_compact {
                            p.warn
                        } else {
                            p.muted
                        })
                        .accessibility_label(format!(
                            "{} · {} Token",
                            usage_label(usage),
                            budget_label(usage)
                        )),
                )
                .tooltip(move |w, cx| {
                    let view = view.clone();
                    Tooltip::element(move |_, cx| context_tip(&view, cx))
                        .max_w(px(400.))
                        .build(w, cx)
                })
                .test_support(),
        );
    }
    status
}

#[cfg(test)]
mod tests {
    use super::{ContextBreakdown, ContextUsage, budget_label, component_rows, usage_label};

    #[test]
    fn ring_labels_distinguish_window_fallback_capacity_and_missing_requests() {
        let usage = ContextUsage {
            used: 15_000,
            size: 128_000,
            left: 85_000,
            should_compact: false,
            breakdown: ContextBreakdown {
                system: 4_000,
                conversation: 8_000,
                attachments: 3_000,
                ..Default::default()
            },
            last_request: None,
            reserved: 8_192,
            input_limit: 100_000,
            available: 85_000,
            fallback_window: true,
            output_known: false,
        };
        assert!(usage_label(usage).contains("默认窗口 128,000"));
        assert_eq!(
            budget_label(usage),
            "预留 8,192 · 可用 85,000 · 输入上限 100,000"
        );
        let parts = component_rows(usage.breakdown);
        assert_eq!(parts[8], ("合计", usage.used));
        assert_eq!(parts[..8].iter().map(|(_, n)| n).sum::<u32>(), usage.used);
    }
}
