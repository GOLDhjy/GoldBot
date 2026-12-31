//! 动态成员工作时在正文之后展示，结束后与任务图共用原位摘要。
use goldbot_core::{ActivityState, WorkerPhase};
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{
    Goldesk,
    style::*,
    timeline::{Line, Timeline, WorkerStep, WorkerView},
    workers::{elapsed, phase_color, reason, reveal, task_label},
};

#[derive(Clone, Copy)]
pub(super) enum Placement {
    Preview,
    History,
    Tail { compact: bool, clock: bool },
}

impl Placement {
    fn live(self) -> bool {
        matches!(self, Self::Tail { .. })
    }

    fn compact(self) -> bool {
        matches!(self, Self::Tail { compact: true, .. })
    }
}

struct Member<'a> {
    index: usize,
    title: String,
    phase: WorkerPhase,
    view: &'a WorkerView,
    details: &'a [String],
}

impl<'a> Member<'a> {
    fn new(history: &'a Timeline, index: usize, ordinal: Option<usize>) -> Self {
        let Line::Worker {
            title,
            state,
            details,
            view,
        } = &history.lines[index]
        else {
            unreachable!("子任务组只含子任务")
        };
        let phase = view.report.as_ref().map_or_else(
            || match state {
                ActivityState::Running => WorkerPhase::Running,
                ActivityState::Completed => WorkerPhase::Completed,
                ActivityState::Cancelled => WorkerPhase::Cancelled,
                ActivityState::Failed => WorkerPhase::Failed,
            },
            |r| r.phase,
        );
        Self {
            index,
            title: task_label(title, view.report.as_deref(), ordinal),
            phase,
            view,
            details,
        }
    }

    fn time(&self, place: Placement) -> Option<String> {
        if self.view.report.as_ref().is_some_and(|r| r.runs == 0) {
            return None;
        }
        self.view.duration().map(|time| {
            let duration = if place.live() && time.as_secs() > 0 {
                super::format_elapsed(time)
            } else {
                elapsed(time)
            };
            if self.view.report.as_ref().is_some_and(|r| r.runs > 1) {
                format!("累计 {duration}")
            } else {
                duration
            }
        })
    }

    fn summary(&self) -> String {
        if let Some(text) = self.view.report.as_deref().and_then(reason) {
            return text;
        }
        if !self.view.current.is_empty() {
            return self.view.current.clone();
        }
        if self.view.latest.is_none() {
            return String::new();
        }
        self.view
            .steps
            .iter()
            .rev()
            .find(|(_, step)| matches!(step, WorkerStep::Tool | WorkerStep::Message))
            .and_then(|(i, _)| self.details.get(*i))
            .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
            .map(|text| text.chars().take(160).collect())
            .unwrap_or_default()
    }

    fn status(&self, place: Placement) -> (&str, String) {
        if !place.live() {
            return (self.phase.label(), self.summary());
        }
        // 等待模型是当前阶段，不能替换刚完成的公开工具。工具回执和压缩消息不作动作标题。
        let tool = self
            .view
            .steps
            .iter()
            .rev()
            .find(|(_, step)| matches!(step, WorkerStep::Tool))
            .and_then(|(i, _)| self.details.get(*i));
        let label = if self.phase == WorkerPhase::Running
            && !self.view.current.is_empty()
            && tool != Some(&self.view.current)
        {
            self.view.current.as_str()
        } else {
            self.phase.label()
        };
        let note = tool
            .cloned()
            .or_else(|| self.view.report.as_deref().and_then(reason))
            .unwrap_or_default();
        (label, note)
    }

