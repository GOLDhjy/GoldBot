//! 标题编辑器只在弹窗打开期间存在，始终绑定打开弹窗时的会话。
use goldbot_core::SessionError;
use gpui_kit::{
    component::input::{Input, InputEvent, InputState},
    *,
};

use crate::{
    Goldesk,
    overlay::{self, Overlay, ThreadOverlay},
    style::*,
};

pub(crate) struct Rename {
    id: String,
    original: Option<String>,
    input: Entity<InputState>,
    error: Option<String>,
}

pub(super) fn action(id: &str, p: Palette, cx: &mut Context<Goldesk>) -> impl IntoElement + use<> {
    let id = id.to_owned();
    control("rename", p)
        .child(icon("pencil", 15.))
        .child("重命名")
        .on_click(cx.listener(move |this, _, w, cx| open(this, &id, w, cx)))
        .test_support()
}

fn target_title(desk: &Goldesk, id: &str) -> Result<Option<String>, &'static str> {
    if let Some(chat) = desk.chats.get(id) {
        if chat.stale {
            return Err("会话已更新，请重新加载后再重命名。");
        }
        if chat.busy() {
            return Err("请等待这条对话的任务结束后再重命名。");
        }
        return Ok(chat.handle.snapshot().title);
    }
    desk.workspace
        .sessions
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.title.clone())
        .ok_or("会话已移除，请刷新会话列表。")
}

fn open(desk: &mut Goldesk, id: &str, w: &mut Window, cx: &mut Context<Goldesk>) {
    if desk.workspace.loading {
        return;
    }
    let original = match target_title(desk, id) {
        Ok(title) => title,
        Err(reason) => {
            overlay::dismiss(desk, w, cx);
            desk.ui.notice = Some(reason.into());
            return;
        }
    };
    let input = cx.new(|cx| InputState::new(w, cx).placeholder("输入新的会话标题"));
    input.update(cx, |s, cx| {
        s.set_value(original.clone().unwrap_or_default(), w, cx)
    });
    cx.subscribe_in(&input, w, |desk, input, event: &InputEvent, w, cx| {
        let Some(form) = desk.ui.overlay.as_mut().and_then(Overlay::rename_mut) else {
            return;
        };
        if &form.input != input {
            return;
        }
        match event {
            InputEvent::PressEnter { .. } => save(desk, w, cx),
            InputEvent::Change if form.error.take().is_some() => cx.notify(),
            _ => {}
        }
    })
    .detach();
    overlay::show(
        desk,
        Overlay::Thread(ThreadOverlay::Rename(Rename {
            id: id.to_owned(),
            original,
            input: input.clone(),
            error: None,
        })),
        w,
        cx,
    );
    input.update(cx, |s, cx| {
        s.focus(w, cx);
        s.select_all(w, cx);
    });
}

fn save(desk: &mut Goldesk, w: &mut Window, cx: &mut Context<Goldesk>) {
    if desk.workspace.loading {
        return;
    }
    let Some(form) = desk.ui.overlay.as_mut().and_then(Overlay::rename_mut) else {
        return;
    };
    let title = form.input.read(cx).value().trim().to_owned();
    if title.is_empty() {
        form.error = Some("会话标题不能为空。".into());
        cx.notify();
        return;
    }
    if form.original.as_ref() == Some(&title) {
        overlay::dismiss(desk, w, cx);
        return;
    }
    let id = form.id.clone();
    let original = form.original.clone();
    if let Err(reason) = target_title(desk, &id) {
        overlay::dismiss(desk, w, cx);
        desk.ui.notice = Some(reason.into());
        return;
    }
    desk.workspace.loading = true;
    cx.notify();
    let engine = desk.engine.clone();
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
                    if let Some(form) = desk.ui.overlay.as_mut().and_then(Overlay::rename_mut) {
                        form.error = Some(err.to_string());
                        form.input.update(cx, |s, cx| s.focus(w, cx));
                    }
                    cx.notify();
                    return;
                }
            }
            overlay::dismiss(desk, w, cx);
        });
    })
    .detach();
}

pub(crate) fn render_dialog(
    desk: &Goldesk,
    form: &Rename,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Stateful<Div> {
    let mut card = overlay::dialog_card("rename-dialog", "pencil", "重命名对话", p, cx)
        .child(Input::new(&form.input).disabled(desk.workspace.loading));
    if let Some(error) = &form.error {
        card = card.child(div().text_color(p.bad).child(error.clone()));
    }
    if desk.workspace.loading {
        return card.child(div().text_color(p.muted).child("正在保存…"));
    }
    card.child(
        row()
            .justify_end()
            .gap_2()
            .child(
                control("cancel-rename", p)
                    .child("取消")
                    .on_click(cx.listener(|this, _, w, cx| overlay::dismiss(this, w, cx)))
                    .test_support(),
            )
            .child(
                primary("save-title", "保存", p)
                    .on_click(cx.listener(|this, _, w, cx| save(this, w, cx)))
                    .test_support(),
            ),
    )
}
