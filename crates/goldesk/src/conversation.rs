mod chrome;
pub(crate) mod find;
pub(crate) mod links;
mod recovery;
mod scrollbar;
mod todo;
mod tools;
mod worker_chat;

use std::time::Duration;

use goldbot_core::{CoreEvent, ToolOutputPart};
use gpui_kit::{
    component::{label::Label, text::TextView},
    prelude::FluentBuilder,
    *,
};

use crate::{
    Chat, Goldesk,
    overlay::Overlay,
    style::*,
    timeline::{FailureLevel, Line, RecoveryAction, Row, Timeline},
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
        .markdown_extensions(crate::mermaid::markdown_extensions(desk.clone()))
        .image_source(|_| ImageSource::from("icons/image.svg"))
        .on_link_click(move |url, event, _, cx| {
            if url.starts_with("https://") || url.starts_with("http://") {
                cx.open_url(url)
            } else if let Some(desk) = &desk
                && !event.is_right_click()
                && !matches!(event, ClickEvent::Touch(t) if t.long_press)
            {
                let _ = desk.update(cx, |_, cx| links::open(url.clone(), cx));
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

#[derive(Default)]
struct BatchUpdates {
    refresh: bool,
    first_worker: bool,
    alerts: Vec<crate::activity::Signal>,
    final_reply: Option<String>,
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

    fn apply_event_batch(&mut self, batch: Vec<CoreEvent>) -> BatchUpdates {
        let mut updates = BatchUpdates::default();
        let had_workers = !self.history.worker_rows.is_empty();
        let previous = self.history.rows.len();
        let mut unchanged = previous;
        let mut changes = find::Changes::default();
        for mut event in batch {
            if let CoreEvent::QueuedMessagesReturned(messages) = event {
                self.drafts.return_messages(messages);
                continue;
            }
            let was_running = self.history.started.is_some();
            match &mut event {
                CoreEvent::TurnStarted { .. } => {
                    // Activity 在换轮时会丢弃上一轮提醒，同批的临时正文也必须一起清空。
                    updates.final_reply = None;
                    if !self.find.as_ref().is_some_and(find::Find::has_hits) {
                        self.scroll.set_follow_mode(FollowMode::Tail);
                    }
                }
                CoreEvent::TurnFinished {
                    status,
                    final_reply,
                    ..
                } => {
                    unchanged = unchanged.min(self.history.turn_row());
                    updates.refresh = true;
                    if was_running && *status == goldbot_core::TurnStatus::Completed {
                        updates.final_reply = final_reply.take();
                    }
                }
                CoreEvent::TitleChanged(_) => updates.refresh = true,
                _ => {}
            }
            let active_question = self.history.question.as_ref().map(|q| q.id);
            let observation =
                crate::activity::Observation::from_event(&event, was_running, active_question);
            let updated = self.history.updated_row(&event);
            if self.find.is_some() {
                changes.record(&event, updated, &self.history, &self.scroll);
            }
            if let Some(i) = updated
                && (self.history.expanded.contains(&i) || self.history.live_worker_group(i))
                && let Some(row) = self.history.row_for_line(i)
                && row + 1 < unchanged
            {
                self.scroll.remeasure_items(row..row + 1);
            }
            let failed = matches!(
                event,
                CoreEvent::TurnFinished {
                    status: goldbot_core::TurnStatus::Failed,
                    ..
                }
            );
            self.history.apply(event);
            if failed
                && let Some(card) = &mut self.history.recovery
                && let RecoveryAction::Network(token) = &mut card.action
            {
                *token = self.handle.model_retry();
            }
            if let Some(observation) = observation {
                self.activity.observe(observation, &mut updates.alerts);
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
        updates.first_worker = !had_workers && self.history.active_workers() > 0;
        updates
    }
}

impl Goldesk {
    pub fn receive(&mut self, id: &str, batch: Vec<CoreEvent>, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        let BatchUpdates {
            refresh,
            first_worker,
            alerts,
            final_reply,
        } = chat.apply_event_batch(batch);
        for signal in alerts {
            self.ui.notifications.show(
                chat,
                signal,
                final_reply.as_deref(),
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
                                && desk.chat().is_some_and(|c| {
                                    !c.history.needs_attention()
                                        || c.history.live_worker_heads().next().is_some()
                                })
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
            self.committed_page(id, cx);
            self.refresh(cx);
        }
        self.dismiss_expired(cx);
        cx.notify();
    }

    pub fn forget_chat(&mut self, id: &str, cx: &App) {
        self.flush_page(id, cx);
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
            self.remember_selection();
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
        let Some(mut visible) = history.row_for_line(row) else {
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
            (Some(Line::Worker { .. }), None) => {
                if history.live_worker_group(row) {
                    visible = history.rows.len();
                }
                history.toggle_worker(row)
            }
            (Some(Line::Tools(_)), None) => {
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

    pub(crate) fn playback_line(
        &self,
        id: &str,
        history: &Timeline,
        i: usize,
        p: Palette,
        w: &mut Window,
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
            Some(Row::Line(line)) => self.message_line(id, history, line, p, w, cx),
            Some(Row::Step(line)) => div()
                .w_full()
                .pl_3()
                .border_l_1()
                .border_color(p.line)
                .child(self.message_line(id, history, line, p, w, cx)),
            None => div(),
        }
    }

    fn message_line(
        &self,
        id: &str,
        history: &Timeline,
        i: usize,
        p: Palette,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let line = &history.lines[i];
        let chat = self
            .chats
            .get(id)
            .filter(|chat| std::ptr::eq(&chat.history, history));
        let marks = chat
            .and_then(|chat| chat.find.as_ref())
            .map(|find| find.marks(i))
            .unwrap_or_default();
        let highlighted = chat.is_some() && history.memory_highlight == Some(i);
        let block = col()
            .flex_shrink_0()
            .w_full()
            .gap(px(5.))
            .when(highlighted, |block| {
                block
                    .rounded_lg()
                    .px_3()
                    .bg(p.accent.opacity(0.08))
                    .border_l_2()
                    .border_color(p.accent)
                    .child(
                        row()
                            .text_color(p.accent)
                            .text_size(px(13.))
                            .gap_2()
                            .child(icon("brain", 15.))
                            .child("项目记忆来源")
                            .child(
                                button("dismiss-memory-highlight", "x", "取消突出显示", p)
                                    .on_click(cx.listener(|desk, _, _, cx| {
                                        if let Some(chat) = desk.active_chat_mut() {
                                            chat.history.memory_highlight = None;
                                        }
                                        cx.notify();
                                    }))
                                    .test_support(),
                            ),
                    )
            });
        let memory = if history.memory_lines.contains_key(&i)
            && chat.is_some_and(|c| c.handle.snapshot().use_memory)
        {
            let id = id.to_owned();
            Some(
                button(("save-memory", i), "brain", "保存为项目记忆", p)
                    .text_color(p.muted)
                    .on_click(cx.listener(move |desk, _, w, cx| {
                        let selection = gpui_kit::base::TextSelection::selected_text(w, cx);
                        desk.draft_memory(&id, i, &selection, w, cx);
                    }))
                    .test_support(),
            )
        } else {
            None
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
                    block.child(
                        row()
                            .children(memory)
                            .child(copy_button(("copy-user", i), text.clone(), p).test_support()),
                    )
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
                    .child(
                        row()
                            .child(copy_button(("copy", i), text.clone(), p).test_support())
                            .children(memory),
                    )
            }
            Line::Tools(steps) => tools::tool_group(id, history, i, steps, marks, p, cx),
            Line::Worker { .. } => {
                let place = if chat.is_some() {
                    worker_chat::Placement::History
                } else {
                    worker_chat::Placement::Preview
                };
                worker_chat::render(id, history, i, place, p, w, cx)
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
                if let Some(card) = history.recovery.as_ref().filter(|card| card.line == i)
                    && let Some(actions) = self.recovery_controls(id, card, p, cx)
                {
                    content = content.child(actions);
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
            cx.processor(move |desk, i: usize, w, cx| {
                let Some(chat) = desk.chats.get(&showing) else {
                    return div().into_any_element();
                };
                let history = &chat.history;
                if let Some(Row::Line(head)) = history.rows.get(i)
                    && history.live_worker_group(*head)
                {
                    // 保留虚拟列表索引，活动期间原位置连行间距也不渲染。
                    return div().h_0().into_any_element();
                }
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
                if i < history.rows.len() {
                    content = content.child(desk.playback_line(&showing, history, i, p, w, cx));
                } else {
                    for (n, head) in history.live_worker_heads().enumerate() {
                        let place = worker_chat::Placement::Tail {
                            compact: crate::splitter::work_width(&desk.workspace.prefs, w)
                                < px(460.),
                            clock: n == 0
                                && (!tools::running_tool(history) || history.needs_attention()),
                        };
                        content = content.child(worker_chat::render(
                            &showing, history, head, place, p, w, cx,
                        ));
                    }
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
            .child(scrollbar::render(
                scroll,
                p,
                chat.observe_position(self.restore.generation, cx),
            ))
    }

    pub fn body(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Div {
        let Some(chat) = self.chat() else {
            return chrome::empty_project_state(self, p, cx);
        };
        let snapshot = chat.handle.snapshot();
        let fresh = chat.history.lines.is_empty() && !snapshot.running;
        let mut frame = col()
            .flex_1()
            .w_full()
            .items_center()
            .overflow_hidden()
            .child(chrome::header(self, chat, &snapshot, fresh, w, p, cx));
        if let Some(menu) = self.ui.menu.filter(|m| m.thread()) {
            frame = frame.child(div().w_full().px_5().child(self.thread_panel(menu, p, cx)));
        }
        let frame = frame.children(self.find_bar(p, cx));
        let mut center = col().relative().w_full().flex_1().items_center();
        center = if fresh {
            center.child(chrome::welcome(self, chat, &snapshot, w, p, cx))
        } else {
            center.child(self.messages(chat, p, cx).test_support())
        };
        let available = if chat.show_terminal {
            crate::splitter::terminal_composer_limit(&self.workspace.prefs, w)
        } else {
            w.viewport_size().height - px(112.)
        };
        let available_width = crate::splitter::work_width(&self.workspace.prefs, w);
        let body_width = if chat.show_review && available_width >= px(890.) {
            available_width
                - crate::splitter::review_width(&self.workspace.prefs, available_width)
                - px(6.)
        } else {
            available_width
        };
        let lower = col()
            .id("composer-area")
            .max_h(available.max(px(164.)))
            .overflow_y_scroll()
            .w_full()
            .px_6()
            .items_center()
            .flex_shrink_0()
            .pt_2()
            .gap_2()
            .children(todo::panel(self, p, cx))
            .children(self.interaction(w, p, cx))
            .child(self.composer(p, cx))
            .child(chrome::status_bar(self, chat, &snapshot, body_width, p, cx));
        if fresh {
            center = center.child(chrome::starter_hints(chat, w, p, cx));
        }
        frame.child(
            center
                .child(lower)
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
                        details: None,
                    },
                    HistoryItem::AssistantText {
                        text: "完成".into(),
                    },
                    HistoryItem::Compaction {
                        id: "compact".into(),
                        state: ActivityState::Completed,
                        dropped: 1,
                        details: None,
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
