//! 统一管理本机模型密钥与 `.env` 配置：优先读取进程内线程安全覆盖表，其次进程环境变量，
//! 最后回退从 `<data_dir>/.env` 加载的线程安全配置表，全程不使用 `unsafe set_var`。

use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, OnceLock, RwLock},
};

use anyhow::{Context, Result, bail, ensure};

fn runtime_keys() -> &'static RwLock<HashMap<String, String>> {
    static KEYS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    KEYS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn dotenv_values() -> &'static RwLock<HashMap<String, String>> {
    static VALUES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    VALUES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 在进程内线程安全地写入或更新运行期密钥，不修改进程环境变量。
#[cfg(test)]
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

/// 终端和 ACP 首次启动时尝试创建默认模板，已有环境变量时也允许从只读目录启动。
pub fn ensure_default_dot_env() {
    let home = crate::paths::data_dir();
    if !home.join(".env").exists() {
        let _ = create_template(&home, include_str!("../../../../.env.example"));
    }
}

/// 只创建缺失的模板，避免覆盖另一个入口刚保存的凭据。
pub fn create_template(data_dir: &Path, template: &str) -> Result<()> {
    crate::tools::atomic_file::create_private(&data_dir.join(".env"), template)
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
    persist_fields(data_dir, &[(key_name, key_value.as_str())])
}

/// 同步修改同一后端的地址、模型和凭据。不能把不可读文件当作空文件覆盖。
pub(crate) fn persist_fields(data_dir: &Path, fields: &[(&str, &str)]) -> Result<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(data_dir).context("无法创建配置目录")?;
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(".model-settings.lock"))
        .context("无法打开模型配置锁")?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("另一进程正在修改模型配置，请稍后重试"))?;
    let path = data_dir.join(".env");
    ensure!(!path.is_symlink(), "请直接编辑链接指向的配置文件");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("无法读取已有模型配置"),
    };
    let updated = merge_fields(raw.as_deref().unwrap_or_default(), fields)?;
    crate::tools::atomic_file::replace_private(&path, raw.as_deref(), &updated)
        .context("配置已变化或无法保存，请检查后重试")?;
    let mut keys = runtime_keys().write().unwrap_or_else(|e| e.into_inner());
    for &(key, value) in fields {
        keys.insert(key.to_owned(), value.to_owned());
    }
    Ok(())
}

fn merge_fields(raw: &str, fields: &[(&str, &str)]) -> Result<String> {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_start();
        let assignment = trimmed
            .strip_prefix("export")
            .filter(|s| s.starts_with(char::is_whitespace))
            .unwrap_or(trimmed);
        if let Some((key, _)) = assignment.split_once('=')
            && fields.iter().any(|(k, _)| key.trim() == *k)
        {
            continue;
        }
        lines.push(line.to_owned());
    }
    for &(key, value) in fields {
        ensure!(
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "无效的配置项"
        );
        ensure!(
            !value.is_empty()
                && !value.chars().any(char::is_control)
                && !value.contains(['\'', '\\']),
            "配置值包含不支持的字符"
        );
        // 单引号避免 dotenvy 在终端入口展开值中的美元符号。
        if value.contains(['$', '#', '"', ' ']) {
            lines.push(format!("{key}='{value}'"));
        } else {
            lines.push(format!("{key}={value}"));
        }
    }
    Ok(lines.join("\n") + "\n")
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
    fn first_launch_and_concurrent_updates_cannot_clobber_credentials() {
        let dir = std::env::temp_dir().join(format!("goldbot-provider-{}", uuid::Uuid::new_v4()));
        create_template(&dir, "EXISTING=yes\n").unwrap();
        let path = dir.join(".env");
        assert!(create_template(&dir, "BAD=yes\n").is_err());
        let lock = std::fs::File::create(dir.join(".model-settings.lock")).unwrap();
        lock.try_lock().unwrap();
        assert!(persist_fields(&dir, &[("TEST_FIELD", "value")]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "EXISTING=yes\n");
        drop(lock);
        assert!(crate::tools::atomic_file::replace_private(&path, Some("old"), "wrong").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "EXISTING=yes\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn updating_fields_preserves_siblings_and_prevents_injected_keys() {
        let next = merge_fields(
            "# header\nA=keep\nexport B = old\nB=duplicate\n",
            &[("B", "key$with#suffix"), ("C", "custom")],
        )
        .unwrap();
        assert_eq!(next, "# header\nA=keep\nB='key$with#suffix'\nC=custom\n");
        assert_eq!(parse_dotenv(&next)["B"], "key$with#suffix");
        assert!(merge_fields("", &[("B", "ok\nOTHER=value")]).is_err());
    }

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
