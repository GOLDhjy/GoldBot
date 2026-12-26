//! 右栏摘要。Git 信息来自当前项目，子智能体和来源只读当前会话。
use std::{cell::Cell, path::Path, rc::Rc, sync::Arc};

use goldbot_core::{
    paths::display_path,
    tools::git::{self, PushTarget, Worktrees},
};
use gpui_kit::{base::ElementExt, component::tooltip::Tooltip, prelude::FluentBuilder, *};

use crate::{Chat, Goldesk, style::*};

#[derive(Default, Clone, Copy, PartialEq)]
pub(crate) enum Tab {
    #[default]
    Summary,
    Review,
    Files,
    Workers,
}

#[derive(Default)]
pub(crate) struct Summary {
    pub tab: Tab,
    pub automatic: bool,
    pub writing: bool,
    loading: bool,
    refresh_again: bool,
    repo: Option<Repository>,
    menu: Option<Panel>,
    notice: Option<String>,
}

struct Repository {
    trees: Arc<Worktrees>,
    changes: Result<(usize, usize), String>,
    remote: Result<PushTarget, String>,
}

#[cfg(test)]
impl Summary {
    pub(crate) fn ready(&self) -> bool {
        self.repo.is_some() && !self.loading && !self.writing
    }
}

impl Repository {
    fn load(cwd: &Path, home: Option<&Path>) -> Result<Self, String> {
        let trees = crate::worktree::inspect(cwd, home)?;
        let changes = git::status(cwd)
            .and_then(|s| s.line_changes())
            .map_err(|e| e.to_string());
        let remote = trees.push_target().map_err(|e| e.to_string());
        Ok(Self {
            trees,
            changes,
            remote,
        })
    }
}

#[derive(Clone)]
enum Panel {
    Actions,
    Branches,
    Trees,
    Environment,
    Confirm(Write),
}

#[derive(Clone)]
enum Write {
    Switch(Arc<Worktrees>, String),
    Push(PushTarget),
}

impl Write {
    fn perform(&self) -> Result<&'static str, String> {
        match self {
            Self::Switch(trees, name) => trees.switch_branch(name).map(|_| "已切换分支"),
            Self::Push(remote) => remote.push().map(|_| "已推送当前分支"),
        }
        .map_err(|e| e.to_string())
    }
}

fn worktree_root(chat: &Chat) -> Option<&Path> {
    match &chat.trees {
        Some(Ok(trees)) => Some(trees.root()),
        _ => chat.summary.repo.as_ref().map(|repo| repo.trees.root()),
    }
}

// 子目录通常与上级项目共用文件，但嵌套的工作树独立检出。Git 信息尚未就绪时保留原保护。
fn affects(scope: &Path, path: &Path, root: Option<&Path>) -> bool {
    path.starts_with(scope) && root.is_none_or(|root| scope.starts_with(root))
}

