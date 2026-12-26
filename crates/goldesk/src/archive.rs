//! 侧栏可按 ID 归档。删除只允许通过确认过的当前会话句柄执行，由核心复核版本。
use goldbot_core::{SessionError, SessionInfo, paths::display_path};
use gpui_kit::{component::tooltip::Tooltip, *};

use crate::{Chat, Goldesk, navigation::elapsed, projects::Popup, style::*};

impl Goldesk {
    pub fn prompt_archive(&mut self, id: &str, w: &mut Window, cx: &mut Context<Self>) {
        if !self.loading {
            self.show_project_popup(Popup::Archive(id.to_owned()), w, cx);
        }
    }

    fn deletable_chat(&self, id: &str, cx: &App) -> Result<&Chat, &'static str> {
        let chat = self
            .chat()
            .filter(|chat| chat.handle.id() == id)
            .ok_or("当前会话已切换，请重新确认。")?;
        if chat.stale {
            return Err("会话已更新，请重新加载后再删除。");
        }
        if let Some(reason) = chat.close_blocker(cx) {
            return Err(reason);
        }
        if chat.history.lines.is_empty() {
            return Err("当前会话还没有历史记录，无需删除。");
        }
        Ok(chat)
    }

    pub fn prompt_delete_session(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active.as_deref() else {
            return;
        };
        if self.loading {
            return;
        }
        match self.deletable_chat(id, cx) {
            Ok(chat) => {
                let handle = chat.handle.clone();
                self.show_project_popup(Popup::DeleteSession(handle), w, cx);
            }
            Err(reason) => {
                self.notice = Some(reason.into());
                cx.notify();
            }
        }
    }

    fn confirm_delete_session(&mut self, id: &str, w: &mut Window, cx: &mut Context<Self>) {
        let Some(Popup::DeleteSession(handle)) = &self.project_popup else {
            return;
        };
        if self.loading || handle.id() != id {
            return;
        }
        if let Err(reason) = self.deletable_chat(id, cx) {
            self.dismiss_project_popup(w, cx);
            self.notice = Some(reason.into());
            return;
        }
        // 始终使用打开弹窗时的句柄。若会话已重载，不能按同一个 ID 删除新版本。
        let handle = handle.clone();
        let base = self.engine.data_dir().to_owned();
        self.loading = true;
        cx.notify();
        cx.spawn_in(w, async move |this, cx| {
            let result = handle.delete().await;
            if result.is_ok() {
                let deleted = handle.clone();
                let _ = cx
                    .background_spawn(async move {
                        crate::preferences::AutoApproval::forget(&base, &deleted)
                    })
                    .await;
            }
            let _ = this.update_in(cx, |desk, w, cx| {
                desk.loading = false;
                match result {
                    Ok(()) => {
                        desk.forget_saved_chat(handle.id());
                        desk.dismiss_project_popup(w, cx);
                        desk.open(handle.cwd().to_path_buf(), None, w, cx);
                    }
                    Err(err) => {
                        if let Some(chat) = desk.chats.get_mut(handle.id()) {
                            chat.report(err);
                        }
                        desk.dismiss_project_popup(w, cx);
                    }
                }
                desk.refresh(cx);
            });
        })
        .detach();
    }

    fn forget_saved_chat(&mut self, id: &str) {
        self.forget_chat(id);
        self.sessions.retain(|item| item.id != id);
        if self.prefs.pinned.remove(id) {
            self.save_preferences();
        }
    }

    pub fn show_archived(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.show_project_popup(Popup::Archived(None), w, cx);
        let engine = self.engine.clone();
        cx.spawn_in(w, async move |this, cx| {
            let result = engine.list_archived_sessions().await;
            let _ = this.update_in(cx, |desk, w, cx| {
                if !matches!(desk.project_popup, Some(Popup::Archived(None))) {
                    return;
                }
                match result {
                    Ok(sessions) => desk.project_popup = Some(Popup::Archived(Some(sessions))),
                    Err(err) => {
                        desk.dismiss_project_popup(w, cx);
                        desk.notice = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn archive_blocker(&self, id: &str, cx: &App) -> Option<&'static str> {
        let chat = self.chats.get(id)?;
        if chat.stale {
            return Some("会话已更新，请重新加载后再归档。");
        }
        if self.active.as_deref() == Some(id) && self.settings.is_some() {
            return Some("请先退出插件页，再归档当前会话。");
        }
        chat.close_blocker(cx)
    }

    fn change_archive(&mut self, id: &str, w: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let restore = match &self.project_popup {
            Some(Popup::Archive(target)) if target == id => {
                if let Some(reason) = self.archive_blocker(id, cx) {
                    self.dismiss_project_popup(w, cx);
                    self.notice = Some(reason.into());
                    return;
                }
                None
            }
            Some(Popup::Archived(Some(list))) => {
                let Some(item) = list.iter().find(|item| item.id == id) else {
                    return;
                };
                Some(item.cwd.clone())
            }
            _ => return,
        };
        let engine = self.engine.clone();
        let id = id.to_owned();
        self.loading = true;
        cx.notify();
        cx.spawn_in(w, async move |this, cx| {
            let result = if restore.is_some() {
                engine.restore_session(id.clone()).await
            } else {
                engine.archive_session(id.clone()).await
            };
            let _ = this.update_in(cx, |desk, w, cx| {
                desk.loading = false;
                if let Err(err) = result {
                    if matches!(err, SessionError::Stale)
                        && let Some(chat) = desk.chats.get_mut(&id)
                    {
                        chat.stale = true;
                    }
                    desk.notice = Some(err.to_string());
                } else if let Some(path) = restore {
                    let project = desk.prefs.project_root(&path);
                    desk.collapsed.remove(project);
                    desk.notice = Some(if let Some(chat) = desk.chats.get_mut(&id) {
                        chat.stale = true;
                        "会话已恢复，请重新加载后继续。草稿会保留。".into()
                    } else if desk.prefs.removed_projects.contains(project) {
                        "会话已恢复。请从「已移除」恢复所属项目后查看。".into()
                    } else {
                        "会话已恢复到原项目。".into()
                    });
                } else {
                    desk.forget_saved_chat(&id);
                    desk.notice = Some("已归档会话，可在侧栏「已归档」中恢复。".into());
                }
                desk.dismiss_project_popup(w, cx);
                desk.refresh(cx);
            });
        })
        .detach();
    }

    fn session_card(
        &self,
        title: &'static str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let delete = matches!(self.project_popup, Some(Popup::DeleteSession(_)));
        col()
            .id(if delete {
                "delete-session-dialog"
            } else {
                "archive-dialog"
            })
            .w(px(462.))
            .p_4()
            .gap_3()
            .bg(p.field)
            .border_1()
            .border_color(p.line)
            .rounded(px(17.))
            .shadow_lg()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                row()
                    .gap_2()
                    .child(icon(if delete { "trash" } else { "archive" }, 17.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(
                        button("dismiss-archive", "x", "关闭", p)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)),
                            )
                            .test_support(),
                    ),
            )
    }

    fn session_target(&self, id: &str, p: Palette) -> Div {
        let live = self.chats.get(id);
        let item = self.sessions.iter().find(|s| s.id == id);
        let title = live
            .and_then(|c| c.handle.snapshot().title)
            .or_else(|| item.and_then(|s| s.title.clone()))
            .unwrap_or_else(|| "未命名对话".into());
        let path = live
            .map(|c| c.handle.cwd())
            .or_else(|| item.map(|s| s.cwd.as_path()));
        let mut target = col()
            .rounded_lg()
            .bg(p.rail)
            .p_2()
            .child(div().truncate().child(title));
        if let Some(path) = path {
            target = target.child(
                div()
                    .text_color(p.muted)
                    .text_size(px(12.))
                    .truncate()
                    .child(display_path(path).display().to_string()),
            );
        }
        target
    }

    pub fn delete_session_prompt(
        &self,
        id: &str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let card = self.session_card("删除当前会话？", p, cx)
            .child(self.session_target(id, p))
            .child(div().text_color(p.muted).child(
                "删除后将新建对话。所有入口都将无法继续此会话，也无法从「已归档」恢复。项目文件会保留。",
            ));
        if self.loading {
            return card.child(div().text_color(p.muted).child("正在删除…"));
        }
        let id = id.to_owned();
        card.child(
            row()
                .justify_end()
                .gap_2()
                .child(
                    control("cancel-delete-session", p)
                        .child("取消")
                        .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)))
                        .test_support(),
                )
                .child(
                    primary("confirm-operation", "删除会话", p)
                        .bg(p.bad)
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.confirm_delete_session(&id, w, cx)
                        }))
                        .test_support(),
                ),
        )
    }

    pub fn archive_prompt(&self, id: &str, p: Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        let target = self.session_target(id, p);
        let mut actions = row().justify_end().gap_2();
        if let Some(reason) = self.archive_blocker(id, cx) {
            return self
                .session_card("暂时无法归档", p, cx)
                .child(target)
                .child(div().text_color(p.muted).child(reason))
                .child(
                    actions.child(
                        primary("confirm-operation", "知道了", p)
                            .on_click(
                                cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)),
                            )
                            .test_support(),
                    ),
                );
        }
        let id = id.to_owned();
        if self.loading {
            actions = actions.child(div().text_color(p.muted).child("正在归档…"));
        } else {
            actions = actions
                .child(
                    control("cancel-archive", p)
                        .child("取消")
                        .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)))
                        .test_support(),
                )
                .child(
                    primary("confirm-operation", "归档会话", p)
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.change_archive(&id, w, cx)),
                        )
                        .test_support(),
                );
        }
        self.session_card("归档会话？", p, cx)
            .child(target)
            .child(div().text_color(p.muted).child(
                "桌面、终端和编辑器将隐藏这条对话。历史和项目文件会保留，可从「已归档」恢复。",
            ))
            .child(actions)
    }

    pub fn archived_list(
        &self,
        sessions: Option<&[SessionInfo]>,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let card = self.session_card("已归档的会话", p, cx);
        if self.loading {
            return card.child(div().text_color(p.muted).child("正在恢复…"));
        }
        let Some(sessions) = sessions else {
            return card.child(div().text_color(p.muted).child("正在加载…"));
        };
        if sessions.is_empty() {
            return card.child(div().text_color(p.muted).child("暂无已归档的会话"));
        }
        let mut list = col().id("archive-list").overflow_y_scroll().max_h(px(312.));
        for (i, session) in sessions.iter().enumerate() {
            let id = session.id.clone();
            let title = session.title.as_deref().unwrap_or("未命名对话").to_owned();
            let path = display_path(&session.cwd).display().to_string();
            let detail = format!("{title}\n{path}");
            list = list.child(
                control(("restore-session", i), p)
                    .w_full()
                    .h(px(56.))
                    .child(
                        col().flex_1().child(div().truncate().child(title)).child(
                            div()
                                .text_color(p.muted)
                                .text_size(px(12.))
                                .truncate()
                                .child(path),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.muted)
                            .child(elapsed(&session.updated_at)),
                    )
                    .child(div().flex_shrink_0().text_color(p.accent).child("恢复"))
                    .tooltip(move |w, cx| Tooltip::new(detail.clone()).build(w, cx))
                    .on_click(cx.listener(move |this, _, w, cx| this.change_archive(&id, w, cx)))
                    .test_support(),
            );
        }
        card.child(list)
    }
}
