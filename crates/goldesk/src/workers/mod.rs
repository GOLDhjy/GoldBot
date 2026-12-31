//! 子智能体面板视图渲染。只读取当前会话的公开时间线，展开记录不会向核心发起请求。

mod projection;

use goldbot_core::{ActivityState, WorkerMessageKind, WorkerPhase};
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Chat, Goldesk,
    conversation::{copy_button, markdown},
    style::*,
    summary::Tab,
    timeline::{Line, WorkerStep},
};
use projection::{PanelItem, is_running, legacy_title_parts, number, panel_items, worker_metadata};
pub(crate) use projection::{elapsed, reason, status_label, task_label};

fn badge(index: usize, size: f32, p: Palette) -> impl IntoElement {
    let (glyph, color) = match index % 4 {
        0 => ("aperture", p.good),
        1 => ("component", rgb(0x23989d).into()),
        2 => ("orbit", p.accent),
        _ => ("atom", rgb(0x9877d2).into()),
    };
    icon(glyph, size).text_color(color)
}

pub(crate) fn render_summary(chat: &Chat, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let log = &chat.history;
    let count = log.active_workers();
    let members = log
        .worker_rows
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, i)| log.latest_worker(i) == i);
    let total = members.clone().count();
    let mut link = control("worker-summary", p).w_full().gap_1();
    if total == 0 {
        link = link.child(icon("bot", 16.)).text_color(p.muted);
    }
    for (ordinal, _) in members
        .filter(|&(_, i)| count == 0 || is_running(&log.lines[i]))
        .take(4)
    {
        link = link.child(badge(ordinal, 16., p));
    }
    let label = if count > 0 {
        format!("{count} 个活跃 · 共 {total} 个")
    } else if total > 0 {
        format!("{total} 个已结束")
    } else {
        "暂无子智能体".to_owned()
    };
    col()
        .w_full()
        .flex_shrink_0()
        .gap_1()
        .child(div().px_2().text_color(p.muted).child("子智能体"))
        .child(
            link.child(div().pl_1().child(label.clone()))
                .role(Role::Button)
                .aria_label(format!("查看子智能体 · {label}"))
                .tab_index(0)
                .focus(move |el| el.bg(p.selected))
                .on_click(cx.listener(|this, _, w, cx| this.show_tab(Tab::Workers, w, cx)))
                .test_support(),
        )
}

pub(crate) fn reveal(
    desk: &mut Goldesk,
    key: &str,
    i: usize,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    if desk.active.as_deref() != Some(key) {
        return;
    }
    let Some(chat) = desk.chats.get_mut(key) else {
        return;
    };
    if !matches!(chat.history.lines.get(i), Some(Line::Worker { .. })) {
        return;
    }
    let latest = chat.history.latest_worker(i);
    let Some(position) = panel_items(&chat.history)
        .iter()
        .position(|row| matches!(row, PanelItem::Worker { line, .. } if *line == latest))
    else {
        return;
    };
    if let Line::Worker { view, .. } = &mut chat.history.lines[latest] {
        view.expanded = true;
        chat.summary.worker_scroll.scroll_to_top_of_item(position);
        desk.show_tab(Tab::Workers, w, cx);
    }
}

pub(crate) fn render_panel(chat: &Chat, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let log = &chat.history;
    let mut list = col()
        .id(SharedString::from(format!("workers-{}", chat.handle.id())))
        .flex_1()
        .overflow_y_scroll()
        .track_scroll(&chat.summary.worker_scroll)
        .items_center()
        .px_2()
        .pb_4()
        .text_size(px(13.))
        .line_height(px(20.));
    if log.worker_rows.is_empty() {
        list = list.child(
            col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(p.muted)
                .child(icon("bot", 24.))
                .child("当前会话还没有子智能体"),
        );
    }
    let available = chat.handle.snapshot().resumable_workers;
    for item in panel_items(log) {
        let row = match item {
            PanelItem::Section { active, count } => {
                let (id, title) = if active {
                    ("workers-active", "活跃")
                } else {
                    ("workers-ended", "已结束")
                };
                row()
                    .id(id)
                    .w_full()
                    .max_w(px(800.))
                    .flex_shrink_0()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .gap_2()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title)
                    .child(div().text_color(p.muted).child(count.to_string()))
                    .child(div().flex_1().h(px(1.)).bg(p.line))
                    .test_support()
                    .into_any_element()
            }
            PanelItem::Header {
                label,
                first,
                active,
                total,
            } => {
                let summary = if active > 0 && active < total {
                    format!("{} 项已结束 · 共 {total} 项", total - active)
                } else {
                    format!("共 {total} 项")
                };
                row()
                    .id(("worker-group", first))
                    .w_full()
                    .max_w(px(800.))
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child(label)
                    .child(div().flex_1())
                    .child(summary)
                    .test_support()
                    .into_any_element()
            }
            PanelItem::Worker { index, line } => worker_row(chat, index, line, &available, p, cx)
                .max_w(px(800.))
                .into_any_element(),
        };
        list = list.child(row);
    }
    col().flex_1().w_full().child(list)
}

