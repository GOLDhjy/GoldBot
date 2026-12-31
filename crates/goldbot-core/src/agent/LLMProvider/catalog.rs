//! 启动时加载本机 models.toml，覆盖内置目录。

use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::Path,
    sync::{Arc, RwLock},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use super::builtin;
use super::spec::{self, CustomProvider, CustomProviderDecl, Provider};
use super::valid_model_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ThinkingMode {
    Server,
    Toggle,
    Effort,
    EffortWithOff,
    Graded,
}

impl ThinkingMode {
    pub(crate) fn levels(self) -> &'static [&'static str] {
        match self {
            Self::Server => &[],
            Self::Toggle => &["off", "on"],
            Self::Effort => &["low", "high", "max"],
            Self::EffortWithOff => &["off", "low", "high", "max"],
            Self::Graded => &["off", "low", "medium", "high"],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ModelProfile {
    pub thinking: Option<ThinkingMode>,
    pub context_window_tokens: Option<u32>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub images: Option<bool>,
}

// 与凭据表相同，本机模型目录由同一进程内的会话共享。会话独立保留选中模型的能力。
static PROFILES: RwLock<BTreeMap<String, ModelProfile>> = RwLock::new(BTreeMap::new());

/// 解析 `models.toml`：顶层 `"供应商/模型"` 表是模型能力覆盖，`[providers.<名称>]` 声明
/// 通用 OpenAI 兼容供应商。只解析不登记，错误信息不回显任何取值。
fn parse_models_toml(
    text: &str,
) -> Result<(
    BTreeMap<String, ModelProfile>,
    BTreeMap<String, CustomProviderDecl>,
)> {
    let root: toml::Table = toml::from_str(text)
        .map_err(|_| anyhow!("models.toml 格式错误，请检查模型的思考方式、上下文和图片配置"))?;
    let providers = match root.get("providers") {
        Some(toml::Value::Table(table)) => table
            .iter()
            .map(|(name, value)| {
                let decl: CustomProviderDecl = value.clone().try_into().map_err(|_| {
                    anyhow!(
                        "models.toml 的通用供应商 {name} 声明无效，允许的键为 base_url、\
                         api_key_env、models、context_window_tokens、default_model、thinking"
                    )
                })?;
                Ok((name.clone(), decl))
            })
            .collect::<Result<_>>()?,
        Some(_) => return Err(anyhow!("models.toml 的 providers 必须是表")),
        None => BTreeMap::new(),
    };
    let mut profiles = BTreeMap::new();
    for (key, value) in &root {
        if key == "providers" {
            continue;
        }
        let profile: ModelProfile = value.clone().try_into().map_err(|_| {
            anyhow!(
                "models.toml 的 {key} 配置无效，允许的键为 thinking、context_window_tokens、\
                 max_input_tokens、max_output_tokens、images"
            )
        })?;
        let (provider, model) = key
            .split_once('/')
            .context("models.toml 需要 供应商/模型 ID")?;
        ensure!(
            provider
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
                && !provider.is_empty()
                && valid_model_id(model)
                && profile.context_window_tokens != Some(0)
                && profile.max_input_tokens != Some(0)
                && profile.max_output_tokens != Some(0),
            "models.toml 的供应商、模型 ID 或上下文长度无效"
        );
        let id = builtin::providers()
            .find(|p| p.eq_ignore_ascii_case(provider))
            .map_or(model, |name| builtin::canonical(name, model));
        ensure!(
            profiles
                .insert(format!("{provider}/{id}"), profile)
                .is_none(),
            "models.toml 重复配置了同一模型的别名"
        );
    }
    Ok((profiles, providers))
}

/// 通用供应商的模型条目可以引用本文件刚声明的名称。
fn validate_profile_providers(
    profiles: &BTreeMap<String, ModelProfile>,
    custom: &[Arc<CustomProvider>],
) -> Result<()> {
    for key in profiles.keys() {
        let provider = key.split('/').next().unwrap_or_default();
        let known = builtin::providers().any(|name| name.to_ascii_lowercase() == provider)
            || custom
                .iter()
                .any(|c| c.name.to_ascii_lowercase() == provider);
        ensure!(known, "models.toml 的供应商、模型 ID 或上下文长度无效");
    }
    Ok(())
}

/// 只从用户数据目录加载能力配置。
/// 任何一处校验失败都不会改动进程内目录。
pub fn load_model_config(data_dir: &Path) -> Result<()> {
    let (profiles, providers) = match fs::read_to_string(data_dir.join("models.toml")) {
        Ok(text) => parse_models_toml(&text)?,
        Err(e) if e.kind() == ErrorKind::NotFound => (BTreeMap::new(), BTreeMap::new()),
        Err(_) => return Err(anyhow!("无法读取 models.toml")),
    };
    let custom = spec::prepare_custom_providers(providers)?;
    validate_profile_providers(&profiles, &custom)?;
    spec::install_custom_providers(custom);
    *PROFILES.write().unwrap_or_else(|e| e.into_inner()) = profiles;
    Ok(())
}

pub(super) fn profile(provider: &Provider, model: &str) -> ModelProfile {
    let spec = provider.spec();
    let id = format!("{}/{model}", spec.id.to_ascii_lowercase());
    let profiles = PROFILES.read().unwrap_or_else(|e| e.into_inner());
    let builtin = builtin::lookup(spec.id, model);
    let configured = profiles
        .get(&id)
        .or_else(|| {
            // Coding 专属别名的配置也适用于重开后的规范 ID。通用端点的独立型号保持隔离。
            let aliases = &builtin?.coding_aliases;
            aliases
                .iter()
                .filter(|alias| builtin::lookup(spec.id, alias).is_none())
                .filter(|alias| (spec.prepare_session_model)(spec, alias.to_string()).0 == model)
                .find_map(|alias| {
                    profiles.get(&format!("{}/{alias}", spec.id.to_ascii_lowercase()))
                })
        })
        .copied();
    let mut profile = configured.unwrap_or_default();
    // 未知 ID 的思考方式沿用供应商的网关兼容策略。
    if profile.thinking.is_none() && builtin.is_none() {
        profile.thinking = (spec.unknown_model_thinking)(model, configured.is_some());
    }
    profile
}

pub(super) fn extra_models(provider: &Provider) -> Vec<String> {
    let spec = provider.spec();
    let prefix = format!("{}/", spec.id.to_ascii_lowercase());
    let mut ids = PROFILES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .filter_map(|id| id.strip_prefix(&prefix).map(str::to_owned))
        .collect::<Vec<_>>();
    ids.extend((spec.extra_models)(spec));
    ids
}

#[cfg(test)]
pub(super) fn set_profiles_for_tests(profiles: BTreeMap<String, ModelProfile>) {
    *PROFILES.write().unwrap_or_else(|e| e.into_inner()) = profiles;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::{ENV_LOCK, LlmBackend};

    fn parse_profiles(text: &str) -> Result<BTreeMap<String, ModelProfile>> {
        let (profiles, providers) = parse_models_toml(text)?;
        let custom = spec::prepare_custom_providers(providers)?;
        validate_profile_providers(&profiles, &custom)?;
        Ok(profiles)
    }

    #[test]
    fn model_profiles_use_full_ids_and_reject_invalid_capabilities() {
        let profiles = parse_profiles(
            r#"
            ["mimo/Team/Next"]
            thinking = "graded"
            max_input_tokens = 100000
            context_window_tokens = 128000
            max_output_tokens = 32000
            images = true
            ["deepseek/Team/Next"]
            thinking = "server"
        "#,
        )
        .unwrap();
        let mimo = profiles["mimo/Team/Next"];
        assert_eq!(
            mimo.thinking.unwrap().levels(),
            ["off", "low", "medium", "high"]
        );
        assert_eq!(mimo.context_window_tokens, Some(128_000));
        assert_eq!(mimo.max_input_tokens, Some(100_000));
        assert_eq!(mimo.max_output_tokens, Some(32_000));
        assert_eq!(mimo.images, Some(true));
        assert!(
            profiles["deepseek/Team/Next"]
                .thinking
                .unwrap()
                .levels()
                .is_empty()
        );
        for invalid in [
            "[\"mimo/Team/Next\"]\nthinking = 'private-value'",
            "[\"mimo/Team/Next\"]\ncontext_window_tokens = 0",
            "[\"mimo/Team/Next\"]\nmax_output_tokens = 0",
            "[\"mimo/Team/Next\"]\nmax_input_tokens = 0",
            "[\"mimo/Team/Next\"]\nbase_url = 'private-value'",
            "[\"unknown/Next\"]",
            "[\"mimo/bad id\"]",
            "providers = 'private-value'",
            "[providers.gw]\nbase_url = 'private-value'",
        ] {
            assert!(
                !parse_profiles(invalid)
                    .unwrap_err()
                    .to_string()
                    .contains("private-value"),
                "{invalid}"
            );
        }
    }

    #[test]
    fn custom_provider_declarations_are_strict_and_do_not_leak_values() {
        let valid = r#"
            [providers."my-gateway"]
            base_url = "https://gateway.invalid/v1/"
            api_key_env = "MY_GATEWAY_KEY"
            models = ["model-a", "model-b"]
            context_window_tokens = 200000
            ["my-gateway/model-a"]
            thinking = "toggle"
        "#;
        let (profiles, providers) = parse_models_toml(valid).unwrap();
        let custom = spec::prepare_custom_providers(providers).unwrap();
        validate_profile_providers(&profiles, &custom).unwrap();
        assert_eq!(
            profiles["my-gateway/model-a"].thinking,
            Some(ThinkingMode::Toggle)
        );
        let spec = &custom[0].spec;
        assert_eq!(spec.id, "my-gateway");
        assert_eq!(spec.default_base_url, "https://gateway.invalid/v1");
        assert_eq!(spec.key_env, "MY_GATEWAY_KEY");
        assert_eq!(spec.presets.as_ref(), ["model-a", "model-b"]);
        assert_eq!(spec.declared_context_window_tokens, Some(200_000));
        assert_eq!(spec.default_thinking, ThinkingMode::Server);

        for invalid in [
            // 未知键、缺少必填项、非法地址、非法变量名、空列表或重复模型。
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1\nsecret = 'private-value'",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']",
            "[providers.gw]\nbase_url = 'private-value'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://u:p@g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid/v1/chat/completions'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'private-value key'\nmodels = ['m']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = []\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m', 'm']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['bad id']\ncontext_window_tokens = 1",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 0",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1\ndefault_model = 'other'",
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1\nthinking = 'private-value'",
            // 与内置重名、名称含非法字符。
            "[providers.glm]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1",
            "[providers.\"a/b\"]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1",
            // 模型条目引用未声明的通用供应商。
            "[providers.gw]\nbase_url = 'https://g.invalid'\napi_key_env = 'K'\nmodels = ['m']\ncontext_window_tokens = 1\n[\"other/m\"]\nthinking = 'toggle'",
        ] {
            let error = parse_profiles(invalid).unwrap_err();
            assert!(!error.to_string().contains("private-value"), "{invalid}");
        }
    }

    /// 进程级自定义供应商与 models.toml 表只在测试中替换；守卫析构时恢复。
    struct CatalogGuard;

    impl CatalogGuard {
        fn install(text: &str) -> Self {
            let (profiles, providers) = parse_models_toml(text).unwrap();
            let custom = spec::prepare_custom_providers(providers).unwrap();
            validate_profile_providers(&profiles, &custom).unwrap();
            spec::install_custom_providers(custom);
            set_profiles_for_tests(profiles);
            Self
        }
    }

    impl Drop for CatalogGuard {
        fn drop(&mut self) {
            spec::install_custom_providers(Vec::new());
            set_profiles_for_tests(BTreeMap::new());
        }
    }

    #[test]
    fn custom_provider_models_appear_in_session_models_with_the_declared_facts() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _catalog = CatalogGuard::install(
            r#"
            [providers."My-Gateway"]
            base_url = "https://gateway.invalid/v1"
            api_key_env = "MY_GATEWAY_KEY"
            models = ["model-a", "model-b"]
            context_window_tokens = 123456
            default_model = "model-b"
            thinking = "effort"
            ["my-gateway/model-b"]
            context_window_tokens = 222222
        "#,
        );
        let models = LlmBackend::session_models();
        let gateway: Vec<_> = models
            .iter()
            .filter(|m| m.backend_label() == "My-Gateway")
            .collect();
        assert_eq!(gateway.len(), 2);
        // 默认模型来自 default_model，而非列表首项。
        assert_eq!(gateway[0].model_name(), "model-b");
        assert_eq!(gateway[1].model_name(), "model-a");
        assert_eq!(gateway[0].required_key_name(), "MY_GATEWAY_KEY");
        assert_eq!(
            gateway[0].context_window_tokens(),
            222_222,
            "models.toml 条目优先"
        );
        assert_eq!(gateway[1].context_window_tokens(), 123_456);
        assert_eq!(gateway[0].thought_levels(), &["low", "high", "max"]);
        assert_eq!(gateway[0].thought_level(), Some("high"));
        assert!(!gateway[0].supports_images());
        assert_eq!(gateway[0].display_info().1, "https://gateway.invalid/v1");
        let request = serde_json::to_value(crate::agent::provider::request::ApiRequest::new(
            gateway[0],
            &[],
            &[],
            Default::default(),
        ))
        .unwrap();
        assert_eq!(request["model"], "model-b");
        assert_eq!(request["thinking"]["type"], "enabled");
        assert_eq!(request["reasoning_effort"], "high");
        // 显式 LLM_PROVIDER 可以选中通用供应商。
        let previous = std::env::var_os("LLM_PROVIDER");
        unsafe { std::env::set_var("LLM_PROVIDER", "my-gateway") }
        assert_eq!(LlmBackend::from_env().backend_label(), "My-Gateway");
        unsafe {
            match previous {
                Some(value) => std::env::set_var("LLM_PROVIDER", value),
                None => std::env::remove_var("LLM_PROVIDER"),
            }
        }
        assert!(LlmBackend::from_label("My-Gateway", "model-a").is_some());
        assert!(
            LlmBackend::from_label("my-gateway", "model-a").is_none(),
            "名称区分大小写"
        );
    }

    #[test]
    fn custom_provider_defaults_to_server_thinking_and_first_model() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _catalog = CatalogGuard::install(
            r#"
            [providers.plain]
            base_url = "http://127.0.0.1:8080/v1"
            api_key_env = "PLAIN_KEY"
            models = ["only-model"]
            context_window_tokens = 32000
        "#,
        );
        let models = LlmBackend::session_models();
        let plain = models
            .iter()
            .find(|m| m.backend_label() == "plain")
            .unwrap();
        assert_eq!(plain.model_name(), "only-model");
        assert!(plain.thought_levels().is_empty());
        let request = serde_json::to_value(crate::agent::provider::request::ApiRequest::new(
            plain,
            &[],
            &[],
            Default::default(),
        ))
        .unwrap();
        // 服务端思考模式不发送 thinking 开关和强度。
        assert!(request.get("thinking").is_none());
        assert!(request.get("reasoning_effort").is_none());
    }

    #[test]
    fn model_alias_and_qualified_local_overrides_use_the_canonical_id() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _catalog = CatalogGuard::install(
            r#"
            ["mimo/MiMo-V2-6-Pro"]
            context_window_tokens = 124000
            max_input_tokens = 104000
            max_output_tokens = 12000
            images = false
        "#,
        );
        let m = LlmBackend::from_label("Mimo", "mimo-v2.6-pro").unwrap();
        assert_eq!(m.context_window_tokens(), 124_000);
        assert_eq!(m.max_input_tokens(), Some(104_000));
        assert_eq!(m.max_output_tokens(), Some(12_000));
        assert!(!m.supports_images());
        let custom = m.with_model("Team/mimo-v2.6-pro");
        assert_eq!(custom.context_window_tokens(), 128_000);
        assert_eq!(custom.max_output_tokens(), None);
        assert!(!custom.supports_images());
    }

    #[test]
    fn coding_only_alias_overrides_survive_canonical_restore() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _catalog = CatalogGuard::install(
            r#"
            ["kimi/k2p5"]
            max_output_tokens = 12000
            ["kimi/kimi-k2.5"]
            max_output_tokens = 18000
        "#,
        );
        let previous = std::env::var_os("KIMI_BASE_URL");
        unsafe { std::env::set_var("KIMI_BASE_URL", "https://api.kimi.com/coding/v1") };
        let coding = LlmBackend::from_label("Kimi", "k2p5").unwrap();
        let restored = coding.with_model("kimi-for-coding");
        unsafe { std::env::set_var("KIMI_BASE_URL", "https://gateway.invalid/v1") };
        let general = coding.with_model("kimi-k2.5");
        unsafe {
            match previous {
                Some(v) => std::env::set_var("KIMI_BASE_URL", v),
                None => std::env::remove_var("KIMI_BASE_URL"),
            }
        }
        assert_eq!(coding.model_name(), "kimi-for-coding");
        assert_eq!(coding.request_output_tokens(false), Some(12_000));
        assert_eq!(restored.request_output_tokens(false), Some(12_000));
        assert_eq!(general.request_output_tokens(false), Some(18_000));
    }

    #[test]
    fn backend_presets_match_registered_specs() {
        for (label, presets) in super::super::backend_presets() {
            let provider = Provider::from_label(label).unwrap();
            assert_eq!(provider.spec().presets.as_ref(), presets, "{label}");
        }
    }
}
