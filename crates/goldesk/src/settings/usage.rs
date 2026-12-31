//! 设置页只保存已聚合的快照与 UI 选择。独立实体销毁时取消刷新，旧请求无法更新新页面。
mod calendar;

use std::{cmp::Reverse, collections::HashMap, time::Duration};

use chrono::{Datelike, Days, NaiveDate};
use goldbot_core::usage::{Counts, UsageReport, project_key};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Goldesk, style::*};

pub(super) const WIDTH: f32 = 800.;
const YEAR: Days = Days::new(364);

pub(super) struct Panel {
    pub(super) focus: FocusHandle,
    report: Option<UsageReport>,
    names: HashMap<String, String>,
    selected: Option<NaiveDate>,
    models: bool,
    scroll: ScrollHandle,
    width: Pixels,
    _bounds: Subscription,
    _refresh: Task<()>,
}

fn panel_width(w: &Window) -> Pixels {
    (w.viewport_size().width - super::rail_width(w) - px(48.)).min(px(WIDTH))
}

impl Panel {
    pub(super) fn new(desk: &Goldesk, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine = desk.engine.clone();
        let refresh = cx.spawn(async move |this, cx| {
            loop {
                let report = engine.token_usage().await;
                if this
                    .update(cx, |panel, cx| {
                        if panel.report.as_ref() != Some(&report) {
                            let align = panel
                                .report
                                .as_ref()
                                .is_none_or(|r| r.today != report.today);
                            panel.selected = panel
                                .selected
                                .filter(|d| (report.today - YEAR..report.today).contains(d));
                            let today = report.today;
                            let target = panel.selected.unwrap_or(today);
                            panel.report = Some(report);
                            if align {
                                // 首次加载或跨午夜后列可能前移，重新对齐原选择或今天。
                                panel.scroll.scroll_to_item(calendar::column(today, target));
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
                // 也要看到其他进程的写入、跨午夜和系统时区变化。
                cx.background_executor().timer(Duration::from_secs(5)).await;
            }
        });
        let bounds = cx.observe_window_bounds(w, |panel, w, _| {
            panel.sync_width(w);
        });
        let prefs = &desk.workspace.prefs;
        let names = desk
            .visible_projects()
            .into_iter()
            .chain(prefs.worktree_projects.keys().map(|p| p.as_path()))
            .filter(|path| prefs.visible_project_root(path).is_some())
            .map(|path| (project_key(path), prefs.project_name(path)))
            .collect();
        Self {
            focus: cx.focus_handle(),
            report: None,
            names,
            selected: None,
            models: false,
            scroll: ScrollHandle::new(),
            width: panel_width(w),
            _bounds: bounds,
            _refresh: refresh,
        }
    }

    fn sync_width(&mut self, w: &Window) {
        let width = panel_width(w);
        if self.width != width {
            self.width = width;
            if let Some(report) = &self.report {
                self.scroll.scroll_to_item(calendar::column(
                    report.today,
                    self.selected.unwrap_or(report.today),
                ));
            }
        }
    }

    fn select(&mut self, date: NaiveDate, cx: &mut Context<Self>) {
        if let Some(report) = &self.report {
            let date = date.clamp(report.today - YEAR, report.today);
            self.selected = (date != report.today).then_some(date);
            self.scroll
                .scroll_to_item(calendar::column(report.today, date));
            cx.notify();
        }
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = &self.report else { return };
        let day = self.selected.unwrap_or(report.today);
        let next = match ev.keystroke.key.as_str() {
            "left" => day - Days::new(7),
            "right" => day + Days::new(7),
            "up" => day - Days::new(1),
            "down" => day + Days::new(1),
            "home" => report.today - YEAR,
            "end" => report.today,
            _ => return,
        };
        self.select(next, cx);
        window.prevent_default();
        cx.stop_propagation();
    }

    fn tabs(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut tabs = row().p(px(3.)).gap(px(2.)).rounded(px(8.)).bg(p.rail);
        for (models, label, id) in [
            (false, "按项目", "usage-projects"),
            (true, "按模型", "usage-models"),
        ] {
            tabs = tabs.child(
                control(id, p)
                    .h(px(25.))
                    .rounded(px(6.))
                    .text_color(p.muted)
                    .when(self.models == models, |el| {
                        el.bg(p.bg).text_color(p.text).shadow_sm()
                    })
                    .child(label)
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        panel.models = models;
                        cx.notify();
                    }))
                    .test_support(),
            );
        }
        tabs
    }

    fn details(&self, report: &UsageReport, p: Palette, cx: &mut Context<Self>) -> Div {
        let today = report.today;
        let date = self.selected.unwrap_or(today);
        let title = if date == today {
            format!("{}月{}日 · 今天", date.month(), date.day())
        } else {
            format!(
                "{} · {}",
                date.format("%Y年%-m月%-d日"),
                calendar::weekday(date)
            )
        };
        let mut body = col()
            .w_full()
            .border_t_1()
            .border_color(p.line)
            .pt_4()
            .gap_3()
            .child(
                row()
                    .gap_1()
                    .flex_wrap()
                    .child(heading(title))
                    .when(self.selected.is_some(), |el| {
                        el.child(
                            control("usage-today", p)
                                .text_color(p.muted)
                                .underline()
                                .child("回到今天")
                                .on_click(
                                    cx.listener(move |panel, _, _, cx| panel.select(today, cx)),
                                )
                                .test_support(),
                        )
                    })
                    .child(div().flex_1())
                    .child(self.tabs(p, cx)),
            );
        if self.selected.is_some() {
            body = body.child(period_totals(report, date, p));
        }
        let Some(day) = report.days.get(&date) else {
            return body.child(super::hint("这一天还没有统计记录", p));
        };
        if day.total.missing > 0 {
            body = body.child(div().text_color(p.warn).child(format!(
                "有 {} 次请求缺少用量回执，数量和占比仅含已知用量。",
                day.total.missing
            )));
        }
        let groups = if self.models {
            &day.models
        } else {
            &day.projects
        };
        let mut groups = groups.iter().collect::<Vec<_>>();
        groups.sort_by_key(|(_, c)| Reverse(c.tokens));
        for (i, (key, counts)) in groups.into_iter().enumerate() {
            let label = if self.models {
                key.clone()
            } else {
                self.names
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| format!("项目 {}", key.chars().take(8).collect::<String>()))
            };
            body = body.child(group(i, label, *counts, day.total.tokens, p));
        }
        body
    }
}

