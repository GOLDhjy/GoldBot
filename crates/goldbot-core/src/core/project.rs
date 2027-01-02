//! 桌面与其他本地宿主的项目配置。仅管理工作区内的 MCP 和技能，不修改第三方全局配置。
use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};

use super::{CoreEngine, configuration::endpoint};
use crate::{
    memory::project::ProjectStore,
    paths::sha256,
    tools::{atomic_file, mcp, skills, workspace_path},
};

#[derive(Clone)]
pub struct ProjectConfiguration {
    root: PathBuf,
    data: PathBuf,
    inherit_user_mcp: bool,
}

#[derive(Clone)]
pub struct ManagedSkill {
    pub name: String,
    pub enabled: bool,
    pub description: String,
    pub source: String,
}

#[derive(Clone)]
pub struct ServerSetting {
    pub name: String,
    pub enabled: bool,
    pub remote: bool,
    revision: [u8; 32],
}

pub enum ServerTransport {
    Local {
        command: String,
        args: Vec<String>,
    },
    LocalOptions {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        env_vars: Vec<String>,
        cwd: Option<String>,
    },
    Remote {
        url: String,
    },
}

impl CoreEngine {
    pub fn project_configuration(&self, cwd: &Path) -> Result<ProjectConfiguration> {
        let root = crate::session::workspace(cwd)?;
        Ok(ProjectConfiguration {
            root,
            data: self.data_dir().to_owned(),
            inherit_user_mcp: self.inherit_user_mcp,
        })
    }
}

fn managed_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let resolved = workspace_path(root, relative).context("配置路径超出项目范围")?;
    ensure!(
        resolved == root.join(relative) && !resolved.is_symlink(),
        "不能通过链接修改配置"
    );
    Ok(resolved)
}

fn key_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn validate_server_name(name: &str) -> Result<()> {
    ensure!(
        key_valid(&name.replace('_', "-")) && !matches!(name, "mcp" | "mcpServers"),
        "服务名支持英文、数字、连字符和下划线"
    );
    Ok(())
}

fn local_server(command: &str, args: &[String]) -> Result<Value> {
    ensure!(
        !command.trim().is_empty()
            && !command.chars().any(char::is_control)
            && args.iter().all(|s| !s.contains('\0')),
        "请填写可执行文件与有效参数"
    );
    Ok(json!({"type":"local","command":command.trim(),"args":args,"enabled":true}))
}

fn read_config(path: &Path) -> Result<Option<String>> {
    let metadata = match path.metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("无法打开项目配置"),
    };
    ensure!(
        metadata.is_file() && metadata.len() <= 1024 * 1024,
        "仅支持 1 MiB 内的项目配置"
    );
    Ok(Some(fs::read_to_string(path).context("无法读取项目配置")?))
}

struct ServerFile {
    path: PathBuf,
    raw: Option<String>,
    root: Value,
    wrapper: Option<&'static str>,
}

impl ServerFile {
    fn entries(&mut self) -> Result<&mut Map<String, Value>> {
        let map = if let Some(key) = self.wrapper {
            &mut self.root[key]
        } else {
            &mut self.root
        };
        map.as_object_mut().context("项目 MCP 配置需要 JSON 对象")
    }

    fn current_server(&mut self, current: &ServerSetting) -> Result<&mut Value> {
        let value = self
            .entries()?
            .get_mut(&current.name)
            .context("服务已被移除")?;
        ensure!(
            current.revision == sha256(value.to_string().as_bytes()),
            "服务已更新，请刷新"
        );
        Ok(value)
    }

    fn write(self) -> Result<()> {
        let text = serde_json::to_string_pretty(&self.root)? + "\n";
        ensure!(mcp::valid_config(&text), "无法解析新的 MCP 配置");
        atomic_file::replace(&self.path, self.raw.as_deref(), &text)
            .context("MCP 配置保存失败，请刷新后重试")
    }
}

