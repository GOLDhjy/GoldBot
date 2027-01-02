//! 本机桌面权限。首次使用先询问，获得明确选择后才创建会话。
mod store;

use std::{
    io,
    path::{Path, PathBuf},
};

use goldbot_core::{OpenSessionRequest, SessionError, types::AssistMode};
use gpui_kit::*;

use self::store::Policy;
use crate::{Goldesk, navigation::Target, style::*};

const READ_FAILED: &str =
    "无法读取本机权限，已禁用自动完全访问。请检查数据目录中的 goldesk-permissions.json。";
const LOCK_BUSY: &str = "本机权限正在更新，已临时停用自动完全访问，请稍后重试。";
const SAVE_FAILED: &str = "权限未保存。请检查数据目录后重试，重启仍可能使用先前的设置。";
const SAVE_LOCK_BUSY: &str = "本机权限正在更新，本次更改未保存，请稍后重试。";

pub(crate) fn load_policy(base: &Path) -> io::Result<Policy> {
    Policy::load(base)
}

fn read_error(err: &io::Error) -> &'static str {
    if err.kind() == io::ErrorKind::WouldBlock {
        LOCK_BUSY
    } else {
        READ_FAILED
    }
}

fn save_error(err: &io::Error) -> &'static str {
    if err.kind() == io::ErrorKind::WouldBlock {
        SAVE_LOCK_BUSY
    } else {
        SAVE_FAILED
    }
}

pub(crate) enum Prompt {
    Open(PathBuf, Box<Target>),
    Default,
    Session(String),
}

pub(crate) struct Access {
    pub policy: Policy,
    pub prompt: Option<Prompt>,
    pub error: Option<&'static str>,
    // 串行化本窗口内的权限异步写盘，避免连续操作互相抢锁或与打开会话读盘竞争。
    pending_save: Option<async_channel::Receiver<()>>,
    save_seq: u64,
}

impl Access {
    pub fn load(base: &Path) -> Self {
        let mut access = Self {
            policy: Policy::default(),
            prompt: None,
            error: None,
            pending_save: None,
            save_seq: 0,
        };
        match Policy::load(base) {
            Ok(policy) => access.policy = policy,
            Err(err) => access.fail(read_error(&err)),
        }
        access
    }

    pub fn pending_save(&self) -> Option<async_channel::Receiver<()>> {
        self.pending_save.clone()
    }

    pub fn saving(&self) -> bool {
        self.pending_save.is_some()
    }

    fn fail(&mut self, error: &'static str) {
        self.policy = Policy::default();
        self.policy.set_default(AssistMode::Off);
        self.error = Some(error);
    }

    /// 接收后台线程读取的权限结果并构造会话打开请求。每次均允许从先前错误恢复。
    pub fn request_with(
        &mut self,
        loaded: io::Result<Policy>,
        cwd: &Path,
        id: Option<&str>,
        dirs: &[PathBuf],
    ) -> OpenSessionRequest {
        match loaded {
            Ok(policy) => {
                self.policy = policy;
                self.error = None;
            }
            Err(err) => self.fail(read_error(&err)),
        }
        self.policy.request(cwd, id, dirs)
    }
}

impl Goldesk {
    fn queue_permission_save(
        &mut self,
        edit: impl FnOnce(&mut Policy) + Send + 'static,
        cx: &mut Context<Self>,
    ) -> (u64, Task<io::Result<Policy>>) {
        let (tx, rx) = async_channel::bounded::<()>(1);
        let prev = self.permissions.pending_save.replace(rx);
        self.permissions.save_seq += 1;
        let seq = self.permissions.save_seq;
        let base = self.engine.data_dir().to_owned();
        let task = cx.background_spawn(async move {
            let _done = tx;
            if let Some(prev) = prev {
                let _ = prev.recv().await;
            }
            Policy::update(&base, edit)
        });
        (seq, task)
    }

    fn apply_permission_save(
        &mut self,
        seq: u64,
        saved: io::Result<Policy>,
        cx: &mut Context<Self>,
    ) {
        match saved {
            Ok(policy) => {
                self.permissions.policy = policy;
                self.permissions.error = None;
            }
            Err(err) => {
                let message = save_error(&err);
                self.permissions.fail(message);
                self.ui.notice = Some(message.into());
            }
        }
        if self.permissions.save_seq == seq {
            self.permissions.pending_save = None;
        }
        cx.notify();
    }

    pub(crate) fn save_permissions(
        &mut self,
        edit: impl FnOnce(&mut Policy) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let (seq, task) = self.queue_permission_save(edit, cx);
        cx.spawn(async move |this, cx| {
            let saved = task.await;
            let _ = this.update(cx, |desk, cx| {
                desk.apply_permission_save(seq, saved, cx);
            });
        })
        .detach();
    }

