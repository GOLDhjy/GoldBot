//! 自定义 MCP 编辑器只在当前页面保留草稿，绝不从项目文件回填连接参数。
use goldbot_core::{ServerSetting, ServerTransport};
use gpui_kit::{
    component::input::{Input, InputEvent, InputState},
    prelude::FluentBuilder,
    *,
};

use super::{Confirmation, Goldesk, Job, Settings, column, heading, hint, label, transport};
use crate::style::*;

type Text = Entity<InputState>;

pub(super) enum Editor {
    Add {
        remote: bool,
        url: Text,
        args: Vec<Text>,
        env: Vec<(Text, Text)>,
        env_vars: Vec<Text>,
        cwd: Text,
    },
    Manage(ServerSetting),
}

#[derive(Clone, Copy)]
enum Rows {
    Args,
    Env,
    Forward,
}

fn input(placeholder: &'static str, w: &mut Window, cx: &mut Context<Goldesk>) -> Text {
    cx.new(|cx| InputState::new(w, cx).placeholder(placeholder))
}

fn field(id: impl Into<ElementId>, state: &Text, disabled: bool, p: Palette) -> impl IntoElement {
    div()
        .id(id)
        .min_w_0()
        .flex_1()
        .child(
            Input::new(state)
                .h(px(36.))
                .bg(p.field)
                .rounded(px(8.))
                .disabled(disabled),
        )
        .test_support()
}

fn section(title: &'static str, p: Palette) -> Div {
    col()
        .flex_shrink_0()
        .gap(px(6.))
        .py_3()
        .border_t_1()
        .border_color(p.line.opacity(0.65))
        .child(label(title))
}