fn source_matches_turn(source: &crate::MemorySource, turn: &crate::Turn) -> bool {
    match source.message {
        crate::MemoryMessage::User(index) => turn
            .events
            .iter()
            .filter_map(|event| match event {
                crate::HistoryEvent::User { text } => Some(text),
                _ => None,
            })
            .nth(index)
            .is_some_and(|text| source.matches(text)),
        crate::MemoryMessage::Final if turn.status == crate::TurnStatus::Completed => {
            // 流式正文可能分块。独立压缩事件可在答复之后追加。
            let mut events = turn
                .events
                .iter()
                .rev()
                .skip_while(|event| matches!(event, crate::HistoryEvent::Compaction { .. }));
            let mut chunks = vec![];
            for event in &mut events {
                match event {
                    crate::HistoryEvent::Assistant { text } => chunks.push(text.as_str()),
                    crate::HistoryEvent::Todo { .. }
                    | crate::HistoryEvent::ToolUpdate { .. }
                    | crate::HistoryEvent::WorkerDetail { .. } => continue,
                    _ => break,
                }
            }
            chunks.reverse();
            source.matches(&chunks.concat())
        }
        _ => false,
    }
}

impl ProjectConfiguration {
    /// 只读的外部配置清单，与项目配置、当前会话状态及本机启动偏好分别展示。
    pub fn codex_servers(&self) -> Vec<mcp::CodexServerInfo> {
        if !self.inherit_user_mcp {
            return vec![];
        }
        let Some(home) = crate::paths::home_dir() else {
            return vec![];
        };
        match read_config(&home.join(mcp::CODEX_CONFIG_FILE)) {
            Ok(Some(text)) => mcp::codex_server_info(&text),
            _ => vec![],
        }
    }

    pub(crate) fn memory(&self) -> ProjectStore {
        ProjectStore::new(&self.data, &self.root)
    }

    pub fn memory_enabled(&self) -> bool {
        self.memory().enabled()
    }

    pub fn memory_entries(&self) -> Result<Vec<crate::MemoryEntry>> {
        self.memory().entries()
    }

    pub fn memory_notes(&self) -> Result<Vec<String>> {
        self.memory().notes()
    }

    pub fn memory_path_display(&self) -> String {
        self.memory().memory_path_display()
    }

    pub fn append_memory(&self, note: &str) -> Result<bool> {
        self.memory().append_memory(note)
    }

    pub fn remove_memory(&self, entry: &crate::MemoryEntry) -> Result<()> {
        self.memory().remove_entry(entry)
    }

    pub fn set_memory_active(&self, entry: &crate::MemoryEntry, active: bool) -> Result<()> {
        self.memory().set_active(entry, active)
    }

    pub fn set_memory_pinned(&self, entry: &crate::MemoryEntry, pinned: bool) -> Result<()> {
        self.memory().set_pinned(entry, pinned)
    }

    /// 仅检查本项目已提交的那条消息，归档、已删除或内容变更时不猜测候选项。
    pub fn check_memory_source(&self, source: &crate::MemorySource) -> Result<()> {
        ensure!(self.memory().enabled(), "当前项目未开启记忆");
        let error = "来源消息不可用，可能已删除、归档或不属于此项目";
        let turns = crate::session::SessionManager::new(self.data.clone())
            .read_saved_history(&self.root, &source.session_id)
            .map_err(|_| anyhow::anyhow!(error))?;
        ensure!(
            turns
                .get(source.turn)
                .is_some_and(|turn| source_matches_turn(source, turn)),
            error
        );
        Ok(())
    }

    pub fn save_memory_from(&self, note: &str, source: crate::MemorySource) -> Result<bool> {
        ensure!(
            !note.trim().is_empty() && note.chars().count() <= 120,
            "请填写 1 至 120 个字符"
        );
        ensure!(!crate::MemorySource::sensitive(note), "请移除凭据再保存");
        self.check_memory_source(&source)?;
        self.memory().append(note, Some(source))
    }

    /// 手动替换没有对话来源；从消息发起替换时复核新来源。两种方式都保留原条目。
    pub fn replace_memory(
        &self,
        old: &crate::MemoryEntry,
        note: &str,
        source: Option<crate::MemorySource>,
    ) -> Result<()> {
        if let Some(source) = &source {
            self.check_memory_source(source)?;
        }
        self.memory().replace_entry(old, note, source)
    }