pub(crate) fn phase_color(phase: WorkerPhase, p: Palette) -> Hsla {
    match phase {
        WorkerPhase::Running => p.accent,
        WorkerPhase::Completed => p.good,
        WorkerPhase::Failed | WorkerPhase::TimedOut => p.bad,
        WorkerPhase::Retrying | WorkerPhase::Cancelling | WorkerPhase::Incomplete => p.warn,
        _ => p.muted,
    }
}

fn worker_row(
    chat: &Chat,
    index: Option<usize>,
    i: usize,
    available: &[String],
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    let Line::Worker {
        title,
        state,
        details,
        view,
    } = &chat.history.lines[i]
    else {
        unreachable!("子智能体面板索引应指向子任务")
    };
    let report = view.report.as_deref();
    let legacy = legacy_title_parts(title, report);
    let status = report.map_or(status_label(*state), |r| r.phase.label());
    let color = report.map_or_else(
        || match state {
            ActivityState::Running | ActivityState::Cancelled => p.muted,
            ActivityState::Completed => p.good,
            ActivityState::Failed => p.bad,
        },
        |r| phase_color(r.phase, p),
    );
    let label = match legacy {
        Some((name, _)) => name.to_owned(),
        None => task_label(title, report, index),
    };
    let ordinal = chat.history.worker_rows.binary_search(&i).unwrap();
    let heading = row()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .when(!view.expanded, |el| el.truncate())
                .font_weight(FontWeight::MEDIUM)
                .child(label.clone()),
        )
        .child(
            div()
                .id(("worker-status", i))
                .flex_shrink_0()
                .rounded(px(5.))
                .px_1()
                .text_size(px(12.))
                .text_color(color)
                .bg(color.opacity(0.09))
                .child(status)
                .test_support(),
        )
        .child(
            icon(
                if view.expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                13.,
            )
            .text_color(p.muted),
        );
    let explanation = report.and_then(reason);
    let preview = explanation
        .as_deref()
        .or_else(|| (!view.current.is_empty()).then_some(view.current.as_str()))
        .or_else(|| view.reply.map(|(n, _)| details[n].as_str()))
        .or_else(|| view.latest.and_then(|n| details.get(n)).map(String::as_str))
        .or_else(|| legacy.and_then(|(_, task)| (!task.is_empty()).then_some(task)))
        .and_then(|text| text.lines().find(|line| !line.trim().is_empty()));
    let metadata = worker_metadata(view, is_running(&chat.history.lines[i]), available);
    let key = chat.handle.id().to_owned();
    let head = control(("worker", i), p)
        .w_full()
        .h_auto()
        .py_2()
        .gap_2()
        .items_start()
        .role(Role::Button)
        .aria_label(format!("{} · {label} · {status} · {metadata}", view.kind()))
        .tab_index(0)
        .focus(move |el| el.bg(p.selected))
        .when(view.expanded, |el| el.bg(p.hover))
        .child(div().pt(px(1.)).child(badge(ordinal, 18., p)))
        .child(
            col()
                .flex_1()
                .gap(px(2.))
                .child(heading)
                .when_some(preview.filter(|_| !view.expanded), |el, text| {
                    let text = text.chars().take(180).collect::<String>();
                    el.child(
                        div()
                            .id(("worker-preview", i))
                            .truncate()
                            .aria_label(text.clone())
                            .child(text)
                            .test_support(),
                    )
                })
                .child(
                    div()
                        .id(("worker-metrics", i))
                        .text_size(px(12.))
                        .text_color(p.muted)
                        .child(metadata)
                        .test_support(),
                ),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(chat) = this.chats.get_mut(&key)
                && let Some(Line::Worker { view, .. }) = chat.history.lines.get_mut(i)
            {
                view.expanded = !view.expanded;
                cx.notify();
            }
        }))
        .test_support();
    let mut block = col().w_full().flex_shrink_0().child(head);
    if view.expanded {
        block = block.child(worker_details(chat, i, p, cx));
    }
    block
}