    pub(crate) fn default_mode(&mut self, mode: AssistMode, cx: &mut Context<Self>) {
        if mode == AssistMode::Yolo && !self.permissions.policy.confirmed() {
            self.permissions.prompt = Some(Prompt::Default);
            cx.notify();
        } else {
            self.save_permissions(move |p| p.set_default(mode), cx);
        }
    }

    pub(crate) fn toggle_mode_memory(&mut self, cx: &mut Context<Self>) {
        self.save_permissions(|p| p.set_remember(!p.remember), cx);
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
                self.workspace.loading = true;
                let (seq, task) = self.queue_permission_save(move |p| p.set_default(mode), cx);
                cx.spawn_in(w, async move |this, cx| {
                    let saved = task.await;
                    let _ = this.update_in(cx, |desk, w, cx| {
                        desk.apply_permission_save(seq, saved, cx);
                        desk.workspace.loading = false;
                        desk.load_chat(path, *target, w, cx);
                    });
                })
                .detach();
            }
            Prompt::Default => {
                if yes || self.permissions.policy.pending() {
                    self.save_permissions(move |p| p.set_default(mode), cx);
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
        let prev = self.permissions.pending_save();
        self.chats.get_mut(&id).unwrap().changing = true;
        cx.spawn(async move |this, cx| {
            let current = id.clone();
            let saved = cx
                .background_spawn(async move {
                    if let Some(prev) = prev {
                        let _ = prev.recv().await;
                    }
                    Policy::stage(&base, |p| {
                        p.select(&target.cwd, &current, &dirs, mode, confirm);
                        // 恢复未发送草稿时，首轮提交前仍沿用旧草稿标识。
                        if target.fresh && target.id != current {
                            p.select(&target.cwd, &target.id, &dirs, mode, confirm);
                        }
                    })
                })
                .await;
            let result = match &saved {
                Err(err) if mode == AssistMode::Yolo => {
                    Err(SessionError::Operation(save_error(err).into()))
                }
                _ => handle.set_mode(mode).await.map(|_| ()),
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
                    Err(err) => {
                        let message = save_error(&err);
                        desk.permissions.fail(message);
                        desk.ui.notice = Some(message.into());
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

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use goldbot_core::types::AssistMode::{Off, Plan, Yolo};

    use super::{Access, LOCK_BUSY, Policy, READ_FAILED};

    #[test]
    fn transient_would_block_recovers_on_subsequent_load() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cwd = base.join("project");
        Policy::update(&base, |p| {
            p.set_default(Yolo);
            p.select(&cwd, "session-1", &[], Yolo, false);
        })
        .unwrap();

        let mut access = Access::load(&base);
        assert!(access.error.is_none());
        assert_eq!(access.policy.default, Yolo);

        // 模拟另一窗口短暂持有本机权限锁导致的 WouldBlock。
        let staged = Policy::stage(&base, |p| p.set_default(Plan)).unwrap();
        let locked = Policy::load(&base);
        assert_eq!(
            locked.as_ref().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let req = access.request_with(locked, &cwd, Some("session-1"), &[]);
        assert_eq!(access.error, Some(LOCK_BUSY));
        assert_eq!(access.policy.default, Off);
        assert!(req.policy.reset_yolo_on_open);

        // 锁释放后再次打开会话应立即恢复正常读取并清空错误，不再永久短路。
        staged.rollback().unwrap();
        let req = access.request_with(Policy::load(&base), &cwd, Some("session-1"), &[]);
        assert!(access.error.is_none());
        assert_eq!(access.policy.default, Yolo);
        assert!(!req.policy.reset_yolo_on_open);

        // 损坏文件应返回与瞬态锁忙不同的错误提示，修复后同样可恢复。
        fs::write(base.join("goldesk-permissions.json"), "{broken").unwrap();
        let req = access.request_with(Policy::load(&base), &cwd, Some("session-1"), &[]);
        assert_eq!(access.error, Some(READ_FAILED));
        assert!(req.policy.reset_yolo_on_open);

        fs::remove_file(base.join("goldesk-permissions.json")).unwrap();
        Policy::update(&base, |p| p.set_default(Yolo)).unwrap();
        let req = access.request_with(Policy::load(&base), &cwd, Some("session-1"), &[]);
        assert!(access.error.is_none());
        assert!(!req.policy.reset_yolo_on_open);

        fs::remove_dir_all(base).unwrap();
    }
}
