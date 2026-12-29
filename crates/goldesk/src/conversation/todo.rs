//! 固定在输入区上方的任务待办清单面板（纯视图投影，无独立状态）。

use goldbot_core::types::TodoStatus;
use gpui_kit::{prelude::FluentBuilder, *};

use crate::{Goldesk, style::*};

pub(super) fn panel(
    desk: &Goldesk,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Option<impl IntoElement + use<>> {
    let chat = desk.chat()?;
    let todos = &chat.history.todos;
    if todos.is_empty() {
        return None;
    }
    let total = todos.len();
    let done = todos
        .iter()
        .filter(|item| item.status == TodoStatus::Done)
        .count();
    let all_done = done == total;
    let running = todos.iter().find(|item| item.status == TodoStatus::Running);
    let accent = if all_done {
        p.good
    } else if running.is_some() {
        p.accent
    } else {
        p.muted
    };
    let expanded = chat.history.todo_expanded;
    let preview = if expanded {
        None
    } else if all_done {
        Some(("已完成".to_owned(), p.good))
    } else {
        running
            .or_else(|| todos.iter().find(|item| item.status == TodoStatus::Pending))
            .map(|item| (item.label.clone(), p.muted))
    };
    let mut header = hit("todo-toggle")
        .w_full()
        .h(px(34.))
        .px_3()
        .gap_2()
        .text_size(px(13.))
        .hover(move |el| el.bg(p.hover))
        .child(icon("list-checks", 15.).text_color(accent))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.text)
                .flex_shrink_0()
                .child("任务清单"),
        )
        .child(
            div()
                .text_color(accent)
                .text_size(px(12.))
                .flex_shrink_0()
                .child(format!("{done}/{total}")),
        );
    if let Some((text, color)) = preview {
        header = header
            .child(div().text_color(p.muted).flex_shrink_0().child("·"))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(text),
            );
    } else if all_done {
        header = header
            .child(
                div()
                    .text_color(p.good)
                    .text_size(px(12.))
                    .flex_shrink_0()
                    .child("已完成"),
            )
            .child(div().flex_1());
    } else {
        header = header.child(div().flex_1());
    }
    let header = header
        .child(
            icon(
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                14.,
            )
            .text_color(p.muted),
        )
        .on_click(cx.listener(|this, _, _, cx| {
            if let Some(chat) = this.active_chat_mut() {
                chat.history.toggle_todo();
                cx.notify();
            }
        }))
        .test_support();

    let mut card = col()
        .id("todo-panel")
        .w_full()
        .max_w(px(748.))
        .flex_shrink_0()
        .bg(p.field)
        .rounded_xl()
        .border_1()
        .border_color(p.line)
        .shadow_sm()
        .overflow_hidden()
        .child(header);
    if expanded {
        let mut list = col()
            .id("todo-items")
            .w_full()
            .max_h(px(164.))
            .overflow_y_scroll()
            .border_t_1()
            .border_color(p.line)
            .px_3()
            .py_2()
            .gap(px(6.));
        for item in todos {
            let (glyph, icon_color, text_color, is_running) = match item.status {
                TodoStatus::Done => ("circle-check", p.good, p.muted, false),
                TodoStatus::Running => ("circle-dot", p.accent, p.text, true),
                TodoStatus::Pending => ("circle", p.muted, p.muted, false),
            };
            list = list.child(
                row()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .text_size(px(13.))
                    .child(
                        div()
                            .pt(px(2.))
                            .child(icon(glyph, 14.).text_color(icon_color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(text_color)
                            .when(is_running, |el| el.font_weight(FontWeight::MEDIUM))
                            .child(item.label.clone()),
                    ),
            );
        }
        card = card.child(list.test_support());
    }
    Some(card.test_support())
}
