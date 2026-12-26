//! 子智能体面板只读取当前会话的公开时间线，展开记录不会向核心发起请求。
use std::time::Duration;

use goldbot_core::ActivityState;
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{Chat, Goldesk, style::*, summary::Tab, timeline::Line};

pub(crate) fn status_label(state: ActivityState) -> &'static str {
    match state {
        ActivityState::Running => "处理中",
        ActivityState::Completed => "已完成",
        ActivityState::Cancelled => "已取消",
        ActivityState::Failed => "失败",
    }
}

fn badge(index: usize, size: f32, p: Palette) -> impl IntoElement {
    let (glyph, color) = match index % 4 {
        0 => ("aperture", p.good),
        1 => ("component", rgb(0x23989d).into()),
        2 => ("orbit", p.accent),
        _ => ("atom", rgb(0x9877d2).into()),
    };
    icon(glyph, size).text_color(color)
}

fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
}

fn running(line: &Line) -> bool {
    matches!(
        line,
        Line::Worker {
            state: ActivityState::Running,
            ..
        }
    )
}

impl Goldesk {
    pub(crate) fn worker_summary(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let log = &chat.history;
        let count = log.active_workers();
        let total = log.worker_rows.len();
        let mut link = control("worker-summary", p).w_full().gap_1();
        if total == 0 {
            link = link.child(icon("bot", 16.)).text_color(p.muted);
        }
        for (ordinal, _) in log
            .worker_rows
            .iter()
            .enumerate()
            .filter(|&(_, &i)| count == 0 || running(&log.lines[i]))
            .take(4)
        {
            link = link.child(badge(ordinal, 16., p));
        }
        let label = if count > 0 {
            format!("{count} 个运行中")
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
                link.child(div().pl_1().child(label))
                    .on_click(cx.listener(|this, _, w, cx| this.show_tab(Tab::Workers, w, cx)))
                    .test_support(),
            )
    }

    pub(crate) fn worker_panel(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let log = &chat.history;
        let mut list = col()
            .id(SharedString::from(format!("workers-{}", chat.handle.id())))
            .flex_1()
            .overflow_y_scroll()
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
        let active = log.active_workers();
        for (is_active, id, title, count) in [
            (true, "workers-active", "活跃", active),
            (
                false,
                "workers-ended",
                "已结束",
                log.worker_rows.len() - active,
            ),
        ] {
            if count == 0 {
                continue;
            }
            let rows = log
                .worker_rows
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, i)| running(&log.lines[i]) == is_active);
            let mut group = col()
                .w_full()
                .max_w(px(800.))
                .flex_shrink_0()
                .gap_1()
                .child(
                    div()
                        .id(id)
                        .px_2()
                        .pt_4()
                        .pb_1()
                        .text_color(p.muted)
                        .child(format!("{title} · {count}"))
                        .test_support(),
                );
            // 活跃任务按启动顺序固定位置，旧轮次依然可从已结束分组中查看。
            if is_active {
                for (ordinal, i) in rows {
                    group = group.child(self.worker_row(chat, ordinal, i, p, cx));
                }
            } else {
                for (ordinal, i) in rows.rev() {
                    group = group.child(self.worker_row(chat, ordinal, i, p, cx));
                }
            }
            list = list.child(group);
        }
        col().flex_1().w_full().child(list)
    }

    fn worker_row(
        &self,
        chat: &Chat,
        ordinal: usize,
        i: usize,
        p: Palette,
        cx: &mut Context<Self>,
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
        let (name, task) = title.split_once(" · ").unwrap_or((title, ""));
        let status = status_label(*state);
        let color = match state {
            ActivityState::Running | ActivityState::Cancelled => p.muted,
            ActivityState::Completed => p.good,
            ActivityState::Failed => p.bad,
        };
        let preview = view
            .latest
            .and_then(|index| details.get(index))
            .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
            .unwrap_or(if task.is_empty() { status } else { task });
        let heading = row()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(name.to_owned()),
            )
            .when(
                !matches!(state, ActivityState::Running) && preview != status,
                |el| el.child(div().text_size(px(12.)).text_color(color).child(status)),
            )
            .when_some(view.duration(), |el, duration| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.))
                        .text_color(p.muted)
                        .child(elapsed(duration)),
                )
            });
        let key = chat.handle.id().to_owned();
        let head = control(("worker", i), p)
            .w_full()
            .h_auto()
            .py_2()
            .gap_3()
            .when(view.expanded, |el| el.bg(p.selected))
            .child(badge(ordinal, 20., p))
            .child(
                col().flex_1().gap(px(3.)).child(heading).child(
                    div()
                        .text_color(if preview == status { color } else { p.muted })
                        .truncate()
                        .child(preview.chars().take(180).collect::<String>()),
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
            let body = if details.is_empty() {
                status.to_owned()
            } else {
                details.join("\n")
            };
            block = block.child(
                col()
                    .id(("worker-details", i))
                    .ml_4()
                    .mt_1()
                    .mr_2()
                    .pl_3()
                    .py_1()
                    .border_l_1()
                    .border_color(p.line)
                    .gap_2()
                    .flex_shrink_0()
                    .child(title.clone())
                    .child(div().text_size(px(12.)).text_color(p.muted).child(body))
                    .test_support(),
            );
        }
        block
    }
}
