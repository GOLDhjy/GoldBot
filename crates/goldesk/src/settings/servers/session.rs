use goldbot_core::{McpStatusSummary, ServerSetting};
use gpui_kit::{prelude::FluentBuilder, *};

use super::{Goldesk, Job, Settings, empty, hint, label, switch, transport};
use crate::style::*;

struct SessionServer<'a> {
    name: &'a str,
    count: Option<usize>,
    tools: &'a [String],
    remote: bool,
    disabled: bool,
    ms: Option<u64>,
    tokens: Option<usize>,
}

fn session_servers<'a>(
    status: &'a McpStatusSummary,
    only_failed: bool,
    query: &'a str,
) -> impl Iterator<Item = (SessionServer<'a>, &'a str)> {
    let active = status.ok.iter().map(|(name, n)| (name, Some(*n)));
    let disabled = status.disabled.iter().map(|name| (name, None));
    let failed = status.failed.iter().map(|name| (name, None));
    active
        .chain(disabled)
        .filter(move |_| !only_failed)
        .chain(failed)
        .filter_map(move |(name, count)| {
            let tools = status
                .tools
                .get(name)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let tool_query = if query.is_empty() || name.to_lowercase().contains(query) {
                ""
            } else if tools.iter().any(|t| t.to_lowercase().contains(query)) {
                query
            } else {
                return None;
            };
            Some((
                SessionServer {
                    name,
                    count,
                    tools,
                    remote: status.remote.contains(name),
                    disabled: status.disabled.contains(name),
                    ms: status.startup_ms.get(name).copied(),
                    tokens: status.tool_tokens.get(name).copied(),
                },
                tool_query,
            ))
        })
}

fn duration(ms: u64) -> String {
    match ms {
        0 => "<1 ms".into(),
        1..=999 => format!("{ms}ms"),
        _ => format!("{:.1}秒", ms as f64 / 1000.),
    }
}

fn server_row(p: Palette) -> Div {
    row()
        .w_full()
        .flex_shrink_0()
        .gap_2()
        .border_t_1()
        .border_color(p.line.opacity(0.65))
}

fn title(name: &str, summary: Option<String>, p: Palette) -> Div {
    col()
        .flex_1()
        .gap_1()
        .py_3()
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(name.to_owned()),
        )
        .when_some(summary, |el, msg| {
            el.child(hint(msg, p).line_height(px(19.)))
        })
}

fn project_actions(i: usize, server: &ServerSetting, p: Palette, cx: &mut Context<Goldesk>) -> Div {
    let edit = server.clone();
    let toggle = server.clone();
    let enabled = server.enabled;
    row()
        .gap_2()
        .child(
            button(("manage-server", i), "settings", "管理项目服务器", p)
                .text_color(p.muted)
                .on_click(
                    cx.listener(move |this, _, w, cx| this.edit_server(Some(edit.clone()), w, cx)),
                )
                .test_support(),
        )
        .child(
            switch(
                ("enable-server", i),
                enabled,
                if enabled {
                    "停用项目服务器"
                } else {
                    "启用项目服务器"
                },
                p,
            )
            .on_click(cx.listener(move |this, _, w, cx| {
                super::project::run_job(this, Job::Server(toggle.clone(), Some(!enabled)), w, cx)
            }))
            .test_support(),
        )
}

pub(crate) fn status_popup(
    status: &McpStatusSummary,
    pending: &[String],
    p: Palette,
) -> impl IntoElement {
    let mut servers = session_servers(status, false, "").collect::<Vec<_>>();
    servers.sort_by_key(|(server, _)| (status.builtin.contains(server.name), server.name));
    let mut rows = col().id("mcp-status").w_full().flex_shrink_0();
    let mut any = false;
    for (server, _) in servers {
        any = true;
        let (glyph, state, label, tone) = server.availability(p);
        rows = rows.child(status_row(
            server.name,
            server.summary(),
            glyph,
            state,
            label,
            tone,
            p,
        ));
    }
    for name in pending.iter().filter(|name| !status.contains_server(name)) {
        any = true;
        rows = rows.child(status_row(
            name,
            Some("等待信任确认后加载".into()),
            "shield-question-mark",
            "pending",
            "待信任",
            p.warn,
            p,
        ));
    }
    if !any {
        rows = rows.child(
            row()
                .id("mcp-status-empty")
                .h(px(52.))
                .px_2()
                .text_color(p.muted)
                .child("当前会话没有已加载的 MCP 服务器")
                .test_support(),
        );
    }
    rows.test_support()
}

fn status_row(
    name: &str,
    summary: Option<String>,
    glyph: &'static str,
    state: &'static str,
    label: &'static str,
    tone: Hsla,
    p: Palette,
) -> impl IntoElement {
    row()
        .id(SharedString::from(format!("mcp-status-server-{name}")))
        .w_full()
        .min_h(px(44.))
        .flex_shrink_0()
        .gap_2()
        .border_t_1()
        .border_color(p.line.opacity(0.65))
        .px_2()
        .py_2()
        .child(icon(glyph, 15.).text_color(tone))
        .child(
            col()
                .flex_1()
                .gap_1()
                .child(div().truncate().child(name.to_owned()))
                .when_some(summary, |el, summary| {
                    el.child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(p.muted)
                            .child(summary),
                    )
                }),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "mcp-status-state-{state}-{name}"
                )))
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(tone)
                .child(label)
                .test_support(),
        )
        .test_support()
}

