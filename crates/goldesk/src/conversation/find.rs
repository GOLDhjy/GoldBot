//! 当前聊天的查找状态。原文行号在折叠、展开和流式写入时保持稳定。
mod highlight;
mod markdown;
pub(super) use highlight::Marks;

use std::collections::HashMap;

use goldbot_core::{CoreEvent, HistoryItem, ToolOutputPart};
use gpui_kit::{
    component::input::{Input, InputEvent, InputState},
    prelude::FluentBuilder,
    *,
};

use crate::{
    Chat, Goldesk,
    style::*,
    timeline::{Line, Row, Timeline},
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Hit {
    line: usize,
    step: Option<usize>,
    start: usize,
}

pub(crate) struct Find {
    pub(crate) input: Entity<InputState>,
    query: String,
    hits: Vec<Hit>,
    current: usize,
    indexed: usize,
    markdown: HashMap<usize, String>,
    indexing: Option<Task<()>>,
    reveal: highlight::Reveal,
}

#[derive(Default)]
pub(crate) struct Changes {
    edited: Vec<usize>,
    finished_from: Option<usize>,
    reading: Option<(usize, Pixels)>,
}

impl Changes {
    pub(super) fn record(
        &mut self,
        event: &CoreEvent,
        updated: Option<usize>,
        history: &Timeline,
        scroll: &ListState,
    ) {
        match event {
            CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(_)) => self.edited.extend(updated),
            CoreEvent::HistoryAppended(
                HistoryItem::AssistantText { .. } | HistoryItem::ToolCall(_),
            ) => {
                self.edited.extend(history.lines.len().checked_sub(1));
            }
            CoreEvent::TurnFinished { .. } if self.finished_from.is_none() => {
                let first = history.turn_row();
                if let Some(Row::Line(line)) = history.rows.get(first) {
                    self.finished_from = Some(*line);
                }
                // splice 会把被替换范围内的视口重置到轮首，预先保留原文行和行内偏移。
                let top = scroll.logical_scroll_top();
                if !scroll.is_following_tail()
                    && top.item_ix >= first
                    && let Some(Row::Line(line)) = history.rows.get(top.item_ix)
                {
                    self.reading = Some((*line, top.offset_in_item));
                }
            }
            _ => {}
        }
    }
}

impl Find {
    pub(super) fn has_hits(&self) -> bool {
        !self.hits.is_empty()
    }

    pub(crate) fn label(&self) -> String {
        if self.query.is_empty() {
            String::new()
        } else if self.indexing.is_some() {
            "查找中…".into()
        } else if self.hits.is_empty() {
            "无结果".into()
        } else {
            format!("{} / {}", self.current + 1, self.hits.len())
        }
    }

    fn scan(&mut self, line: usize, item: &Line) {
        let query = &self.query;
        let ascii = query.bytes().any(|c| c.is_ascii_alphabetic());
        let mut record = |step: Option<usize>, offset: usize, text: &str| {
            // 只折叠 ASCII 大小写，匹配和绘制始终使用原文 UTF-8 字节偏移。
            let lower;
            let text = if ascii {
                lower = text.to_ascii_lowercase();
                lower.as_str()
            } else {
                text
            };
            self.hits
                .extend(text.match_indices(query).map(|(start, _)| Hit {
                    line,
                    step,
                    start: offset + start,
                }));
        };
        match item {
            Line::User(text) | Line::Note(text) => record(None, 0, text),
            Line::Assistant(text) => record(None, 0, self.markdown.get(&line).unwrap_or(text)),
            Line::Error(error) => record(None, 0, &error.message),
            Line::Tools(steps) => {
                for (i, step) in steps.iter().enumerate() {
                    let call = &step.call;
                    record(Some(i), 0, &call.title);
                    // 与工具展开正文的换行一致，标题只算一次。排除预览、原始参数、退出码和文件差异。
                    let mut offset = call.title.len() + 1;
                    for part in &call.outputs {
                        if let ToolOutputPart::Text(text) = part {
                            record(Some(i), offset, text);
                            offset += text.len() + 1;
                        }
                    }
                }
            }
            Line::Picture(_) | Line::Worker { .. } | Line::Compaction(_) | Line::Resource(_) => {}
        }
    }

    fn search(&mut self, history: &mut Timeline, scroll: &ListState) {
        let had_hits = self.has_hits();
        self.hits.clear();
        self.current = 0;
        self.indexed = history.lines.len();
        if !self.query.is_empty() && self.indexing.is_none() {
            for (line, item) in history.lines.iter().enumerate() {
                self.scan(line, item);
            }
        }
        if had_hits && !self.has_hits() {
            restore_follow_mode(scroll);
        }
        self.jump(history, scroll);
    }

