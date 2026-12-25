//! 统一管理本机模型密钥与 `.env` 配置：优先读取进程内线程安全覆盖表，其次进程环境变量，
//! 最后回退从 `<data_dir>/.env` 加载的线程安全配置表，全程不使用 `unsafe set_var`。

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

fn dotenv_values() -> &'static RwLock<HashMap<String, String>> {
    static VALUES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    VALUES.get_or_init(|| RwLock::new(HashMap::new()))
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

/// 线程安全地从指定 `.env` 文件加载配置项（供独立 GUI 等不经 `dotenvy` 启动的宿主使用）。
/// 进程自身已设置的环境变量优先级高于 `.env`；运行期调用 `set_runtime_key` 优先级最高。
pub fn load_dotenv(path: &Path) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    let parsed = parse_dotenv(&content);
    let mut guard = dotenv_values()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = parsed;
}

/// 读取配置项：按 运行期覆盖表 → 进程环境变量 → `<data_dir>/.env` 顺序回退。
pub fn resolve_env(name: &str) -> Option<String> {
    if let Some(value) = runtime_keys()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(name)
        .cloned()
    {
        return Some(value);
    }
    if let Ok(value) = std::env::var(name) {
        return Some(value);
    }
    dotenv_values()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(name)
        .cloned()
}

/// 读取有效的 API Key：先查运行期覆盖表，再查进程环境变量，最后查 `.env`；均会过滤占位符。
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
    if let Ok(value) = std::env::var(key_name)
        && let Some(valid) = normalize_api_key_value(key_name, &value)
    {
        return Some(valid);
    }
    dotenv_values()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key_name)
        .and_then(|value| normalize_api_key_value(key_name, value))
}

fn parse_dotenv(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for raw_line in content.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export")
            && rest.starts_with(char::is_whitespace)
        {
            line = rest.trim_start();
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = parse_dotenv_value(raw_val.trim());
        map.insert(key.to_owned(), value);
    }
    map
}

fn parse_dotenv_value(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => break,
                },
                other => out.push(other),
            }
        }
        return out;
    }
    if let Some(rest) = raw.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_owned();
        }
        return rest.to_owned();
    }
    // 未加引号时仅剥离空白之后的行内 `# 注释`，保留 URL/密钥中紧贴字符的 `#`。
    let mut prev_ws = false;
    for (idx, ch) in raw.char_indices() {
        if ch == '#' && prev_ws {
            return raw[..idx].trim_end().to_owned();
        }
        prev_ws = ch.is_whitespace();
    }
    raw.to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dotenv_supports_export_quotes_and_comments() {
        let parsed = parse_dotenv(
            r#"
# full line comment
export LLM_PROVIDER=deepseek
BIGMODEL_API_KEY="sk-quoted-123" # inline comment
KIMI_BASE_URL='https://example.com/v1#keep'
DEEPSEEK_API_KEY=your_deepseek_api_key_here
MIMO_BASE_URL=https://api.example.com/v1   # trailing comment
INVALID-KEY=ignored
"#,
        );
        assert_eq!(
            parsed.get("LLM_PROVIDER").map(String::as_str),
            Some("deepseek")
        );
        assert_eq!(
            parsed.get("BIGMODEL_API_KEY").map(String::as_str),
            Some("sk-quoted-123")
        );
        assert_eq!(
            parsed.get("KIMI_BASE_URL").map(String::as_str),
            Some("https://example.com/v1#keep")
        );
        assert_eq!(
            parsed.get("MIMO_BASE_URL").map(String::as_str),
            Some("https://api.example.com/v1")
        );
        assert!(!parsed.contains_key("INVALID-KEY"));
    }

    #[test]
    fn resolve_env_and_key_respect_precedence_and_filter_placeholders() {
        let _guard = crate::agent::provider::ENV_LOCK.lock().unwrap();
        let prev_dotenv = dotenv_values().read().unwrap().clone();
        let key = "GOLDBOT_TEST_DOTENV_API_KEY";
        let env_only = "GOLDBOT_TEST_DOTENV_SETTING";
        let prev_env = std::env::var_os(key);

        let dir = std::env::temp_dir().join(format!("goldbot-dotenv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join(".env");
        std::fs::write(
            &env_path,
            format!("{key}=sk-from-dotenv\n{env_only}=from-file\nDEEPSEEK_API_KEY=your_deepseek_api_key_here\n"),
        )
        .unwrap();

        unsafe {
            std::env::remove_var(key);
        }
        load_dotenv(&env_path);
        assert_eq!(resolve_key(key).as_deref(), Some("sk-from-dotenv"));
        assert_eq!(resolve_env(env_only).as_deref(), Some("from-file"));

        // 运行期覆盖高于 .env 与进程环境变量。
        set_runtime_key(key, "sk-from-runtime");
        assert_eq!(resolve_key(key).as_deref(), Some("sk-from-runtime"));
        set_runtime_key(key, "");
        assert_eq!(resolve_key(key).as_deref(), Some("sk-from-dotenv"));

        // 恢复测试前状态，避免污染其他用例。
        *dotenv_values().write().unwrap() = prev_dotenv;
        unsafe {
            if let Some(v) = prev_env {
                std::env::set_var(key, v);
            } else {
                std::env::remove_var(key);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
