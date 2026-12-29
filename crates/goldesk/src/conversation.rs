pub(crate) mod find;
mod scrollbar;
mod tools;

use std::time::Duration;

use goldbot_core::{CoreEvent, ToolOutputPart, types::TodoStatus};
use gpui_kit::{
    component::{
        Sizable, label::Label, progress::ProgressCircle, text::TextView, tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};

use crate::{
    Chat, Goldesk,
    composer::Menu,
    overlay::Overlay,
    style::*,
    timeline::{FailureLevel, Line, Row, Timeline},
};

fn format_elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    match secs {
        0..60 => format!("{secs} 秒"),
        60..3600 => format!("{} 分 {} 秒", secs / 60, secs % 60),
        _ => format!(
            "{} 小时 {} 分 {} 秒",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        ),
    }
}

fn process_label(history: &Timeline, index: usize, label: String) -> String {
    match history.turn_durations.get(&index) {
        Some(time) if time.as_secs() == 0 => format!("{label} · 用时不足 1 秒"),
        Some(time) => format!("{label} · 用时 {}", format_elapsed(*time)),
        None => label,
    }
}

pub fn copy_button(id: impl Into<ElementId>, text: String, p: Palette) -> Stateful<Div> {
    button(id, "copy", "复制", p)
        .text_color(p.muted)
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        })
}

pub fn markdown(id: SharedString, text: String, p: Palette) -> TextView {
    markdown_view(TextView::markdown(id, text), p, None)
}

fn markdown_view(view: TextView, p: Palette, desk: Option<WeakEntity<Goldesk>>) -> TextView {
    view.selectable(true)
        .scrollable(false)
        .stream_fade(true)
        .markdown_extensions(crate::mermaid::markdown_extensions(desk))
        .image_source(|_| ImageSource::from("icons/image.svg"))
        .on_link_click(|url, _, _, cx| {
            if url.starts_with("https://") || url.starts_with("http://") {
                cx.open_url(url)
            }
        })
        .code_block_actions(move |block, _, _| {
            copy_button("copy-code", block.code().to_string(), p)
        })
}

