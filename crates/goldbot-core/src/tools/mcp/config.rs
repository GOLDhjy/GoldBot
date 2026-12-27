use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::PathBuf,
    time::Duration,
};

use serde::{Deserialize, de::IgnoredAny};
use serde_json::Value;

use super::{
    DEFAULT_MCP_DISCOVERY_TIMEOUT_MS, DEFAULT_MCP_SERVERS_FILENAME, ENV_MCP_DISCOVERY_TIMEOUT_MS,
    ENV_MCP_SERVERS_FILE,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum RawServerEntry {
    Disabled(bool),
    Config(RawServerConfig),
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RawServerConfig {
    #[serde(default = "default_server_type")]
    pub(super) r#type: String,
    pub(super) command: Option<RawCommand>,
    #[serde(default)]
    pub(super) args: Vec<String>,
    #[serde(default)]
    pub(super) env: HashMap<String, String>,
    #[serde(default)]
    pub(super) env_vars: Vec<String>,
    #[serde(default)]
    pub(super) headers: HashMap<String, String>,
    pub(super) cwd: Option<String>,
    #[serde(default = "default_enabled")]
    pub(super) enabled: bool,
    /// Wire format override: "line" (default) or "framed" (Content-Length/LSP style).
    pub(super) transport: Option<String>,
    #[allow(dead_code)]
    pub(super) url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum RawCommand {
    String(String),
    Array(Vec<String>),
}

fn default_server_type() -> String {
    "local".to_string()
}

fn default_enabled() -> bool {
    true
}

pub(crate) fn validate_env_names<'a>(
    names: impl Iterator<Item = &'a String>,
) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        let mut bytes = name.bytes();
        anyhow::ensure!(
            bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "环境变量名仅支持英文字母、数字和下划线，且不能以数字开头"
        );
        let key = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.clone()
        };
        anyhow::ensure!(seen.insert(key), "环境变量名不能重复或同时设为传递");
    }
    Ok(())
}

/// 只描述 Codex 源配置，不表示该服务已接入或已获运行许可。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexServerInfo {
    pub name: String,
    pub remote: bool,
    pub enabled: bool,
}

pub(crate) fn codex_server_info(text: &str) -> Vec<CodexServerInfo> {
    // 只关心命令、地址字段是否存在。忽略所有连接参数，不解析凭据引用或回传解析错误。
    #[derive(Deserialize)]
    struct Source {
        mcp_servers: BTreeMap<String, Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        command: Option<IgnoredAny>,
        url: Option<IgnoredAny>,
        #[serde(default = "default_enabled")]
        enabled: bool,
    }

    let Ok(source) = toml::from_str::<Source>(text) else {
        return vec![];
    };
    source
        .mcp_servers
        .into_iter()
        .filter(|(_, e)| e.command.is_some() || e.url.is_some())
        .map(|(name, e)| CodexServerInfo {
            name,
            remote: e.command.is_none(),
            enabled: e.enabled,
        })
        .collect()
}

