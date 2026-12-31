//! 随程序发布的只读目录。编辑 models.json 后重编译，运行时不接触远程目录或旧缓存。

use std::{collections::BTreeMap, sync::LazyLock};

use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Price {
    input: f64,
    cached_input: f64,
    output: f64,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    pub id: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    pub coding_aliases: Vec<String>,
    pub display_name: Option<String>,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default)]
    pub legacy: bool,
    pub images: bool,
    pub context_window_tokens: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub default_output_tokens: Option<u32>,
    pub thinking_output_tokens: Option<u32>,
    pub max_effort_output_tokens: Option<u32>,
    // 仅供维护时查阅，不参与回执统计或推算账单。
    pub price_cny_per_million: Option<Price>,
    pub peak_price_cny_per_million: Option<Price>,
    pub source: String,
}

static MODELS: LazyLock<BTreeMap<String, Vec<Model>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("models.json")).expect("内置模型目录格式错误")
});

pub(super) fn providers() -> impl Iterator<Item = &'static str> {
    MODELS.keys().map(String::as_str)
}

pub(super) fn presets(provider: &str) -> Vec<String> {
    MODELS[provider]
        .iter()
        .filter(|m| !m.legacy)
        .map(|m| m.id.clone())
        .collect()
}

pub(super) fn lookup(provider: &str, id: &str) -> Option<&'static Model> {
    // 仅对原本允许大小写变体的供应商放宽内置 ID 匹配。自定义网关名称保持原样。
    let matches = |name: &str| {
        name == id
            || (matches!(provider, "GLM" | "Mimo" | "DeepSeek") && name.eq_ignore_ascii_case(id))
    };
    MODELS
        .get(provider)?
        .iter()
        .find(|m| matches(&m.id) || m.aliases.iter().any(|alias| matches(alias)))
}

// Kimi 的旧 ID 只在 Coding 端点映射，通用端点保留原名。
pub(super) fn coding_alias(id: &str) -> &str {
    MODELS["Kimi"]
        .iter()
        .find(|m| m.coding_aliases.iter().any(|a| a == id))
        .map_or(id, |m| &m.id)
}

pub(super) fn canonical<'a>(provider: &str, id: &'a str) -> &'a str {
    lookup(provider, id).map_or(id, |m| m.id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::{Provider, valid_model_id};

    #[test]
    fn all_models_and_aliases_resolve_exactly_once_with_documented_limits() {
        assert_eq!(MODELS.len(), 5);
        for (name, models) in MODELS.iter() {
            let provider = Provider::from_label(name).unwrap();
            assert!(!provider.is_custom());
            assert!(!provider.spec().presets.is_empty());
            for m in models {
                assert!(!m.source.is_empty());
                for alias in &m.coding_aliases {
                    assert_eq!(name, "Kimi");
                    assert_eq!(coding_alias(alias), m.id);
                }
                for output in [
                    m.default_output_tokens,
                    m.thinking_output_tokens,
                    m.max_effort_output_tokens,
                ]
                .into_iter()
                .flatten()
                {
                    assert!(output > 0 && Some(output) <= m.max_output_tokens);
                }
                for id in std::iter::once(&m.id).chain(&m.aliases) {
                    assert!(valid_model_id(id));
                    assert!(std::ptr::eq(lookup(name, id).unwrap(), m));
                }
                for n in [
                    m.context_window_tokens,
                    m.max_input_tokens,
                    m.max_output_tokens,
                ]
                .into_iter()
                .flatten()
                {
                    assert!(n > 0 && n <= m.context_window_tokens.unwrap_or(u32::MAX));
                }
            }
        }
        assert!(lookup("Mimo", "Team/mimo-v2.6-pro").is_none());
        assert!(lookup("Mimo", "mimo-v2.6-pro-test").is_none());
        assert!(lookup("GLM", "mimo-v2.6-pro").is_none());
        assert!(lookup("Other", "deepseek-flash").is_none());
        assert_eq!(canonical("DeepSeek", "DeepSeek-V4-Flash"), "deepseek-flash");
        assert_eq!(canonical("Mimo", "MiMo-V2-6-Flash"), "mimo-v2.6-flash");
        assert_eq!(canonical("Mimo", "Team/Next"), "Team/Next");
    }
}
