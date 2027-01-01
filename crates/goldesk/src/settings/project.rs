use goldbot_core::{
    ManagedSkill, MemoryEntry, MemorySource, ProjectConfiguration, ServerSetting, ServerTransport,
};
use gpui_kit::*;

use super::{Goldesk, Page, Settings};

pub(super) enum Job {
    Load,
    SetMemory(bool),
    AddNote(String, Option<MemorySource>),
    RemoveNote(MemoryEntry),
    Activate(MemoryEntry),
    Pin(MemoryEntry),
    Replace(MemoryEntry, String, Option<MemorySource>),
    Locate(MemorySource),
    AddServer(String, ServerTransport),
    RenameServer(ServerSetting, String),
    Server(ServerSetting, Option<bool>),
    Toggle(ManagedSkill),
    Write(String, Option<ManagedSkill>, String),
}

enum List {
    Memory(Vec<MemoryEntry>),
    Located(MemorySource),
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
        Job::Load | Job::SetMemory(_) => Ok(()),
        Job::AddNote(text, source) => {
            if text.trim().is_empty() || text.chars().count() > 120 {
                return Err("请填写 1 至 120 个字符".into());
            }
            if MemorySource::sensitive(&text) {
                return Err("请移除凭据再保存".into());
            }
            let saved = match source {
                Some(source) => config.save_memory_from(&text, source),
                None => config.memory().append_memory(&text),
            };
            if !saved.map_err(|e| e.to_string())? {
                return Err("内容为空或记忆已存在，未更改原来源或状态".into());
            }
            Ok(())
        }
        Job::RemoveNote(note) => config.memory().remove_entry(&note),
        Job::Activate(note) => config.memory().set_active(&note, !note.active),
        Job::Pin(note) => config.memory().set_pinned(&note, !note.pinned),
        Job::Replace(old, text, source) => config.replace_memory(&old, &text, source),
        Job::Locate(source) => {
            config
                .check_memory_source(&source)
                .map_err(|e| e.to_string())?;
            return Ok((List::Located(source), None));
        }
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
        _ => List::Memory(config.memory().entries().map_err(|e| e.to_string())?),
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

pub(super) fn run_job(desk: &mut Goldesk, job: Job, w: &mut Window, cx: &mut Context<Goldesk>) {
    let Some(handle) = desk.chat().map(|c| c.handle.clone()) else {
        return;
    };
    let cwd = handle.cwd().to_owned();
    let Some(s) = &mut desk.ui.settings else {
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
    let local_mcp = matches!(desk.mcp, goldbot_core::McpPolicy::Local);
    let clear = page != Page::Memory
        || matches!(job, Job::AddNote(..) | Job::Replace(..) | Job::SetMemory(_));
    let engine = desk.engine.clone();
    let origin = cwd.clone();
    let task = cx.background_spawn(async move {
        if let Job::SetMemory(enabled) = job {
            handle
                .set_use_memory(enabled)
                .await
                .map_err(|_| "无法更新项目记忆开关".to_owned())?;
        } else if matches!(job, Job::Load) && page == Page::Memory {
            handle
                .refresh_memory()
                .await
                .map_err(|_| "无法读取项目记忆开关".to_owned())?;
        }
        let config = engine
            .project_configuration(&cwd)
            .map_err(|e| e.to_string())?;
        perform(&config, job, page, local_mcp)
    });
    cx.spawn_in(w, async move |this, cx| {
        let result = task.await;
        let _ = this.update_in(cx, |desk, w, cx| {
            if desk.chat().is_none_or(|c| c.handle.cwd() != origin) {
                desk.ui.settings = None;
                cx.notify();
                return;
            }
            if let Some(s) = &mut desk.ui.settings {
                s.busy = false;
                match result {
                    Ok((data, notice)) => {
                        match data {
                            List::Located(source) => {
                                desk.open_memory_source(origin, source, w, cx);
                                return;
                            }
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
                        if clear {
                            s.memory_draft = None;
                            s.clear(w, cx);
                        }
                        if notice.is_some() || s.memory_draft.is_none() {
                            s.notice = notice;
                        }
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
