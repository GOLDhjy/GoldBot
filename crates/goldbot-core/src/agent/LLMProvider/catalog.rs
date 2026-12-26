//! 模型目录只在启动时读取本机配置。用户主动刷新时，只允许远端补充 ID 与能力。

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{ErrorKind, Read},
    path::Path,
    sync::RwLock,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use super::models_dev::{self, DiscoveredModel};
use super::{BACKEND_PRESETS, Provider, mimo, valid_model_id};
use crate::{agent::credentials::resolve_key, paths::sha256_hex, tools::atomic_file};

const CACHE_FILE: &str = "mimo-models.json";
const MAX_BYTES: usize = 512 * 1024;
const MAX_MODELS: usize = 128;

/// 刷新失败的原因。内置目录始终可用，宿主按类型分流，无需匹配文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRefreshError {
    Unsupported,
    MissingKey(&'static str),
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
            Self::MissingKey(name) => return write!(f, "请先配置 {name}"),
            Self::Network => "请求模型列表失败，请检查服务地址和网络；已保留内置目录",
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
pub(super) enum ThinkingMode {
    Server,
    Toggle,
    Effort,
    EffortWithOff,
    Graded,
}

impl ThinkingMode {
    pub(super) fn levels(self) -> &'static [&'static str] {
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

#[derive(Serialize, Deserialize)]
struct ModelCache {
    scope: String,
    models: Vec<String>,
}

// 与凭据表相同，本机模型目录由同一进程内的会话共享。会话独立保留选中模型的能力。
static PROFILES: RwLock<BTreeMap<String, ModelProfile>> = RwLock::new(BTreeMap::new());
static CACHE: RwLock<Option<ModelCache>> = RwLock::new(None);

fn parse_profiles(text: &str) -> Result<BTreeMap<String, ModelProfile>> {
    let profiles = toml::from_str::<BTreeMap<String, ModelProfile>>(text)
        .map_err(|_| anyhow!("models.toml 格式错误，请检查模型的思考方式、上下文和图片配置"))?;
    for (key, profile) in &profiles {
        let (provider, model) = key
            .split_once('/')
            .context("models.toml 需要 供应商/模型 ID")?;
        ensure!(
            BACKEND_PRESETS
                .iter()
                .any(|(name, _)| name.to_ascii_lowercase() == provider)
                && valid_model_id(model)
                && profile.context_window_tokens != Some(0)
                && profile.max_output_tokens != Some(0),
            "models.toml 的供应商、模型 ID 或上下文长度无效"
        );
    }
    Ok(profiles)
}

/// 只从用户数据目录加载能力配置。缓存可重建，损坏或缺失时仍可离线使用预设。
pub fn load_model_cache(data_dir: &Path) -> Result<()> {
    let profiles = match fs::read_to_string(data_dir.join("models.toml")) {
        Ok(text) => parse_profiles(&text)?,
        Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
        Err(_) => return Err(anyhow!("无法读取 models.toml")),
    };
    let cache = fs::File::open(data_dir.join(CACHE_FILE))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, ModelCache>(file.take(MAX_BYTES as u64)).ok())
        .filter(|cache| {
            cache.models.len() <= MAX_MODELS
                && cache
                    .models
                    .iter()
                    .all(|id| mimo::chat_id(id) == Some(id.as_str()))
        });
    models_dev::load(data_dir);
    *PROFILES.write().unwrap_or_else(|e| e.into_inner()) = profiles;
    *CACHE.write().unwrap_or_else(|e| e.into_inner()) = cache;
    Ok(())
}

// 缓存按端点和凭据隔离。文件中不写地址、密钥或原始响应。
fn scope(url: &str, key: &str) -> String {
    sha256_hex(format!("{url}\0{key}").as_bytes())
}

fn cached_models() -> Vec<String> {
    let cache = CACHE.read().unwrap_or_else(|e| e.into_inner());
    let Some(cache) = cache.as_ref() else {
        return Vec::new();
    };
    if resolve_key("MIMO_API_KEY").is_some_and(|key| scope(&mimo::base_url(), &key) == cache.scope)
    {
        cache.models.clone()
    } else {
        Vec::new()
    }
}

pub(super) fn profile(label: &str, model: &str) -> ModelProfile {
    let id = format!("{}/{model}", label.to_ascii_lowercase());
    let configured = PROFILES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .copied();
    let mut profile = configured.unwrap_or_default();
    // 列表接口不提供能力。不能从版本号或同厂商的另一款模型推测思考协议。
    if label == "Mimo"
        && profile.thinking.is_none()
        && !mimo::known_model(model)
        && (configured.is_some()
            || mimo::chat_id(model).is_some()
            || mimo::extra_models().iter().any(|id| id == model))
    {
        profile.thinking = Some(ThinkingMode::Server);
    }
    profile
}

/// models.dev 缓存中当前端点的条目。只补充窗口、输出上限和废弃状态，不推导思考模式。
pub(super) fn discovered(provider: Provider, model: &str) -> Option<DiscoveredModel> {
    models_dev::discovered(provider.label(), model, &provider.base_url())
}

pub(super) fn extra_models(provider: Provider) -> Vec<String> {
    let label = provider.label();
    let prefix = format!("{}/", label.to_ascii_lowercase());
    let mut ids = PROFILES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .filter_map(|id| id.strip_prefix(&prefix).map(str::to_owned))
        .collect::<Vec<_>>();
    // 远端目录只补充不在内置预设中的模型；内置列表保证历史会话始终能选回。
    let presets = BACKEND_PRESETS
        .iter()
        .find(|(name, _)| *name == label)
        .map(|(_, presets)| *presets)
        .unwrap_or(&[] as &[&str]);
    let base_url = provider.base_url();
    ids.extend(models_dev::extra_models(label, &base_url, presets));
    if label == "Mimo" {
        ids.extend(mimo::extra_models());
        ids.extend(cached_models());
    }
    ids
}

/// 五家内置供应商都可刷新：MiMo 请求自己的列表接口，其余读取 models.dev 公共目录。
pub fn can_refresh_models(label: &str) -> bool {
    Provider::from_label(label).is_some()
}

fn parse_models(body: &[u8]) -> Result<Vec<String>> {
    let data: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| ModelRefreshError::InvalidResponse)?;
    let items = data["data"]
        .as_array()
        .ok_or(ModelRefreshError::InvalidResponse)?;
    let ids = items
        .iter()
        .filter_map(|item| mimo::chat_id(item["id"].as_str()?))
        .collect::<BTreeSet<_>>();
    ensure!(!ids.is_empty(), ModelRefreshError::InvalidResponse);
    ensure!(ids.len() <= MAX_MODELS, ModelRefreshError::TooLarge);
    Ok(ids.into_iter().map(str::to_owned).collect())
}

