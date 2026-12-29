//! 桌面端全局浮层（模态对话框与定位菜单）的统一调度、遮罩壳层与键盘行为判定。
//! 各业务域只维护自己的子浮层枚举，避免跨模块交叉依赖。

use goldbot_core::{SessionHandle, SessionInfo};
use gpui_kit::*;

use crate::{
    Goldesk,
    projects::{ProjectEditor, ProjectOverlay},
    style::*,
    thread::{Rename, rename},
    worktree::WorktreeHistory,
};

/// 顶层浮层总控：按业务域分流，统一收口遮罩、关闭策略与键盘拦截判定。
pub(crate) enum Overlay {
    Project(ProjectOverlay),
    Thread(ThreadOverlay),
    WorktreeHistory(Box<WorktreeHistory>),
}

/// 会话域浮层（侧栏右键菜单、重命名、归档/删除确认与已归档列表）。
pub(crate) enum ThreadOverlay {
    Actions(String, Point<Pixels>),
    Rename(Rename),
    Archive(String),
    DeleteSession(SessionHandle),
    Archived(Option<Vec<SessionInfo>>),
}

impl Overlay {
    /// 浮层内是否包含文本输入框，允许普通打字与编辑快捷键透传给表单。
    pub(crate) fn captures_text_input(&self) -> bool {
        matches!(
            self,
            Self::Project(ProjectOverlay::Editor(_)) | Self::Thread(ThreadOverlay::Rename(_))
        )
    }

    /// 顶层浮层打开期间默认屏蔽全局窗口快捷键，避免误切会话或打开重叠浮层。
    pub(crate) fn allows_global_shortcuts(&self) -> bool {
        false
    }

    /// 异步关闭/保存进行中时锁定不可取消的浮层，防止中途丢弃关键状态。
    pub(crate) fn is_dismissible(&self, workspace_loading: bool) -> bool {
        if matches!(self, Self::Project(ProjectOverlay::Removing(_))) {
            return false;
        }
        !(workspace_loading
            && matches!(
                self,
                Self::Project(ProjectOverlay::Editor(_))
                    | Self::Thread(
                        ThreadOverlay::Archive(_)
                            | ThreadOverlay::Rename(_)
                            | ThreadOverlay::DeleteSession(_)
                            | ThreadOverlay::Archived(_)
                    )
            ))
    }

    /// 右键/锚点菜单返回屏幕定位坐标；模态居中对话框返回 `None`。
    pub(crate) fn anchored_position(&self) -> Option<Point<Pixels>> {
        match self {
            Self::Project(ProjectOverlay::Actions(_, point) | ProjectOverlay::Restore(point))
            | Self::Thread(ThreadOverlay::Actions(_, point)) => Some(*point),
            _ => None,
        }
    }

    pub(crate) fn project_editor_mut(&mut self) -> Option<&mut ProjectEditor> {
        match self {
            Self::Project(ProjectOverlay::Editor(form)) => Some(form),
            _ => None,
        }
    }

    pub(crate) fn rename_mut(&mut self) -> Option<&mut Rename> {
        match self {
            Self::Thread(ThreadOverlay::Rename(form)) => Some(form),
            _ => None,
        }
    }

    pub(crate) fn worktree_history(&self) -> Option<&WorktreeHistory> {
        match self {
            Self::WorktreeHistory(view) => Some(view),
            _ => None,
        }
    }

    pub(crate) fn worktree_history_mut(&mut self) -> Option<&mut WorktreeHistory> {
        match self {
            Self::WorktreeHistory(view) => Some(view),
            _ => None,
        }
    }
}

/// 显示全局浮层并收起底部瞬时菜单。
pub(crate) fn show(
    desk: &mut Goldesk,
    overlay: Overlay,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) {
    desk.ui.menu = None;
    desk.ui.overlay = Some(overlay);
    w.focus(&desk.ui.focus, cx);
    cx.notify();
}

/// 按当前浮层的关闭策略安全关闭浮层，恢复焦点并同步活动状态。
pub(crate) fn dismiss(desk: &mut Goldesk, w: &mut Window, cx: &mut Context<Goldesk>) {
    if desk
        .ui
        .overlay
        .as_ref()
        .is_some_and(|overlay| !overlay.is_dismissible(desk.workspace.loading))
    {
        return;
    }
    desk.ui.overlay = None;
    if desk.ui.searching {
        desk.ui.search.update(cx, |s, cx| s.focus(w, cx));
    } else if desk.ui.settings.is_none() {
        desk.focus_content(w, cx);
    }
    desk.sync_activity(w, cx);
    cx.notify();
}

/// 顶层浮层键盘拦截入口：返回 `true` 表示当前存在活跃浮层并已接管按键。
pub(crate) fn handle_key(
    desk: &mut Goldesk,
    ev: &KeyDownEvent,
    w: &mut Window,
    cx: &mut Context<Goldesk>,
) -> bool {
    let Some(overlay) = &desk.ui.overlay else {
        return false;
    };
    if ev.keystroke.key == "escape" {
        dismiss(desk, w, cx);
        cx.stop_propagation();
        return true;
    }
    if !overlay.captures_text_input() && !overlay.allows_global_shortcuts() {
        cx.stop_propagation();
    }
    true
}