fn worker_details(
    chat: &Chat,
    i: usize,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> impl IntoElement + use<> {
    let Line::Worker {
        title,
        view,
        state,
        details,
    } = &chat.history.lines[i]
    else {
        unreachable!()
    };
    let mut body = col()
        .id(("worker-details", i))
        .ml_4()
        .mt_1()
        .mr_2()
        .pl_3()
        .py_1()
        .border_l_1()
        .border_color(p.line)
        .gap_1()
        .flex_shrink_0()
        .text_size(px(12.))
        .text_color(p.muted);
    if let Some(r) = view.report.as_deref() {
        if !r.dependencies.is_empty() {
            body = body.child(div().child(format!("依赖 · {}", r.dependencies.join("、"))));
        }
        if let Some(note) = reason(r) {
            body = body.child(div().text_color(phase_color(r.phase, p)).child(note));
        }
        if !view.interrupted && r.usage.reported > 0 {
            let scope = if r.runs > 1 { "累计" } else { "" };
            body = body.child(div().child(format!("{scope}用量已报 {} 次", r.usage.reported)));
        }
    } else {
        body = body.child(div().text_color(p.text).child(title.to_owned()));
    }
    if let Some((used, size)) = view.context {
        body = body.child(
            div()
                .id(("worker-context", i))
                .child(format!(
                    "上下文占用 · {} / {}",
                    number(used.into()),
                    number(size.into())
                ))
                .test_support(),
        );
    }
    // 运行时直接展示公开步骤。只从终态判断是否折叠，刷新和重绘不重置用户选择。
    let ended = !matches!(state, ActivityState::Running);
    if ended {
        let key = chat.handle.id().to_owned();
        let label = format!("执行过程 · {} 条记录", view.steps.len());
        body = body.child(
            control(("worker-steps", i), p)
                .w_full()
                .px_0()
                .tab_index(0)
                .role(Role::Button)
                .aria_label(label.clone())
                .gap_2()
                .focus(move |el| el.bg(p.selected))
                .child(icon("list-tree", 14.))
                .child(div().min_w_0().truncate().child(label))
                .child(icon(
                    if view.steps_expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    14.,
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(chat) = this.chats.get_mut(&key)
                        && let Some(Line::Worker { view, .. }) = chat.history.lines.get_mut(i)
                    {
                        view.steps_expanded = !view.steps_expanded;
                        cx.notify();
                    }
                }))
                .test_support(),
        );
    } else if !view.steps.is_empty() || !view.current.is_empty() {
        body = body.child(
            div()
                .pt_1()
                .font_weight(FontWeight::MEDIUM)
                .child("执行过程"),
        );
    }
    if !ended || view.steps_expanded {
        let mut process = col().id(("worker-process", i)).gap_1().flex_shrink_0();
        if ended && view.steps.is_empty() {
            process = process.child("没有公开步骤");
        }
        for &(n, step) in &view.steps {
            let (glyph, color) = match step {
                WorkerStep::Tool => ("square-terminal", p.muted),
                WorkerStep::Receipt(true) => ("check", p.good),
                WorkerStep::Receipt(false) => ("circle-alert", p.bad),
                WorkerStep::Message => ("message-square", p.accent),
                WorkerStep::Compaction => ("archive", p.muted),
            };
            process = process.child(
                row()
                    .items_start()
                    .gap_2()
                    .child(div().pt(px(3.)).child(icon(glyph, 14.).text_color(color)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(p.text)
                            .child(details[n].clone()),
                    ),
            );
        }
        if !view.current.is_empty() && view.latest.is_none_or(|n| details[n] != view.current) {
            process = process.child(div().text_color(p.accent).child(view.current.clone()));
        }
        body = body.child(process.test_support());
    }
    if let Some((n, kind)) = view.reply {
        let partial = kind == WorkerMessageKind::Incomplete;
        let label = if partial {
            "阶段答复 · 未完成"
        } else {
            "最终答复"
        };
        let text = &details[n];
        body = body.child(
            col()
                .id(("worker-result", i))
                .flex_shrink_0()
                .mt_1()
                .pt_1()
                .pb_2()
                .border_t_1()
                .border_color(p.line)
                .text_color(p.text)
                .text_size(px(13.))
                .child(
                    row()
                        .justify_between()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .when(partial, |el| el.text_color(p.warn))
                                .child(label),
                        )
                        .child(
                            copy_button(("worker-copy", i), text.clone(), p)
                                .role(Role::Button)
                                .tab_index(0)
                                .focus(move |el| el.bg(p.selected))
                                .aria_label(format!("复制{label}"))
                                .test_support(),
                        ),
                )
                .child(markdown(
                    format!("worker-result-{}-{i}", view.id).into(),
                    text.clone(),
                    p,
                ))
                .test_support(),
        );
    } else if ended
        && view
            .report
            .as_ref()
            .is_some_and(|r| matches!(r.phase, WorkerPhase::Completed | WorkerPhase::Incomplete))
    {
        let label = if view.report.as_ref().is_some_and(|r| r.dispatch == 0) {
            "旧记录未单独标记答复"
        } else {
            "未收到最终答复"
        };
        body = body.child(div().id(("worker-empty", i)).child(label).test_support());
    }
    body.test_support()
}