/// Parse MCP server entries from a Codex-style TOML config.
/// Reads the `[mcp_servers.<name>]` tables and converts them to our internal entry map.
pub(super) fn parse_toml_mcp_servers(
    text: &str,
) -> std::result::Result<BTreeMap<String, RawServerEntry>, String> {
    let doc: toml::Value = toml::from_str(text).map_err(|e| format!("not valid TOML: {e}"))?;

    let Some(mcp_servers) = doc.get("mcp_servers").and_then(|v| v.as_table()) else {
        return Ok(BTreeMap::new());
    };

    let mut out = BTreeMap::new();
    for (name, val) in mcp_servers {
        let Some(table) = val.as_table() else {
            continue;
        };

        // Skip remote servers (have `url` but no `command`).
        if table.contains_key("url") && !table.contains_key("command") {
            continue;
        }

        let command = match table.get("command").and_then(|v| v.as_str()) {
            Some(s) if !s.trim().is_empty() => Some(RawCommand::String(s.trim().to_string())),
            _ => None,
        };
        let mut args: Vec<String> = table
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        // Codex configs often omit -y; add it so npx doesn't hang waiting for input.
        if matches!(&command, Some(RawCommand::String(s)) if s == "npx")
            && !args.iter().any(|a| a == "-y")
        {
            args.insert(0, "-y".to_string());
        }
        let env: HashMap<String, String> = table
            .get("env")
            .and_then(|v| v.as_table())
            .map(|t| {
                t.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let env_vars = table
            .get("env_vars")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        let cwd: Option<String> = table
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let enabled = table
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        out.insert(
            name.clone(),
            RawServerEntry::Config(RawServerConfig {
                r#type: "local".to_string(),
                command,
                args,
                env,
                env_vars,
                headers: HashMap::new(),
                cwd,
                enabled,
                transport: None,
                url: None,
            }),
        );
    }
    Ok(out)
}

pub(super) fn walk_to_git_root_mcp(start: &std::path::Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = start.to_path_buf();
    loop {
        dirs.push(cur.clone());
        if cur.join(".git").exists() {
            break;
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
    dirs
}

#[derive(Clone, Copy)]
pub(super) enum JsonConfigKind {
    Dedicated,
    Settings,
}

impl JsonConfigKind {
    pub(super) fn parse(
        self,
        raw: &str,
    ) -> std::result::Result<BTreeMap<String, RawServerEntry>, String> {
        let mut value: Value =
            serde_json::from_str(raw).map_err(|e| format!("not valid JSON: {e}"))?;
        let Some(root) = value.as_object_mut() else {
            return Err("top-level JSON must be an object".to_string());
        };
        let inner = ["mcp", "mcpServers"]
            .into_iter()
            .find_map(|key| root.get_mut(key).filter(|v| v.is_object()).map(Value::take));
        if let Some(servers) = inner {
            value = servers;
        } else if matches!(self, Self::Settings) {
            if root.contains_key("mcp") || root.contains_key("mcpServers") {
                return Err("MCP server list must be an object".to_string());
            }
            return Ok(BTreeMap::new());
        }
        serde_json::from_value(value).map_err(|e| format!("unsupported config shape: {e}"))
    }
}

pub(super) fn parse_server_entries(
    raw: &str,
) -> std::result::Result<BTreeMap<String, RawServerEntry>, String> {
    JsonConfigKind::Dedicated.parse(raw)
}

pub(super) fn extract_local_command_and_args(
    cfg: &RawServerConfig,
) -> Option<(String, Vec<String>)> {
    let mut args = Vec::new();
    let command = match cfg.command.as_ref()? {
        RawCommand::String(cmd) => {
            let trimmed = cmd.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.to_string()
        }
        RawCommand::Array(parts) => {
            let mut iter = parts
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let command = iter.next()?;
            args.extend(iter);
            command
        }
    };

    args.extend(
        cfg.args
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    );

    Some((command, args))
}

/// 写入本地 MCP 服务配置，保留其他服务及外层配置。
pub fn create_mcp_server(name: &str, config: &serde_json::Value) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, bail};

    if name.trim().is_empty() {
        bail!("MCP server name must not be empty");
    }
    if !config.is_object() {
        bail!("MCP server config must be a JSON object");
    }
    if config.get("command").is_none() {
        bail!("MCP server config requires a `command` field");
    }

    let path = resolve_mcp_servers_file_path();

    // 配置不可读或格式异常时保留原文件，避免添加单个服务覆盖全部已有配置。
    let mut root: serde_json::Map<String, Value> = match fs::read_to_string(&path) {
        Ok(text) if text.trim().is_empty() => Default::default(),
        Ok(text) => serde_json::from_str(&text).context("MCP 配置必须是有效的 JSON 对象")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(error) => return Err(error).context("无法读取已有 MCP 配置"),
    };

    // Normalise into canonical format: command array, explicit type + enabled.
    let mut spec = config.as_object().cloned().unwrap_or_default();
    spec.remove("name");

    // Merge `command` (string or array) + `args` into a single command array.
    let cmd_val = spec.remove("command");
    let args_val = spec.remove("args");
    let mut cmd_parts: Vec<serde_json::Value> = match &cmd_val {
        Some(serde_json::Value::Array(arr)) => arr.clone(),
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            vec![serde_json::Value::String(s.clone())]
        }
        _ => vec![],
    };
    if let Some(serde_json::Value::Array(extra)) = args_val {
        cmd_parts.extend(extra);
    }
    spec.insert("command".to_string(), serde_json::Value::Array(cmd_parts));

    // Always write type and enabled explicitly.
    spec.insert(
        "type".to_string(),
        serde_json::Value::String("local".to_string()),
    );
    spec.insert("enabled".to_string(), serde_json::Value::Bool(true));

    // Remove empty env / headers.
    for key in &["env", "headers"] {
        if spec
            .get(*key)
            .and_then(|v| v.as_object())
            .map_or(false, |m| m.is_empty())
        {
            spec.remove(*key);
        }
    }

    let spec_value = serde_json::Value::Object(spec);

    // Insert server at the right level (handle mcpServers/mcp wrappers).
    if let Some(inner) = root.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
        inner.insert(name.to_string(), spec_value);
    } else if let Some(inner) = root.get_mut("mcp").and_then(|v| v.as_object_mut()) {
        inner.insert(name.to_string(), spec_value);
    } else {
        root.insert(name.to_string(), spec_value);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config dir `{}`", parent.display()))?;
    }
    fs::write(
        &path,
        serde_json::to_string_pretty(&serde_json::Value::Object(root))?,
    )
    .with_context(|| format!("failed to write MCP config `{}`", path.display()))?;

    Ok(path)
}

fn resolve_mcp_servers_file_path() -> PathBuf {
    if let Some(path) = crate::agent::credentials::resolve_env(ENV_MCP_SERVERS_FILE) {
        let p = PathBuf::from(path);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }

    crate::paths::data_dir().join(DEFAULT_MCP_SERVERS_FILENAME)
}

pub(super) fn mcp_discovery_timeout() -> Duration {
    let ms = crate::agent::credentials::resolve_env(ENV_MCP_DISCOVERY_TIMEOUT_MS)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MCP_DISCOVERY_TIMEOUT_MS);
    Duration::from_millis(ms)
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    #[test]
    fn codex_metadata_includes_remote_and_disabled_without_connection_details() {
        let input = r#"
            [other]
            ignored = "private"
            [mcp_servers.local]
            command = "private-command"
            args = ["private-argument"]
            env = { TOKEN = "private-value" }
            [mcp_servers."remote-name"]
            url = "https://example.invalid/private"
            enabled = false
            [mcp_servers."remote-name".http_headers]
            Authorization = "private-header"
            [mcp_servers.incomplete]
            enabled = true
        "#;
        assert_eq!(
            codex_server_info(input),
            vec![
                CodexServerInfo {
                    name: "local".into(),
                    remote: false,
                    enabled: true
                },
                CodexServerInfo {
                    name: "remote-name".into(),
                    remote: true,
                    enabled: false
                },
            ]
        );
        assert!(codex_server_info("[mcp_servers.bad").is_empty());
        assert!(codex_server_info("[other]").is_empty());
    }
}
