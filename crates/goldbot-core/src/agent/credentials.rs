//! 统一管理本机模型密钥：优先读取进程内线程安全覆盖表，再回退环境变量，避免运行期 `unsafe set_var`。

use std::{
    collections::HashMap,
    path::Path,
    sync::{OnceLock, RwLock},
};

use anyhow::{Context, Result, bail};

fn runtime_keys() -> &'static RwLock<HashMap<String, String>> {
    static KEYS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    KEYS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 在进程内线程安全地写入或更新运行期密钥，不修改进程环境变量。
pub fn set_runtime_key(key_name: &str, raw_value: &str) {
    let mut guard = runtime_keys()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match normalize_api_key_value(key_name, raw_value) {
        Some(valid) => {
            guard.insert(key_name.to_owned(), valid);
        }
        None => {
            guard.remove(key_name);
        }
    }
}

/// 读取有效的 API Key：先查运行期覆盖表，再查环境变量；均会过滤占位符。
pub fn resolve_key(key_name: &str) -> Option<String> {
    if let Some(value) = runtime_keys()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key_name)
        .cloned()
        && let Some(valid) = normalize_api_key_value(key_name, &value)
    {
        return Some(valid);
    }
    std::env::var(key_name)
        .ok()
        .and_then(|value| normalize_api_key_value(key_name, &value))
}

/// 将密钥写入 `<data_dir>/.env`（原子私有写）并立即生效于进程内凭据表。
pub fn persist_api_key(data_dir: &Path, key_name: &str, raw_value: &str) -> Result<()> {
    let key_name = key_name.trim();
    if key_name.is_empty()
        || !key_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("无效的密钥环境变量名");
    }
    let Some(key_value) = normalize_api_key_value(key_name, raw_value) else {
        bail!("请输入有效的 {key_name}");
    };
    let env_path = data_dir.join(".env");
    let raw = std::fs::read_to_string(&env_path).unwrap_or_default();
    let mut lines: Vec<String> = raw.lines().map(ToOwned::to_owned).collect();
    let mut found = false;
    for line in &mut lines {
        let trimmed = line.trim_start();
        if trimmed.starts_with(&format!("{key_name}="))
            || trimmed.starts_with(&format!("{key_name} ="))
        {
            *line = format!("{key_name}={key_value}");
            found = true;
        }
    }
    if !found {
        lines.push(format!("{key_name}={key_value}"));
    }
    let content = lines.join("\n") + "\n";
    crate::tools::atomic_file::write_overwrite(&env_path, &content, true)
        .with_context(|| format!("写入 {} 失败", env_path.display()))?;
    set_runtime_key(key_name, &key_value);
    Ok(())
}

pub fn normalize_api_key_value(key_name: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() || is_placeholder_api_key(key_name, trimmed) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_placeholder_api_key(key_name: &str, value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let known_placeholder = match key_name {
        "BIGMODEL_API_KEY" => "your_bigmodel_api_key_here",
        "KIMI_API_KEY" => "your_kimi_api_key_here",
        "MIMO_API_KEY" => "your_mimo_api_key_here",
        "DEEPSEEK_API_KEY" => "your_deepseek_api_key_here",
        "MINIMAX_API_KEY" => "your_minimax_api_key_here",
        _ => "",
    };
    if !known_placeholder.is_empty() && lower == known_placeholder {
        return true;
    }
    matches!(
        lower.as_str(),
        "changeme" | "replace_me" | "your_api_key_here"
    ) || (lower.starts_with("your_") && lower.ends_with("_here") && lower.contains("api_key"))
}
