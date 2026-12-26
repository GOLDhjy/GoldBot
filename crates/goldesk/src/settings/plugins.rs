//! 主侧栏的插件页。两个列表共享项目数据和页头，搜索与编辑状态彼此独立。
use gpui_kit::{
    component::input::{Input, InputState},
    prelude::FluentBuilder,
    *,
};

use super::{Goldesk, Page, Settings, hint, servers::column};
use crate::style::*;

impl Goldesk {
    fn plugin_tab(&mut self, page: Page, w: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &mut self.settings else { return };
        if s.busy || s.confirm.is_some() {
            return;
        }
        s.catalog = false;
        s.add_menu = false;
        s.clear(w, cx);
        if s.mcp.close_editor() {
            s.mcp.error = None;
        }
        if page == Page::Skills {
            s.name = cx.new(|cx| InputState::new(w, cx).placeholder("技能名，例如 review-code"));
            s.value = cx.new(|cx| InputState::new(w, cx).placeholder("一句话说明用途"));
        }
        s.page = page;
        s.notice = None;
        w.focus(&self.focus, cx);
        cx.notify();
    }

    fn add_menu(p: Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut popover = col()
            .id("add-options")
            .w(px(188.))
            .p_1()
            .gap_1()
            .occlude()
            .rounded(px(12.))
            .bg(p.field)
            .border_1()
            .border_color(p.line)
            .shadow_md()
            .on_click(|_, _, cx| cx.stop_propagation());
        for (id, page, glyph, text) in [
            ("new-server", Page::Servers, "plug", "添加 MCP 服务器"),
            ("new-skill", Page::Skills, "blocks", "新建技能"),
        ] {
            popover = popover.child(
                control(id, p)
                    .gap_2()
                    .h(px(34.))
                    .child(icon(glyph, 16.))
                    .child(text)
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.plugin_tab(page, w, cx);
                        if page == Page::Servers {
                            this.edit_server(None, w, cx);
                        } else {
                            this.edit_skill(None, w, cx);
                        }
                    }))
                    .test_support(),
            );
        }
        col()
            .id("add-overlay")
            .absolute()
            .inset_0()
            .occlude()
            .items_center()
            .px_6()
            .pt(px(52.))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(s) = &mut this.settings {
                    s.add_menu = false;
                    cx.notify();
                }
            }))
            .child(column().items_end().child(popover))
    }

    fn plugin_title(&self, s: &Settings, p: Palette, cx: &mut Context<Self>) -> Div {
        let locked = s.busy || s.confirm.is_some() || self.chat().is_none();
        row()
            .w_full()
            .items_start()
            .gap_2()
            .child(
                col()
                    .flex_1()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(24.))
                            .line_height(px(32.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("插件"),
                    )
                    .child(div().text_color(p.muted).child("管理 MCP 服务器和技能")),
            )
            .child(
                control("browse-catalog", p)
                    .h(px(28.))
                    .mt_1()
                    .border_1()
                    .border_color(p.line.opacity(0.7))
                    .rounded(px(10.))
                    .bg(p.user.opacity(0.4))
                    .text_size(px(13.))
                    .child(if s.catalog {
                        "返回列表"
                    } else {
                        "浏览目录"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(s) = &mut this.settings
                            && s.confirm.is_none()
                        {
                            s.catalog = !s.catalog;
                            cx.notify();
                        }
                    }))
                    .test_support(),
            )
            .child(
                hit("plugin-add")
                    .h(px(28.))
                    .mt_1()
                    .bg(p.text)
                    .text_color(p.bg)
                    .rounded(px(10.))
                    .text_size(px(13.))
                    .gap_1()
                    .px(px(10.))
                    .child("添加")
                    .child(icon("chevron-down", 14.))
                    .when(locked, |el| el.opacity(0.5).cursor_default())
                    .when(!locked, |el| {
                        el.hover(move |el| el.bg(p.text.opacity(0.85)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(s) = &mut this.settings {
                                    s.add_menu = true;
                                    cx.notify();
                                }
                            }))
                    })
                    .test_support(),
            )
    }

    fn plugin_tabs(&self, s: &Settings, narrow: bool, p: Palette, cx: &mut Context<Self>) -> Div {
        let library = s.library.as_ref().unwrap();
        let mut tabs = row().gap_1().text_size(px(13.)).text_color(p.muted);
        for (id, page, label, count) in [
            ("tab-mcp", Page::Servers, "MCP", self.server_count(s)),
            ("tab-skills", Page::Skills, "技能", self.skill_count(s)),
        ] {
            tabs = tabs.child(
                control(id, p)
                    .h(px(28.))
                    .rounded(px(9.))
                    .gap(px(6.))
                    .when(s.page == page && !s.catalog, |el| {
                        el.bg(p.user.opacity(0.65)).text_color(p.text)
                    })
                    .child(label)
                    .child(div().text_color(p.muted).child(count.to_string()))
                    .on_click(cx.listener(move |this, _, w, cx| this.plugin_tab(page, w, cx)))
                    .test_support(),
            );
        }
        if s.catalog || !s.mcp.browsing() || !library.browsing() {
            return tabs;
        }
        let (id, state) = if s.page == Page::Skills {
            ("skill-search", &library.search)
        } else {
            ("mcp-search", s.mcp.search.as_ref().unwrap())
        };
        let search = div()
            .id(id)
            .when(narrow, |el| el.w_full())
            .when(!narrow, |el| el.w(px(224.)))
            .child(
                Input::new(state)
                    .h(px(32.))
                    .rounded(px(9.))
                    .bg(p.field)
                    .prefix(icon("search", 16.).text_color(p.muted))
                    .cleanable(true),
            )
            .test_support();
        if narrow {
            col().gap_2().child(tabs).child(search)
        } else {
            row().justify_between().child(tabs).child(search)
        }
    }

    fn plugin_catalog(&self, s: &Settings, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut directory = column()
            .pt_6()
            .gap_3()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("本地目录"));
        for (id, page, glyph, title, detail) in [
            (
                "catalog-mcp",
                Page::Servers,
                "plug",
                "MCP 服务器",
                format!(
                    "{} 个服务器 · 查看当前会话、项目及本机配置",
                    self.server_count(s)
                ),
            ),
            (
                "catalog-skills",
                Page::Skills,
                "blocks",
                "技能",
                format!(
                    "{} 个技能 · 管理项目技能、浏览已安装技能及推荐模板",
                    self.skill_count(s)
                ),
            ),
        ] {
            directory = directory.child(
                control(id, p)
                    .h_auto()
                    .py_3()
                    .gap_3()
                    .child(icon(glyph, 19.))
                    .child(col().flex_1().child(title).child(hint(detail, p)))
                    .child(icon("chevron-right", 16.).text_color(p.muted))
                    .on_click(cx.listener(move |this, _, w, cx| this.plugin_tab(page, w, cx)))
                    .test_support(),
            );
        }
        col().flex_1().child(
            col()
                .id("local-catalog")
                .flex_1()
                .overflow_y_scroll()
                .px_6()
                .items_center()
                .child(directory),
        )
    }

    pub fn plugins_page(
        &self,
        s: &Settings,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let compact = w.viewport_size().height < px(660.);
        let narrow = w.viewport_size().width
            < px(480.
                + if self.prefs.hide_sidebar {
                    0.
                } else {
                    SIDEBAR_WIDTH
                });
        let mut header = column()
            .pt(px(if compact { 8. } else { 16. }))
            .gap(px(if compact { 12. } else { 32. }))
            .child(self.plugin_title(s, p, cx))
            .child(self.plugin_tabs(s, narrow, p, cx));
        if !s.mcp.browsing() {
            header = header.pb(px(if compact { 8. } else { 38. }));
        }
        let mut area = col()
            .relative()
            .flex_1()
            .child(col().flex_shrink_0().items_center().px_6().child(header));
        if s.catalog {
            area = area.child(self.plugin_catalog(s, p, cx));
        } else if s.page == Page::Servers {
            area = area.child(self.servers_page(s, w, p, cx));
        } else {
            if let Some(e) = &s.skill_error {
                area = area.child(hint(e.clone(), p).text_color(p.bad).mx_6());
            }
            area = area.child(self.skills_page(s, w, p, cx));
        }
        if let Some(action) = &s.confirm {
            area = area.child(self.settings_confirmation(s, action, p, cx));
        }
        if s.add_menu {
            area = area.child(Self::add_menu(p, cx));
        }
        area
    }
}