pub fn outputs(parts: &[ToolOutputPart]) -> String {
    parts
        .iter()
        .map(|item| match item {
            ToolOutputPart::Text(text) => text.clone(),
            ToolOutputPart::Diff(file) => {
                format!("{}\n{}", file.path.display(), file.unified_diff())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Chat {
    pub fn close_blocker(&self, cx: &App) -> Option<&'static str> {
        // 核心可能已空闲，但退回队列和轮次结束事件还在等待界面消费。
        if self.busy()
            || self.history.started.is_some()
            || !self.history.approvals.is_empty()
            || self.history.question.is_some()
        {
            return Some("请先停止或等待会话中的任务完成。");
        }
        if !self.input.read(cx).value().is_empty()
            || !self.files.is_empty()
            || !self.drafts.returned.is_empty()
            || self.attaching
            || self
                .custom_answer()
                .is_some_and(|s| !s.read(cx).value().is_empty())
        {
            return Some("请先处理会话中未发送的草稿或附件。");
        }
        if self
            .terminal
            .as_ref()
            .is_some_and(|term| term.read(cx).running())
        {
            return Some("请先在终端面板中结束进程。");
        }
        if self
            .review
            .as_ref()
            .is_some_and(|r| r.read(cx).pending_work(cx))
        {
            return Some("请先处理更改审查中的操作或提交说明。");
        }
        None
    }
    pub fn apply_event_batch(
        &mut self,
        batch: Vec<CoreEvent>,
    ) -> (bool, bool, Vec<crate::activity::Signal>) {
        let mut alerts = Vec::new();
        let mut refresh = false;
        let had_workers = !self.history.worker_rows.is_empty();
        let previous = self.history.rows.len();
        let mut unchanged = previous;
        let mut changes = find::Changes::default();
        for event in batch {
            if let CoreEvent::QueuedMessagesReturned(messages) = event {
                self.drafts.return_messages(messages);
                continue;
            }
            if matches!(event, CoreEvent::TurnFinished { .. }) {
                unchanged = unchanged.min(self.history.turn_row());
            }
            if matches!(
                event,
                CoreEvent::TurnFinished { .. } | CoreEvent::TitleChanged(_)
            ) {
                refresh = true;
            }
            if matches!(event, CoreEvent::TurnStarted { .. })
                && !self.find.as_ref().is_some_and(find::Find::has_hits)
            {
                self.scroll.set_follow_mode(FollowMode::Tail);
            }
            let was_running = self.history.started.is_some();
            let active_question = self.history.question.as_ref().map(|q| q.id);
            let observation =
                crate::activity::Observation::from_event(&event, was_running, active_question);
            let updated = self.history.updated_row(&event);
            if self.find.is_some() {
                changes.record(&event, updated, &self.history, &self.scroll);
            }
            if let Some(i) = updated
                && self.history.expanded.contains(&i)
                && let Some(row) = self.history.row_for_line(i)
                && row + 1 < unchanged
            {
                self.scroll.remeasure_items(row..row + 1);
            }
            self.history.apply(event);
            if let Some(observation) = observation {
                self.activity.observe(observation, &mut alerts);
            }
        }
        let count = self.history.rows.len();
        if count != previous {
            self.scroll.splice(unchanged..previous, count - unchanged);
        }
        self.scroll
            .remeasure_items(unchanged.saturating_sub(1)..count + 1);
        if let Some(find) = &mut self.find {
            find.refresh(&mut self.history, &self.scroll, changes);
        }
        let first_worker = !had_workers && self.history.active_workers() > 0;
        (refresh, first_worker, alerts)
    }
}

impl Goldesk {
    pub fn receive(&mut self, id: &str, batch: Vec<CoreEvent>, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        let (refresh, first_worker, alerts) = chat.apply_event_batch(batch);
        for signal in alerts {
            self.ui.notifications.show(
                chat,
                signal,
                self.ui.foreground,
                &self.workspace.prefs.notifications,
                cx,
            );
        }
        // 即使系统启用了减少动态效果，等待模型期间也每秒更新一次耗时。
        // 计时任务跟随会话，结束轮次或关闭会话时立即释放。
        if chat.history.started.is_none() {
            chat.progress_tick = None;
        } else if chat.progress_tick.is_none() {
            let key = id.to_owned();
            chat.progress_tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this
                        .update(cx, |desk, cx| {
                            if desk.active.as_ref() == Some(&key)
                                && desk.chat().is_some_and(|c| !c.history.needs_attention())
                            {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
        if first_worker && !chat.show_review {
            chat.summary.automatic = true;
            chat.show_review = true;
            chat.summary.tab = crate::summary::Tab::Summary;
        }
        if (refresh || first_worker)
            && chat.show_review
            && chat.summary.tab == crate::summary::Tab::Summary
        {
            self.load_summary(id, cx);
        }
        if refresh {
            self.refresh(cx);
        }
        self.dismiss_expired(cx);
        cx.notify();
    }

    pub fn forget_chat(&mut self, id: &str, cx: &App) {
        self.chats.remove(id);
        self.git.end_write(id);
        self.workspace.forget_session(id, false);
        if self.active.as_deref() == Some(id) {
            self.ui.image_preview = None;
            self.active = self
                .workspace
                .back
                .iter()
                .rev()
                .find(|key| self.chats.contains_key(*key))
                .cloned();
            self.workspace
                .back
                .retain(|key| Some(key) != self.active.as_ref());
            self.ui.suggestions = Default::default();
        }
        self.dismiss_expired(cx);
    }

    pub fn close_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        self.ui.menu = None;
        let Some(id) = self.active.clone() else {
            return;
        };
        let Some(chat) = self.chats.get(&id) else {
            return;
        };
        if let Some(reason) = chat.close_blocker(cx) {
            self.ui.notice = Some(reason.into());
        } else {
            let handle = chat.handle.clone();
            self.workspace.loading = true;
            cx.spawn_in(window, async move |this, cx| {
                let result = handle.close().await;
                let _ = this.update_in(cx, |desk, w, cx| {
                    desk.workspace.loading = false;
                    if let Err(e) = result {
                        desk.ui.notice = Some(e.to_string())
                    } else {
                        desk.forget_chat(&id, cx);
                        desk.focus_content(w, cx);
                        desk.refresh(cx);
                    }
                    desk.sync_activity(w, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    // 回放窗口与底下的会话各自保留展开状态和滚动位置。
    fn playback_mut(&mut self, id: &str) -> Option<(&mut Timeline, &ListState)> {
        if let Some(view) = self
            .ui
            .overlay
            .as_mut()
            .and_then(Overlay::worktree_history_mut)
        {
            return (view.id == id).then_some((&mut view.history, &view.scroll));
        }
        let chat = self.chats.get_mut(id)?;
        Some((&mut chat.history, &chat.scroll))
    }

    fn toggle_process(&mut self, id: &str, row: usize, cx: &mut Context<Self>) {
        let Some((history, scroll)) = self.playback_mut(id) else {
            return;
        };
        let Some((open, count)) = history.toggle_process(row) else {
            return;
        };
        let next = row + 1;
        if open {
            scroll.pause_following_tail();
            scroll.splice(next..next, count);
        } else {
            scroll.splice(next..next + count, 0);
        }
        cx.notify();
    }

    pub(crate) fn toggle_detail(
        &mut self,
        id: &str,
        row: usize,
        step: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let Some((history, scroll)) = self.playback_mut(id) else {
            return;
        };
        let Some(visible) = history.row_for_line(row) else {
            return;
        };
        let opening = match (history.lines.get_mut(row), step) {
            (Some(Line::Tools(steps)), Some(i)) => {
                let Some(step) = steps.get_mut(i) else {
                    return;
                };
                step.expanded = !step.expanded;
                step.expanded
            }
            (Some(Line::Tools(_) | Line::Worker { .. }), None) => {
                if history.expanded.remove(&row) {
                    false
                } else {
                    history.expanded.insert(row)
                }
            }
            _ => return,
        };
        if opening {
            // 让新内容从点击处往下展开。收起后回到底部，列表会自动恢复跟随。
            scroll.pause_following_tail();
        }
        scroll.remeasure_items(visible..visible + 1);
        cx.notify();
    }

    fn toggle_todo(&mut self, cx: &mut Context<Self>) {
        if let Some(chat) = self.active_chat_mut() {
            chat.history.toggle_todo();
            cx.notify();
        }
    }

    fn todo_panel(&self, p: Palette, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let chat = self.chat()?;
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
            .on_click(cx.listener(|this, _, _, cx| this.toggle_todo(cx)))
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

    pub(crate) fn playback_line(
        &self,
        id: &str,
        history: &Timeline,
        i: usize,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        match history.rows.get(i).copied() {
            Some(Row::Process { start, end, open }) => {
                let id = id.to_owned();
                let count = end - start;
                col().w_full().items_start().py_1().child(
                    control(("process", start), p)
                        .max_w_full()
                        .px_1()
                        .gap_2()
                        .text_color(p.muted)
                        .text_size(px(14.))
                        .child(icon("list-tree", 16.))
                        .child(div().min_w_0().truncate().child(process_label(
                            history,
                            start,
                            format!("执行过程 · {count} 条记录"),
                        )))
                        .child(icon(
                            if open {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            14.,
                        ))
                        .on_click(
                            cx.listener(move |desk, _, _, cx| desk.toggle_process(&id, i, cx)),
                        )
                        .test_support(),
                )
            }
            Some(Row::Line(line)) => self.message_line(id, history, line, p, cx),
            Some(Row::Step(line)) => div()
                .w_full()
                .pl_3()
                .border_l_1()
                .border_color(p.line)
                .child(self.message_line(id, history, line, p, cx)),
            None => div(),
        }
    }

    fn message_line(
        &self,
        id: &str,
        history: &Timeline,
        i: usize,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let line = &history.lines[i];
        let marks = self
            .chats
            .get(id)
            .filter(|chat| std::ptr::eq(&chat.history, history))
            .and_then(|chat| chat.find.as_ref())
            .map(|find| find.marks(i))
            .unwrap_or_default();
        let expanded = history.expanded.contains(&i);
        let mut block = col().flex_shrink_0().w_full().gap(px(5.));
        let disclosure = |name: &'static str, title: String, color: Hsla| {
            let id = id.to_owned();
            control(("detail", i), p)
                .h_auto()
                .py_1()
                .px_1()
                .max_w_full()
                .text_color(color)
                .text_size(px(13.))
                .child(icon(name, 15.))
                .child(div().min_w_0().truncate().child(title))
                .child(icon(
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    13.,
                ))
                .on_click(cx.listener(move |desk, _, _, cx| desk.toggle_detail(&id, i, None, cx)))
                .test_support()
        };
        match line {
            Line::Picture(picture) => match picture.preview() {
                Some(preview) => block.items_end().py_1().child(
                    crate::image_preview::thumbnail(("sent-image", i), preview, cx)
                        .max_w_full()
                        .w(px(288.))
                        .h(px(184.))
                        .rounded_lg()
                        .test_support(),
                ),
                None => block
                    .items_end()
                    .text_color(p.muted)
                    .child("无法显示这张图片"),
            },
            Line::User(text) | Line::Resource(text) => block
                .items_end()
                .py_2()
                .child(
                    div()
                        .bg(p.user)
                        .rounded(px(20.))
                        .px_4()
                        .py(px(10.))
                        .max_w(relative(0.84))
                        .child(if marks.is_empty() {
                            Label::new(text.clone())
                                .id(("user-text", i))
                                .line_height(px(self.workspace.prefs.font() + 10.))
                                .text_color(p.text)
                                .cursor_text()
                                .selectable(true)
                                .into_any_element()
                        } else {
                            marks.plain(text, 0, p)
                        }),
                )
                .when(matches!(line, Line::User(_)), |block| {
                    block.child(copy_button(("copy-user", i), text.clone(), p).test_support())
                }),
            Line::Assistant(text) => {
                crate::mermaid::sync_theme(gpui_kit::component::Theme::global(cx).is_dark());
                block
                    .py_2()
                    .child(marks.markdown(
                        format!("md-{id}-{i}").into(),
                        text.clone(),
                        p,
                        cx.weak_entity(),
                    ))
                    .child(row().child(copy_button(("copy", i), text.clone(), p).test_support()))
            }
            Line::Tools(steps) => tools::tool_group(id, history, i, steps, marks, p, cx),
            Line::Worker {
                title,
                state,
                details,
                ..
            } => {
                block = block.items_start().child(disclosure(
                    "bot",
                    process_label(
                        history,
                        i,
                        format!("{title} · {}", crate::workers::status_label(*state)),
                    ),
                    p.muted,
                ));
                if expanded {
                    block = block.child(
                        div()
                            .bg(p.rail)
                            .rounded_lg()
                            .p_3()
                            .w_full()
                            .child(details.join("\n")),
                    );
                }
                block
            }
            Line::Note(message) | Line::Compaction(message) => block
                .py_2()
                .text_color(p.muted)
                .text_size(px(13.))
                .child(marks.plain(message, 0, p)),
            Line::Error(failure) => {
                let (color, bg, glyph) = match failure.level {
                    FailureLevel::ActionRequired => (p.bad, p.bad.opacity(0.08), "circle-alert"),
                    FailureLevel::Transient => (p.warn, p.warn.opacity(0.08), "triangle-alert"),
                };
                let mut content =
                    col()
                        .flex_1()
                        .gap_1()
                        .child(
                            div()
                                .text_color(color)
                                .child(marks.plain(&failure.message, 0, p)),
                        );
                if let Some(meta) = failure.metadata_line() {
                    content =
                        content.child(div().text_size(px(12.)).text_color(p.muted).child(meta));
                }
                block.py_2().child(
                    row()
                        .w_full()
                        .items_start()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(bg)
                        .child(div().pt(px(2.)).child(icon(glyph, 15.).text_color(color)))
                        .child(content),
                )
            }
        }
    }

    fn messages(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = chat.handle.id().to_owned();
        let showing = id.clone();
        let scroll = chat.scroll.clone();
        let items = list(
            scroll.clone(),
            cx.processor(move |desk, i: usize, _, cx| {
                let Some(chat) = desk.chats.get(&showing) else {
                    return div().into_any_element();
                };
                let mut container = col()
                    .w_full()
                    .items_center()
                    .px_6()
                    .pb_1()
                    .text_size(px(desk.workspace.prefs.font()))
                    .line_height(px(desk.workspace.prefs.font() + 10.));
                if i == 0 {
                    container = container.pt_4();
                }
                let mut content = col().w_full().max_w(px(748.));
                if i < chat.history.rows.len() {
                    content = content.child(desk.playback_line(&showing, &chat.history, i, p, cx));
                } else {
                    content = content.pb_4().children(tools::progress(chat, p));
                }
                container.child(content).into_any_element()
            }),
        )
        .size_full();
        col()
            .id(SharedString::from(format!("messages-{id}")))
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .items_center()
            .child(items)
            .child(scrollbar::render(scroll, p))
    }

    pub fn body(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Div {
        let center = col().flex_1().w_full().items_center().overflow_hidden();
        let Some(chat) = self.chat() else {
            return center
                .justify_center()
                .gap_4()
                .child(mark(46.))
                .child(
                    div()
                        .text_size(px(28.))
                        .line_height(px(36.))
                        .font_weight(FontWeight::MEDIUM)
                        .child("Goldesk"),
                )
                .child(if self.workspace.loading {
                    div().text_color(p.muted).child("正在打开项目…")
                } else {
                    div().child(
                        primary("open-project", "创建项目", p)
                            .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                    )
                });
        };
        let snapshot = chat.handle.snapshot();
        let fresh = chat.history.lines.is_empty() && !snapshot.running;
        let center = center.child(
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
                .child(self.menu_trigger(
                    Menu::Thread,
                    button("thread-settings", "ellipsis", "会话操作", p).text_color(p.muted),
                    p,
                    cx,
                ))
                .child(div().flex_1())
                .when(
                    self.workspace.loading
                        || (chat.planned_tree.is_some() && chat.history.submitting),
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
                    self.menu_trigger(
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
                                    && crate::splitter::work_width(&self.workspace.prefs, w)
                                        < px(890.)),
                            |el| el.bg(p.selected),
                        )
                        .on_click(cx.listener(|this, _, w, cx| this.toggle_review(w, cx)))
                        .test_support(),
                ),
        );
        let frame = if let Some(menu) = self.ui.menu.filter(|m| m.thread()) {
            center.child(div().w_full().px_5().child(self.thread_panel(menu, p, cx)))
        } else {
            center
        };
        let frame = frame.children(self.find_bar(p, cx));
        let center = col().relative().w_full().flex_1().items_center();
        let mut center = if fresh {
            center.child(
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
                        self.menu_trigger(
                            Menu::Project,
                            control("pick-project", p)
                                .min_w_0()
                                .max_w_full()
                                .h(px(38.))
                                .text_color(p.muted)
                                .child(div().min_w_0().truncate().child(
                                    self.workspace.prefs.project_name(
                                        self.workspace.prefs.project_root(&snapshot.cwd),
                                    ),
                                ))
                                .child(icon("chevron-down", 18.)),
                            p,
                            cx,
                        ),
                    ),
            )
        } else {
            center.child(self.messages(chat, p, cx).test_support())
        };
        let available = w.viewport_size().height
            - if chat.show_terminal {
                px(348.)
            } else {
                px(112.)
            };
        let mut lower = col()
            .id("composer-area")
            .max_h(available.max(px(164.)))
            .overflow_y_scroll()
            .w_full()
            .px_6()
            .items_center()
            .flex_shrink_0()
            .pt_2()
            .gap_2();
        let available_width = crate::splitter::work_width(&self.workspace.prefs, w);
        let body_width = if chat.show_review && available_width >= px(890.) {
            available_width
                - crate::splitter::review_width(&self.workspace.prefs, available_width)
                - px(6.)
        } else {
            available_width
        };
        lower = lower
            .children(self.todo_panel(p, cx))
            .children(self.interaction(w, p, cx))
            .child(self.composer(body_width, p, cx));
        let in_worktree = self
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
                self.menu_trigger(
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
                                    self.workspace.prefs.project_name(
                                        self.workspace.prefs.project_root(&snapshot.cwd),
                                    ),
                                ),
                            )
                        })
                        .child(icon("ellipsis", 14.)),
                    p,
                    cx,
                ),
            )
            .when(!snapshot.mcp_status.failed.is_empty(), |el| {
                let names = snapshot.mcp_status.failed.join("、");
                el.child(
                    hit("mcp-warning")
                        .px_1()
                        .h(px(23.))
                        .text_color(p.warn)
                        .hover(move |el| el.bg(p.hover))
                        .child(icon("triangle-alert", 13.))
                        .child(format!(
                            "{} 个 MCP 未连接",
                            snapshot.mcp_status.failed.len()
                        ))
                        .tooltip(move |w, cx| {
                            Tooltip::new(format!("{names} 连接失败，查看 MCP 服务器")).build(w, cx)
                        })
                        .on_click(cx.listener(|this, _, w, cx| this.show_failed_servers(w, cx)))
                        .test_support(),
                )
            })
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
            let summary = format!(
                "上下文已用 {pct:.0}%（{} / {} tokens）",
                usage.used, usage.size
            );
            status = status.child(
                row()
                    .id("context-status")
                    .px_1()
                    .h(px(23.))
                    .flex_shrink_0()
                    .child(
                        ProgressCircle::new("usage")
                            .with_size(px(15.))
                            .value(pct)
                            .color(if usage.should_compact {
                                p.warn
                            } else {
                                p.muted
                            })
                            .accessibility_label(summary.clone()),
                    )
                    .tooltip(move |w, cx| Tooltip::new(summary.clone()).build(w, cx)),
            );
        }
        if fresh {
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
            center = center.child(hints);
        }
        frame.child(
            center
                .child(lower.child(status))
                .children(self.attachment_drop_target(p, cx)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goldbot_core::{ActivityState, HistoryItem, TurnHistory, TurnStatus};

    use super::{Row, Timeline, format_elapsed, process_label};

    #[test]
    fn process_label_uses_saved_time_after_compaction_and_omits_unknown_time() {
        let label = |duration_ms| {
            let history = Timeline::replay(vec![TurnHistory {
                status: TurnStatus::Completed,
                duration_ms,
                items: vec![
                    HistoryItem::Compaction {
                        id: "pre".into(),
                        state: ActivityState::Completed,
                        dropped: 1,
                    },
                    HistoryItem::AssistantText {
                        text: "完成".into(),
                    },
                    HistoryItem::Compaction {
                        id: "compact".into(),
                        state: ActivityState::Completed,
                        dropped: 1,
                    },
                ],
            }]);
            assert!(matches!(
                history.rows.as_slice(),
                [
                    Row::Process {
                        start: 0,
                        end: 1,
                        ..
                    },
                    Row::Line(1),
                    Row::Line(2)
                ]
            ));
            process_label(&history, 0, "执行过程 · 1 条记录".into())
        };
        assert_eq!(label(None), "执行过程 · 1 条记录");
        assert_eq!(label(Some(999)), "执行过程 · 1 条记录 · 用时不足 1 秒");
        assert_eq!(
            label(Some(505_123)),
            "执行过程 · 1 条记录 · 用时 8 分 25 秒"
        );
        assert_eq!(
            format_elapsed(Duration::from_secs(3661)),
            "1 小时 1 分 1 秒"
        );
    }
}
