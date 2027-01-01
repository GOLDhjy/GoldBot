//! 本机桌面权限。首次使用先询问，获得明确选择后才创建会话。
mod store;

use std::path::{Path, PathBuf};

use goldbot_core::{OpenSessionRequest, SessionError, types::AssistMode};
use gpui_kit::*;

use self::store::Policy;
use crate::{Goldesk, navigation::Target, style::*};

const READ_FAILED: &str =
    "无法读取本机权限，已禁用自动完全访问。请检查数据目录中的 goldesk-permissions.json。";
const SAVE_FAILED: &str = "权限未保存。请检查数据目录后重试，重启仍可能使用先前的设置。";

pub(crate) enum Prompt {
    Open(PathBuf, Box<Target>),
    Default,
    Session(String),
}

pub(crate) struct Access {
    pub policy: Policy,
    pub prompt: Option<Prompt>,
    pub error: Option<&'static str>,
}

impl Access {
    pub fn load(base: &Path) -> Self {
        let mut access = Self {
            policy: Policy::default(),
            prompt: None,
            error: None,
        };
        match Policy::load(base) {
            Ok(policy) => access.policy = policy,
            Err(_) => access.fail(READ_FAILED),
        }
        access
    }

    fn fail(&mut self, error: &'static str) {
        self.policy = Policy::default();
        self.policy.set_default(AssistMode::Off);
        self.error = Some(error);
    }

    pub fn request(
        &mut self,
        base: &Path,
        cwd: &Path,
        id: Option<&str>,
        dirs: &[PathBuf],
    ) -> OpenSessionRequest {
        if self.error.is_none() {
            match Policy::load(base) {
                Ok(policy) => self.policy = policy,
                Err(_) => self.fail(READ_FAILED),
            }
        }
        self.policy.request(cwd, id, dirs)
    }
}

impl Goldesk {
    pub(crate) fn save_permissions(
        &mut self,
        edit: impl FnOnce(&mut Policy),
        cx: &mut Context<Self>,
    ) {
        match Policy::update(self.engine.data_dir(), edit) {
            Ok(policy) => {
                self.permissions.policy = policy;
                self.permissions.error = None;
            }
            Err(_) => {
                self.permissions.fail(SAVE_FAILED);
                self.ui.notice = Some(SAVE_FAILED.into());
            }
        }
        cx.notify();
    }

    pub(crate) fn default_mode(&mut self, mode: AssistMode, cx: &mut Context<Self>) {
        if mode == AssistMode::Yolo && !self.permissions.policy.confirmed() {
            self.permissions.prompt = Some(Prompt::Default);
            cx.notify();
        } else {
            self.save_permissions(|p| p.set_default(mode), cx);
        }
    }

    pub(crate) fn toggle_mode_memory(&mut self, cx: &mut Context<Self>) {
        let next = !self.permissions.policy.remember;
        self.save_permissions(|p| p.set_remember(next), cx);
    }

