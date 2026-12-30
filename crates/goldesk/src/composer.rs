use goldbot_core::{
    HistoryEvent, SessionHandle, SessionResult, SessionSnapshot, TurnInput, command::match_builtin,
    types::AssistMode,
};
use gpui_kit::{
    component::{input::Textarea, tooltip::Tooltip},
    prelude::FluentBuilder,
    *,
};

use crate::{Chat, Goldesk, style::*, timeline::Line};

pub(crate) mod commands;
mod menus;
mod picker;
mod queue;
pub use menus::Menu;
pub use picker::Picker;
pub(crate) use queue::Drafts;

pub(crate) const DEFAULT_COMPOSER_PLACEHOLDER: &str =
    "向 Goldesk 提问，输入 @ 添加内容、/ 使用命令、$ 选择技能";

/// 只保留当前会话翻历史前的草稿，已发送内容直接从时间线读取。
pub(super) struct Recall {
    row: usize,
    draft: SharedString,
    cursor: usize,
}

impl Chat {
    // 空白、组字和加载中的附件暂时不能发送，但都不能让点击变成停止。
    fn draft_empty(&self, cx: &App) -> bool {
        let input = self.input.read(cx);
        input.value().is_empty()
            && !input.is_composing()
            && self.files.is_empty()
            && !self.attaching
    }

    fn draft_ready(&self, cx: &App) -> bool {
        let input = self.input.read(cx);
        !self.stale
            && !self.attaching
            && !self.updating()
            && !input.is_composing()
            && (!input.value().trim().is_empty() || !self.files.is_empty())
    }

    pub(crate) fn followup_placeholder(&self) -> &str {
        if !self.stale
            && self.history.started.is_none()
            && self.history.question.is_none()
            && self.history.approvals.is_empty()
            && let Some(text) = self.history.followup.as_deref()
        {
            text
        } else {
            DEFAULT_COMPOSER_PLACEHOLDER
        }
    }

    pub(crate) fn active_followup(&self, cx: &App) -> Option<&str> {
        if self.stale
            || self.busy()
            || self.history.started.is_some()
            || self.history.question.is_some()
            || !self.history.approvals.is_empty()
        {
            return None;
        }
        let input = self.input.read(cx);
        if !input.value().is_empty() || input.is_composing() {
            return None;
        }
        self.history.followup.as_deref()
    }
}

