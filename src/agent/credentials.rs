//! 统一判断本机模型密钥是否有效，避免把配置文件中的占位符当成凭据。

pub(crate) fn normalize_api_key_value(key_name: &str, raw: &str) -> Option<String> {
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