impl Goldesk {
    pub(super) fn server_list(
        &self,
        s: &Settings,
        status: &McpStatusSummary,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let query = s
            .mcp
            .search
            .as_ref()
            .map(|search| search.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();
        let filter = s.mcp.failures_only && !status.failed.is_empty();
        let mut matches = session_servers(status, filter, &query).collect::<Vec<_>>();
        matches.sort_by_key(|(v, _)| (status.builtin.contains(v.name), v.name));
        let mut rows = col().flex_shrink_0();
        let mut any = false;
        for (i, server) in s.servers.iter().enumerate() {
            if filter
                || status.is_project_server_linked(&server.name)
                || !server.name.to_lowercase().contains(&query)
            {
                continue;
            }
            any = true;
            let info = server.enabled.then(|| {
                format!(
                    "项目配置 · {} · 尚未在当前会话中加载",
                    transport(server.remote)
                )
            });
            rows = rows.child(
                server_row(p)
                    .min_h(px(52.))
                    .child(title(&server.name, info, p))
                    .child(project_actions(i, server, p, cx)),
            );
        }
        let mut builtins = false;
        for (i, (server, tool_query)) in matches.into_iter().enumerate() {
            if !builtins && status.builtin.contains(server.name) {
                builtins = true;
                rows = rows.child(label("内置服务器").mt_6().mb_3());
            }
            any = true;
            let expanded = s.mcp.expanded.as_deref() == Some(server.name);
            let project = s
                .servers
                .iter()
                .enumerate()
                .find(|(_, v)| v.name == server.name && status.project.contains(server.name));
            let enabled = !self
                .workspace
                .prefs
                .disabled_mcp_servers
                .contains(server.name);
            let actions = if let Some((index, v)) = project
                && enabled
                && !server.disabled
            {
                project_actions(index, v, p, cx)
            } else {
                server.actions(i, expanded, enabled, p, cx)
            };
            let name = server.name.to_owned();
            let mut item = server_row(p)
                .child(
                    row()
                        .id(("session-server", i))
                        .min_h(px(52.))
                        .flex_1()
                        .cursor_pointer()
                        .child(title(server.name, server.summary(), p))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.expand_server(&name, expanded, cx)
                        }))
                        .test_support(),
                )
                .child(actions);
            if server.disabled && enabled || !server.disabled && !enabled {
                item = item.child(icon("clock", 14.).text_color(p.muted));
            }
            rows = rows.child(item);
            if expanded || !tool_query.is_empty() {
                rows = rows.child(server.details(tool_query, p));
            }
        }
        if !filter {
            let extra = status
                .external_codex_servers(&s.codex_servers)
                .filter(|v| v.name.to_lowercase().contains(&query));
            for (i, v) in extra.enumerate() {
                if i == 0 {
                    rows = rows.child(
                        row()
                            .gap_2()
                            .mt_6()
                            .mb_3()
                            .child(label("来自 Codex"))
                            .child(hint("仅查看配置", p)),
                    );
                }
                any = true;
                let state = if !v.enabled {
                    "已停用"
                } else {
                    "未接入 Goldesk"
                };
                rows = rows.child(
                    server_row(p)
                        .min_h(px(52.))
                        .child(title(&v.name, None, p))
                        .child(hint(transport(v.remote), p))
                        .child(hint(state, p)),
                );
            }
        }
        if !any {
            rows = rows.child(empty(
                if !query.is_empty() {
                    "没有匹配的服务器或工具"
                } else if s.busy {
                    "正在读取配置…"
                } else {
                    "当前会话还没有加载 MCP 服务器"
                },
                p,
            ));
        }
        rows
    }

    fn expand_server(&mut self, name: &str, expanded: bool, cx: &mut Context<Self>) {
        if let Some(s) = &mut self.ui.settings {
            s.mcp.expanded = (!expanded).then(|| name.to_owned());
            cx.notify();
        }
    }

    fn set_server_enabled(&mut self, name: &str, enabled: bool, cx: &mut Context<Self>) {
        if enabled {
            self.workspace.prefs.disabled_mcp_servers.remove(name);
        } else {
            self.workspace
                .prefs
                .disabled_mcp_servers
                .insert(name.to_owned());
        }
        self.save_preferences();
        if let Some(s) = &mut self.ui.settings {
            s.notice = Some("已更新 Goldesk 的同名服务器设置。新建或重新打开会话后生效。".into());
        }
        cx.notify();
    }
}