    pub(crate) fn refresh(
        &mut self,
        history: &mut Timeline,
        scroll: &ListState,
        mut changes: Changes,
    ) {
        let anchor = self.hits.get(self.current).copied();
        changes.edited.sort_unstable();
        changes.edited.dedup();
        let indexed = self.indexed;
        let searching = !self.query.is_empty() && self.indexing.is_none();
        for line in changes
            .edited
            .into_iter()
            .filter(|&i| i < indexed)
            .chain(indexed..history.lines.len())
        {
            let item = &history.lines[line];
            // 追加后原来的行尾空格可能进入正文，不能沿用旧投影或让后台结果覆盖新版。
            if let Line::Assistant(text) = item
                && (self.indexing.is_some()
                    || self.markdown.contains_key(&line)
                    || markdown::needs_parse(text))
            {
                self.markdown.insert(line, markdown::visible(text));
            }
            if !searching {
                continue;
            }
            if line >= indexed {
                self.scan(line, item);
            } else {
                // 回执可能在后续消息之后才到，替换这一行的命中并保持有序。
                let first = self.hits.partition_point(|hit| hit.line < line);
                let end = self.hits.partition_point(|hit| hit.line <= line);
                let tail = self.hits.split_off(end);
                self.hits.truncate(first);
                self.scan(line, item);
                self.hits.extend(tail);
            }
        }
        self.indexed = history.lines.len();
        if let Some(hit) = anchor {
            self.current = self
                .hits
                .partition_point(|other| *other < hit)
                .min(self.hits.len().saturating_sub(1));
            if changes.finished_from.is_some_and(|first| hit.line >= first)
                && self.hits.get(self.current) == Some(&hit)
            {
                // 完成轮次会重建执行过程，保留当前展开项，不因收到回执而再次跳转。
                hit.expand(history, scroll);
            }
            if let Some((line, offset_in_item)) = changes.reading
                && let Some(item_ix) = history.row_for_line(line)
            {
                scroll.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item,
                });
            }
            if self.hits.is_empty() {
                restore_follow_mode(scroll);
            }
        }
    }

    fn jump(&mut self, history: &mut Timeline, scroll: &ListState) {
        let Some(hit) = self.hits.get(self.current).copied() else {
            return;
        };
        // 短会话仍贴着底部时，暂停跟随会在下一帧自动解除。显式回底仍能立即恢复跟随。
        scroll.set_follow_mode(FollowMode::Normal);
        hit.expand(history, scroll);
        if let Some(row) = history.row_for_line(hit.line) {
            self.reveal = highlight::Reveal::new();
            // 未测量的屏外行没有可靠像素高度，先按逻辑位置挂载，再由文本定位行内范围。
            if scroll.bounds_for_item(row).is_some() {
                scroll.scroll_to_reveal_item(row);
            } else {
                scroll.scroll_to(ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                });
            }
        }
    }
}

impl Hit {
    fn expand(self, history: &mut Timeline, scroll: &ListState) {
        if let Some(process) = history.collapsed_process(self.line)
            && let Some((true, count)) = history.toggle_process(process)
        {
            scroll.splice(process + 1..process + 1, count);
        }
        if let Some(step) = self.step
            && let Line::Tools(steps) = &mut history.lines[self.line]
            && let Some(tool) = steps.get_mut(step)
        {
            let changed = history.expanded.insert(self.line) || !tool.expanded;
            tool.expanded = true;
            if changed && let Some(row) = history.row_for_line(self.line) {
                scroll.remeasure_items(row..row + 1);
            }
        }
    }
}

fn restore_follow_mode(scroll: &ListState) {
    if !scroll.is_following_tail() {
        let top = scroll.logical_scroll_top();
        scroll.set_follow_mode(FollowMode::Tail);
        scroll.scroll_to(top);
    }
}

impl Chat {
    pub(crate) fn dismiss_find(&mut self) {
        if self.find.take().is_some_and(|find| find.has_hits()) {
            restore_follow_mode(&self.scroll);
        }
    }
}