    pub(crate) fn answer_permission(&mut self, yes: bool, w: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.permissions.prompt.take() else {
            return;
        };
        let mode = if yes {
            AssistMode::Yolo
        } else {
            AssistMode::Off
        };
        match prompt {
            Prompt::Open(path, target) => {
                self.save_permissions(|p| p.set_default(mode), cx);
                self.load_chat(path, *target, w, cx);
            }
            Prompt::Default => {
                if yes || self.permissions.policy.pending() {
                    self.save_permissions(|p| p.set_default(mode), cx);
                }
            }
            Prompt::Session(id) => {
                if yes && self.active.as_ref() == Some(&id) {
                    self.apply_mode(mode, true, cx);
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn permission_prompt(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let session = matches!(self.permissions.prompt, Some(Prompt::Session(_)));
        let (title, detail, cancel, accept) = if session {
            (
                "记住此会话的完全访问？",
                "重开此会话时仍可完全访问。之后手动选中的完全访问也会被记住。可在通用设置关闭会话记忆。",
                "取消",
                "确认并记住",
            )
        } else {
            (
                "将完全访问设为本机默认权限？",
                "新对话和没有单独选择权限的旧对话将使用完全访问，包括重启和更新后。计划模式和已明确收紧的权限会保留。可在通用设置更改。",
                "保留需要审批",
                "确认默认完全访问",
            )
        };
        let heading = row()
            .gap_2()
            .text_color(p.warn)
            .child(icon("shield-alert", 20.))
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            );
        let actions = row()
            .flex_wrap()
            .justify_end()
            .gap_2()
            .child(
                control("decline-full", p)
                    .child(cancel)
                    .on_click(cx.listener(|desk, _, w, cx| desk.answer_permission(false, w, cx)))
                    .test_support(),
            )
            .child(
                primary("confirm-full", accept, p)
                    .on_click(cx.listener(|desk, _, w, cx| desk.answer_permission(true, w, cx)))
                    .test_support(),
            );
        let risk = "Goldesk 可使用当前系统账户直接读写项目内外的文件、执行命令，通常无需逐次批准。仅在信任相关项目和任务时启用。";
        let card = col()
            .w_full()
            .max_w(px(520.))
            .p_5()
            .gap_4()
            .rounded_xl()
            .border_1()
            .border_color(p.line)
            .child(heading)
            .child(risk)
            .child(div().text_color(p.muted).child(detail))
            .child(actions);
        col()
            .flex_1()
            .items_center()
            .justify_center()
            .p_5()
            .child(card)
    }

    pub(crate) fn choose_mode(&mut self, mode: AssistMode, cx: &mut Context<Self>) {
        self.ui.menu = None;
        if mode == AssistMode::Yolo
            && self.permissions.policy.remember
            && !self.permissions.policy.confirmed()
        {
            if let Some(id) = self.active.clone() {
                self.permissions.prompt = Some(Prompt::Session(id));
                cx.notify();
            }
        } else {
            self.apply_mode(mode, false, cx);
        }
    }

    fn apply_mode(&mut self, mode: AssistMode, confirm: bool, cx: &mut Context<Self>) {
        let Some(chat) = self.chat() else { return };
        if self.workspace.loading || chat.changing || chat.stale || chat.history.submitting {
            return;
        }
        let target = chat.target();
        let handle = chat.handle.clone();
        let id = handle.id().to_owned();
        let dirs = handle.snapshot().additional_directories;
        let base = self.engine.data_dir().to_owned();
        self.chats.get_mut(&id).unwrap().changing = true;
        cx.spawn(async move |this, cx| {
            let current = id.clone();
            let saved = cx
                .background_spawn(async move {
                    Policy::stage(&base, |p| {
                        p.select(&target.cwd, &current, &dirs, mode, confirm);
                        // 恢复未发送草稿时，首轮提交前仍沿用旧草稿标识。
                        if target.fresh && target.id != current {
                            p.select(&target.cwd, &target.id, &dirs, mode, confirm);
                        }
                    })
                })
                .await;
            let result = if mode == AssistMode::Yolo && saved.is_err() {
                Err(SessionError::Operation(SAVE_FAILED.into()))
            } else {
                handle.set_mode(mode).await.map(|_| ())
            };
            let saved = match saved {
                Ok(change) if result.is_err() && mode == AssistMode::Yolo => {
                    cx.background_spawn(async move { change.rollback() }).await
                }
                other => other.map(|change| change.next),
            };
            let _ = this.update(cx, |desk, cx| {
                match saved {
                    Ok(p) => {
                        desk.permissions.policy = p;
                        desk.permissions.error = None;
                    }
                    Err(_) => {
                        desk.permissions.fail(SAVE_FAILED);
                        desk.ui.notice = Some(SAVE_FAILED.into());
                    }
                }
                if let Some(chat) = desk.chats.get_mut(&id) {
                    chat.changing = false;
                    if let Err(e) = result {
                        chat.report(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
