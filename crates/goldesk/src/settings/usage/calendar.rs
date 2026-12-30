//! 固定 53 个自然周，月份标在包含月初的列，与日期同步横滚。
use std::time::Duration;

use chrono::{Datelike, Days, NaiveDate};
use goldbot_core::usage::{Counts, UsageReport};
use gpui_kit::{
    component::{Theme, tooltip::Tooltip},
    prelude::FluentBuilder,
    *,
};

use super::{Panel, YEAR, description, heading};
use crate::style::*;

const AXIS: f32 = 34.;
const HEADER: f32 = 23.;
const DAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

pub(super) fn weekday(date: NaiveDate) -> &'static str {
    DAYS[date.weekday().num_days_from_monday() as usize]
}

fn monday(today: NaiveDate) -> NaiveDate {
    let first = today - YEAR;
    first - Days::new(first.weekday().num_days_from_monday().into())
}

pub(super) fn column(today: NaiveDate, date: NaiveDate) -> usize {
    (date - monday(today)).num_days() as usize / 7
}

struct Scale {
    colors: [u32; 5],
    cap: f64,
}

impl Scale {
    fn new(report: &UsageReport, dark: bool) -> Self {
        let mut positive = report
            .days
            .range(report.today - YEAR..=report.today)
            .map(|(_, d)| d.total.tokens)
            .filter(|t| *t > 0)
            .collect::<Vec<_>>();
        positive.sort_unstable();
        let p95 = (positive.len() * 95).div_ceil(100).saturating_sub(1);
        let cap = positive.get(p95).copied().unwrap_or(1);
        Self {
            colors: if dark {
                [0x303a3c, 0x165936, 0x238747, 0x39b96b, 0x7ee998]
            } else {
                [0xe9eeec, 0xb7edbf, 0x6bd98a, 0x29ae60, 0x117640]
            },
            cap: cap as f64,
        }
    }

    fn level(&self, n: u64) -> usize {
        if n == 0 {
            return 0;
        }
        // 正值按 95 分位封顶后对数分档。仅影响配色，不更改读数。
        let log = |v: f64| (v / 9000.).ln_1p();
        1 + ((4. * log(n as f64) / log(self.cap)) as usize).min(3)
    }

    fn tile(&self, c: Counts, size: f32, p: Palette) -> Div {
        div()
            .size(px(size))
            .rounded(px(2.))
            .flex_shrink_0()
            .when(c.reported > 0, |e| {
                e.bg(rgb(self.colors[self.level(c.tokens)]))
            })
            .when(c.reported == 0, |e| e.border_1().border_color(p.line))
            .when(c.missing > 0, |e| {
                e.relative().child(
                    div()
                        .absolute()
                        .right_0()
                        .top_0()
                        .size(px(4.))
                        .bg(p.warn)
                        .rounded_full(),
                )
            })
    }

    fn legend(&self, p: Palette) -> Div {
        row()
            .flex_shrink_0()
            .gap_1()
            .child("少")
            .children(
                self.colors
                    .iter()
                    .map(|&color| div().size(px(10.)).rounded(px(2.)).bg(rgb(color))),
            )
            .child("多")
            .child(self.tile(Counts::default(), 10., p).ml_2())
            .child("无记录")
            .child(
                self.tile(
                    Counts {
                        missing: 1,
                        ..Default::default()
                    },
                    10.,
                    p,
                )
                .ml_2(),
            )
            .child("有缺报")
    }
}

fn tooltip(date: NaiveDate, c: Counts) -> String {
    let tokens = match (c.reported, c.missing) {
        (0, _) => description(c),
        (_, 0) => format!("{} Tokens", super::number(c)),
        (_, m) => format!("已知 {} Tokens · 缺报 {m} 次", super::number(c)),
    };
    format!("{} · {tokens}", date.format("%Y年%-m月%-d日"))
}