impl Goldesk {
    pub fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        menus::toggle(self, menu, cx);
    }

    pub fn menu_trigger(
        &self,
        menu: Menu,
        trigger: Stateful<Div>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        menus::render_trigger(self, menu, trigger, p, cx)
    }

    pub fn suggestions_popup(&self, p: Palette, cx: &mut Context<Self>) -> Option<Deferred> {
        menus::render_suggestions_popup(self, p, cx)
    }

    pub fn picker_key(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        picker::handle_key(self, key, w, cx);
    }

    pub(crate) fn sync_followup_placeholder(&mut self, id: &str, w: &mut Window, cx: &mut App) {
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        let expected = chat.followup_placeholder();
        if chat.placeholder.as_ref() != expected {
            let next = SharedString::from(expected.to_owned());
            chat.placeholder = next.clone();
            chat.input.update(cx, |state, cx| {
                state.set_placeholder(next, w, cx);
            });
        }
    }

    pub(crate) fn can_accept_followup(&self, cx: &App) -> Option<&str> {
        if self.ui.has_modal() || self.ui.menu.is_some() {
            return None;
        }
        self.chat()?.active_followup(cx)
    }

    pub(super) fn accept_followup(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(suggestion) = self.can_accept_followup(cx).map(str::to_owned) else {
            return;
        };
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        chat.recall = None;
        let caret = suggestion.len();
        chat.input.update(cx, |input, cx| {
            input.set_value(SharedString::from(suggestion), w, cx);
            input.set_selected_range(caret..caret, cx);
            input.focus(w, cx);
        });
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn recall_input(&mut self, older: bool, w: &mut Window, cx: &mut Context<Self>) {
        if self.ui.has_modal() {
            return;
        }
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        let input = chat.input.read(cx);
        if input.is_composing() || !input.selected_range().is_empty() {
            return;
        }
        // 软换行也算一行，输入框内部的上下移动仍交给文本控件。
        let cursor = input.cursor();
        let display = input.display_map();
        let row = display.offset_to_display_row(cursor, false);
        if (older && row > 0) || (!older && row + 1 < display.display_row_count()) {
            return;
        }

        let lines = &chat.history.lines;
        let draft = input.value();
        // 调出的内容已被编辑或替换时，从新草稿开始浏览。
        if let Some(saved) = &chat.recall
            && !matches!(lines.get(saved.row), Some(Line::User(text)) if text == draft.as_str())
        {
            chat.recall = None;
        }
        let index = chat.recall.as_ref().map_or(lines.len(), |s| s.row);
        let user = |i: usize| match &lines[i] {
            Line::User(text) if !text.trim().is_empty() => Some((i, text)),
            _ => None,
        };
        let next = if older {
            (0..index).rev().find_map(user)
        } else {
            (index + 1..lines.len()).find_map(user)
        };
        let (value, caret) = if let Some((row, text)) = next {
            chat.recall.get_or_insert(Recall { row, draft, cursor }).row = row;
            (SharedString::from(text.clone()), text.len())
        } else if !older && let Some(saved) = chat.recall.take() {
            (saved.draft, saved.cursor)
        } else {
            return;
        };
        chat.input.update(cx, |input, cx| {
            input.set_value(value, w, cx);
            input.set_selected_range(caret..caret, cx);
        });
        w.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_draft(false, window, cx);
    }

    fn submit_draft(&mut self, queue: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active.clone() else {
            return;
        };
        if self
            .chat()
            .is_some_and(|chat| self.git_writing(chat.handle.cwd()))
        {
            self.ui.notice = Some("此工作树正在执行 Git 操作，请稍后再发送。".into());
            cx.notify();
            return;
        }
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        if self.workspace.loading || !chat.draft_ready(cx) {
            return;
        }
        let text = chat.input.read(cx).value().to_string();
        if queue {
            if chat.history.started.is_some() {
                self.ui.dismiss_menu();
                chat.enqueue(text, window, cx);
                cx.notify();
            }
            return;
        }
        if chat.history.started.is_none() {
            if chat.handle.snapshot().running {
                return;
            }
            // 仅空闲时分派命令，轮内补充按原文发送。
            if let Some(action) = match_builtin(&text) {
                commands::run_builtin(self, action, window, cx);
                return;
            }
        }
        if chat.planned_tree.is_some() && !chat.history.lines.is_empty() {
            chat.planned_tree = None;
            chat.history.notice = Some(
                "当前对话已有记录，已取消新建工作树。请在新对话中选择工作树或再次发送到原目录。"
                    .into(),
            );
            cx.notify();
            return;
        }
        self.ui.dismiss_menu();
        chat.recall = None;
        chat.history.notice = None;
        chat.scroll.set_follow_mode(FollowMode::Tail);
        chat.history.submitting = true;
        let mut events: Vec<_> = chat.files.iter().map(|f| f.event.clone()).collect();
        if !text.trim().is_empty() {
            events.push(HistoryEvent::user(text.clone()));
        }
        if let Some(plan) = chat.planned_tree.as_mut() {
            plan.begin_prepare();
            let plan = plan.clone();
            self.prepare_worktree(id, plan, text, events, window, cx);
            return;
        }
        let cwd = chat.handle.cwd().to_owned();
        let validated = self.validate_events(&cwd, events, cx);
        self.send_prepared(id, text, validated, window, cx);
    }

    pub(crate) fn validate_events(
        &self,
        cwd: &std::path::Path,
        events: Vec<HistoryEvent>,
        cx: &App,
    ) -> Task<SessionResult<TurnInput>> {
        let checkout = self
            .workspace
            .prefs
            .worktree_projects
            .get(cwd)
            .map(|home| (cwd.to_owned(), home.clone()));
        cx.background_spawn(async move {
            let input = TurnInput::new(events)?;
            if let Some((cwd, home)) = checkout
                && crate::worktree::inspect(&cwd, Some(&home)).is_err()
            {
                return Err(goldbot_core::SessionError::Invalid(
                    "工作树已移除或不可用，草稿已保留。请从左下角切换到主项目。",
                ));
            }
            Ok(input)
        })
    }

    pub(crate) fn send_prepared(
        &mut self,
        id: String,
        text: String,
        validated: impl Future<Output = SessionResult<TurnInput>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.chats.get_mut(&id) else {
            return;
        };
        let handle = chat.handle.clone();
        let guidance = chat.history.started.is_some();
        let turn = chat.activity.turn;
        chat.drafts.cancelled = false;
        // 指导可能要等工具或审批结束。保留并选中原文，继续打字即可另写草稿。
        if guidance {
            chat.input
                .update(cx, |input, cx| input.set_selected_range(0..text.len(), cx));
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            // 等同一帧已输入的 Change 事件处理完，再记下待发送稿件的版本。
            let Ok(Some(revision)) = this.update(cx, |desk, _| {
                desk.chats.get(&id).map(|chat| chat.drafts.revision)
            }) else {
                return;
            };
            let input = validated.await;
            // 校验期间可能已经停止，或核心已开始处理下一条追问。
            let current = this.update(cx, |desk, _| {
                desk.chats.get(&id).is_some_and(|chat| {
                    !chat.drafts.cancelled && (!guidance || chat.activity.turn == turn)
                })
            });
            let result = match input {
                Ok(_) if !matches!(current, Ok(true)) => Err(goldbot_core::SessionError::Invalid(
                    "任务已停止或轮次已结束，消息未发送。",
                )),
                Ok(input) if guidance => handle.interject_input(input).await,
                Ok(input) => handle.submit_turn_with_recovery(input).await,
                Err(err) => Err(err),
            };
            let _ = this.update_in(cx, |desk, w, cx| {
                if let Some(chat) = desk.chats.get_mut(&id) {
                    chat.finish_submission(text, revision, result, w, cx);
                    desk.sync_followup_placeholder(&id, w, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn choose_mode(&mut self, mode: AssistMode, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        let executor = cx.background_executor().clone();
        self.request(cx, move |handle| async move {
            handle.set_mode(mode).await?;
            // 只有用户亲自选择且核心已接受的模式才会写入，点击已选中的默认值也算。
            let result = executor
                .spawn(async move {
                    let dirs = handle.snapshot().additional_directories;
                    engine.save_session_auto_approval(handle.id(), mode, handle.cwd(), &dirs)
                })
                .await;
            Ok(result
                .err()
                .map(|_| "当前模式已切换，但未能保存本机偏好。重新打开后请核对权限。".into()))
        });
    }

    pub fn request<F, Fut>(&mut self, cx: &mut Context<Self>, work: F)
    where
        F: FnOnce(SessionHandle) -> Fut + 'static,
        Fut: Future<Output = SessionResult<Option<String>>> + 'static,
    {
        self.ui.menu = None;
        if let Some(id) = self.active.clone() {
            self.request_for(&id, cx, work);
        }
    }

    pub(crate) fn request_for<F, Fut>(&mut self, id: &str, cx: &mut Context<Self>, work: F)
    where
        F: FnOnce(SessionHandle) -> Fut + 'static,
        Fut: Future<Output = SessionResult<Option<String>>> + 'static,
    {
        if self.workspace.loading {
            return;
        }
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        if chat.changing || chat.stale || chat.history.submitting {
            return;
        }
        chat.changing = true;
        let handle = chat.handle.clone();
        let id = handle.id().to_owned();
        cx.spawn(async move |this, cx| {
            let result = work(handle).await;
            let _ = this.update(cx, |desk, cx| {
                if let Some(chat) = desk.chats.get_mut(&id) {
                    chat.changing = false;
                    match result {
                        Ok(note) => chat.history.notice = note,
                        Err(err) => chat.report(err),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn composer_action(
        &self,
        snapshot: &SessionSnapshot,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let chat = self.chat().unwrap();
        let id = chat.handle.id().to_owned();
        let turn = chat.activity.turn;
        let guiding = chat.history.started.is_some();
        let busy = guiding || snapshot.running || chat.history.submitting;
        let stop = busy && chat.draft_empty(cx);
        let button = hit(if stop { "stop" } else { "send" })
            .role(Role::Button)
            .size(px(32.))
            .rounded_full()
            .p_0()
            .justify_center();
        if stop {
            return button
                .aria_label("停止任务")
                .bg(p.text)
                .child(div().size(px(11.)).rounded(px(2.)).bg(p.bg))
                .hover(move |el| el.bg(p.text.opacity(0.86)))
                .tooltip(|w, cx| Tooltip::new("停止任务  Esc").build(w, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.chat().is_some_and(|c| {
                        c.handle.id() == id && c.activity.turn == turn && c.draft_empty(cx)
                    }) {
                        this.stop_sending(cx);
                    }
                }))
                .test_support();
        }

        let (label, hint) = if guiding {
            let hint = match (self.workspace.prefs.ctrl_enter, cfg!(target_os = "macos")) {
                (false, _) => "补充本轮任务  Enter",
                (true, true) => "补充本轮任务  ⌘Enter",
                (true, false) => "补充本轮任务  Ctrl+Enter",
            };
            ("补充本轮任务", hint)
        } else {
            ("发送消息", "发送消息")
        };
        let ready = (!busy || (guiding && !snapshot.compacting))
            && !self.workspace.loading
            && chat.draft_ready(cx);
        button
            .aria_label(label)
            .bg(p.accent)
            .text_color(p.bg)
            .when(!ready, |el| el.bg(p.text.opacity(0.31)).cursor_default())
            .when(ready, |el| {
                el.hover(move |el| el.bg(p.accent.opacity(0.86)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.chat().is_some_and(|c| {
                            c.handle.id() == id
                                && c.activity.turn == turn
                                && c.history.started.is_some() == guiding
                        }) {
                            this.submit(window, cx);
                        }
                    }))
            })
            .child(icon("arrow-up", 20.))
            .tooltip(move |w, cx| Tooltip::new(hint).build(w, cx))
            .test_support()
    }

    pub fn composer(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let chat = self.chat().unwrap();
        let snapshot = chat.handle.snapshot();
        let backend = &snapshot.settings.backend;
        let (mode_icon, mode_label, _) = picker::mode_info(snapshot.settings.mode);
        let mode_color = if snapshot.settings.mode == AssistMode::Yolo {
            p.warn
        } else {
            p.muted
        };
        let mut panel = col()
            .gap(px(8.))
            .w_full()
            .max_w(px(748.))
            .flex_shrink_0()
            .text_size(px(13.));
        let weak = cx.weak_entity();
        let id = chat.handle.id().to_owned();
        let input = Textarea::new(&chat.input)
            .appearance(false)
            .bordered(false)
            .aria_label("发送消息")
            .on_paste(move |clip, window, cx| {
                let mut sources = vec![];
                for entry in clip.entries() {
                    match entry {
                        ClipboardEntry::Image(image) => {
                            sources.push(crate::attachments::Source::Clipboard(image.clone()))
                        }
                        ClipboardEntry::ExternalPaths(paths) => sources.extend(
                            paths
                                .paths()
                                .iter()
                                .cloned()
                                .map(crate::attachments::Source::File),
                        ),
                        _ => {}
                    }
                }
                if sources.is_empty() {
                    return false;
                }
                let weak = weak.clone();
                let id = id.clone();
                window.defer(cx, move |_, cx| {
                    let _ = weak.update(cx, |desk, cx| desk.attach(id, sources, cx));
                });
                true
            });
        if let Some(msg) = &chat.history.notice {
            let soft =
                chat.history.notice_kind == goldbot_core::NoticeKind::ModelCatalogRefreshFailed;
            let (bg, tone) = if soft {
                (p.accent.opacity(0.08), p.accent)
            } else {
                (p.warn.opacity(0.08), p.warn)
            };
            panel = panel.child(
                row()
                    .w_full()
                    .gap_2()
                    .bg(bg)
                    .px_3()
                    .py_1()
                    .child(icon("circle-alert", 15.).text_color(tone))
                    .rounded_lg()
                    .child(
                        div()
                            .id("chat-notice")
                            .min_w_0()
                            .flex_1()
                            .max_h(px(88.))
                            .overflow_y_scroll()
                            .child(msg.clone()),
                    )
                    .child(button("dismiss-chat", "x", "关闭", p).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(chat) =
                                this.active.as_ref().and_then(|id| this.chats.get_mut(id))
                            {
                                chat.history.notice = None;
                                chat.history.notice_kind = goldbot_core::NoticeKind::General;
                            }
                            cx.notify()
                        },
                    ))),
            );
        }
        if chat.stale {
            panel = panel.child(
                row()
                    .gap_2()
                    .px_2()
                    .child(div().flex_1().child("会话版本已过期，草稿仍在本窗口。"))
                    .child(primary("reload-stale", "重新加载", p).on_click(
                        cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Reload, cx)),
                    )),
            );
        }
        panel = panel.children(queue::panel(self, &snapshot.queued_followups, p, cx));
        let mut toolbar = row()
            .gap(px(2.))
            .w_full()
            .text_color(p.muted)
            .child(self.menu_trigger(
                Menu::More,
                button("actions", "plus", "添加附件与会话操作", p),
                p,
                cx,
            ))
            .child(
                self.menu_trigger(
                    Menu::Mode,
                    hit("mode")
                        .hover(move |el| el.bg(p.hover))
                        .gap(px(5.))
                        .rounded_full()
                        .text_color(mode_color)
                        .child(icon(mode_icon, 15.))
                        .child(mode_label)
                        .child(icon("chevron-down", 12.)),
                    p,
                    cx,
                ),
            )
            .child(div().flex_1())
            .child(
                self.menu_trigger(
                    Menu::Model,
                    control("model", p)
                        .max_w(px(220.))
                        .min_w_0()
                        .flex_shrink(1.)
                        .rounded_full()
                        .gap_1()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(backend.display_name().to_owned()),
                        )
                        .child(icon("chevron-down", 12.)),
                    p,
                    cx,
                ),
            );
        if !backend.thought_levels().is_empty() {
            toolbar = toolbar.child(
                self.menu_trigger(
                    Menu::Thinking,
                    control("think", p)
                        .rounded_full()
                        .gap_1()
                        .child(
                            backend
                                .thought_level()
                                .map(picker::effort_label)
                                .unwrap_or("思考"),
                        )
                        .child(icon("chevron-down", 12.)),
                    p,
                    cx,
                ),
            );
        }
        toolbar = toolbar.child(self.composer_action(&snapshot, p, cx));
        let show_tab_hint = self.can_accept_followup(cx).is_some();
        panel.child(
            col()
                .border_1()
                .border_color(p.line)
                .bg(p.field)
                .rounded(px(21.))
                .shadow_sm()
                .py(px(11.))
                .px(px(12.))
                .gap(px(18.))
                .when(!chat.files.is_empty() || chat.attaching, |el| {
                    el.child(self.attachment_row(p, cx))
                })
                .relative()
                .children(self.suggestions_popup(p, cx))
                .child(
                    self.composer_field(cx)
                        .capture_key_down(cx.listener(queue::key))
                        .id("composer-input")
                        .test_support()
                        .child(
                            row()
                                .items_start()
                                .gap_2()
                                .w_full()
                                .child(div().flex_1().min_w_0().child(input))
                                .when(show_tab_hint, |el| {
                                    el.child(
                                        hit("followup-tab-hint")
                                            .h(px(22.))
                                            .px(px(6.))
                                            .mt(px(3.))
                                            .rounded(px(6.))
                                            .border_1()
                                            .border_color(p.line)
                                            .bg(p.rail)
                                            .text_size(px(11.))
                                            .text_color(p.muted)
                                            .hover(move |el| el.bg(p.hover).text_color(p.text))
                                            .child("Tab")
                                            .tooltip(|w, cx| {
                                                Tooltip::new("按 Tab 采纳建议").build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, w, cx| {
                                                this.accept_followup(w, cx)
                                            }))
                                            .test_support(),
                                    )
                                }),
                        ),
                )
                .child(toolbar),
        )
    }
}
