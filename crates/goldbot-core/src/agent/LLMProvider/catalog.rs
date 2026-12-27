//! 模型目录只在启动时读取本机配置。用户主动刷新时，只允许远端补充 ID 与能力。

use std::{
    collections::BTreeMap,
    fmt, fs,
    io::ErrorKind,
    path::Path,
    sync::{Arc, RwLock},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use super::models_dev::{self, DiscoveredModel};
use super::spec::{self, CustomProvider, CustomProviderDecl, Provider, RefreshSource};
use super::{BACKEND_PRESETS, valid_model_id};

/// 刷新失败的原因。内置目录始终可用，宿主按类型分流，无需匹配文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRefreshError {
    Unsupported,
    Network,
    Status(u16),
    InvalidResponse,
    TooLarge,
    Storage,
}

impl fmt::Display for ModelRefreshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "此供应商不支持刷新模型列表",
            Self::Network => "请求 models.dev 模型目录失败，请检查网络；已保留内置目录",
            Self::Status(status) => return write!(f, "获取模型列表失败，HTTP {status}"),
            Self::InvalidResponse => "无法解析模型列表；已保留内置目录",
            Self::TooLarge => "模型列表过大；已保留内置目录",
            Self::Storage => "无法保存模型列表，请检查数据目录权限",
        })
    }
}

impl std::error::Error for ModelRefreshError {}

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
                 max_output_tokens、images"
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
                && profile.max_output_tokens != Some(0),
            "models.toml 的供应商、模型 ID 或上下文长度无效"
        );
        profiles.insert(key.clone(), profile);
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
        let known = BACKEND_PRESETS
            .iter()
            .any(|(name, _)| name.to_ascii_lowercase() == provider)
            || custom
                .iter()
                .any(|c| c.name.to_ascii_lowercase() == provider);
        ensure!(known, "models.toml 的供应商、模型 ID 或上下文长度无效");
    }
    Ok(())
}

/// 只从用户数据目录加载能力配置。缓存可重建，损坏或缺失时仍可离线使用预设。
/// 任何一处校验失败都不会改动进程内目录。
pub fn load_model_cache(data_dir: &Path) -> Result<()> {
    let (profiles, providers) = match fs::read_to_string(data_dir.join("models.toml")) {
        Ok(text) => parse_models_toml(&text)?,
        Err(e) if e.kind() == ErrorKind::NotFound => (BTreeMap::new(), BTreeMap::new()),
        Err(_) => return Err(anyhow!("无法读取 models.toml")),
    };
    let custom = spec::prepare_custom_providers(providers)?;
    validate_profile_providers(&profiles, &custom)?;
    models_dev::load(data_dir);
    spec::install_custom_providers(custom);
    *PROFILES.write().unwrap_or_else(|e| e.into_inner()) = profiles;
    Ok(())
}

pub(super) fn profile(provider: &Provider, model: &str) -> ModelProfile {
    let spec = provider.spec();
    let id = format!("{}/{model}", spec.id.to_ascii_lowercase());
    let configured = PROFILES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .copied();
    let mut profile = configured.unwrap_or_default();
    // 列表接口不提供能力。不能从版本号或同厂商的另一款模型推测思考协议。
    if profile.thinking.is_none()
        && let Some(mode) = (spec.unknown_model_thinking)(spec, model, configured.is_some())
    {
        profile.thinking = Some(mode);
    }
    profile
}

/// models.dev 缓存中当前端点的条目。只补充窗口、输出上限和废弃状态，不推导思考模式。
pub(super) fn discovered(provider: &Provider, model: &str) -> Option<DiscoveredModel> {
    let spec = provider.spec();
    models_dev::discovered(spec.id, model, &(spec.resolve_base_url)(spec))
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
    // 远端目录只补充不在内置预设中的模型；内置列表保证历史会话始终能选回。
    let presets = BACKEND_PRESETS
        .iter()
        .find(|(name, _)| *name == spec.id)
        .map(|(_, presets)| *presets)
        .unwrap_or(&[] as &[&str]);
    ids.extend(models_dev::extra_models(
        spec.id,
        &(spec.resolve_base_url)(spec),
        presets,
    ));
    ids.extend((spec.extra_models)(spec));
    ids
}

/// 内置供应商从 models.dev 刷新，通用供应商不参与刷新。
pub fn can_refresh_models(label: &str) -> bool {
    Provider::from_label(label).is_some_and(|p| p.spec().refresh_source != RefreshSource::None)
}

/// 从 models.dev 拉取公共目录，校验和落盘均成功后才更新选择器。
/// 失败时内存与磁盘都保留上一次结果。
pub async fn refresh_models(
    label: &str,
    client: &reqwest::Client,
    data_dir: &Path,
) -> Result<usize> {
    let provider = Provider::from_label(label).ok_or(ModelRefreshError::Unsupported)?;
    let spec = provider.spec();
    match spec.refresh_source {
        RefreshSource::None => Err(ModelRefreshError::Unsupported.into()),
        RefreshSource::ModelsDev => {
            models_dev::refresh(spec.id, &provider.base_url(), client, data_dir).await
        }
    }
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
        assert_eq!(spec.builtin_context_window_tokens, Some(200_000));
        assert_eq!(spec.default_thinking, ThinkingMode::Server);
        assert_eq!(spec.refresh_source, RefreshSource::None);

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
        assert!(!can_refresh_models("My-Gateway"));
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
    fn backend_presets_match_registered_specs() {
        for &(label, presets) in BACKEND_PRESETS {
            let provider = Provider::from_label(label).unwrap();
            assert_eq!(provider.spec().presets.as_ref(), presets, "{label}");
        }
    }
}
