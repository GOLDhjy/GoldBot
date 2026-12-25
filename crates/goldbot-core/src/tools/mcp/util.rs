use std::collections::BTreeSet;

use serde_json::Value;

use super::types::McpToolSpec;

const MAX_FUNCTION_NAME: usize = 64;

pub(super) fn unique_action_name(
    server_name: &str,
    tool_name: &str,
    used: &mut BTreeSet<String>,
) -> String {
    let server = sanitize_token(server_name);
    let tool = sanitize_token(tool_name);
    // 名称已转为 ASCII。截断时给冲突后缀留出空间，仍能回查原始 MCP 名称。
    let mut base = format!("mcp_{server}_{tool}");
    base.truncate(MAX_FUNCTION_NAME);

    if used.insert(base.clone()) {
        return base;
    }

    let mut index = 2usize;
    loop {
        let suffix = format!("_{index}");
        base.truncate(MAX_FUNCTION_NAME - suffix.len());
        let candidate = format!("{base}{suffix}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

pub(super) fn sanitize_token(input: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;

    for ch in input.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }

    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "tool".to_string()
    } else {
        trimmed
    }
}

pub(super) fn normalize_action_name_for_lookup(action_name: &str) -> Option<String> {
    let trimmed = action_name.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = sanitize_token(trimmed);
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(super) fn normalize_arguments_for_tool(tool: &McpToolSpec, arguments: &Value) -> Value {
    let Some(obj) = arguments.as_object() else {
        return arguments.clone();
    };

    let mut normalized = obj.clone();

    // Context7 `resolve-library-id` requires both `libraryName` and `query`.
    // When the model only provides `libraryName`, mirror it into `query`
    // to avoid a noisy first-call validation failure.
    if tool.server_name == "context7"
        && tool.tool_name == "resolve-library-id"
        && !normalized.contains_key("query")
        && let Some(library_name) = normalized
            .get("libraryName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        normalized.insert("query".to_string(), Value::String(library_name.to_string()));
    }

    Value::Object(normalized)
}

/// Replace `${VAR_NAME}` placeholders in a string with environment variable values.
/// 单趟前向扫描，避免展开结果再次包含 `${...}` 时进入死循环。
pub(super) fn resolve_env_var_refs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(rel_end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var_name = &after[..rel_end];
        if let Some(value) = crate::agent::credentials::resolve_env(var_name) {
            out.push_str(&value);
        }
        rest = &after[rel_end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::resolve_env_var_refs;

    #[test]
    fn resolve_env_var_refs_does_not_loop_on_self_reference() {
        let name = "GOLDBOT_TEST_SELF_REF_ENV_VAR";
        unsafe {
            std::env::set_var(name, format!("prefix-${{{name}}}-suffix"));
        }
        let resolved = resolve_env_var_refs(&format!("v=${{{name}}}"));
        unsafe {
            std::env::remove_var(name);
        }
        assert_eq!(resolved, format!("v=prefix-${{{name}}}-suffix"));
    }

    #[test]
    fn resolve_env_var_refs_reads_runtime_credentials() {
        let name = "GOLDBOT_TEST_RUNTIME_MCP_API_KEY";
        crate::agent::credentials::set_runtime_key(name, "sk-runtime-mcp");
        let resolved = resolve_env_var_refs(&format!("Bearer ${{{name}}}"));
        crate::agent::credentials::set_runtime_key(name, "");
        assert_eq!(resolved, "Bearer sk-runtime-mcp");
    }
}