impl Goldesk {
    pub(crate) fn load_summary(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(chat) = self.chats.get_mut(id) else {
            return;
        };
        let summary = &mut chat.summary;
        if summary.loading || summary.writing {
            summary.refresh_again = true;
            return;
        }
        summary.loading = true;
        summary.refresh_again = false;
        let cwd = chat.handle.cwd().to_owned();
        let key = id.to_owned();
        let home = self.prefs.worktree_projects.get(&cwd).cloned();
        let task = cx.background_spawn(async move { Repository::load(&cwd, home.as_deref()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |desk, cx| {
                let Some(chat) = desk.chats.get_mut(&key) else {
                    return;
                };
                let summary = &mut chat.summary;
                summary.loading = false;
                // 刷新时丢弃旧菜单，避免把确认界面绑定到新读到的分支。
                summary.menu = None;
                match result {
                    Ok(repo) => {
                        if summary.repo.is_none() {
                            summary.notice = None;
                        }
                        chat.trees = Some(Ok(repo.trees.clone()));
                        summary.repo = Some(repo);
                    }
                    Err(e) => {
                        chat.trees = Some(Err(e.clone()));
                        summary.repo = None;
                        summary.notice = Some(e);
                    }
                }
                if summary.refresh_again {
                    desk.load_summary(&key, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_git_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id))
            && chat.summary.menu.take().is_some()
        {
            cx.notify();
            return true;
        }
        false
    }

    fn git_menu(&mut self, panel: Panel, cx: &mut Context<Self>) {
        if let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id))
            && !chat.summary.writing
            && !chat.summary.loading
        {
            chat.summary.menu = Some(panel);
            self.menu = None;
            cx.notify();
        }
    }

    fn confirm_git(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active.clone() else {
            return;
        };
        let cwd = self.chats[&id].handle.cwd().to_owned();
        let busy = self.chats.values().any(|c| {
            affects(&cwd, c.handle.cwd(), worktree_root(c))
                && (c.busy()
                    || c.review
                        .as_ref()
                        .is_some_and(|r| r.read(cx).pending_work(cx)))
        });
        let chat = self.chats.get_mut(&id).unwrap();
        let Some(Panel::Confirm(write)) = chat.summary.menu.take() else {
            return;
        };
        if busy || self.loading || chat.summary.loading {
            chat.summary.notice = Some("请先处理当前工作区的运行任务或待确认的审查操作。".into());
            cx.notify();
            return;
        }
        chat.summary.notice = None;
        chat.summary.writing = true;
        let task = cx.background_spawn(async move { write.perform() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |desk, cx| {
                let Some(chat) = desk.chats.get_mut(&id) else {
                    return;
                };
                chat.summary.writing = false;
                chat.summary.notice = Some(result.map(str::to_owned).unwrap_or_else(|e| e));
                let related: Vec<_> = desk
                    .chats
                    .iter()
                    .filter(|(_, c)| affects(&cwd, c.handle.cwd(), worktree_root(c)))
                    .map(|(id, _)| id.clone())
                    .collect();
                for key in related {
                    if id == key || desk.chats[&key].show_review {
                        desk.load_summary(&key, cx);
                    } else {
                        desk.query_worktrees(key, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn git_writing(&self, path: &Path) -> bool {
        let root = self
            .chats
            .values()
            .filter(|c| c.handle.cwd() == path)
            .find_map(worktree_root);
        self.chats
            .values()
            .any(|c| c.summary.writing && affects(c.handle.cwd(), path, root))
    }

    pub(crate) fn side_panel(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let active = chat.history.active_workers();
        let mut tabs = row().h(px(46.)).flex_shrink_0().px_2().gap_1();
        for (tab, id, label) in [
            (Tab::Summary, "tab-summary", "摘要"),
            (Tab::Review, "tab-review", "变更"),
            (Tab::Files, "project-files", "文件"),
            (Tab::Workers, "tab-workers", "子智能体"),
        ] {
            let selected = chat.summary.tab == tab;
            tabs = tabs.child(
                control(id, p)
                    .gap_1()
                    .child(label)
                    .when(tab == Tab::Workers && active > 0, |el| {
                        el.child(div().text_color(p.good).child(active.to_string()))
                    })
                    .when(selected, |el| {
                        el.bg(p.selected).font_weight(FontWeight::MEDIUM)
                    })
                    .when(!selected, |el| el.text_color(p.muted))
                    .on_click(cx.listener(move |this, _, w, cx| this.show_tab(tab, w, cx)))
                    .test_support(),
            );
        }
        let tabs = tabs
            .child(div().flex_1())
            .when(chat.summary.tab == Tab::Summary, |el| {
                el.child(
                    button("refresh-summary", "refresh-cw", "刷新更改", p)
                        .text_color(p.muted)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) = this.active.clone() {
                                if let Some(chat) = this.chats.get_mut(&id) {
                                    chat.summary.notice = None;
                                }
                                this.load_summary(&id, cx);
                            }
                        }))
                        .test_support(),
                )
            })
            .child(
                button("hide-review", "panel-right", "收起侧栏", p)
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_review(w, cx)))
                    .test_support(),
            );
        let panel = col()
            .size_full()
            .text_size(px(13.))
            .line_height(px(20.))
            .child(tabs);
        match chat.summary.tab {
            Tab::Review | Tab::Files => panel.children(chat.review.clone()),
            Tab::Workers => panel.child(self.worker_panel(chat, p, cx)),
            Tab::Summary => panel.child(
                col()
                    .id("summary-list")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .px_2()
                    .pt_2()
                    .pb_4()
                    .gap_4()
                    .child(self.git_summary(chat, p, cx))
                    .child(self.worker_summary(chat, p, cx))
                    .child(self.source_summary(chat, p, cx)),
            ),
        }
    }

    fn git_summary(&self, chat: &Chat, p: Palette, cx: &mut Context<Self>) -> Div {
        let summary = &chat.summary;
        let mut area = col().w_full().flex_shrink_0().gap_1().child(
            row()
                .px_2()
                .text_color(p.muted)
                .child("更改")
                .child(div().flex_1())
                .when(summary.writing || summary.loading, |el| {
                    el.child(if summary.writing {
                        "正在执行…"
                    } else {
                        "正在刷新…"
                    })
                }),
        );
        if let Some(repo) = &summary.repo {
            let cwd = chat.handle.cwd();
            let project = self.prefs.project_root(cwd);
            let name = if cwd != project && repo.trees.current.starts_with("HEAD @ ") {
                "分离状态的工作树".to_owned()
            } else {
                format!(
                    "{} · {}",
                    self.prefs.project_name(project),
                    repo.trees.current
                )
            };
            let detail = format!(
                "{} · {}\n查看更改",
                display_path(cwd).display(),
                repo.trees.current
            );
            let mut link = control("summary-changes", p)
                .min_w_0()
                .flex_1()
                .child(icon("git-branch", 16.))
                .child(div().flex_1().min_w_0().truncate().child(name))
                .tooltip(move |w, cx| Tooltip::new(detail.clone()).build(w, cx))
                .on_click(cx.listener(|this, _, w, cx| this.show_tab(Tab::Review, w, cx)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| this.git_menu(Panel::Actions, cx)),
                )
                .test_support();
            if let Ok((added, removed)) = repo.changes {
                link = link.child(
                    row()
                        .gap_1()
                        .flex_shrink_0()
                        .child(div().text_color(p.good).child(format!("+{added}")))
                        .child(div().text_color(p.bad).child(format!("-{removed}"))),
                );
            }
            let mut branch = row().relative().w_full().child(link).child(
                button("git-actions", "ellipsis", "分支与工作树操作", p)
                    .when(summary.menu.is_some(), |el| el.bg(p.selected))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.close_git_menu(cx) {
                            this.git_menu(Panel::Actions, cx);
                        }
                    }))
                    .test_support(),
            );
            if let Some(panel) = &summary.menu {
                let bounds = Rc::new(Cell::new(Bounds::default()));
                let origin = bounds.clone();
                let popup = self
                    .branch_panel(chat, repo, panel, p, cx)
                    .id("branch-menu")
                    .w(px(288.))
                    .occlude()
                    .on_mouse_down_out(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        if !bounds.get().contains(&ev.position) {
                            this.close_git_menu(cx);
                        }
                    }))
                    .test_support();
                branch = branch.on_prepaint(move |b, _, _| origin.set(b)).child(
                    div().absolute().size_0().left_0().top_0().child(
                        deferred(
                            anchored()
                                .anchor(Anchor::TopRight)
                                .offset(point(px(-10.), px(0.)))
                                .snap_to_window_with_margin(px(8.))
                                .child(popup),
                        )
                        .with_priority(3),
                    ),
                );
            }
            area = area.child(branch);
            if let Err(error) = &repo.changes {
                area = area.child(div().px_2().text_color(p.muted).child(error.clone()));
            }
        }
        if let Some(note) = &summary.notice {
            area = area.child(div().px_2().text_color(p.muted).child(note.clone()));
        }
        area
    }

    fn branch_panel(
        &self,
        chat: &Chat,
        repo: &Repository,
        panel: &Panel,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut body = col()
            .id("git-options")
            .overflow_y_scroll()
            .max_h(px(300.))
            .w_full();
        let action = |id: &'static str, glyph: &'static str, text: &'static str| {
            control(id, p)
                .h(px(34.))
                .w_full()
                .child(icon(glyph, 16.))
                .child(text)
        };
        let disabled = |el: Stateful<Div>, message: String| {
            el.opacity(0.5)
                .cursor_default()
                .tooltip(move |w, cx| Tooltip::new(message.clone()).build(w, cx))
        };
        let submenu = |id, glyph, text, next: Panel| {
            action(id, glyph, text)
                .child(div().flex_1())
                .child(icon("chevron-right", 14.).text_color(p.muted))
                .on_click(cx.listener(move |this, _, _, cx| this.git_menu(next.clone(), cx)))
                .test_support()
        };
        let back = |text| {
            action("git-back", "chevron-left", text)
                .text_color(p.muted)
                .on_click(cx.listener(|this, _, _, cx| this.git_menu(Panel::Actions, cx)))
                .test_support()
        };
        match panel {
            Panel::Actions => {
                let push = action("git-push", "arrow-up", "推送");
                let pr = action("git-pr", "git-pull-request", "创建 Pull Request");
                let push = match &repo.remote {
                    Ok(target) => {
                        let target = target.clone();
                        push.on_click(cx.listener(move |this, _, _, cx| {
                            this.git_menu(Panel::Confirm(Write::Push(target.clone())), cx)
                        }))
                    }
                    Err(e) => disabled(push, e.clone()),
                };
                let pr = if let Some(url) = repo
                    .remote
                    .as_ref()
                    .ok()
                    .and_then(PushTarget::pull_request_url)
                {
                    pr.on_click(cx.listener(move |this, _, _, cx| {
                        this.close_git_menu(cx);
                        cx.open_url(&url);
                    }))
                    .tooltip(|w, cx| {
                        Tooltip::new("在 GitHub 中填写并确认，需先推送分支").build(w, cx)
                    })
                } else {
                    disabled(pr, "需要 GitHub 的 origin 和本地分支".into())
                };
                body = body
                    .child(
                        action("git-commit", "git-commit-horizontal", "提交")
                            .on_click(cx.listener(|this, _, w, cx| this.start_commit(w, cx)))
                            .test_support(),
                    )
                    .child(push.test_support())
                    .child(submenu(
                        "git-switch",
                        "git-branch",
                        "切换分支",
                        Panel::Branches,
                    ))
                    .child(pr.test_support())
                    .child(submenu(
                        "git-trees",
                        "folder-git-2",
                        "选择工作树",
                        Panel::Trees,
                    ))
                    .child(submenu("git-env", "monitor", "环境", Panel::Environment));
            }
            Panel::Branches => {
                body = body.child(back("切换本地分支"));
                for (i, branch) in repo.trees.branches().enumerate() {
                    let current = branch == repo.trees.current;
                    let choice = Write::Switch(repo.trees.clone(), branch.to_owned());
                    let name = branch.to_owned();
                    body = body.child(
                        control(("git-branch", i), p)
                            .w_full()
                            .child(div().min_w_0().flex_1().truncate().child(name.clone()))
                            .when(current, |el| el.child(icon("check", 15.)).cursor_default())
                            .when(!current, |el| {
                                el.on_click(cx.listener(move |this, _, _, cx| {
                                    this.git_menu(Panel::Confirm(choice.clone()), cx)
                                }))
                            })
                            .tooltip(move |w, cx| Tooltip::new(name.clone()).build(w, cx))
                            .test_support(),
                    );
                }
                if repo.trees.branches().len() == 0 {
                    body = body.child(div().p_2().text_color(p.muted).child("还没有本地分支"));
                }
            }
            Panel::Trees => {
                body = body.child(back("选择工作树"));
                for (i, path) in repo.trees.paths.iter().enumerate() {
                    let current = chat.handle.cwd() == path;
                    let cwd = path.clone();
                    let project = repo.trees.main_project();
                    let full = display_path(path).display().to_string();
                    body = body.child(
                        control(("git-worktree", i), p)
                            .w_full()
                            .child(icon("folder-git-2", 15.))
                            .child(div().min_w_0().flex_1().truncate().child(full.clone()))
                            .when(current, |el| el.child(icon("check", 15.)))
                            .tooltip(move |w, cx| Tooltip::new(full.clone()).build(w, cx))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.close_git_menu(cx);
                                if !current {
                                    this.open_worktree(&cwd, &project, w, cx);
                                }
                            }))
                            .test_support(),
                    );
                }
            }
            Panel::Environment => {
                body = body
                    .child(back("本地环境"))
                    .child(self.local_environment(chat, p, cx));
            }
            Panel::Confirm(write) => {
                let (title, question) = match write {
                    Write::Switch(trees, name) => (
                        "切换分支",
                        format!(
                            "将 {} 切换到 {name}？这会更改此工作树中所有会话使用的文件。",
                            trees.current
                        ),
                    ),
                    Write::Push(remote) => {
                        ("推送", format!("将当前提交推送到 {}？", remote.label()))
                    }
                };
                body = body
                    .child(back(title))
                    .child(div().p_2().child(question))
                    .child(
                        row()
                            .justify_end()
                            .gap_2()
                            .p_2()
                            .child(control("git-cancel", p).child("取消").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.close_git_menu(cx);
                                },
                            )))
                            .child(
                                primary("git-confirm", format!("确认{title}"), p)
                                    .on_click(cx.listener(|this, _, _, cx| this.confirm_git(cx)))
                                    .test_support(),
                            ),
                    );
            }
        }
        col()
            .bg(p.field)
            .text_color(p.text)
            .p(px(5.))
            .rounded(px(13.))
            .border_1()
            .border_color(p.line)
            .shadow_md()
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, affects};

    #[test]
    fn git_operations_cover_subdirectories_but_not_nested_worktrees() {
        let main = Path::new("repo");
        let project = main.join("src");
        let tree = project.join(".goldbot/worktrees/branch");
        let nested = tree.join("src");
        assert!(affects(main, &project, Some(main)));
        assert!(affects(&tree, &nested, Some(&tree)));
        assert!(!affects(main, &tree, Some(&tree)));
        assert!(!affects(&project, &nested, Some(&tree)));
        assert!(!affects(&tree, main, Some(main)));
        assert!(affects(main, &nested, None));
    }
}
