//! Windows x86_64 桌面更新界面状态与重启交接。无 UI 更新引擎由 `goldbot-updater` 提供。
use std::{error::Error, ffi::OsString, thread};

pub use goldbot_updater::release::{Progress, Release};
use goldbot_updater::{install, release};
use gpui_kit::{component::tooltip::Tooltip, *};

use crate::{Goldesk, Launch, composer::Menu, settings::Settings, style::*};

const USER_AGENT: &str = concat!("Goldesk/", env!("CARGO_PKG_VERSION"));

pub type StartupOutcome = Option<(Vec<OsString>, Option<bool>)>;

pub fn startup(mut args: Vec<OsString>) -> Result<StartupOutcome, Box<dyn Error>> {
    if let [flag, pid] = args.as_slice()
        && flag == "--apply-update"
    {
        install::apply_gui_update(pid.to_string_lossy().parse()?)?;
        return Ok(None);
    }
    let mut restarted = None;
    if args.len() >= 2 && args[args.len() - 2] == "--update-result" {
        let result = args.pop().unwrap();
        args.pop();
        restarted = result.to_str().and_then(install::handle_restart_result);
    }
    Ok(Some((args, restarted)))
}

pub enum Status {
    Idle,
    Checking,
    Current,
    RolledBack,
    Failed(String),
    Available(Release, Option<String>),
    Installing(Release, Progress),
    Restarting,
}

impl Status {
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Installing(..) | Self::Restarting
        )
    }

    pub fn description(&self) -> String {
        match self {
            Self::Idle => "可随时手动检查更新。".into(),
            Self::Checking => "正在检查更新…".into(),
            Self::Current => "已是最新版本。".into(),
            Self::RolledBack => "更新未完成，请检查目录权限并关闭其他 GoldBot 和 Goldesk 进程，再到「设置 → 通用」重试。".into(),
            Self::Failed(error) | Self::Available(_, Some(error)) => error.clone(),
            Self::Available(release, None) => {
                format!("发现 {}，点击左下角下载按钮即可重启更新。", release.tag)
            }
            Self::Installing(_, Progress::Downloading(n)) => format!("正在下载更新 {n}%"),
            Self::Installing(_, Progress::Verifying) => "正在验证更新…".into(),
            Self::Restarting => "正在重启…".into(),
        }
    }
}

impl Goldesk {
    pub fn start_updates(mut self, restarted: Option<bool>, cx: &mut Context<Self>) -> Self {
        if restarted == Some(false) {
            self.update = Status::RolledBack;
        } else if restarted.is_none() && !self.workspace.prefs.disable_update_checks {
            self.check_update(cx);
        }
        self
    }