impl Goldesk {
    pub(in crate::settings) fn edit_server(
        &mut self,
        server: Option<ServerSetting>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(s) = &mut self.ui.settings else {
            return;
        };
        if s.busy || s.confirm.is_some() {
            return;
        }
        s.notice = None;
        s.mcp.error = None;
        // 新建实体，切换服务器后撤销也不会带出前一份表单内容。
        s.name = input("MCP server name", w, cx);
        s.value = input("例如 npx 或可执行文件路径", w, cx);
        let url = input("https://example.com/mcp", w, cx);
        for state in [&s.name, &s.value, &url] {
            cx.subscribe(state, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
        }
        s.mcp.editor = Some(if let Some(existing) = server {
            s.name.update(cx, |input, cx| {
                input.set_value(existing.name.clone(), w, cx)
            });
            Editor::Manage(existing)
        } else {
            Editor::Add {
                remote: false,
                url,
                args: vec![input("", w, cx)],
                env: vec![(input("键", w, cx), input("值", w, cx))],
                env_vars: vec![input("", w, cx)],
                cwd: input("默认为项目目录", w, cx),
            }
        });
        s.name.update(cx, |input, cx| input.focus(w, cx));
        cx.notify();
    }

    fn edit_server_rows(
        &mut self,
        kind: Rows,
        remove: Option<usize>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(s) = &mut self.ui.settings else {
            return;
        };
        if s.busy {
            return;
        }
        let Some(Editor::Add {
            args,
            env,
            env_vars,
            ..
        }) = &mut s.mcp.editor
        else {
            return;
        };
        if let Some(i) = remove {
            match kind {
                Rows::Args if i < args.len() => {
                    args.remove(i);
                }
                Rows::Env if i < env.len() => {
                    env.remove(i);
                }
                Rows::Forward if i < env_vars.len() => {
                    env_vars.remove(i);
                }
                _ => return,
            }
            w.focus(&self.ui.focus, cx);
        } else {
            let first = input(if matches!(kind, Rows::Env) { "键" } else { "" }, w, cx);
            first.update(cx, |state, cx| state.focus(w, cx));
            match kind {
                Rows::Args => args.push(first),
                Rows::Env => env.push((first, input("值", w, cx))),
                Rows::Forward => env_vars.push(first),
            }
        }
        cx.notify();
    }

    fn save_server(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = &self.ui.settings else { return };
        if s.busy || s.confirm.is_some() {
            return;
        }
        let trimmed = |input: &Text| input.read(cx).value().trim().to_owned();
        let name = trimmed(&s.name);
        let job = match &s.mcp.editor {
            Some(Editor::Manage(server)) => Job::RenameServer(server.clone(), name),
            Some(Editor::Add {
                remote: true, url, ..
            }) => Job::AddServer(name, ServerTransport::Remote { url: trimmed(url) }),
            Some(Editor::Add {
                args,
                env,
                env_vars,
                cwd,
                ..
            }) => {
                let cwd = trimmed(cwd);
                let spec = ServerTransport::LocalOptions {
                    command: trimmed(&s.value),
                    args: args
                        .iter()
                        .map(|a| a.read(cx).value().to_string())
                        .filter(|v| !v.trim().is_empty())
                        .collect(),
                    env: env
                        .iter()
                        .map(|(k, v)| (trimmed(k), v.read(cx).value().to_string()))
                        .filter(|(k, v)| !k.is_empty() || !v.is_empty())
                        .collect(),
                    env_vars: env_vars
                        .iter()
                        .map(trimmed)
                        .filter(|v| !v.is_empty())
                        .collect(),
                    cwd: (!cwd.is_empty()).then_some(cwd),
                };
                Job::AddServer(name, spec)
            }
            None => return,
        };
        super::project::run_job(self, job, w, cx);
    }

    pub(super) fn server_editor(
        &self,
        s: &Settings,
        editor: &Editor,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let busy = s.busy || s.confirm.is_some();
        let compact = w.viewport_size().height < px(660.);
        let (title, action) = match editor {
            Editor::Add { .. } => ("连接至自定义 MCP", "add-server"),
            Editor::Manage(_) => ("服务器设置", "rename-server"),
        };
        let back = control("back-servers", p)
            .gap_1()
            .h(px(26.))
            .text_color(p.muted)
            .child(icon("arrow-left", 15.))
            .child("返回")
            .on_click(cx.listener(|this, _, w, cx| {
                super::cancel_view(this, w, cx);
            }))
            .test_support();
        let mut form = column()
            .text_size(px(13.))
            .line_height(px(20.))
            .child(row().child(back))
            .child(heading(title).mt(px(if compact { 8. } else { 20. })))
            .child(
                row().mt_1().child(
                    hit("server-docs")
                        .h(px(22.))
                        .px_0()
                        .gap_1()
                        .text_color(p.muted)
                        .hover(move |el| el.text_color(p.text))
                        .child("文档")
                        .child(icon("globe", 11.))
                        .on_click(|_, _, cx| cx.open_url("https://modelcontextprotocol.io/")),
                ),
            )
            .child(
                col()
                    .mt(px(if compact { 12. } else { 30. }))
                    .gap(px(6.))
                    .pb_3()
                    .child(label("名称"))
                    .child(row().child(field("server-name", &s.name, busy, p))),
            );
        let mut actions = row().w_full().gap_3().flex_shrink_0().justify_end();
        let mut disabled = busy || s.name.read(cx).value().trim().is_empty();
        match editor {
            Editor::Add {
                remote,
                url,
                args,
                env,
                env_vars,
                cwd,
            } => {
                form = form.child(transport_picker(*remote, p, cx));
                if *remote {
                    disabled |= url.read(cx).value().trim().is_empty();
                    form = form.child(
                        col()
                            .gap(px(6.))
                            .child(label("URL"))
                            .child(row().child(field("server-url", url, busy, p))),
                    );
                } else {
                    disabled |= s.value.read(cx).value().trim().is_empty();
                    form = form
                        .child(
                            col()
                                .gap(px(6.))
                                .pb_3()
                                .child(label("启动命令"))
                                .child(row().child(field("server-command", &s.value, busy, p))),
                        )
                        .child(Rows::Args.fields(args.iter().map(|arg| (arg, None)), busy, p, cx))
                        .child(Rows::Env.fields(env.iter().map(|(k, v)| (k, Some(v))), busy, p, cx))
                        .child(Rows::Forward.fields(
                            env_vars.iter().map(|v| (v, None)),
                            busy,
                            p,
                            cx,
                        ))
                        .child(section("工作目录", p).pb_0().child(row().child(field(
                            "server-cwd",
                            cwd,
                            busy,
                            p,
                        ))));
                }
                actions = actions.child(
                    hint("配置将写入项目的 mcp_servers.json。请勿填写密钥。", p)
                        .flex_1()
                        .min_w_0(),
                );
            }
            Editor::Manage(server) => {
                disabled |= s.name.read(cx).value().trim() == server.name;
                for (title, value) in [
                    ("类型", transport(server.remote)),
                    (
                        "项目配置",
                        if server.enabled {
                            "已启用"
                        } else {
                            "已停用"
                        },
                    ),
                ] {
                    form = form.child(
                        row()
                            .border_t_1()
                            .border_color(p.line)
                            .py_3()
                            .justify_between()
                            .child(label(title))
                            .child(hint(value, p)),
                    );
                }
                form = form.child(hint(
                    "重命名会保留原有连接配置。要更改连接参数，请编辑项目的 mcp_servers.json。",
                    p,
                ));
                let current = server.clone();
                actions = actions
                    .child(
                        control("delete-server", p)
                            .text_color(p.bad)
                            .child(icon("trash", 15.))
                            .child("移除服务器")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &mut this.ui.settings
                                    && !s.busy
                                {
                                    s.confirm = Some(Confirmation::RemoveServer(current.clone()));
                                    cx.notify();
                                }
                            }))
                            .test_support(),
                    )
                    .child(div().flex_1());
            }
        }
        actions = actions.child(
            primary(action, if s.busy { "保存中…" } else { "保存" }, p)
                .h(px(28.))
                .px_2()
                .rounded(px(9.))
                .when(disabled, |el| el.opacity(0.42).cursor_default())
                .when(!disabled, |el| {
                    el.on_click(cx.listener(|this, _, w, cx| this.save_server(w, cx)))
                })
                .test_support(),
        );
        let mut footer = column().gap_2().py_3().text_size(px(13.));
        if let Some(msg) = &s.mcp.error {
            footer = footer.child(hint(msg.clone(), p).text_color(p.bad));
        }
        if s.confirm.is_none() {
            footer = footer.child(actions);
        }
        // 短窗口固定操作区，让输入项保持可滚动。
        let dock = compact
            || w.viewport_size().width < px(850.)
            || matches!(editor, Editor::Add { remote: false, .. })
                && w.viewport_size().height < px(1110.);
        let area = col().w_full().flex_1();
        let scroll = col()
            .id("server-editor")
            .flex_1()
            .px_6()
            .items_center()
            .overflow_y_scroll()
            .test_support();
        if dock {
            area.child(scroll.child(form.pb_4())).child(
                col()
                    .flex_shrink_0()
                    .items_center()
                    .px_6()
                    .border_t_1()
                    .border_color(p.line)
                    .child(footer),
            )
        } else {
            area.child(scroll.child(form).child(footer))
        }
    }
}

