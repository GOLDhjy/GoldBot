//! Activity 共用会话实体和交互表单。导航热区只覆盖标题行，卡片点击不切换会话。
use std::cmp::Reverse;

use chrono::Local;
use gpui_kit::{prelude::FluentBuilder, *};

use super::Signal;
use crate::{Chat, Goldesk, style::*};

impl Chat {
    fn attention_count(&self) -> usize {
        if self.stale {
            return 0;
        }
        self.pending_count() + usize::from(self.activity.unread)
    }

    fn activity_status(&self, p: Palette) -> Option<(&'static str, &'static str, Hsla)> {
        if self.stale {
            return None;
        }
        if !self.history.approvals.is_empty() || self.history.consent.is_some() {
            Some(("shield-question-mark", "待审批", p.warn))
        } else if self.history.question.is_some() || self.activity.saved.is_some() {
            Some(("circle-question-mark", "待回答", p.accent))
        } else if self.history.started.is_some() {
            Some(("loader-circle", "运行中", p.accent))
        } else {
            match self.activity.result {
                Some(Signal::Completed) if self.activity.unread => {
                    Some(("circle-check", "已完成", p.good))
                }
                Some(Signal::Failed) => Some(("circle-alert", "失败", p.bad)),
                _ => None,
            }
        }
    }
}

impl Goldesk {
    pub(crate) fn attention_count(&self) -> usize {
        self.chats.values().map(Chat::attention_count).sum()
    }

    pub(crate) fn activity_button(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let count = self.attention_count();
        control("activity", p)
            .h(px(34.))
            .gap_3()
            .child(icon("activity", 17.))
            .child("Activity")
            .when(self.ui.activity, |el| el.bg(p.selected))
            .when(count > 0, |el| {
                el.child(div().flex_1()).child(
                    div()
                        .id("activity-count")
                        .rounded_full()
                        .bg(p.accent.opacity(0.13))
                        .text_color(p.accent)
                        .text_size(px(12.))
                        .line_height(px(19.))
                        .px_2()
                        .child(count.to_string())
                        .test_support(),
                )
            })
            .on_click(cx.listener(|this, _, w, cx| this.show_activity(w, cx)))
            .test_support()
    }

    pub(crate) fn activity_page(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut rows = self
            .chats
            .iter()
            .filter_map(|(id, chat)| {
                let status = chat.activity_status(p)?;
                Some((id, chat, status))
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|(id, chat, _)| {
            (chat.pending_count() == 0, Reverse(chat.activity.at), *id)
        });
        let compact = crate::splitter::work_width(&self.workspace.prefs, w) < px(550.);
        let mut list = col()
            .w_full()
            .max_w(px(784.))
            .flex_shrink_0()
            .pt_5()
            .pb_8()
            .child(
                row()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(24.))
                            .line_height(px(34.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Activity"),
                    )
                    .child(div().flex_1())
                    .child(
                        button("activity-close", "x", "返回对话  Esc", p)
                            .on_click(cx.listener(|this, _, w, cx| this.hide_activity(w, cx)))
                            .test_support(),
                    ),
            );
        if rows.is_empty() {
            list = list.child(
                col()
                    .id("activity-empty")
                    .items_center()
                    .mt(px(100.))
                    .gap_2()
                    .text_color(p.muted)
                    .child(icon("inbox", 32.))
                    .child(
                        div()
                            .text_color(p.text)
                            .font_weight(FontWeight::MEDIUM)
                            .child("暂无活动"),
                    )
                    .child("任务进展和需要你处理的请求会显示在这里。")
                    .test_support(),
            );
        }
        let mut group = None;
        let today = Local::now().date_naive();
        for (id, chat, (glyph, label, color)) in rows {
            let pending = chat.pending_count() > 0;
            if group != Some(pending) {
                group = Some(pending);
                list = list.child(
                    div()
                        .mt_5()
                        .mb_1()
                        .text_size(px(13.))
                        .text_color(p.muted)
                        .child(if pending {
                            "需要处理"
                        } else {
                            "近期活动"
                        }),
                );
            }
            let prefs = &self.workspace.prefs;
            let cwd = chat.handle.cwd();
            let root = prefs.project_root(cwd);
            let mut project = prefs.project_name(root);
            if root != cwd {
                project = format!("{project}  /  {}", prefs.project_name(cwd));
            }
            let title = chat
                .handle
                .snapshot()
                .title
                .unwrap_or_else(|| "新对话".to_owned());
            let time = chat
                .activity
                .at
                .map(|t| {
                    t.format(if t.date_naive() == today {
                        "%H:%M"
                    } else {
                        "%m/%d %H:%M"
                    })
                    .to_string()
                })
                .unwrap_or_else(|| "待继续".into());
            let key = id.clone();
            let header = control(SharedString::from(format!("activity-open-{id}")), p)
                .w_full()
                .h(px(62.))
                .gap_3()
                .child(icon(glyph, 18.).text_color(color))
                .child(
                    col()
                        .flex_1()
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.muted)
                                .truncate()
                                .child(project),
                        ),
                )
                .when(chat.activity.unread, |el| {
                    el.child(div().size(px(6.)).rounded_full().bg(p.accent))
                })
                .child(
                    col()
                        .items_end()
                        .text_size(px(12.))
                        .child(div().text_color(color).child(label))
                        .child(div().text_color(p.muted).child(time)),
                )
                .when(!compact, |el| {
                    el.child(icon("chevron-right", 15.).text_color(p.muted))
                })
                .on_click(cx.listener(move |desk, _, w, cx| desk.open_activity_chat(&key, w, cx)))
                .test_support();
            let mut section = col()
                .flex_shrink_0()
                .border_t_1()
                .border_color(p.line)
                .child(header);
            for (request, card) in self.interaction_cards(chat, w, p, cx) {
                section = section.child(
                    col()
                        .id(SharedString::from(format!("request-{request}")))
                        .items_center()
                        .flex_shrink_0()
                        .pb_3()
                        .child(card),
                );
            }
            list = list.child(section);
        }
        col().flex_1().child(
            col()
                .id("activity-list")
                .flex_1()
                .overflow_y_scroll()
                .items_center()
                .px(px(if compact { 10. } else { 28. }))
                .child(list)
                .test_support(),
        )
    }
}