    /// 返回当前项目的可读记忆摘要文本（供前端 `/memory` 等命令展示）。
    pub fn memory_message(&self) -> Option<String> {
        self.memory().build_memory_message(None)
    }

    fn server_file(&self) -> Result<ServerFile> {
        let path = managed_path(&self.root, "mcp_servers.json")?;
        let raw = read_config(&path)?;
        let text = raw
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(r#"{"mcpServers":{}}"#);
        ensure!(mcp::valid_config(text), "现有 MCP 配置格式无效，未修改");
        let root: Value = serde_json::from_str(text).context("无法解析 MCP 配置")?;
        let wrapper = ["mcp", "mcpServers"]
            .into_iter()
            .find(|k| root.get(k).is_some_and(Value::is_object));
        Ok(ServerFile {
            path,
            raw,
            root,
            wrapper,
        })
    }

    /// 不把环境变量、请求头、命令行参数等敏感内容带到界面。
    pub fn servers(&self) -> Result<Vec<ServerSetting>> {
        Ok(self
            .server_file()?
            .entries()?
            .iter()
            .map(|(name, s)| ServerSetting {
                name: name.clone(),
                enabled: s.is_object() && s["enabled"].as_bool().unwrap_or(true),
                remote: s["type"].as_str() == Some("remote"),
                revision: sha256(s.to_string().as_bytes()),
            })
            .collect())
    }

    pub fn add_server(&self, name: &str, transport: ServerTransport) -> Result<()> {
        validate_server_name(name)?;
        let mut file = self.server_file()?;
        let entries = file.entries()?;
        ensure!(!entries.contains_key(name), "该服务名已存在");
        let server = match transport {
            ServerTransport::Remote { url } => {
                json!({"type":"remote","url":endpoint(&url)?,"enabled":true})
            }
            ServerTransport::Local { command, args } => local_server(&command, &args)?,
            ServerTransport::LocalOptions {
                command,
                args,
                env,
                env_vars,
                cwd,
            } => {
                let mut server = local_server(&command, &args)?;
                mcp::validate_env_names(env.iter().map(|(k, _)| k).chain(&env_vars))?;
                ensure!(
                    env.iter().all(|(_, v)| !v.chars().any(char::is_control)),
                    "环境变量值不能包含控制字符"
                );
                if !env.is_empty() {
                    server["env"] = Value::Object(
                        env.into_iter()
                            .map(|(k, v)| (k, Value::String(v)))
                            .collect(),
                    );
                }
                if !env_vars.is_empty() {
                    server["env_vars"] = json!(env_vars);
                }
                if let Some(path) = cwd {
                    ensure!(
                        !path.chars().any(char::is_control),
                        "工作目录不能包含控制字符"
                    );
                    let path = path.trim();
                    if !path.is_empty() {
                        ensure!(self.root.join(path).is_dir(), "请选择有效的工作目录");
                        server["cwd"] = json!(path);
                    }
                }
                server
            }
        };
        entries.insert(name.into(), server);
        file.write()
    }

    /// 仅修改项目配置的键名，保留未展示的连接参数和凭据。
    pub fn rename_server(&self, current: &ServerSetting, name: &str) -> Result<()> {
        validate_server_name(name)?;
        let mut file = self.server_file()?;
        file.current_server(current)?;
        if name == current.name {
            return Ok(());
        }
        let entries = file.entries()?;
        ensure!(!entries.contains_key(name), "该服务名已存在");
        let value = entries.remove(&current.name).context("服务已被移除")?;
        entries.insert(name.into(), value);
        file.write()
    }

    /// Some 为启停，None 为移除。只更改选中的服务，并保留同一文件的其他字段。
    pub fn change_server(&self, current: &ServerSetting, enabled: Option<bool>) -> Result<()> {
        let mut file = self.server_file()?;
        let value = file.current_server(current)?;
        if let Some(enabled) = enabled {
            ensure!(value.is_object(), "此服务缺少配置，请重新添加");
            value["enabled"] = json!(enabled);
        } else {
            file.entries()?.remove(&current.name);
        }
        file.write()
    }

    fn skill_path(&self, name: &str, enabled: bool) -> Result<PathBuf> {
        ensure!(key_valid(name), "技能名支持英文、数字和连字符");
        let suffix = if enabled { "" } else { ".disabled" };
        managed_path(
            &self.root,
            &format!(".agents/skills/{name}/SKILL.md{suffix}"),
        )
    }

    pub fn skills(&self) -> Result<Vec<ManagedSkill>> {
        let dir = managed_path(&self.root, ".agents/skills")?;
        if !dir.exists() {
            return Ok(vec![]);
        }
        let mut list = Vec::new();
        for entry in fs::read_dir(dir)?.flatten() {
            let Some(name) = entry
                .file_name()
                .into_string()
                .ok()
                .filter(|s| key_valid(s))
            else {
                continue;
            };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            for enabled in [true, false] {
                let path = self.skill_path(&name, enabled)?;
                let Some(source) = read_config(&path)? else {
                    continue;
                };
                let description = skills::parse_frontmatter(&source)
                    .and_then(|(m, _)| m.get("description").cloned())
                    .unwrap_or_default();
                list.push(ManagedSkill {
                    name: name.clone(),
                    source,
                    enabled,
                    description,
                });
            }
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }

    pub fn write_skill(
        &self,
        name: &str,
        previous: Option<&ManagedSkill>,
        source: &str,
    ) -> Result<()> {
        let path = self.skill_path(name, previous.is_none_or(|s| s.enabled))?;
        ensure!(source.len() <= 1024 * 1024, "技能文件超过 1 MiB");
        let (meta, body) = skills::parse_frontmatter(source).context("请保留技能头部的两行 ---")?;
        ensure!(
            meta.get("name").is_some_and(|v| v == name),
            "技能头部的 name 必须与目录名相同"
        );
        ensure!(!body.trim().is_empty(), "请填写技能内容");
        if let Some(skill) = previous {
            ensure!(skill.name == name, "编辑时不能更改技能名");
        } else if self.skill_path(name, false)?.exists() {
            bail!("该技能已停用，请先启用")
        }
        atomic_file::replace(&path, previous.map(|s| s.source.as_str()), source)
            .context("技能已存在或内容已更新，请刷新")
    }

    pub fn toggle_skill(&self, current: &ManagedSkill) -> Result<()> {
        let path = self.skill_path(&current.name, current.enabled)?;
        let dest = self.skill_path(&current.name, !current.enabled)?;
        ensure!(
            read_config(&path)?.as_deref() == Some(&current.source),
            "技能内容已更新，请刷新"
        );
        ensure!(!dest.exists(), "目标位置已有同名技能");
        fs::rename(path, dest).context("无法切换技能状态")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_server_options_keep_process_values_out_of_project_and_session() {
        let temp = std::env::temp_dir().join(format!("goldbot-project-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(temp.join(".git")).unwrap();
        fs::create_dir(temp.join("工作目录")).unwrap();
        let config = ProjectConfiguration {
            root: temp.canonicalize().unwrap(),
            data: temp.join("data"),
            inherit_user_mcp: false,
        };
        let path = temp.join("mcp_servers.json");
        let local = |env, env_vars, cwd| ServerTransport::LocalOptions {
            command: "example".into(),
            args: vec!["--stdio".into()],
            env,
            env_vars,
            cwd,
        };
        assert!(config.codex_servers().is_empty());
        config
            .add_server("simple", local(vec![], vec![], None))
            .unwrap();
        config
            .add_server(
                "custom",
                local(
                    vec![("LANGUAGE".into(), "zh".into())],
                    vec!["PATH".into()],
                    Some("工作目录".into()),
                ),
            )
            .unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        let data: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            data["mcpServers"]["simple"],
            json!({
                "command": "example", "args": ["--stdio"], "type": "local", "enabled": true
            })
        );
        assert_eq!(
            data["mcpServers"]["custom"],
            json!({
                "command": "example", "args": ["--stdio"], "type": "local", "enabled": true,
                "env": {"LANGUAGE": "zh"}, "env_vars": ["PATH"], "cwd": "工作目录"
            })
        );

        // 只读取待授权配置，不启动服务或继承本机其他配置。
        let (registry, pending, warnings) = mcp::McpRegistry::for_workspace_with_user_config(
            &config.root,
            &config.data,
            false,
            false,
        );
        assert!(warnings.is_empty() && !registry.has_servers());
        let pending = pending.unwrap();
        let mcp::ServerSpec::Local(spec) = &pending.servers["custom"] else {
            panic!("应保留本地 STDIO 配置")
        };
        assert_eq!(spec.env.len(), 1);
        assert_eq!(spec.env["LANGUAGE"], "zh");
        assert_eq!(spec.cwd.as_ref(), Some(&config.root.join("工作目录")));

        let pair = ("KEY".to_owned(), "value".to_owned());
        for invalid in [
            local(vec![pair.clone(), pair.clone()], vec![], None),
            local(vec![pair], vec!["KEY".into()], None),
            local(vec![], vec!["KEY".into(), "KEY".into()], None),
            local(vec![], vec!["1INVALID".into()], None),
            local(vec![("BAD=NAME".into(), "value".into())], vec![], None),
            local(vec![("KEY".into(), "secret\ntext".into())], vec![], None),
            local(vec![], vec![], Some("工作目录\r".into())),
            local(vec![], vec![], Some("mcp_servers.json".into())),
        ] {
            let error = config.add_server("invalid", invalid).unwrap_err();
            assert!(!error.to_string().contains("secret"));
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn rename_server_preserves_hidden_fields_and_rejects_conflicts() {
        let temp = std::env::temp_dir().join(format!("goldbot-project-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let config = ProjectConfiguration {
            root: temp.canonicalize().unwrap(),
            data: temp.join("data"),
            inherit_user_mcp: false,
        };
        let path = temp.join("mcp_servers.json");
        let server = json!({
            "type": "remote", "url": "https://example.invalid/mcp", "enabled": false,
            "headers": {"Authorization": "Bearer ${TOKEN}"}, "extra": 1
        });
        let original = json!({"version": 2, "mcp": {"one": server, "two": false}}).to_string();
        fs::write(&path, &original).unwrap();
        let current = config
            .servers()
            .unwrap()
            .into_iter()
            .find(|s| s.name == "one")
            .unwrap();
        for name in ["two", "", "mcp", "mcpServers", "../invalid"] {
            assert!(config.rename_server(&current, name).is_err());
        }
        config.rename_server(&current, "one").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        config.rename_server(&current, "new_name").unwrap();
        assert!(config.rename_server(&current, "another").is_err());
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved,
            json!({"version": 2, "mcp": {"new_name": server, "two": false}})
        );

        let changed = original.replace("example.invalid", "updated.invalid");
        fs::write(&path, &changed).unwrap();
        assert!(config.rename_server(&current, "stale").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), changed);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn project_memory_sources_require_committed_matching_public_messages() {
        use crate::session::{SessionContext, SessionManager, TitleGuard};
        use crate::{HistoryEvent, MemoryMessage, MemorySource, SessionSettings, TurnStatus};

        let temp = tempfile::tempdir().unwrap();
        let config = ProjectConfiguration {
            root: temp.path().canonicalize().unwrap(),
            data: temp.path().join("data"),
            inherit_user_mcp: false,
        };
        config.memory().set_enabled(true).unwrap();
        let session = SessionManager::new(config.data.clone())
            .create(config.root.clone(), SessionSettings::defaults())
            .unwrap();
        let user = MemorySource::new(session.id(), 0, MemoryMessage::User(0), "原始问题");
        session
            .begin_edit(vec![HistoryEvent::user("原始问题")])
            .unwrap();
        assert!(config.save_memory_from("未提交", user.clone()).is_err());
        session
            .record_chunk(HistoryEvent::assistant("最终"))
            .unwrap();
        session
            .record_chunk(HistoryEvent::assistant("回答"))
            .unwrap();
        session
            .finish(TurnStatus::Completed, SessionContext::default())
            .unwrap();
        let answer = MemorySource::new(session.id(), 0, MemoryMessage::Final, "最终回答");
        assert!(config.check_memory_source(&user).is_ok());
        assert!(
            config
                .save_memory_from("api_key=sample-secret", user.clone())
                .is_err()
        );
        assert!(
            config
                .save_memory_from("保留此规则", answer.clone())
                .unwrap()
        );
        assert!(!config.save_memory_from("保留此规则", user.clone()).unwrap());
        session.set_title("改名", TitleGuard::Any).unwrap();
        let store = config.memory();
        let entry = store.entries().unwrap().remove(0);
        assert_eq!(entry.source, Some(answer.clone()));
        config.check_memory_source(&answer).unwrap();
        assert!(
            !store
                .build_memory_message(None)
                .unwrap()
                .contains(session.id())
        );
        let file = fs::read_to_string(store.memory_path_display()).unwrap();
        assert!(!file.contains("原始问题") && !file.contains("最终回答"));
        store.set_active(&entry, false).unwrap();
        assert!(!config.save_memory_from("保留此规则", user).unwrap());
        assert!(store.build_memory_message(None).is_none());
        assert_eq!(store.entries().unwrap()[0].source, Some(answer.clone()));
        let wrong = MemorySource::new(session.id(), 0, MemoryMessage::Final, "不是最终回答");
        assert!(config.check_memory_source(&wrong).is_err());
        let other = ProjectConfiguration {
            root: config.data.canonicalize().unwrap(),
            ..config.clone()
        };
        assert!(other.save_memory_from("不能串读", answer.clone()).is_err());
        assert!(other.memory().entries().unwrap().is_empty());
        session.delete().unwrap();
        assert!(config.check_memory_source(&answer).is_err());
        assert_eq!(store.entries().unwrap().len(), 1);
    }

    #[test]
    fn project_editing_preserves_metadata_and_detects_external_changes() {
        let temp = std::env::temp_dir().join(format!("goldbot-project-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&temp).unwrap();
        let config = ProjectConfiguration {
            root: temp.canonicalize().unwrap(),
            data: temp.join("data"),
            inherit_user_mcp: false,
        };
        let path = temp.join("mcp_servers.json");
        fs::write(
            &path,
            r#"{"version":2,"mcpServers":{"one":{"command":"test","env":{"SAMPLE":"preserved"}}}}"#,
        )
        .unwrap();
        let st = config.servers().unwrap().remove(0);
        config.change_server(&st, Some(false)).unwrap();
        assert!(config.change_server(&st, None).is_err());
        config
            .add_server(
                "two",
                ServerTransport::Remote {
                    url: "https://example.invalid/mcp".into(),
                },
            )
            .unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("preserved") && content.contains("version"));
        let servers = config.servers().unwrap();
        assert_eq!(servers.len(), 2);
        assert!(servers.iter().any(|s| !s.enabled));
        config.change_server(&servers[0], None).unwrap();
        assert_eq!(config.servers().unwrap().len(), 1);
        let source = "---\nname: greet\ndescription: Hello\n---\nSay hello.";
        assert!(config.write_skill("../bad", None, source).is_err());
        config.write_skill("greet", None, source).unwrap();
        assert!(config.write_skill("greet", None, source).is_err());
        let old = config.skills().unwrap().remove(0);
        config.toggle_skill(&old).unwrap();
        assert!(!config.skills().unwrap()[0].enabled);
        assert!(config.write_skill("greet", Some(&old), source).is_err());
        let memory = config.memory();
        memory.set_enabled(true).unwrap();
        assert!(memory.append_memory("中文说明").unwrap());
        assert!(!memory.append_memory("中文说明").unwrap());
        memory.remove_note(&memory.notes().unwrap()[0]).unwrap();
        assert!(memory.notes().unwrap().is_empty());
        fs::remove_dir_all(temp).unwrap();
    }
}