    pub fn check_update(&mut self, cx: &mut Context<Self>) {
        if self.update.busy() {
            return;
        }
        self.update = Status::Checking;
        let (tx, rx) = async_channel::bounded(1);
        thread::spawn(move || {
            let result = install::install_directory().and_then(|_| {
                release::check_windows_release(env!("CARGO_PKG_VERSION"), USER_AGENT)
            });
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            let result = rx.recv().await;
            let _ = this.update(cx, |desk, cx| {
                desk.update = match result {
                    Ok(Ok(Some(release))) => Status::Available(release, None),
                    Ok(Ok(None)) => Status::Current,
                    Ok(Err(error)) => Status::Failed(error.to_string()),
                    Err(_) => Status::Failed("检查中断，请重试".into()),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn update_button(&self, p: Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mut button = hit("download-update")
            .h(px(32.))
            .px(px(7.))
            .gap_1()
            .justify_center()
            .text_size(px(12.))
            .text_color(p.accent);
        let label = match &self.update {
            Status::Available(release, error) => {
                let label = format!("下载 {}，完成后将自动重启更新", release.tag);
                button = button
                    .role(Role::Button)
                    .bg(p.accent.opacity(0.09))
                    .hover(move |el| el.bg(p.accent.opacity(0.18)))
                    .child(icon("download", 17.))
                    .on_click(cx.listener(|desk, _, _, cx| desk.install_update(cx)));
                if let Some(error) = error {
                    button = button.text_color(p.warn);
                    format!("{error} {label}")
                } else {
                    label
                }
            }
            Status::Installing(_, progress) => {
                button = button.cursor_default().child(match progress {
                    Progress::Downloading(n) => format!("{n}%"),
                    Progress::Verifying => "验证中".into(),
                });
                self.update.description()
            }
            _ => return None,
        };
        Some(
            button
                .aria_label(label.clone())
                .tooltip(move |w, cx| Tooltip::new(label.clone()).build(w, cx))
                .test_support()
                .into_any_element(),
        )
    }

    fn update_blocker(&self, cx: &App) -> Option<&'static str> {
        if self.workspace.loading || self.updating_automation() {
            return Some("请等待项目加载或自动化任务完成。");
        }
        if self.ui.project_popup.is_some()
            || self
                .ui
                .settings
                .as_ref()
                .is_some_and(Settings::blocks_update)
            || matches!(self.ui.menu, Some(Menu::Rename))
            || self.automations.has_draft(cx)
        {
            return Some("请先处理未完成的表单或自动化草稿。");
        }
        self.chats.values().find_map(|chat| {
            chat.close_blocker(cx).or_else(|| {
                (chat.input.read(cx).is_composing()
                    || chat.summary.has_draft()
                    || chat.history.started.is_some()
                    || chat.history.needs_attention())
                .then_some("请先处理会话中待确认的操作或草稿。")
            })
        })
    }

    fn update_error(&mut self, release: Release, error: impl ToString, cx: &mut Context<Self>) {
        let message = format!("暂时无法更新。{} 可点击下载按钮重试。", error.to_string());
        self.update = Status::Available(release, Some(message));
        cx.notify();
    }

    fn install_update(&mut self, cx: &mut Context<Self>) {
        let Status::Available(release, _) = &self.update else {
            return;
        };
        let release = release.clone();
        if let Some(reason) = self.update_blocker(cx) {
            return self.update_error(release, reason, cx);
        }
        self.update = Status::Installing(release.clone(), Progress::Downloading(0));
        let (tx, rx) = async_channel::unbounded();
        let (finished, result) = async_channel::bounded(1);
        thread::spawn(move || {
            let outcome = install::prepare_gui_update(release, USER_AGENT, |step| {
                let _ = tx.try_send(step);
            });
            let _ = finished.send_blocking(outcome);
        });
        cx.spawn(async move |this, cx| {
            while let Ok(step) = rx.recv().await {
                if this
                    .update(cx, |desk, cx| {
                        if let Status::Installing(_, progress) = &mut desk.update {
                            *progress = step;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let outcome = result.recv().await;
            let _ = this.update(cx, |desk, cx| {
                let Status::Installing(release, _) = &desk.update else {
                    return;
                };
                let release = release.clone();
                let pending = match outcome {
                    Ok(Ok(pending)) => pending,
                    Ok(Err(e)) => return desk.update_error(release, e, cx),
                    Err(_) => return desk.update_error(release, "下载中断。", cx),
                };
                // 下载期间可继续编辑，交接前要重新检查所有会话。
                if let Some(reason) = desk.update_blocker(cx) {
                    return desk.update_error(release, reason, cx);
                }
                let mut launch = Launch::default();
                if let Some(chat) = desk.chat() {
                    launch.project = Some(chat.handle.cwd().to_owned());
                    if !chat.history.lines.is_empty() && !chat.stale {
                        launch.session = Some(chat.handle.id().to_owned());
                    }
                }
                let target = install::RestartTarget {
                    project: launch.project,
                    session: launch.session,
                };
                if let Err(e) = pending.authorize(target) {
                    return desk.update_error(release, e, cx);
                }
                desk.update = Status::Restarting;
                let engine = desk.engine.clone();
                cx.spawn(async move |_, cx| {
                    engine.shutdown().await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