impl SessionServer<'_> {
    fn availability(&self, p: Palette) -> (&'static str, &'static str, &'static str, Hsla) {
        if self.disabled {
            ("clock", "disabled", "已停用", p.muted)
        } else if self.count.is_some() {
            ("check", "available", "可用", p.good)
        } else {
            ("x", "failed", "连接失败", p.bad)
        }
    }

    fn summary(&self) -> Option<String> {
        if self.disabled {
            return None;
        }
        let elapsed = self.ms.map(duration);
        let Some(n) = self.count else {
            let time = elapsed
                .map(|value| format!("，耗时 {value}"))
                .unwrap_or_default();
            return Some(format!("启动失败{time} · 工具不可用"));
        };
        let time = elapsed
            .map(|value| format!("启动耗时 {value} · "))
            .unwrap_or_default();
        let estimate = self
            .tokens
            .map(|v| format!("（约 {v} 个 Token）"))
            .unwrap_or_default();
        Some(format!("{time}{n} 个工具{estimate}"))
    }

    fn actions(
        &self,
        i: usize,
        expanded: bool,
        enabled: bool,
        p: Palette,
        cx: &mut Context<Goldesk>,
    ) -> Div {
        let name = self.name.to_owned();
        let toggle = name.clone();
        row()
            .gap_2()
            .child(
                button(("inspect-server", i), "settings", "查看连接详情与工具", p)
                    .text_color(p.muted)
                    .when(expanded, |el| el.bg(p.user).text_color(p.text))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.expand_server(&name, expanded, cx)),
                    )
                    .test_support(),
            )
            .child(
                switch(
                    ("session-enable", i),
                    enabled,
                    "在 Goldesk 新会话中启用或停用同名服务器",
                    p,
                )
                .on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.set_server_enabled(&toggle, !enabled, cx)
                    }),
                )
                .test_support(),
            )
    }

    fn details(&self, tool_query: &str, p: Palette) -> impl IntoElement {
        let mut detail = col().id("mcp-detail").px_4().pb_3().gap_2().child(hint(
            format!("{}  ·  {}", transport(self.remote), self.name),
            p,
        ));
        if self.disabled {
            detail = detail.child(hint("此服务器在当前会话中已停用。", p));
        } else if self.count.is_none() {
            let message = if self.remote {
                "检查服务器地址、网络和鉴权配置，修正后新建或重新打开会话。"
            } else {
                "检查启动命令、参数和环境变量，确认程序可以在本机运行，再新建或重新打开会话。"
            };
            detail = detail.child(hint(message, p));
        } else if self.tools.is_empty() {
            detail = detail.child(hint("当前会话尚未从此服务器发现工具。", p));
        } else {
            let mut names = row().w_full().gap_1().flex_wrap();
            for tool in self
                .tools
                .iter()
                .filter(|tool| tool_query.is_empty() || tool.to_lowercase().contains(tool_query))
            {
                names = names.child(
                    div()
                        .max_w_full()
                        .truncate()
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.line)
                        .rounded_md()
                        .px_2()
                        .font_family(mono())
                        .text_size(px(12.))
                        .child(tool.clone()),
                );
            }
            detail = detail.child(names);
        }
        detail.test_support()
    }
}

#[cfg(test)]
mod tests {
    use super::{McpStatusSummary, session_servers};

    #[test]
    fn filter_matches_tool_names_without_changing_session_status() {
        let status = McpStatusSummary {
            ok: vec![("Blender".into(), 2), ("empty".into(), 0)],
            failed: vec!["docs".into()],
            tools: std::collections::BTreeMap::from([(
                "Blender".into(),
                vec!["get_Scene".into(), "render".into()],
            )])
            .into(),
            remote: std::collections::BTreeSet::from(["docs".into()]).into(),
            ..Default::default()
        };
        let (server, filter) = session_servers(&status, false, "scene").next().unwrap();
        assert_eq!(
            (server.name, server.count, filter),
            ("Blender", Some(2), "scene")
        );
        assert_eq!(
            session_servers(&status, false, "blen").next().unwrap().1,
            ""
        );
        assert_eq!(session_servers(&status, false, "").count(), 3);
        let failed = session_servers(&status, true, "").collect::<Vec<_>>();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].0.remote && failed[0].0.count.is_none());
        assert_eq!(session_servers(&status, true, "scene").count(), 0);
    }

    #[test]
    fn status_rows_keep_timing_failure_and_disabled_summaries() {
        let status = McpStatusSummary {
            ok: vec![("online".into(), 1)],
            failed: vec!["offline".into()],
            disabled: std::collections::BTreeSet::from(["disabled".into()]).into(),
            startup_ms: std::collections::BTreeMap::from([
                ("online".into(), 42),
                ("offline".into(), 7),
            ])
            .into(),
            ..Default::default()
        };
        let servers = session_servers(&status, false, "")
            .map(|(server, _)| server)
            .collect::<Vec<_>>();
        let server = |name| servers.iter().find(|server| server.name == name).unwrap();
        assert_eq!(
            server("online").summary().as_deref(),
            Some("启动耗时 42ms · 1 个工具")
        );
        assert_eq!(
            server("offline").summary().as_deref(),
            Some("启动失败，耗时 7ms · 工具不可用")
        );
        assert_eq!(server("disabled").summary(), None);
    }
}
