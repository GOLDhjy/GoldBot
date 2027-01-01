//! 桌面端全局界面状态（焦点、浮层弹窗、搜索框、底部菜单、补全与设置页）。
//! 从顶层 `Goldesk` 结构体拆出，使会话运行时、工作区状态与瞬时界面浮层职责分明。

use gpui_kit::{component::input::InputState, *};

use crate::{composer, image_preview, overlay, settings, suggestions};

pub(crate) struct UiState {
    pub focus: FocusHandle,
    pub review_drag: Option<Pixels>,
    pub terminal_drag: Option<Pixels>,
    pub search: Entity<InputState>,
    pub searching: bool,
    pub activity: bool,
    pub foreground: bool,
    pub notifications: crate::notifications::Notifications,
    pub overlay: Option<overlay::Overlay>,
    pub image_preview: Option<image_preview::ImagePreview>,
    pub notice: Option<String>,
    pub menu: Option<composer::Menu>,
    pub picker: composer::Picker,
    pub suggestions: suggestions::Suggestions,
    pub settings: Option<settings::Settings>,
}

impl UiState {
    pub(crate) fn new(focus: FocusHandle, search: Entity<InputState>) -> Self {
        Self {
            focus,
            review_drag: None,
            terminal_drag: None,
            search,
            searching: false,
            activity: false,
            foreground: true,
            notifications: Default::default(),
            overlay: None,
            image_preview: None,
            notice: None,
            menu: None,
            picker: Default::default(),
            suggestions: Default::default(),
            settings: None,
        }
    }

    /// 是否存在任意模态层或弹出菜单，避免键盘快捷键误触发底层输入框行为。
    pub(crate) fn has_modal(&self) -> bool {
        self.menu.is_some() || self.overlay.is_some() || self.image_preview.is_some()
    }

    /// 关闭当前底部菜单及其联想补全。
    pub(crate) fn dismiss_menu(&mut self) {
        self.menu = None;
        self.suggestions = Default::default();
    }

    pub(crate) fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// 切换活动会话时清理仅属于上一视图的瞬时提示、预览与菜单。
    pub(crate) fn clear_for_chat_switch(&mut self) {
        self.terminal_drag = None;
        self.activity = false;
        self.image_preview = None;
        self.suggestions = Default::default();
        self.clear_notice();
        self.searching = false;
        self.menu = None;
    }

    pub(crate) fn showing_plugins(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(settings::Settings::is_plugins)
    }
}