impl Goldesk {
    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ui.dismiss_menu();
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        if let Some(find) = &chat.find {
            find.input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("在当前聊天中查找"));
        cx.subscribe(&input, |desk, field, event: &InputEvent, cx| {
            let Some(chat) = desk.active_chat_mut() else {
                return;
            };
            let Some(find) = chat.find.as_mut().filter(|f| f.input == field) else {
                return;
            };
            if matches!(event, InputEvent::Change) {
                let query = field.read(cx).value().to_ascii_lowercase();
                if query != find.query {
                    find.query = query;
                    find.search(&mut chat.history, &chat.scroll);
                }
            }
            cx.notify();
        })
        .detach();
        let mut find = Find {
            input: input.clone(),
            query: String::new(),
            hits: vec![],
            current: 0,
            indexed: chat.history.lines.len(),
            markdown: HashMap::new(),
            indexing: None,
            reveal: Default::default(),
        };
        // 打开时仅投影带标记的助手正文。长会话放到后台，关闭或切换时随查找状态取消。
        let rich: Vec<_> = chat
            .history
            .lines
            .iter()
            .enumerate()
            .filter_map(|(line, item)| {
                if let Line::Assistant(text) = item
                    && markdown::needs_parse(text)
                {
                    Some((line, text.clone()))
                } else {
                    None
                }
            })
            .collect();
        if !rich.is_empty() {
            let field = input.clone();
            let projection = cx.background_spawn(async move {
                rich.into_iter()
                    .map(|(i, text)| (i, markdown::visible(&text)))
                    .collect::<Vec<_>>()
            });
            find.indexing = Some(cx.spawn(async move |this, cx| {
                let projected = projection.await;
                let _ = this.update(cx, |desk, cx| {
                    let Some(chat) = desk.active_chat_mut() else {
                        return;
                    };
                    let Some(find) = chat.find.as_mut().filter(|f| f.input == field) else {
                        return;
                    };
                    for (line, text) in projected {
                        // 期间流式增量已刷新的行优先。
                        find.markdown.entry(line).or_insert(text);
                    }
                    find.indexing = None;
                    find.search(&mut chat.history, &chat.scroll);
                    cx.notify();
                });
            }));
        }
        chat.find = Some(find);
        input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn next_hit(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        let Some(find) = &mut chat.find else { return };
        let count = find.hits.len();
        if count != 0 {
            let delta = if back { count - 1 } else { 1 };
            find.current = (find.current + delta) % count;
            find.jump(&mut chat.history, &chat.scroll);
        }
        find.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(chat) = self.active_chat_mut() {
            chat.dismiss_find();
            chat.focus_composer(window, cx);
            cx.notify();
        }
    }

    pub(crate) fn can_find(&self, w: &Window, cx: &App) -> bool {
        let Some(chat) = self.chat() else {
            return false;
        };
        let compact_review = chat.show_review
            && !chat.summary.automatic
            && crate::splitter::work_width(&self.workspace.prefs, w) < px(890.);
        !self.ui.activity
            && !self.automations.visible
            && !compact_review
            && (self.ui.focus.is_focused(w)
                || chat.input.focus_handle(cx).is_focused(w)
                || chat
                    .find
                    .as_ref()
                    .is_some_and(|f| f.input.focus_handle(cx).is_focused(w)))
    }

    pub(super) fn find_bar(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let find = self.chat()?.find.as_ref()?;
        let enabled = find.has_hits();
        let jump = |back, id, glyph, label| {
            button(id, glyph, label, p)
                .when(!enabled, |el| el.opacity(0.35).cursor_default())
                .when(enabled, |el| {
                    el.on_click(cx.listener(move |desk, _, w, cx| {
                        desk.next_hit(back, w, cx);
                    }))
                })
                .test_support()
        };
        Some(
            row()
                .w_full()
                .flex_shrink_0()
                .justify_end()
                .px_3()
                .pt_2()
                .child(
                    row()
                        .id("chat-find")
                        .capture_action(cx.listener(|desk, _: &base::input::Escape, w, cx| {
                            desk.close_find(w, cx);
                            w.prevent_default();
                            cx.stop_propagation();
                        }))
                        .capture_action(cx.listener(|desk, ev: &base::input::Enter, w, cx| {
                            if desk
                                .chat()
                                .and_then(|chat| chat.find.as_ref())
                                .is_some_and(|find| !find.input.read(cx).is_composing())
                            {
                                desk.next_hit(ev.shift, w, cx);
                                w.prevent_default();
                                cx.stop_propagation();
                            }
                        }))
                        .w(px(400.))
                        .max_w_full()
                        .gap_1()
                        .pr_1()
                        .rounded_lg()
                        .border_1()
                        .border_color(p.line)
                        .bg(p.field)
                        .shadow_sm()
                        .child(
                            div().min_w_0().flex_1().child(
                                Input::new(&find.input)
                                    .appearance(false)
                                    .aria_label("在当前聊天中查找")
                                    .prefix(icon("search", 15.).text_color(p.muted)),
                            ),
                        )
                        .child(
                            div()
                                .id("find-count")
                                .text_size(px(12.))
                                .text_color(p.muted)
                                .flex_shrink_0()
                                .child(find.label())
                                .test_support(),
                        )
                        .child(div().h(px(16.)).w(px(1.)).bg(p.line).mx_1())
                        .child(jump(true, "find-prev", "chevron-up", "上一项  Shift+Enter"))
                        .child(jump(false, "find-next", "chevron-down", "下一项  Enter"))
                        .child(
                            button("find-close", "x", "关闭查找  Esc", p)
                                .on_click(cx.listener(|desk, _, w, cx| desk.close_find(w, cx)))
                                .test_support(),
                        )
                        .test_support(),
                ),
        )
    }
}
