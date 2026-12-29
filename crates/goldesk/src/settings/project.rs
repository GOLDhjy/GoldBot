use goldbot_core::{ManagedSkill, ProjectConfiguration, ServerSetting, ServerTransport};
use gpui_kit::{component::input::Input, *};

use super::{Confirmation, Goldesk, Page, Settings, card, entry};
use crate::style::*;

pub(super) enum Job {
    Load,
    AddNote(String),
    RemoveNote(String),
    AddServer(String, ServerTransport),
    RenameServer(ServerSetting, String),
    Server(ServerSetting, Option<bool>),
    Toggle(ManagedSkill),
    Write(String, Option<ManagedSkill>, String),
}

enum List {
    Memory(Vec<String>),
    Library {
        servers: Result<Vec<ServerSetting>, String>,
        codex_servers: Vec<goldbot_core::CodexServerInfo>,
        skills: Result<Vec<ManagedSkill>, String>,
    },
}

fn perform(
    config: &ProjectConfiguration,
    job: Job,
    page: Page,
    local_mcp: bool,
) -> Result<(List, Option<String>), String> {
    let loading = matches!(job, Job::Load);
    match job {
        Job::Load => Ok(()),
        Job::AddNote(text) => {
            if text.trim().is_empty() || text.chars().count() > 120 {
                return Err("请填写 1 至 120 个字符".into());
            }
            config.memory().append_memory(&text).map(|_| ())
        }
        Job::RemoveNote(text) => config.memory().remove_note(&text),
        Job::AddServer(name, spec) => config.add_server(&name, spec),
        Job::RenameServer(server, name) => config.rename_server(&server, &name),
        Job::Server(server, enabled) => config.change_server(&server, enabled),
        Job::Toggle(skill) => config.toggle_skill(&skill),
        Job::Write(name, previous, source) => config.write_skill(&name, previous.as_ref(), &source),
    }
    .map_err(|e| e.to_string())?;
    let data = match page {
        Page::Skills | Page::Servers => List::Library {
            servers: config.servers().map_err(|e| e.to_string()),
            codex_servers: if local_mcp {
                config.codex_servers()
            } else {
                vec![]
            },
            skills: config.skills().map_err(|e| e.to_string()),
        },
        _ => List::Memory(config.memory().notes().map_err(|e| e.to_string())?),
    };
    let notice = (!loading).then(|| {
        if page == Page::Memory {
            "已更新项目记忆".into()
        } else if page == Page::Servers {
            "已保存到 mcp_servers.json。新建或重新打开会话后生效。".into()
        } else {
            "已保存。新建或重新打开会话后生效。".into()
        }
    });
    Ok((data, notice))
}

impl Goldesk {
    pub(super) fn project_job(&mut self, job: Job, w: &mut Window, cx: &mut Context<Self>) {
        let Some(cwd) = self.chat().map(|c| c.handle.cwd().to_owned()) else {
            return;
        };
        let Some(s) = &mut self.ui.settings else {
            return;
        };
        if s.busy {
            return;
        }
        s.busy = true;
        s.confirm = None;
        s.notice = None;
        s.mcp.error = None;
        let page = s.page;
        let local_mcp = matches!(self.mcp, goldbot_core::McpPolicy::Local);
        let engine = self.engine.clone();
        let task = cx.background_spawn(async move {
            let config = engine
                .project_configuration(&cwd)
                .map_err(|e| e.to_string())?;
            perform(&config, job, page, local_mcp)
        });
        cx.spawn_in(w, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |desk, w, cx| {
                if let Some(s) = &mut desk.ui.settings {
                    s.busy = false;
                    match result {
                        Ok((data, notice)) => {
                            match data {
                                List::Memory(v) => s.notes = v,
                                List::Library {
                                    servers,
                                    codex_servers,
                                    skills,
                                } => {
                                    s.codex_servers = codex_servers;
                                    s.mcp.error = servers.as_ref().err().cloned();
                                    s.skill_error = skills.as_ref().err().cloned();
                                    s.servers = servers.unwrap_or_default();
                                    s.servers.sort_by(|a, b| a.name.cmp(&b.name));
                                    s.skills = skills.unwrap_or_default();
                                    if s.mcp.close_editor() {
                                        w.focus(&desk.ui.focus, cx);
                                    }
                                }
                            }
                            s.clear(w, cx);
                            s.notice = notice;
                        }
                        Err(e) if page == Page::Servers => s.mcp.error = Some(e),
                        Err(e) => s.notice = Some(e),
                    }
                }
                desk.follow_notification(w, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn memory_form(&self, s: &Settings, p: Palette, cx: &mut Context<Self>) -> Div {
        let mut form = col().gap_4();
        let active = self.chat().unwrap().handle.snapshot().use_memory;
        form = form.child(
            card(p)
                .child(
                    entry(
                        "在当前会话中使用记忆",
                        "按项目共享，开启后在后续请求中按需注入。",
                        p,
                    )
                    .child(
                        control("use-memory", p)
                            .bg(p.rail)
                            .child(if active { "已开启" } else { "已关闭" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.request(cx, move |h| async move {
                                    h.set_use_memory(!active).await?;
                                    Ok(None)
                                });
                            })),
                    ),
                )
                .child(
                    row()
                        .gap_2()
                        .child(div().min_w_0().flex_1().child(Input::new(&s.name)))
                        .child(primary("add-memory", "添加", p).on_click(cx.listener(
                            |this, _, w, cx| {
                                let value = this
                                    .ui
                                    .settings
                                    .as_ref()
                                    .unwrap()
                                    .name
                                    .read(cx)
                                    .value()
                                    .to_string();
                                this.project_job(Job::AddNote(value), w, cx);
                            },
                        ))),
                ),
        );
        let mut list = card(p).child(format!("项目记忆  ·  {}", s.notes.len()));
        for (i, note) in s.notes.iter().enumerate() {
            list = list.child(
                row()
                    .gap_2()
                    .child(div().min_w_0().flex_1().child(note.clone()))
                    .child(
                        button(("delete-note", i), "trash", "移除这条记忆", p).on_click(
                            cx.listener(move |this, _, _, cx| {
                                if let Some(s) = &mut this.ui.settings {
                                    s.confirm = Some(Confirmation::Memory(i));
                                }
                                cx.notify();
                            }),
                        ),
                    ),
            );
        }
        form.child(list)
    }
}

impl Settings {
    pub(super) fn clear(&mut self, w: &mut Window, cx: &mut Context<Goldesk>) {
        if let Some(library) = &mut self.library {
            library.reset();
        }
        self.confirm = None;
        self.body.update(cx, |s, cx| s.set_value("", w, cx));
        self.name.update(cx, |s, cx| s.set_value("", w, cx));
        self.value.update(cx, |s, cx| s.set_value("", w, cx));
    }
}