impl Render for Panel {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::get(cx);
        let mut body = col()
            .id("usage-panel")
            .w_full()
            .flex_shrink_0()
            .gap_5()
            .text_size(px(12.))
            .line_height(px(18.))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key));
        let Some(report) = &self.report else {
            return body.child(super::hint("正在读取本机用量…", p));
        };
        let width = panel_width(w);
        if report.degraded {
            body = body.child(
                div()
                    .id("usage-degraded")
                    .text_color(p.warn)
                    .child("部分用量记录无法读取或保存，下列统计可能不完整。")
                    .test_support(),
            );
        }
        body.child(summary(report, width, p))
            .child(self.calendar(report, f32::from(width), p, cx))
            .child(self.details(report, p, cx))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(p.muted)
                    .child("仅统计启用后的本机请求，按请求结束时的当地日期归属。"),
            )
    }
}

fn summary(report: &UsageReport, width: Pixels, p: Palette) -> Div {
    let today = report.today;
    let mut metrics = row().items_stretch().w_full();
    for (i, (label, (a, b, counts))) in [
        ("今日", (today, today, report.day(today))),
        ("本周", report.week(today)),
        ("本月", report.month(today)),
    ]
    .into_iter()
    .enumerate()
    {
        let amount = number(counts);
        let space = f32::from(width) / 3.;
        let size =
            (space / (amount.len() as f32 * 0.58 + 1.)).clamp(13., (space * 0.15).clamp(18., 28.));
        let tip = format!("{label} {} · {}", period(a, b), description(counts));
        metrics = metrics.child(
            col()
                .id(("usage-metric", i))
                .role(Role::Group)
                .aria_label(tip.clone())
                .flex_1()
                .when(i > 0, |el| {
                    el.border_l_1().border_color(p.line).pl(width * 0.03)
                })
                .text_color(p.muted)
                .child(row().gap_1().child(label).when(counts.missing > 0, |el| {
                    el.child(
                        div()
                            .text_color(p.warn)
                            .text_size(px(11.))
                            .child(format!("缺报 {} 次", counts.missing)),
                    )
                }))
                .child(
                    div()
                        .text_size(px(size))
                        .line_height(px(if width < px(600.) { 33. } else { 41. }))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .truncate()
                        .child(amount),
                )
                .child(div().text_size(px(11.)).child(period(a, b)))
                .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                .test_support(),
        );
    }
    metrics
}

