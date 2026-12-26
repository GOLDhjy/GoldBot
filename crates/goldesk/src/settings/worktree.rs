//! 工作树目录属于本机偏好。选择目录只保存位置，创建和复核由核心负责。
use std::sync::Arc;

use goldbot_core::{paths::display_path, session::workspace, tools::git};
use gpui_kit::{component::tooltip::Tooltip, prelude::FluentBuilder, *};

use super::{Goldesk, Settings, card, hint};
use crate::style::*;

impl Goldesk {
    pub(super) fn worktree_location(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        let custom = self.prefs.worktree_dir.is_some();
        let busy = self.settings.as_ref().is_some_and(Settings::busy);
        let dir = self.prefs.worktree_dir.clone().or_else(|| {
            self.chat().map(|chat| match &chat.trees {
                Some(Ok(trees)) => trees.default_dir(),
                _ => git::default_worktree_dir(self.prefs.project_root(chat.handle.cwd())),
            })
        });
        let path = dir
            .map(|dir| display_path(&dir).display().to_string())
            .unwrap_or_else(|| "打开项目后显示默认目录".into());
        let mode = if custom {
            "自定义目录"
        } else {
            "项目目录内"
        };
        card(p)
            .child(
                row()
                    .justify_between()
                    .child("工作树存储位置")
                    .child(hint(mode, p)),
            )
            .child(
                row()
                    .id("worktree-dir")
                    .w_full()
                    .gap_2()
                    .text_size(px(13.))
                    .child(icon("folder", 16.).text_color(p.muted))
                    .child(div().min_w_0().flex_1().truncate().child(path.clone()))
                    .tooltip(move |w, cx| Tooltip::new(path.clone()).build(w, cx))
                    .test_support(),
            )
            .child(hint(
                "更改对所有项目的新工作树生效，已有工作树保留在原处。",
                p,
            ))
            .child(
                row()
                    .gap_2()
                    .child(
                        control("choose-worktree-dir", p)
                            .bg(p.rail)
                            .child(icon("folder-open", 16.))
                            .child("更改目录")
                            .when(busy, |el| el.opacity(0.45).cursor_default())
                            .when(!busy, |el| {
                                el.on_click(
                                    cx.listener(|this, _, _, cx| this.choose_worktree_dir(cx)),
                                )
                            })
                            .test_support(),
                    )
                    .child(
                        control("reset-worktree-dir", p)
                            .child("恢复默认")
                            .when(!custom || busy, |el| el.opacity(0.45).cursor_default())
                            .when(custom && !busy, |el| {
                                el.on_click(cx.listener(|this, _, _, cx| {
                                    this.prefs.worktree_dir = None;
                                    if let Some(s) = &mut this.settings {
                                        s.notice = None;
                                    }
                                    this.save_preferences();
                                    cx.notify();
                                }))
                            })
                            .test_support(),
                    ),
            )
    }

    fn choose_worktree_dir(&mut self, cx: &mut Context<Self>) {
        let Some(s) = &mut self.settings else { return };
        if s.busy {
            return;
        }
        s.busy = true;
        s.notice = None;
        let repo = self.chat().map(|chat| {
            let trees = chat.trees.as_ref().and_then(|r| r.as_ref().ok()).cloned();
            (chat.handle.cwd().to_owned(), trees)
        });
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择工作树存储目录".into()),
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match paths.await {
                Ok(Ok(Some(paths))) => {
                    cx.background_spawn(async move {
                        let Some(path) = paths.first() else {
                            return Ok(None);
                        };
                        let dir = workspace(path)
                            .ok()
                            .filter(|p| p.to_str().is_some())
                            .ok_or_else(|| "请选择可访问的已有文件夹。".to_owned())?;
                        if let Some((cwd, trees)) = repo
                            && let Some(trees) =
                                trees.or_else(|| git::worktrees(&cwd).ok().map(Arc::new))
                        {
                            trees.check_parent(&dir).map_err(|e| e.to_string())?;
                        }
                        Ok(Some(dir))
                    })
                    .await
                }
                Ok(Ok(None)) => Ok(None),
                _ => Err("无法打开目录选择器。".to_owned()),
            };
            let _ = this.update(cx, |desk, cx| {
                let Some(s) = &mut desk.settings else { return };
                s.busy = false;
                match result {
                    Ok(Some(dir)) => {
                        desk.prefs.worktree_dir = Some(dir);
                        desk.save_preferences();
                    }
                    Ok(None) => {}
                    Err(message) => s.notice = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
