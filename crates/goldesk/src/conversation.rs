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
    projects::Popup,
    style::*,
    timeline::{FailureLevel, Line, Timeline},
};

pub fn copy_button(id: impl Into<ElementId>, text: String, p: Palette) -> Stateful<Div> {
    button(id, "copy", "复制", p)
        .text_color(p.muted)
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        })
}

pub fn markdown(id: SharedString, text: String, p: Palette) -> TextView {
    TextView::markdown(id, text)
        .selectable(true)
        .scrollable(false)
        .stream_fade(true)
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
        if self.busy() || !self.history.approvals.is_empty() || self.history.question.is_some() {
            return Some("请先停止或等待会话中的任务完成。");
        }
        if !self.input.read(cx).value().is_empty() || !self.files.is_empty() || self.attaching {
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
    pub fn apply_event_batch(&mut self, batch: Vec<CoreEvent>, is_active: bool) -> (bool, bool) {
        let mut refresh = false;
        let had_workers = !self.history.worker_rows.is_empty();
        let previous = self.history.lines.len();
        for event in batch {
            if matches!(
                event,
                CoreEvent::TurnFinished { .. } | CoreEvent::TitleChanged(_)
            ) {
                refresh = true;
            }
            if matches!(event, CoreEvent::TurnStarted { .. }) {
                self.scroll.set_follow_mode(FollowMode::Tail);
            }
            if !is_active
                && matches!(
                    event,
                    CoreEvent::TurnFinished { .. }
                        | CoreEvent::QuestionRequested(_)
                        | CoreEvent::ApprovalRequested(_)
                )
            {
                self.unread = true;
            }
            if let Some(i) = self.history.updated_row(&event)
                && i + 1 < previous
                && self.history.expanded.contains(&i)
            {
                self.scroll.remeasure_items(i..i + 1);
            }
            self.history.apply(event);
        }
        let count = self.history.lines.len();
        if count != previous {
            self.scroll.splice(previous..previous, count - previous);
        }
        self.scroll
            .remeasure_items(previous.saturating_sub(1)..count + 1);
        let first_worker = !had_workers && self.history.active_workers() > 0;
        (refresh, first_worker)
    }
}

impl Goldesk {
    pub fn receive(&mut self, id: &str, batch: Vec<CoreEvent>, cx: &mut Context<Self>) {
        let is_active = self.active.as_deref() == Some(id);
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        let (refresh, first_worker) = chat.apply_event_batch(batch, is_active);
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
        cx.notify();
    }

    pub fn forget_chat(&mut self, id: &str) {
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
            if let Some(chat) = self.active_chat_mut() {
                chat.unread = false;
            }
        }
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
                        desk.forget_chat(&id);
                        desk.focus_content(w, cx);
                        desk.refresh(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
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
        // 回放窗口与底下的会话各自保留展开状态和滚动位置。
        let (history, scroll) =
            if let Some(Popup::WorktreeHistory(view)) = &mut self.ui.project_popup {
                if view.id != id {
                    return;
                }
                (&mut view.history, &view.scroll)
            } else {
                let Some(chat) = self.chats.get_mut(id) else {
                    return;
                };
                (&mut chat.history, &chat.scroll)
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
        scroll.remeasure_items(row..row + 1);
        cx.notify();
    }

    pub(crate) fn playback_line(
        &self,
        id: &str,
        history: &Timeline,
        i: usize,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(line) = history.lines.get(i) else {
            return div();
        };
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
                        .child(
                            Label::new(text.clone())
                                .id(("user-text", i))
                                .line_height(px(self.workspace.prefs.font() + 10.))
                                .text_color(p.text)
                                .cursor_text()
                                .selectable(true),
                        ),
                )
                .when(matches!(line, Line::User(_)), |block| {
                    block.child(copy_button(("copy-user", i), text.clone(), p).test_support())
                }),
            Line::Assistant(text) => block
                .py_2()
                .child(markdown(format!("md-{id}-{i}").into(), text.clone(), p))
                .child(row().child(copy_button(("copy", i), text.clone(), p))),
            Line::Tools(steps) => tools::tool_group(id, history, i, steps, p, cx),
            Line::Plan(items) => {
                block = block.py_2().gap_1();
                for item in items {
                    let (glyph, color) = match item.status {
                        TodoStatus::Done => ("circle-check", p.good),
                        TodoStatus::Running => ("circle-dot", p.accent),
                        TodoStatus::Pending => ("circle", p.muted),
                    };
                    block = block.child(
                        row()
                            .gap_2()
                            .child(icon(glyph, 15.).text_color(color))
                            .child(item.label.clone()),
                    );
                }
                block
            }
            Line::Worker {
                title,
                state,
                details,
                ..
            } => {
                block = block.items_start().child(disclosure(
                    "bot",
                    format!("{title} · {}", crate::workers::status_label(*state)),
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
            Line::Note(message) => block
                .py_2()
                .text_color(p.muted)
                .text_size(px(13.))
                .child(message.clone()),
            Line::Error(failure) => {
                let (color, bg, glyph) = match failure.level {
                    FailureLevel::ActionRequired => (p.bad, p.bad.opacity(0.08), "circle-alert"),
                    FailureLevel::Transient => (p.warn, p.warn.opacity(0.08), "triangle-alert"),
                };
                let mut content = col()
                    .flex_1()
                    .gap_1()
                    .child(div().text_color(color).child(failure.message.clone()));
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
                if i < chat.history.lines.len() {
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
            .when(!scroll.is_following_tail(), |el| {
                el.child(
                    div().absolute().bottom_2().child(
                        button("to-end", "arrow-down", "跳到最新消息", p)
                            .rounded_full()
                            .shadow_sm()
                            .bg(p.field)
                            .border_1()
                            .border_color(p.line)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                scroll.set_follow_mode(FollowMode::Tail);
                                cx.notify();
                            }))
                            .test_support(),
                    ),
                )
            })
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
        let center = if let Some(menu) = self.ui.menu.filter(|m| m.thread()) {
            center.child(div().w_full().px_5().child(self.thread_panel(menu, p, cx)))
        } else {
            center
        };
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
        lower = lower
            .children(self.interaction(w, p, cx))
            .child(self.composer(p, cx));
        let available_width = crate::splitter::work_width(&self.workspace.prefs, w);
        let body_width = if chat.show_review && available_width >= px(890.) {
            available_width
                - crate::splitter::review_width(&self.workspace.prefs, available_width)
                - px(6.)
        } else {
            available_width
        };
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
        center.child(lower.child(status))
    }
}