/// 会话类模态对话框的统一卡片外壳（标题栏、图标与右上角关闭按钮）。
pub(crate) fn dialog_card(
    id: &'static str,
    symbol: &'static str,
    title: &'static str,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Stateful<Div> {
    col()
        .id(id)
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
                .child(icon(symbol, 17.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    button("dismiss-archive", "x", "关闭", p)
                        .on_click(cx.listener(|this, _, w, cx| dismiss(this, w, cx)))
                        .test_support(),
                ),
        )
}

/// 渲染全局浮层遮罩与前景内容（居中模态框或锚点菜单）。
pub(crate) fn render(
    desk: &Goldesk,
    w: &Window,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Option<impl IntoElement + use<>> {
    let overlay = desk.ui.overlay.as_ref()?;
    let layer = div()
        .id("project-overlay")
        .absolute()
        .inset_0()
        .occlude()
        .on_click(cx.listener(|this, _, w, cx| dismiss(this, w, cx)));
    let modal_frame = |card: Stateful<Div>| {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(black().opacity(0.23))
            .child(card.test_support())
    };
    let layer = if let Some(point) = overlay.anchored_position() {
        let panel = match overlay {
            Overlay::Project(ProjectOverlay::Actions(path, _)) => desk.project_actions(path, p, cx),
            Overlay::Project(ProjectOverlay::Restore(_)) => desk.removed_list(p, cx),
            Overlay::Thread(ThreadOverlay::Actions(id, _)) => desk.sidebar_thread_menu(id, p, cx),
            _ => unreachable!("anchored_position only matches menu overlays"),
        };
        layer.child(
            anchored()
                .position(point)
                .snap_to_window_with_margin(px(8.))
                .child(
                    panel
                        .id("project-actions")
                        .occlude()
                        .rounded(px(13.))
                        .bg(p.field)
                        .border_1()
                        .border_color(p.line)
                        .shadow_md()
                        .text_size(px(13.))
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .test_support(),
                ),
        )
    } else {
        let card = match overlay {
            Overlay::Project(ProjectOverlay::Editor(form)) => {
                crate::projects::render_editor_dialog(desk, form, w, p, cx)
            }
            Overlay::Project(ProjectOverlay::Confirm(path)) => {
                desk.removal_prompt(path, false, p, cx)
            }
            Overlay::Project(ProjectOverlay::Removing(path)) => {
                desk.removal_prompt(path, true, p, cx)
            }
            Overlay::Thread(ThreadOverlay::Rename(form)) => {
                rename::render_dialog(desk, form, p, cx)
            }
            Overlay::Thread(ThreadOverlay::Archive(id)) => desk.archive_prompt(id, p, cx),
            Overlay::Thread(ThreadOverlay::DeleteSession(handle)) => {
                desk.delete_session_prompt(handle.id(), p, cx)
            }
            Overlay::Thread(ThreadOverlay::Archived(sessions)) => {
                desk.archived_list(sessions.as_deref(), p, cx)
            }
            Overlay::WorktreeHistory(view) => desk.worktree_history(view, p, cx),
            Overlay::Project(ProjectOverlay::Actions(..) | ProjectOverlay::Restore(_))
            | Overlay::Thread(ThreadOverlay::Actions(..)) => {
                unreachable!("menu overlays are handled by anchored_position")
            }
        };
        layer.child(modal_frame(card))
    };
    Some(deferred(layer).with_priority(5))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui_kit::{point, px};

    use super::{Overlay, ProjectOverlay, ThreadOverlay};

    #[test]
    fn overlay_classifies_anchor_dismissibility_and_shortcut_policy() {
        let pos = point(px(12.), px(34.));
        let project_actions = Overlay::Project(ProjectOverlay::Actions(PathBuf::from("."), pos));
        assert_eq!(project_actions.anchored_position(), Some(pos));
        assert!(!project_actions.captures_text_input());
        assert!(!project_actions.allows_global_shortcuts());
        assert!(project_actions.is_dismissible(false));
        assert!(project_actions.is_dismissible(true));

        let thread_actions = Overlay::Thread(ThreadOverlay::Actions("s1".into(), pos));
        assert_eq!(thread_actions.anchored_position(), Some(pos));
        assert!(thread_actions.is_dismissible(true));

        let restore = Overlay::Project(ProjectOverlay::Restore(pos));
        assert_eq!(restore.anchored_position(), Some(pos));
        assert!(restore.is_dismissible(true));

        let removing = Overlay::Project(ProjectOverlay::Removing(PathBuf::from(".")));
        assert_eq!(removing.anchored_position(), None);
        assert!(!removing.is_dismissible(false));
        assert!(!removing.is_dismissible(true));

        let archive = Overlay::Thread(ThreadOverlay::Archive("s1".into()));
        assert_eq!(archive.anchored_position(), None);
        assert!(archive.is_dismissible(false));
        assert!(!archive.is_dismissible(true));

        let archived = Overlay::Thread(ThreadOverlay::Archived(None));
        assert!(archived.is_dismissible(false));
        assert!(!archived.is_dismissible(true));
    }
}
