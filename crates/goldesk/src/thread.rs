//! 会话操作只交给所属句柄。撤销范围由核心提供和复核，与 Git 工作树视图分开。
use goldbot_core::{SessionError, SessionHandle};
use gpui_kit::{component::input::Input, prelude::FluentBuilder, *};

use crate::{Goldesk, composer::Menu, style::*, timeline::Timeline};

impl Goldesk {
    pub fn toggle_pin(&mut self, id: &str, cx: &mut Context<Self>) {
        self.workspace.toggle_pin(id);
        self.ui.menu = None;
        self.refresh(cx);
        cx.notify();
    }

    pub fn rename_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        let title = chat.rename.read(cx).value().trim().to_owned();
        if title.is_empty() {
            return;
        }
        self.request(cx, move |h| async move {
            h.set_title(title).await?;
            Ok(None)
        });
    }

    pub(crate) fn preview_undo(&mut self, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let origin = self.ui.menu;
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        if chat.busy() || chat.stale {
            return;
        }
        chat.changing = true;
        let handle = chat.handle.clone();
        let id = handle.id().to_owned();
        cx.spawn(async move |this, cx| {
            let result = handle.undo_preview().await;
            let _ = this.update(cx, |desk, cx| {
                let Some(chat) = desk.chats.get_mut(&id) else {
                    return;
                };
                chat.changing = false;
                if desk.active.as_ref() != Some(&id) || desk.ui.menu != origin {
                    return;
                }
                desk.ui.menu = None;
                match result {
                    Ok(files) if files.is_empty() => {
                        chat.history.notice = Some("本窗口没有可撤销的原生文件编辑。".into())
                    }
                    Ok(files) => {
                        chat.undo_files = files;
                        desk.ui.menu = Some(Menu::Undo);
                    }
                    Err(e) => chat.report(e),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn edit_context(&mut self, menu: Menu, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading || self.ui.menu != Some(menu) {
            return;
        }
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        if chat.busy() || chat.stale {
            return;
        }
        chat.changing = true;
        let handle = chat.handle.clone();
        let id = handle.id().to_owned();
        let preview = std::mem::take(&mut chat.undo_files);
        self.ui.menu = None;
        cx.spawn_in(window, async move |this, cx| {
            let result = match menu {
                Menu::Clear => handle.clear_context().await,
                Menu::Undo => undo(&handle, preview).await,
                _ => unreachable!(),
            };
            // 独立撤销发生冲突时也可能已提交失败记录，始终从核心刷新可见历史。
            let history = match handle.history().await {
                Ok(turns) => Ok(cx
                    .background_spawn(async move { Timeline::replay(turns) })
                    .await),
                Err(e) => Err(e),
            };
            let _ = this.update_in(cx, |desk, w, cx| {
                if let Some(chat) = desk.chats.get_mut(&id) {
                    match history {
                        Ok(mut latest) => {
                            latest.consent = chat.history.consent.take();
                            chat.history = latest;
                            chat.find = None;
                            chat.activity.reset();
                            chat.scroll.reset(chat.history.rows.len() + 1);
                            chat.scroll.set_follow_mode(FollowMode::Tail);
                        }
                        Err(err) => chat.report(err),
                    }
                    if let Err(err) = result {
                        chat.report(err);
                    }
                    chat.changing = false;
                }
                desk.sync_question(&id, w, cx);
                desk.sync_followup_placeholder(&id, w, cx);
                desk.refresh(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn thread_panel(&self, menu: Menu, p: Palette, cx: &mut Context<Self>) -> Div {
        let Some(chat) = self.chat() else {
            return div();
        };
        let committed = !chat.history.lines.is_empty();
        let mut panel = col()
            .max_w(px(510.))
            .w_full()
            .bg(p.field)
            .p_2()
            .border_1()
            .border_color(p.line)
            .shadow_sm()
            .gap_2()
            .rounded_xl()
            .text_size(px(13.));
        let close =
            button("dismiss-thread", "x", "关闭", p).on_click(cx.listener(|this, _, _, cx| {
                this.ui.menu = None;
                cx.notify()
            }));
        if menu == Menu::Thread {
            let mut actions = col().gap(px(1.));
            if committed {
                let id = chat.handle.id().to_owned();
                let pinned = self.workspace.prefs.pinned.contains(&id);
                actions = actions.child(
                    control("pin-thread", p)
                        .child(icon(if pinned { "pin-off" } else { "pin" }, 14.))
                        .child(if pinned { "取消置顶" } else { "置顶" })
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_pin(&id, cx)))
                        .test_support(),
                );
                actions = actions.child(
                    control("copy-resume", p)
                        .child(icon("copy", 15.))
                        .child("复制续聊命令")
                        .on_click(cx.listener(|this, _, _, cx| this.copy_resume(cx))),
                );
                if !chat.busy() {
                    actions = actions.child(
                        control("reload-history", p)
                            .child(icon("refresh-cw", 15.))
                            .child("重新加载")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Reload, cx)),
                            )
                            .test_support(),
                    );
                    if !chat.stale {
                        let id = chat.handle.id().to_owned();
                        actions = actions.child(
                            control("archive-thread", p)
                                .child(icon("archive", 14.))
                                .child("归档")
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.prompt_archive(&id, w, cx)
                                }))
                                .test_support(),
                        );
                        actions = actions
                            .child(
                                control("rename", p)
                                    .child(icon("pencil", 15.))
                                    .child("重命名")
                                    .on_click(cx.listener(|this, _, w, cx| {
                                        if let Some(chat) = this.chat() {
                                            let title =
                                                chat.handle.snapshot().title.unwrap_or_default();
                                            chat.rename.update(cx, |s, cx| {
                                                s.set_value(title, w, cx);
                                                s.focus(w, cx);
                                            });
                                            this.toggle_menu(Menu::Rename, cx);
                                        }
                                    })),
                            )
                            .child(
                                control("preview-undo", p)
                                    .child(icon("undo-2", 15.))
                                    .child("撤销本轮编辑")
                                    .on_click(cx.listener(|this, _, _, cx| this.preview_undo(cx)))
                                    .test_support(),
                            )
                            .child(
                                control("clear-context", p)
                                    .child(icon("eraser", 15.))
                                    .child("清空上下文")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_menu(Menu::Clear, cx)
                                    }))
                                    .test_support(),
                            );
                    }
                }
            }
            actions = actions.child(
                control("close-thread", p)
                    .child(icon("x", 15.))
                    .child("关闭会话")
                    .on_click(cx.listener(|this, _, w, cx| this.close_chat(w, cx)))
                    .test_support(),
            );
            return actions
                .p(px(5.))
                .bg(p.field)
                .border_1()
                .border_color(p.line)
                .rounded(px(13.))
                .shadow_md()
                .text_color(p.text)
                .text_size(px(13.));
        }
        if menu == Menu::Rename {
            return panel.child(
                row()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&chat.rename)))
                    .child(
                        primary("save-title", "保存", p)
                            .on_click(cx.listener(|this, _, _, cx| this.rename_chat(cx))),
                    )
                    .child(close),
            );
        }
        let (label, description) = match menu {
            Menu::Clear => (
                "清空上下文",
                "保留历史和本次授权。下一轮从空上下文开始，当前撤销记录将失效。",
            ),
            Menu::Undo => (
                "确认撤销",
                "仅撤销本次打开后最近一轮的原生文件编辑。Shell、Git 和外部编辑不在范围内。",
            ),
            Menu::Reload => (
                "重新加载",
                "读取最近提交的版本，保留输入和附件，重新建立会话授权。当前撤销记录将失效。",
            ),
            _ => return div(),
        };
        panel = panel.child(
            row()
                .items_start()
                .gap_2()
                .pl_2()
                .child(div().flex_1().child(description))
                .child(close),
        );
        if menu == Menu::Undo {
            let mut files = col()
                .id("affected")
                .overflow_y_scroll()
                .max_h(px(108.))
                .bg(p.rail)
                .rounded_md()
                .p_2();
            for (path, new) in &chat.undo_files {
                let name = path.strip_prefix(chat.handle.cwd()).unwrap_or(path);
                files = files.child(div().child(format!(
                    "{}  {}",
                    if *new { "删除" } else { "还原" },
                    name.display()
                )));
            }
            panel = panel.child(files);
        }
        panel.child(
            row()
                .justify_end()
                .gap_2()
                .child(
                    control("cancel-operation", p)
                        .child("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ui.menu = None;
                            cx.notify();
                        })),
                )
                .child(
                    primary("confirm-operation", label, p)
                        .when(menu != Menu::Reload, |el| el.bg(p.bad).text_color(p.bg))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if menu == Menu::Reload {
                                this.reload_chat(w, cx)
                            } else {
                                this.edit_context(menu, w, cx)
                            }
                        }))
                        .test_support(),
                ),
        )
    }

    pub fn copy_resume(&mut self, cx: &mut Context<Self>) {
        if let Some(chat) = self.chat()
            && !chat.history.lines.is_empty()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(format!(
                "goldbot --session {}",
                chat.handle.id()
            )));
            self.ui.notice = Some("续聊命令已复制，请在相同工作区执行".into());
        } else {
            self.ui.notice = Some("首次提交后即可从终端续聊。".into());
        }
        self.ui.menu = None;
        cx.notify();
    }
}

async fn undo(
    h: &SessionHandle,
    preview: Vec<(std::path::PathBuf, bool)>,
) -> Result<(), SessionError> {
    if preview.is_empty() || h.undo_preview().await? != preview {
        return Err(SessionError::Invalid("撤销范围已变化，请重新预览"));
    }
    h.undo().await.map(|_| ())
}
