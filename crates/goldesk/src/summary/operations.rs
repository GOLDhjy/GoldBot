//! 菜单只保存预览。用户确认后，在后台复核并执行写入。
//! 跨会话 Git 写互斥统一由 `Goldesk.git`（`GitCoordinator`）管理。
use std::{collections::HashSet, path::PathBuf, rc::Rc, sync::Arc};

use gpui_kit::{
    component::input::{InputEvent, InputState},
    *,
};

use super::{Panel, Tab, Write};
use crate::{Chat, Goldesk, git_coordinator};

fn related(roots: &[PathBuf], chat: &Chat) -> bool {
    git_coordinator::related(roots, chat.handle.cwd(), chat.worktree_root())
}

pub(super) fn new_branch_form(desk: &mut Goldesk, w: &mut Window, cx: &mut Context<Goldesk>) {
    let name = cx.new(|cx| InputState::new(w, cx).placeholder("新分支名称"));
    cx.subscribe_in(&name, w, |desk, input, event: &InputEvent, w, cx| {
        if matches!(event, InputEvent::PressEnter { .. })
            && let Some(Panel::Create(current)) = desk.chat().and_then(|c| c.summary.menu.as_ref())
            && current == input
        {
            confirm_git(desk, w, cx);
        }
    })
    .detach();
    desk.git_menu(Panel::Create(name.clone()), cx);
    name.update(cx, |s, cx| s.focus(w, cx));
}

// 在生成预览和最终确认时都核对两侧。Git 分支和暂存区在整个检出目录内共享。
fn git_roots(
    desk: &Goldesk,
    id: &str,
    handoff: bool,
    cx: &App,
) -> Result<Vec<PathBuf>, &'static str> {
    let summary = &desk.chats[id].summary;
    let repo = summary.repo.as_ref().ok_or("请刷新 Git 信息后重试。")?;
    let mut roots = vec![repo.trees.root().to_owned()];
    if handoff {
        roots.push(repo.trees.main_root().to_owned());
    }
    if desk.workspace.loading
        || summary.loading
        || desk.git.has_conflict(&roots)
        || desk.chats.values().any(|c| {
            related(&roots, c)
                && (c.busy()
                    || c.review
                        .as_ref()
                        .is_some_and(|r| r.read(cx).pending_work(cx)))
        })
    {
        return Err(if handoff {
            "工作树或主项目正忙，请先处理运行中的任务、审查操作或提交说明。"
        } else {
            "请先处理当前工作区的运行任务、审查操作或提交说明。"
        });
    }
    Ok(roots)
}

pub(super) fn preview_handoff(desk: &mut Goldesk, cx: &mut Context<Goldesk>) {
    let Some(id) = desk.active.clone() else {
        return;
    };
    let check = git_roots(desk, &id, true, cx);
    let summary = &mut desk.chats.get_mut(&id).unwrap().summary;
    if let Err(message) = check {
        summary.menu = None;
        summary.notice = Some(Err(message.into()));
        cx.notify();
        return;
    }
    let trees = summary.repo.as_ref().unwrap().trees.clone();
    if !trees.can_handoff() {
        return;
    }
    let request = Rc::new(());
    summary.notice = None;
    summary.menu = Some(Panel::Preparing(request.clone()));
    let task = cx.background_spawn(async move {
        let plan = trees.prepare_handoff().map_err(|e| e.to_string())?;
        let deletions = plan.paths().iter().filter(|p| plan.is_deletion(p)).count();
        Ok::<_, String>((plan, deletions))
    });
    cx.spawn(async move |this, cx| {
        let result = task.await;
        let _ = this.update(cx, |desk, cx| {
            let Some(chat) = desk.chats.get_mut(&id) else {
                return;
            };
            let summary = &mut chat.summary;
            // 取消、重新预览或刷新后，迟到的结果不得再次打开确认框。
            if !matches!(&summary.menu, Some(Panel::Preparing(now)) if Rc::ptr_eq(now, &request)) {
                return;
            }
            summary.menu = None;
            match result {
                Ok((plan, deletions)) => {
                    summary.menu = Some(Panel::Handoff {
                        scroll: ListState::new(plan.paths().len(), ListAlignment::Top, px(88.)),
                        plan: Arc::new(plan),
                        deletions,
                    });
                }
                Err(e) => summary.notice = Some(Err(e)),
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

pub(super) fn confirm_git(desk: &mut Goldesk, w: &mut Window, cx: &mut Context<Goldesk>) {
    let Some(id) = desk.active.clone() else {
        return;
    };
    let summary = &mut desk.chats.get_mut(&id).unwrap().summary;
    let write = match summary.menu.take() {
        Some(Panel::Confirm(write)) => write,
        Some(Panel::Handoff { plan, .. }) => Write::Handoff(plan),
        Some(Panel::Create(input)) => {
            let name = input.read(cx).value().to_string();
            if name.trim().is_empty() {
                summary.menu = Some(Panel::Create(input.clone()));
                input.update(cx, |s, cx| s.focus(w, cx));
                cx.notify();
                return;
            }
            let Some(repo) = &summary.repo else { return };
            Write::Create(repo.trees.clone(), name)
        }
        _ => return,
    };
    w.focus(&desk.ui.focus, cx);
    let roots = match git_roots(desk, &id, matches!(write, Write::Handoff(_)), cx) {
        Ok(roots) => roots,
        Err(message) => {
            desk.chats.get_mut(&id).unwrap().summary.notice = Some(Err(message.into()));
            cx.notify();
            return;
        }
    };
    // Git 信息可能在写入期间才就绪。结束时按最初标记的会话解锁，不能只按新根目录反查。
    let mut held = HashSet::new();
    for (key, chat) in &mut desk.chats {
        if key != &id && !related(&roots, chat) {
            continue;
        }
        held.insert(key.clone());
        chat.summary.menu = None;
        chat.summary.writing = true;
    }
    let summary = &mut desk.chats.get_mut(&id).unwrap().summary;
    summary.notice = None;
    desk.git.begin_write(id.clone(), roots);
    let task = cx.background_spawn(async move { write.perform() });
    cx.spawn_in(w, async move |this, cx| {
        let result = task.await;
        let _ = this.update_in(cx, |desk, w, cx| {
            let roots = desk.git.end_write(&id);
            if let Some(chat) = desk.chats.get_mut(&id) {
                chat.summary.notice = Some(result);
            }
            held.extend(
                desk.chats
                    .iter()
                    .filter(|(_, c)| !c.summary.writing && related(&roots, c))
                    .map(|(key, _)| key.clone()),
            );
            for key in held {
                let Some(chat) = desk.chats.get_mut(&key) else {
                    continue;
                };
                chat.summary.writing = false;
                if chat.show_review
                    && matches!(chat.summary.tab, Tab::Review | Tab::Files)
                    && let Some(review) = &chat.review
                {
                    review.update(cx, |r, cx| r.reload(w, cx));
                }
                if id == key || chat.show_review || chat.summary.refresh_again {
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
