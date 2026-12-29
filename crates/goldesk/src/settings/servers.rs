//! 项目配置是下一次打开会话时的输入。会话状态可能来自其他配置，不能按名称推断其来源。
mod editor;
mod session;

use editor::Editor;
use goldbot_core::McpStatusSummary;
use gpui_kit::{
    component::{
        input::{InputEvent, InputState},
        tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};

use super::{Confirmation, Goldesk, Page, Settings, hint, project::Job};
use crate::style::*;

#[derive(Default)]
pub(super) struct Panel {
    editor: Option<Editor>,
    pub(super) error: Option<String>,
    expanded: Option<String>,
    pub(super) search: Option<Entity<InputState>>,
    failures_only: bool,
}

impl Panel {
    pub(super) fn new(plugins: bool, w: &mut Window, cx: &mut Context<Goldesk>) -> Self {
        let search = plugins.then(|| {
            let input = cx.new(|cx| InputState::new(w, cx).placeholder("搜索 MCP 服务器"));
            cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
            input
        });
        Self {
            search,
            ..Default::default()
        }
    }

    pub(super) fn browsing(&self) -> bool {
        self.editor.is_none()
    }

    pub(super) fn close_editor(&mut self) -> bool {
        self.editor.take().is_some()
    }
}

pub(super) fn column() -> Div {
    col().w_full().max_w(px(768.)).flex_shrink_0()
}

fn heading(title: &'static str) -> Div {
    div()
        .text_size(px(20.))
        .line_height(px(28.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title)
}

fn label(text: &'static str) -> Div {
    div()
        .flex_shrink_0()
        .font_weight(FontWeight::SEMIBOLD)
        .child(text)
}

fn empty(text: &'static str, p: Palette) -> Div {
    row().h(px(52.)).px_4().child(hint(text, p))
}

fn transport(remote: bool) -> &'static str {
    if remote { "流式 HTTP" } else { "STDIO" }
}

impl Goldesk {
    pub(super) fn server_count(&self, s: &Settings) -> usize {
        let Some(chat) = self.chat() else { return 0 };
        let status = chat.handle.snapshot().mcp_status;
        status.ok.len()
            + status.failed.len()
            + status.disabled.len()
            + status.external_codex_servers(&s.codex_servers).count()
            + s.servers
                .iter()
                .filter(|v| !status.is_project_server_linked(&v.name))
                .count()
    }

    pub fn show_failed_servers(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.show_settings(Page::Servers, w, cx);
        if let Some(s) = &mut self.ui.settings
            && s.page == Page::Servers
        {
            s.mcp.failures_only = true;
        }
    }

    pub fn cancel_server_view(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(s) = &mut self.ui.settings else {
            return false;
        };
        if s.page != Page::Servers || s.busy {
            return false;
        }
        if s.mcp.close_editor() {
            s.clear(w, cx);
            s.notice = None;
            s.mcp.error = None;
        } else if s.mcp.expanded.take().is_none() {
            if let Some(field) = &s.mcp.search
                && !field.read(cx).value().is_empty()
            {
                field.update(cx, |v, cx| v.set_value("", w, cx));
            } else if !std::mem::take(&mut s.mcp.failures_only) {
                return false;
            }
        }
        w.focus(&self.ui.focus, cx);
        self.follow_notification(w, cx);
        cx.notify();
        true
    }

    pub(super) fn servers_page(
        &self,
        s: &Settings,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(chat) = self.chat() else {
            return col()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_3()
                .child(icon("plug", 28.).text_color(p.muted))
                .child(heading("MCP 服务器"))
                .child(hint("选择项目后即可管理服务器并查看连接状态。", p))
                .child(
                    primary("server-open-project", "创建项目", p)
                        .on_click(cx.listener(|this, _, w, cx| this.pick_project(w, cx))),
                );
        };
        if let Some(editor) = &s.mcp.editor {
            return self.server_editor(s, editor, w, p, cx);
        }
        let compact = w.viewport_size().height < px(660.);
        let status = chat.handle.snapshot().mcp_status;
        let mut body = column()
            .pb_8()
            .pt(px(if compact { 12. } else { 42. }))
            .child(self.server_bar(s, &status, p, cx));
        if let Some(note) = &s.notice {
            body = body.child(hint(note.clone(), p).pb_2());
        }
        if let Some(error) = &s.mcp.error {
            body = body.child(hint(error.clone(), p).text_color(p.bad).pb_2());
        }
        if let Some(consent) = &chat.history.consent {
            body = body.child(
                row()
                    .gap_2()
                    .pb_2()
                    .text_size(px(13.))
                    .child(icon("circle-alert", 15.).text_color(p.warn))
                    .child(div().flex_1().child(format!(
                        "当前会话有 {} 个项目服务器等待信任确认。",
                        consent.servers.len()
                    )))
                    .child(
                        control("server-consent", p)
                            .text_color(p.accent)
                            .child("返回对话确认")
                            .on_click(cx.listener(|this, _, w, cx| this.hide_settings(w, cx))),
                    ),
            );
        }
        col().flex_1().child(
            col()
                .id("mcp-list")
                .flex_1()
                .items_center()
                .overflow_y_scroll()
                .px_6()
                .child(body.child(self.server_list(s, &status, p, cx))),
        )
    }

    fn server_bar(
        &self,
        s: &Settings,
        status: &McpStatusSummary,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let filter = s.mcp.failures_only && !status.failed.is_empty();
        let mut bar = row()
            .pb_3()
            .gap_2()
            .child(label("服务器"))
            .child(div().flex_1());
        if !status.failed.is_empty() {
            bar = bar.child(
                control("mcp-failures", p)
                    .h(px(24.))
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .gap_1()
                    .when(filter, |el| el.bg(p.user).text_color(p.text))
                    .child(icon(if filter { "check" } else { "list-filter" }, 14.))
                    .child(format!("只看失败 ({})", status.failed.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(s) = &mut this.ui.settings {
                            s.mcp.failures_only = !s.mcp.failures_only;
                            s.mcp.expanded = None;
                            cx.notify();
                        }
                    }))
                    .test_support(),
            );
        }
        bar.child(
            button("refresh-settings", "refresh-cw", "重新读取项目配置", p)
                .size(px(24.))
                .text_color(p.muted)
                .on_click(cx.listener(|this, _, w, cx| this.project_job(Job::Load, w, cx)))
                .test_support(),
        )
    }
}

fn switch(
    id: impl Into<ElementId>,
    enabled: bool,
    title: &'static str,
    p: Palette,
) -> Stateful<Div> {
    hit(id)
        .px_0()
        .h(px(32.))
        .child(switch_track(enabled, p))
        .tooltip(move |w, cx| Tooltip::new(title).build(w, cx))
}