/// 复用已保存的地址、密钥与 HTTP 客户端。校验和落盘均成功后才更新选择器。
/// MiMo 读取端点自带的列表；其他供应商读取 models.dev。失败时内存与磁盘都保留上一次结果。
pub async fn refresh_models(
    label: &str,
    client: &reqwest::Client,
    data_dir: &Path,
) -> Result<usize> {
    let provider = Provider::from_label(label).ok_or(ModelRefreshError::Unsupported)?;
    if provider != Provider::Mimo {
        return models_dev::refresh(label, &provider.base_url(), client, data_dir).await;
    }
    let key = resolve_key("MIMO_API_KEY").ok_or(ModelRefreshError::MissingKey("MIMO_API_KEY"))?;
    let url = mimo::base_url();
    let mut response = client
        .get(format!("{url}/models"))
        .bearer_auth(&key)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| ModelRefreshError::Network)?;
    let status = response.status();
    if !status.is_success() {
        return Err(ModelRefreshError::Status(status.as_u16()).into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ModelRefreshError::Network)?
    {
        ensure!(
            body.len() + chunk.len() <= MAX_BYTES,
            ModelRefreshError::TooLarge
        );
        body.extend_from_slice(&chunk);
    }
    let cache = ModelCache {
        scope: scope(&url, &key),
        models: parse_models(&body)?,
    };
    let path = data_dir.join(CACHE_FILE);
    tokio::task::spawn_blocking(move || {
        let count = cache.models.len();
        atomic_file::write_overwrite(&path, &serde_json::to_string(&cache)?, true)
            .map_err(|_| ModelRefreshError::Storage)?;
        *CACHE.write().unwrap_or_else(|e| e.into_inner()) = Some(cache);
        Ok(count)
    })
    .await
    .context("保存模型列表的后台任务中止")?
}

/// 仅在测试中替换进程级 `models.toml` 配置表。
#[cfg(test)]
pub(super) fn set_profiles_for_tests(profiles: BTreeMap<String, ModelProfile>) {
    *PROFILES.write().unwrap_or_else(|e| e.into_inner()) = profiles;
}

#[cfg(test)]
mod tests {
    use super::*;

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
        ] {
            assert!(
                !parse_profiles(invalid)
                    .unwrap_err()
                    .to_string()
                    .contains("private-value")
            );
        }
    }

    #[test]
    fn empty_invalid_and_non_chat_responses_cannot_replace_the_cache() {
        for body in [
            "invalid",
            r#"{"object":"list"}"#,
            r#"{"data":[]}"#,
            r#"{"data":[{"id":"mimo-v3-tts-voiceclone"},{"id":"mimo-v2.5-asr"}]}"#,
        ] {
            assert!(parse_models(body.as_bytes()).is_err());
        }
    }
}