impl Panel {
    pub(super) fn calendar(
        &self,
        report: &UsageReport,
        width: f32,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let today = report.today;
        let origin = monday(today);
        let scale = Scale::new(report, Theme::global(cx).is_dark());
        let step = ((width - AXIS - 2.) / 53.).floor();
        let clipped = step < 9.;
        let step = if clipped { 14. } else { step };
        let square = step - if step >= 13. { 3. } else { 2. };
        let mut header = row()
            .gap_1()
            .child(heading("过去一年"))
            .child(div().flex_1())
            .child(div().text_color(p.muted).child(format!(
                "{} – {}",
                (today - YEAR).format("%Y.%m.%d"),
                today.format("%Y.%m.%d")
            )));
        if clipped {
            for (id, glyph, title, factor) in [
                ("usage-earlier", "chevron-left", "向前滚动", -1.),
                ("usage-later", "chevron-right", "向后滚动", 1.),
            ] {
                header = header.child(
                    button(id, glyph, title, p)
                        .size(px(22.))
                        .on_click(cx.listener(move |panel, _, _, cx| {
                            let scroll = &panel.scroll;
                            let offset =
                                scroll.offset().x - scroll.bounds().size.width * (factor * 0.8);
                            scroll.set_offset(point(offset, px(0.)));
                            cx.notify();
                        }))
                        .test_support(),
                );
            }
        }
        let axis = col()
            .w(px(AXIS))
            .pt(px(HEADER))
            .flex_shrink_0()
            .text_size(px(10.))
            .text_color(p.muted)
            .children(DAYS.iter().enumerate().map(|(i, &label)| {
                div()
                    .h(px(step))
                    .line_height(px(step))
                    .child(if i % 2 == 0 { label } else { "" })
            }));
        let mut grid = row()
            .id("usage-grid")
            .flex_1()
            .items_start()
            .overflow_x_scroll()
            .track_scroll(&self.scroll);
        for week in 0..53 {
            let start = origin + Days::new(week * 7);
            let mut days = col().relative().pt(px(HEADER)).w(px(step)).flex_shrink_0();
            for offset in 0..7 {
                let date = start + Days::new(offset);
                if date < today - YEAR || date > today {
                    days = days.child(div().size(px(step)));
                    continue;
                }
                if date.day() == 1 {
                    days = days.child(
                        div()
                            .absolute()
                            .top_0()
                            .w(px(30.))
                            .whitespace_nowrap()
                            .when(week >= 51, |el| el.right_0().text_right())
                            .text_size(px(11.))
                            .text_color(p.muted)
                            .child(format!("{}月", date.month())),
                    );
                }
                let c = report.day(date);
                let selected = self.selected.unwrap_or(today) == date;
                let text = tooltip(date, c);
                let cell = div()
                    .id(("usage-day", date.num_days_from_ce() as usize))
                    .role(Role::Button)
                    .aria_label(text.clone())
                    .when(selected, |e| e.aria_active_descendant())
                    .size(px(step))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .rounded(px(3.))
                    .when(selected, |el| el.border_1().border_color(p.text))
                    .hover(move |el| el.border_1().border_color(p.text))
                    .child(scale.tile(c, square, p))
                    .tooltip(move |w, cx| Tooltip::new(text.clone()).build(w, cx))
                    .tooltip_show_delay(Duration::ZERO)
                    .on_click(cx.listener(move |panel, _, w, cx| {
                        w.focus(&panel.focus, cx);
                        panel.select(date, cx);
                    }))
                    .test_support();
                days = days.child(cell);
            }
            grid = grid.child(days);
        }
        col()
            .gap_2()
            .child(header)
            .child(row().items_start().child(axis).child(grid.test_support()))
            .child(
                row()
                    .flex_wrap()
                    .gap_1()
                    .text_size(px(11.))
                    .text_color(p.muted)
                    .child("悬停看用量，点选日期看明细")
                    .child(div().flex_1())
                    .child(scale.legend(p)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::super::number;
    use super::{Counts, Days, NaiveDate, Scale, UsageReport, YEAR, column};

    #[test]
    fn leap_window_and_intensity_ignore_hidden_dates_and_outliers() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        for n in 0..7 {
            let today = leap + Days::new(n);
            assert_eq!(column(today, today - YEAR), 0);
            assert_eq!(column(today, today), 52);
            assert_eq!(column(today, today - Days::new(7)), 51);
        }
        let mut report = UsageReport {
            today: leap,
            ..Default::default()
        };
        for n in 0..20 {
            let total = &mut report.days.entry(leap - Days::new(n)).or_default().total;
            total.tokens = if n == 0 { u64::MAX } else { n * 1000 };
        }
        report
            .days
            .entry(leap - Days::new(365))
            .or_default()
            .total
            .tokens = u64::MAX;
        let scale = Scale::new(&report, false);
        assert_eq!(scale.cap, 19000.);
        assert_eq!(scale.level(0), 0);
        assert_eq!(scale.level(1), 1);
        assert_eq!(scale.level(u64::MAX), 4);
        assert_eq!(
            number(Counts {
                tokens: u64::MAX,
                reported: 1,
                missing: 0
            }),
            "18,446,744,073,709,551,615"
        );
    }
}