    fn row(
        &self,
        id: &str,
        single: bool,
        place: Placement,
        p: Palette,
        w: &mut Window,
        cx: &mut Context<Goldesk>,
    ) -> impl IntoElement + use<> {
        let key = id.to_owned();
        let index = self.index;
        let live = place.live();
        let (label, note) = self.status(place);
        let color = phase_color(self.phase, p);
        let time = self.time(place);
        let accessible = format!(
            "查看{} {} · {label} {} {note}",
            self.view.kind(),
            self.title,
            time.as_deref().unwrap_or("")
        );
        let status = row()
            .gap_1()
            .when(place.compact(), |el| el.w_full())
            .when(live && self.phase.is_running(), |el| {
                el.child(super::tools::spinner(p))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(if live && self.phase == WorkerPhase::Running {
                        p.muted
                    } else {
                        color
                    })
                    .child(label.to_owned()),
            )
            .when_some(time, |el, time| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.))
                        .text_color(p.muted)
                        .child(if live { format!("· {time}") } else { time }),
                )
            });
        let head = row()
            .w_full()
            .gap_2()
            .when(place.compact(), |el| el.flex_col().items_start().gap_0())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .map(|el| {
                        if place.compact() {
                            el.w_full()
                        } else {
                            el.flex_1()
                        }
                    })
                    .when(live, |el| el.font_weight(FontWeight::MEDIUM))
                    .child(self.title.to_owned()),
            )
            .child(status);
        control(("worker-link", index), p)
            .w_full()
            .h_auto()
            .py_1()
            .gap_2()
            .focus(move |el| el.bg(p.selected))
            .role(Role::Button)
            .aria_label(accessible)
            .when(!live, |el| {
                el.child(div().size(px(6.)).rounded_full().bg(color).flex_shrink_0())
            })
            .child(
                col()
                    .flex_1()
                    .min_w_0()
                    .when(!single, |el| el.child(head))
                    .when(!live || !note.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .h(px(20.))
                                .truncate()
                                .text_size(px(12.))
                                .text_color(p.muted)
                                .child(if note.is_empty() && self.view.reply.is_some() {
                                    "查看答复".to_owned()
                                } else if note.is_empty() {
                                    "暂无公开步骤".to_owned()
                                } else {
                                    note
                                }),
                        )
                    }),
            )
            .when(single, |el| {
                el.child(icon("chevron-right", 13.).text_color(p.muted))
            })
            .on_click(cx.listener(move |desk, _, w, cx| reveal(desk, &key, index, w, cx)))
            .test_support()
            .track_focus(&focus(id, "worker-link", index, w, cx))
    }
}

fn focus(
    id: &str,
    kind: &str,
    index: usize,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) -> FocusHandle {
    let key = SharedString::from(format!("{id}-{kind}-{index}"));
    w.use_keyed_state(key, cx, |_, cx| cx.focus_handle().tab_stop(true))
        .read(cx)
        .clone()
}

