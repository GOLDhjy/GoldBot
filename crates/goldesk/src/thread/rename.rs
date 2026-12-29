//! 标题编辑器只在弹窗打开期间存在，始终绑定打开弹窗时的会话。
use goldbot_core::SessionError;
use gpui_kit::{
    component::input::{Input, InputEvent, InputState},
    *,
};

use crate::{Goldesk, projects::Popup, style::*};

pub(crate) struct Rename {
    id: String,
    original: Option<String>,
    input: Entity<InputState>,
    error: Option<String>,
}

impl Goldesk {
    pub(super) fn rename_action(
        id: &str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = id.to_owned();
        control("rename", p)
            .child(icon("pencil", 15.))
            .child("重命名")
            .on_click(cx.listener(move |this, _, w, cx| this.prompt_rename(&id, w, cx)))
            .test_support()
    }

    fn rename_target(&self, id: &str) -> Result<Option<String>, &'static str> {
        if let Some(chat) = self.chats.get(id) {
            if chat.stale {
                return Err("会话已更新，请重新加载后再重命名。");
            }
            if chat.busy() {
                return Err("请等待这条对话的任务结束后再重命名。");
            }
            return Ok(chat.handle.snapshot().title);
        }
        self.workspace
            .sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.title.clone())
            .ok_or("会话已移除，请刷新会话列表。")
    }

    fn prompt_rename(&mut self, id: &str, w: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let original = match self.rename_target(id) {
            Ok(title) => title,
            Err(reason) => {
                self.dismiss_project_popup(w, cx);
                self.ui.notice = Some(reason.into());
                return;
            }
        };
        let input = cx.new(|cx| InputState::new(w, cx).placeholder("输入新的会话标题"));
        input.update(cx, |s, cx| {
            s.set_value(original.clone().unwrap_or_default(), w, cx)
        });
        cx.subscribe_in(&input, w, |desk, input, event: &InputEvent, w, cx| {
            let Some(Popup::Rename(form)) = &mut desk.ui.project_popup else {
                return;
            };
            if &form.input != input {
                return;
            }
            match event {
                InputEvent::PressEnter { .. } => desk.save_title(w, cx),
                InputEvent::Change if form.error.take().is_some() => cx.notify(),
                _ => {}
            }
        })
        .detach();
        self.show_project_popup(
            Popup::Rename(Rename {
                id: id.to_owned(),
                original,
                input: input.clone(),
                error: None,
            }),
            w,
            cx,
        );
        input.update(cx, |s, cx| {
            s.focus(w, cx);
            s.select_all(w, cx);
        });
    }

    fn save_title(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let Some(Popup::Rename(form)) = &mut self.ui.project_popup else {
            return;
        };
        let title = form.input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            form.error = Some("会话标题不能为空。".into());
            cx.notify();
            return;
        }
        if form.original.as_ref() == Some(&title) {
            self.dismiss_project_popup(w, cx);
            return;
        }
        let id = form.id.clone();
        let original = form.original.clone();
        if let Err(reason) = self.rename_target(&id) {
            self.dismiss_project_popup(w, cx);
            self.ui.notice = Some(reason.into());
            return;
        }
        self.workspace.loading = true;
        cx.notify();
        let engine = self.engine.clone();
        cx.spawn_in(w, async move |this, cx| {
            let result = engine
                .rename_session_if_unchanged(id.clone(), original, title)
                .await;
            let _ = this.update_in(cx, |desk, w, cx| {
                desk.workspace.loading = false;
                match result {
                    // 打开的会话会发出 TitleChanged，未打开的历史需要主动同步侧栏。
                    Ok(_) if desk.chats.contains_key(&id) => {}
                    Ok(_) => desk.refresh(cx),
                    Err(err @ (SessionError::Stale | SessionError::NotFound)) => {
                        desk.ui.notice = Some(err.to_string());
                        if let Some(chat) = desk.chats.get_mut(&id) {
                            chat.report(err);
                        }
                        desk.refresh(cx);
                    }
                    Err(err) => {
                        if let Some(Popup::Rename(form)) = &mut desk.ui.project_popup {
                            form.error = Some(err.to_string());
                            form.input.update(cx, |s, cx| s.focus(w, cx));
                        }
                        cx.notify();
                        return;
                    }
                }
                desk.dismiss_project_popup(w, cx);
            });
        })
        .detach();
    }

    pub(crate) fn rename_prompt(
        &self,
        form: &Rename,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut card = self
            .session_card("重命名对话", p, cx)
            .child(Input::new(&form.input).disabled(self.workspace.loading));
        if let Some(error) = &form.error {
            card = card.child(div().text_color(p.bad).child(error.clone()));
        }
        if self.workspace.loading {
            return card.child(div().text_color(p.muted).child("正在保存…"));
        }
        card.child(
            row()
                .justify_end()
                .gap_2()
                .child(
                    control("cancel-rename", p)
                        .child("取消")
                        .on_click(cx.listener(|this, _, w, cx| this.dismiss_project_popup(w, cx)))
                        .test_support(),
                )
                .child(
                    primary("save-title", "保存", p)
                        .on_click(cx.listener(|this, _, w, cx| this.save_title(w, cx)))
                        .test_support(),
                ),
        )
    }
}