fn transport_picker(remote: bool, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let mut picker = row()
        .border_t_1()
        .border_color(p.line.opacity(0.65))
        .pt_3()
        .pb_8()
        .child(
            col()
                .flex_1()
                .gap(px(2.))
                .child(label("类型"))
                .child(hint("应用连接到此 MCP 服务器的方式", p)),
        );
    for (id, value) in [("local-server", false), ("remote-server", true)] {
        picker = picker.child(
            control(id, p)
                .h(px(28.))
                .rounded(px(10.))
                .when(remote == value, |el| el.bg(p.text.opacity(0.06)))
                .when(remote != value, |el| el.text_color(p.muted))
                .child(transport(value))
                .on_click(cx.listener(move |this, _, w, cx| {
                    if let Some(s) = &mut this.ui.settings
                        && !s.busy
                        && let Some(Editor::Add { remote, url, .. }) = &mut s.mcp.editor
                    {
                        *remote = value;
                        s.mcp.error = None;
                        let input = if value { &*url } else { &s.value };
                        input.update(cx, |state, cx| state.focus(w, cx));
                        cx.notify();
                    }
                }))
                .test_support(),
        );
    }
    picker
}

impl Rows {
    fn fields<'a>(
        self,
        values: impl Iterator<Item = (&'a Text, Option<&'a Text>)>,
        busy: bool,
        p: Palette,
        cx: &mut Context<Goldesk>,
    ) -> Div {
        let (title, id, add, remove, action) = match self {
            Self::Args => ("参数", "server-arg", "add-arg", "remove-arg", "添加参数"),
            Self::Env => (
                "环境变量",
                "server-env-key",
                "add-env",
                "remove-env",
                "添加环境变量",
            ),
            Self::Forward => (
                "环境变量传递",
                "server-env-var",
                "add-env-var",
                "remove-env-var",
                "添加变量",
            ),
        };
        let mut fields = section(title, p);
        for (i, (first, second)) in values.enumerate() {
            fields = fields.child(
                row()
                    .gap_2()
                    .child(field((id, i), first, busy, p))
                    .when_some(second, |el, value| {
                        el.child(field(("server-env-value", i), value, busy, p))
                    })
                    .child(
                        button((remove, i), "trash", "移除此项", p)
                            .size(px(24.))
                            .text_color(p.muted)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.edit_server_rows(self, Some(i), w, cx)
                            }))
                            .test_support(),
                    ),
            );
        }
        fields.child(
            control(add, p)
                .w_full()
                .h(px(28.))
                .bg(p.text.opacity(0.05))
                .text_color(p.muted)
                .justify_center()
                .gap_1()
                .child(icon("plus", 14.))
                .child(action)
                .on_click(
                    cx.listener(move |this, _, w, cx| this.edit_server_rows(self, None, w, cx)),
                )
                .test_support(),
        )
    }
}