// 异常靠前，窄窗截断也不会被已完成数量盖住。
fn counts(
    members: &[Member<'_>],
    p: Palette,
) -> (String, Vec<(std::ops::Range<usize>, HighlightStyle)>) {
    use WorkerPhase::*;
    let order = [
        (Failed, "失败"),
        (TimedOut, "超时"),
        (Incomplete, "未完成"),
        (Cancelling, "取消中"),
        (Retrying, "重试中"),
        (Running, "运行"),
        (Waiting, "等待"),
        (Queued, "排队"),
        (Cancelled, "取消"),
        (Skipped, "跳过"),
        (Completed, "完成"),
    ];
    let mut summary = String::new();
    let mut highlights = Vec::new();
    for (phase, name) in order {
        let count = members.iter().filter(|m| m.phase == phase).count();
        if count > 0 {
            if !summary.is_empty() {
                summary.push_str(" · ");
            }
            let start = summary.len();
            summary.push_str(&format!("{name} {count}"));
            if matches!(phase, Failed | TimedOut | Incomplete) {
                highlights.push((
                    start..summary.len(),
                    HighlightStyle {
                        color: Some(phase_color(phase, p)),
                        ..Default::default()
                    },
                ));
            }
        }
    }
    (summary, highlights)
}

pub(super) fn render(
    id: &str,
    history: &Timeline,
    head: usize,
    place: Placement,
    p: Palette,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) -> Div {
    let group = &history.worker_groups[&head];
    let members: Vec<_> = group
        .iter()
        .enumerate()
        .map(|(ordinal, &i)| Member::new(history, i, (group.len() > 1).then_some(ordinal)))
        .collect();
    let live = place.live();
    let expanded = history.worker_open(head);
    let single = members.len() == 1 && !(live && expanded);
    let (name, status, color, highlights) = if single {
        let one = &members[0];
        let mut label = one.phase.label().to_string();
        if let Some(time) = one.time(place) {
            label.push_str(&format!(" · {time}"));
        }
        let title = format!("{} · {}", one.view.kind(), one.title);
        (title, label, phase_color(one.phase, p), vec![])
    } else {
        let (summary, highlights) =
            if live && members.iter().all(|m| m.phase == WorkerPhase::Running) {
                ("运行中".to_owned(), vec![])
            } else if members[0].view.dynamic()
                && members.iter().all(|m| m.phase == WorkerPhase::Completed)
            {
                ("全部完成".to_owned(), vec![])
            } else {
                counts(&members, p)
            };
        let kind = members[0].view.kind();
        let name = if members.len() == 1 {
            kind.to_owned()
        } else {
            format!("{kind} · {} 项", members.len())
        };
        (name, summary, p.muted, highlights)
    };
    let clock = history
        .started
        .filter(|_| matches!(place, Placement::Tail { clock: true, .. }))
        .map(|start| format!("本轮 {}", super::format_elapsed(start.elapsed())));
    let mut accessible = if live && expanded && members.len() == 1 {
        format!(
            "{} · {} · {status}",
            members[0].view.kind(),
            members[0].title
        )
    } else {
        format!("{name} · {status}")
    };
    if let Some(time) = &clock {
        accessible.push_str(&format!(" · {time}"));
    }
    let mut clock = clock.map(|time| {
        div()
            .text_size(px(12.))
            .text_color(p.muted)
            .truncate()
            .child(if place.compact() {
                time
            } else {
                format!("· {time}")
            })
    });
    let below = if place.compact() { clock.take() } else { None };
    let key = id.to_owned();
    let header = control(("detail", head), p)
        .max_w_full()
        .px_1()
        .gap_2()
        .focus(move |el| el.bg(p.selected))
        .role(Role::Button)
        .aria_label(accessible)
        .text_color(p.muted)
        .child(icon("bot", 16.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .when(!single, |el| el.flex_shrink_0())
                .text_color(p.text)
                .child(name),
        )
        .child(
            div()
                .text_color(color)
                .truncate()
                .when(single, |el| el.flex_shrink_0())
                .child(StyledText::new(status).with_highlights(highlights)),
        )
        .children(clock)
        .child(icon(
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
            14.,
        ))
        .on_click(cx.listener(move |desk, _, _, cx| desk.toggle_detail(&key, head, None, cx)))
        .test_support()
        .track_focus(&focus(id, "worker-heading", head, w, cx));
    let mut block = col()
        .w_full()
        .items_start()
        .py_1()
        .gap_1()
        .text_size(px(13.))
        .line_height(px(20.))
        .child(header)
        .when_some(below, |el, time| el.child(time.ml_3()));
    if expanded {
        let mut body = col()
            .ml_3()
            .pl_2()
            .border_l_1()
            .border_color(p.line)
            .when(!live, |el| el.max_w(px(520.)))
            .flex_1();
        for member in members {
            if !matches!(place, Placement::Preview) {
                body = body.child(member.row(id, single, place, p, w, cx));
            } else {
                // 只读工作树预览没有关联的侧栏，保留查看历史明细的能力。
                body = body
                    .child(div().child(member.title.to_owned()))
                    .child(div().text_color(p.muted).child(member.details.join("\n")));
            }
        }
        block = block.child(row().w_full().child(body));
    }
    block
}