fn period_totals(report: &UsageReport, date: NaiveDate, p: Palette) -> impl IntoElement {
    let mut ranges = row().flex_wrap().gap_x_4().gap_y_1().text_size(px(11.));
    for (i, (label, (a, b, counts))) in [
        ("当日", (date, date, report.day(date))),
        ("所在周", report.week(date)),
        ("所在月", report.month(date)),
    ]
    .into_iter()
    .enumerate()
    {
        let dates = if label == "当日" {
            String::new()
        } else {
            period(a, b)
        };
        ranges = ranges.child(
            row()
                .id(("usage-period", i))
                .role(Role::Group)
                .aria_label(format!("{label} · {}", description(counts)))
                .gap_1()
                .flex_shrink_0()
                .child(div().text_color(p.muted).child(format!("{label} {dates}")))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(description(counts)),
                )
                .test_support(),
        );
    }
    ranges.id("usage-ranges").test_support()
}

fn group(i: usize, label: String, counts: Counts, total: u64, p: Palette) -> impl IntoElement {
    let known = counts.reported > 0 && total != 0;
    let fraction = if known {
        counts.tokens as f64 / total as f64
    } else {
        0.
    };
    let pct = if known {
        format!("{:.1}%", fraction * 100.)
    } else {
        "—".to_owned()
    };
    let amount = description(counts);
    let info = format!("{label} · {amount} · {pct}");
    row()
        .id(("usage-row", i))
        .role(Role::Group)
        .aria_label(info.clone())
        .gap_2()
        .child(div().w(relative(0.29)).truncate().child(label))
        .child(
            div().h(px(6.)).flex_1().rounded_full().bg(p.rail).child(
                div()
                    .h_full()
                    .rounded_full()
                    .bg(p.good)
                    .w(relative(fraction as f32)),
            ),
        )
        .child(div().min_w(px(68.)).text_right().child(amount))
        .child(
            div()
                .w(px(45.))
                .text_right()
                .text_size(px(11.))
                .text_color(p.muted)
                .child(pct),
        )
        .tooltip(move |w, cx| Tooltip::new(info.clone()).build(w, cx))
        .test_support()
}

fn period(a: NaiveDate, b: NaiveDate) -> String {
    let md = |d: NaiveDate| d.format("%-m/%-d").to_string();
    if a == b {
        md(a)
    } else {
        format!("{} – {}", md(a), md(b))
    }
}

fn heading(title: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title.into())
}

fn number(c: Counts) -> String {
    if c.reported == 0 {
        return if c.missing == 0 {
            "无记录"
        } else {
            "未报告"
        }
        .to_owned();
    }
    let mut s = c.tokens.to_string();
    for i in (1..s.len()).rev().skip(2).step_by(3) {
        s.insert(i, ',');
    }
    s
}

fn description(c: Counts) -> String {
    let n = number(c);
    match (c.reported, c.missing) {
        (_, 0) => n,
        (0, m) => format!("缺报 {m} 次"),
        (_, m) => format!("已知 {n} · 缺报 {m} 次"),
    }
}
