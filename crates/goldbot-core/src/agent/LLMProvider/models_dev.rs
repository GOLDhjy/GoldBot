//! models.dev 公共目录的手动刷新叠加层。启动只读取本地缓存，网络请求仅由用户触发。
//!
//! 叠加顺序：内置预设 → 本缓存 → `models.toml` → 环境变量。本层只补充上下文窗口、最大输出、
//! 废弃状态和新模型 ID；不采用远端的 `env` 变量名，也不从中推导思考模式。

use std::{collections::BTreeMap, io::Read, path::Path, sync::RwLock, time::Duration};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::catalog::ModelRefreshError;
use super::valid_model_id;
use crate::tools::atomic_file;

const URL: &str = "https://models.dev/api.json";
pub(super) const CACHE_FILE: &str = "models-dev.json";
/// 完整目录约 7 MiB。解析前按上限读取，避免异常响应占满内存。
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_MODELS: usize = 256;
const TIMEOUT: Duration = Duration::from_secs(20);

/// GoldBot 供应商 → models.dev provider id，按优先级排列。运行时优先选用 `api` 与当前
/// 基础地址一致的条目，以便同一厂商的编码套餐与通用端点各自得到准确目录。
const PROVIDERS: &[(&str, &[&str])] = &[
    ("GLM", &["zhipuai-coding-plan", "zhipuai"]),
    ("Kimi", &["kimi-code-plan-cn", "moonshotai-cn"]),
    ("Mimo", &["xiaomi"]),
    ("DeepSeek", &["deepseek"]),
    ("MiniMax", &["minimax-cn"]),
];

/// 缓存中每个模型只保留本层消费的字段。文件不写地址中的凭据、密钥或原始响应。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DiscoveredModel {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub tool_call: bool,
    #[serde(default)]
    pub deprecated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct RemoteProvider {
    api: String,
    models: BTreeMap<String, DiscoveredModel>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    providers: BTreeMap<String, RemoteProvider>,
}

// 与 models.toml 相同，本机目录由同一进程内的会话共享，只在加载或刷新时整体替换。
static CACHE: RwLock<Option<Cache>> = RwLock::new(None);

fn ids(label: &str) -> Option<&'static [&'static str]> {
    PROVIDERS
        .iter()
        .find(|(name, _)| *name == label)
        .map(|(_, ids)| *ids)
}

/// 文件只保留映射表中的 provider，且模型数量受限，避免被篡改的缓存撑大内存。
fn valid_cache(cache: &Cache) -> bool {
    cache.providers.len() <= PROVIDERS.iter().map(|(_, ids)| ids.len()).sum::<usize>()
        && cache
            .providers
            .values()
            .all(|p| p.models.len() <= MAX_MODELS)
}

fn positive(value: Option<u64>) -> Option<u32> {
    value.filter(|v| *v > 0).and_then(|v| u32::try_from(v).ok())
}

fn parse(body: &[u8]) -> Result<Cache> {
    let data: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| ModelRefreshError::InvalidResponse)?;
    let root = data.as_object().ok_or(ModelRefreshError::InvalidResponse)?;
    let mut providers: BTreeMap<String, RemoteProvider> = BTreeMap::new();
    for (_, ids) in PROVIDERS {
        for id in *ids {
            if providers.contains_key(*id) {
                continue;
            }
            let Some(entry) = root.get(*id) else {
                continue;
            };
            let mut models = BTreeMap::new();
            if let Some(items) = entry["models"].as_object() {
                for (model, item) in items {
                    if !valid_model_id(model) || models.len() >= MAX_MODELS {
                        continue;
                    }
                    let limit = &item["limit"];
                    models.insert(
                        model.clone(),
                        DiscoveredModel {
                            context_window_tokens: positive(limit["context"].as_u64()),
                            max_output_tokens: positive(limit["output"].as_u64()),
                            tool_call: item["tool_call"].as_bool().unwrap_or(false),
                            deprecated: item["status"].as_str() == Some("deprecated"),
                        },
                    );
                }
            }
            providers.insert(
                (*id).to_owned(),
                RemoteProvider {
                    api: entry["api"]
                        .as_str()
                        .unwrap_or_default()
                        .trim_end_matches('/')
                        .to_owned(),
                    models,
                },
            );
        }
    }
    if providers.is_empty() {
        return Err(ModelRefreshError::InvalidResponse.into());
    }
    Ok(Cache { providers })
}

/// 优先使用与当前基础地址一致的远端条目；没有对应端点时退回映射表首项。
fn active_provider<'a>(
    label: &str,
    base_url: &str,
    cache: &'a Cache,
) -> Option<&'a RemoteProvider> {
    let ids = ids(label)?;
    let base = base_url.trim_end_matches('/');
    ids.iter()
        .filter_map(|id| cache.providers.get(*id))
        .find(|provider| provider.api == base)
        .or_else(|| ids.iter().find_map(|id| cache.providers.get(*id)))
}

/// 当前端点下可用于对话的模型：支持工具调用且未废弃。
fn usable(provider: &RemoteProvider) -> impl Iterator<Item = (&String, &DiscoveredModel)> {
    provider
        .models
        .iter()
        .filter(|(_, model)| model.tool_call && !model.deprecated)
}

pub(super) fn load(data_dir: &Path) {
    let cache = std::fs::File::open(data_dir.join(CACHE_FILE))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, Cache>(file.take(MAX_BYTES as u64)).ok())
        .filter(valid_cache);
    *CACHE.write().unwrap_or_else(|e| e.into_inner()) = cache;
}

pub(super) fn discovered(label: &str, model: &str, base_url: &str) -> Option<DiscoveredModel> {
    let cache = CACHE.read().unwrap_or_else(|e| e.into_inner());
    active_provider(label, base_url, cache.as_ref()?)
        .and_then(|provider| provider.models.get(model))
        .copied()
}

/// 不在内置预设中、支持工具调用且未废弃的模型。`models.toml` 仍可单独覆盖其能力。
pub(super) fn extra_models(label: &str, base_url: &str, known: &[&str]) -> Vec<String> {
    let guard = CACHE.read().unwrap_or_else(|e| e.into_inner());
    let Some(cache) = guard.as_ref() else {
        return Vec::new();
    };
    let Some(provider) = active_provider(label, base_url, cache) else {
        return Vec::new();
    };
    usable(provider)
        .filter(|(id, _)| !known.contains(&id.as_str()))
        .map(|(id, _)| id.clone())
        .collect()
}

/// 仅在测试中替换进程级缓存。传入 models.dev 原始格式的 JSON；`None` 等价于从未刷新。
#[cfg(test)]
pub(super) fn replace_for_tests(json: Option<&str>) {
    let cache = json.and_then(|text| parse(text.as_bytes()).ok());
    *CACHE.write().unwrap_or_else(|e| e.into_inner()) = cache;
}

/// 用户触发时拉取完整目录，只落盘映射表涉及的条目。
pub(super) async fn refresh(
    label: &str,
    base_url: &str,
    client: &reqwest::Client,
    data_dir: &Path,
) -> Result<usize> {
    fetch_and_store(label, base_url, URL, client, data_dir).await
}

/// 校验和写入都成功后才替换内存缓存，失败时磁盘与内存都保留上一次结果。
async fn fetch_and_store(
    label: &str,
    base_url: &str,
    url: &str,
    client: &reqwest::Client,
    data_dir: &Path,
) -> Result<usize> {
    let mut response = client
        .get(url)
        .timeout(TIMEOUT)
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
        if body.len() + chunk.len() > MAX_BYTES {
            return Err(ModelRefreshError::TooLarge.into());
        }
        body.extend_from_slice(&chunk);
    }
    let cache = tokio::task::spawn_blocking(move || parse(&body))
        .await
        .context("解析 models.dev 目录的后台任务中止")??;
    let count = active_provider(label, base_url, &cache).map_or(0, |p| usable(p).count());
    let path = data_dir.join(CACHE_FILE);
    tokio::task::spawn_blocking(move || {
        atomic_file::write_overwrite(&path, &serde_json::to_string(&cache)?, true)
            .map_err(|_| ModelRefreshError::Storage)?;
        *CACHE.write().unwrap_or_else(|e| e.into_inner()) = Some(cache);
        Ok(count)
    })
    .await
    .context("保存 models.dev 目录的后台任务中止")?
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::catalog::{ModelProfile, set_profiles_for_tests};
    use super::*;
    use crate::agent::provider::{ENV_LOCK, LlmBackend};

    /// 进程级缓存只在测试中替换；守卫析构时恢复为“从未刷新”。
    struct CacheGuard;

    impl CacheGuard {
        fn set(body: &serde_json::Value) -> Self {
            replace_for_tests(Some(&body.to_string()));
            Self
        }
    }

    impl Drop for CacheGuard {
        fn drop(&mut self) {
            replace_for_tests(None);
        }
    }

    fn remote() -> serde_json::Value {
        json!({
            "zhipuai-coding-plan": {"api": "https://open.bigmodel.cn/api/coding/paas/v4/", "models": {
                "glm-5.4": {"tool_call": true, "limit": {"context": 1000000, "output": 131072}},
                "glm-5.3": {"tool_call": true, "limit": {"context": 1000000, "output": 131072}},
                "glm-legacy": {"tool_call": true, "status": "deprecated", "limit": {"context": 128000}},
                "glm-embed": {"tool_call": false, "limit": {"context": 2000}}
            }},
            "zhipuai": {"api": "https://open.bigmodel.cn/api/paas/v4", "models": {
                "glm-5.2": {"tool_call": true, "limit": {"context": 1000000}},
                "glm-5.4": {"tool_call": true, "limit": {"context": 999999}}
            }},
            "deepseek": {"api": "https://api.deepseek.com", "models": {
                "deepseek-flash": {"tool_call": true, "limit": {"context": 1048576, "output": 393216}},
                "deepseek-old": {"tool_call": true, "status": "deprecated"},
                "bad id": {"tool_call": true}
            }},
            "xiaomi": {"api": "https://api.xiaomimimo.com/v1", "models": {
                "mimo-v3-pro": {"tool_call": true, "limit": {"context": 512000, "output": 65536}},
                "mimo-v2-old": {"tool_call": true, "status": "deprecated"},
                "mimo-v3-tts": {"tool_call": false}
            }},
            "openai": {"api": "https://api.openai.com/v1", "models": {
                "gpt-9": {"tool_call": true, "limit": {"context": 1000}}
            }}
        })
    }

    /// 在指定 GLM 端点下构造后端，随后恢复环境变量。
    fn glm(base_url: Option<&str>, model: &str) -> LlmBackend {
        let previous = std::env::var_os("BIGMODEL_CODING_BASE_URL");
        unsafe {
            match base_url {
                Some(url) => std::env::set_var("BIGMODEL_CODING_BASE_URL", url),
                None => std::env::remove_var("BIGMODEL_CODING_BASE_URL"),
            }
        }
        let backend = LlmBackend::from_label("GLM", model).unwrap();
        unsafe {
            match previous {
                Some(value) => std::env::set_var("BIGMODEL_CODING_BASE_URL", value),
                None => std::env::remove_var("BIGMODEL_CODING_BASE_URL"),
            }
        }
        backend
    }

    fn glm_models() -> Vec<String> {
        LlmBackend::session_models()
            .into_iter()
            .filter(|m| m.backend_label() == "GLM")
            .map(|m| m.model_name().to_owned())
            .collect()
    }

    fn deepseek_window() -> u32 {
        LlmBackend::from_label("DeepSeek", "deepseek-flash")
            .unwrap()
            .context_window_tokens()
    }

    #[test]
    fn parse_keeps_only_mapped_providers_and_bounded_fields() {
        let cache = parse(remote().to_string().as_bytes()).unwrap();
        assert_eq!(cache.providers.len(), 4, "openai 不在映射表");
        let coding = &cache.providers["zhipuai-coding-plan"];
        assert_eq!(coding.api, "https://open.bigmodel.cn/api/coding/paas/v4");
        assert_eq!(coding.models.len(), 4);
        assert_eq!(
            coding.models["glm-5.4"],
            DiscoveredModel {
                context_window_tokens: Some(1_000_000),
                max_output_tokens: Some(131_072),
                tool_call: true,
                deprecated: false,
            }
        );
        assert!(coding.models["glm-legacy"].deprecated);
        assert!(!coding.models["glm-embed"].tool_call);
        let deepseek = &cache.providers["deepseek"];
        assert!(!deepseek.models.contains_key("bad id"));
        assert_eq!(
            deepseek.models["deepseek-old"],
            DiscoveredModel {
                tool_call: true,
                deprecated: true,
                ..Default::default()
            }
        );
        for invalid in ["not json".as_bytes(), b"[]", b"{}", b"{\"openai\":{}}"] {
            let error = parse(invalid).unwrap_err();
            assert_eq!(
                error.downcast_ref::<ModelRefreshError>(),
                Some(&ModelRefreshError::InvalidResponse)
            );
        }
        // 单个 provider 的模型数封顶，超出部分静默丢弃。
        let huge = json!({"deepseek": {"models": (0..MAX_MODELS + 1)
            .map(|i| (format!("deepseek-{i}"), json!({"tool_call": true})))
            .collect::<serde_json::Map<_, _>>()}});
        assert_eq!(
            parse(huge.to_string().as_bytes()).unwrap().providers["deepseek"]
                .models
                .len(),
            MAX_MODELS
        );
    }

    #[test]
    fn endpoint_selects_the_matching_remote_entry_and_falls_back_to_the_first() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _cache = CacheGuard::set(&remote());
        // 默认 coding 端点命中 zhipuai-coding-plan。
        let coding = glm(None, "glm-5.4");
        assert_eq!(coding.context_window_tokens(), 1_000_000);
        assert_eq!(coding.max_output_tokens(), Some(131_072));
        assert!(glm(None, "glm-legacy").is_deprecated());
        // 换成通用端点后命中 zhipuai：同一模型 ID 采用该端点的窗口，废弃状态随之变化。
        let general = "https://open.bigmodel.cn/api/paas/v4";
        assert_eq!(
            glm(Some(general), "glm-5.4").context_window_tokens(),
            999_999
        );
        assert!(!glm(Some(general), "glm-legacy").is_deprecated());
        // 网关地址没有对应条目时退回映射表首项。
        let gateway = glm(Some("https://gateway.invalid/v1"), "glm-5.4");
        assert_eq!(gateway.context_window_tokens(), 1_000_000);
        // 映射表之外没有缓存的供应商不受影响。
        assert!(
            LlmBackend::from_label("Kimi", "kimi-k2.5")
                .unwrap()
                .max_output_tokens()
                .is_none()
        );
    }

    #[test]
    fn overlay_order_is_builtin_then_models_dev_then_models_toml_then_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        for name in [
            "GOLDBOT_CONTEXT_WINDOW_TOKENS",
            "DEEPSEEK_CONTEXT_WINDOW_TOKENS",
        ] {
            unsafe { std::env::remove_var(name) }
        }
        // 内置：DeepSeek 常量为 1M。
        replace_for_tests(None);
        assert_eq!(deepseek_window(), 1_000_000);
        // 内置 → models.dev。
        let _cache = CacheGuard::set(&remote());
        let deepseek = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        assert_eq!(deepseek.context_window_tokens(), 1_048_576);
        assert_eq!(deepseek.max_output_tokens(), Some(393_216));
        // models.toml 优先于 models.dev。
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "deepseek/deepseek-flash".to_owned(),
            ModelProfile {
                context_window_tokens: Some(123_456),
                max_output_tokens: Some(7_000),
                ..Default::default()
            },
        );
        set_profiles_for_tests(profiles);
        let configured = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        assert_eq!(configured.context_window_tokens(), 123_456);
        assert_eq!(configured.max_output_tokens(), Some(7_000));
        set_profiles_for_tests(BTreeMap::new());
        // 厂商环境变量优先于 models.dev；全局变量优先级最高。
        unsafe { std::env::set_var("DEEPSEEK_CONTEXT_WINDOW_TOKENS", "222222") }
        assert_eq!(deepseek_window(), 222_222);
        unsafe { std::env::set_var("GOLDBOT_CONTEXT_WINDOW_TOKENS", "333333") }
        assert_eq!(deepseek_window(), 333_333);
        unsafe {
            std::env::remove_var("GOLDBOT_CONTEXT_WINDOW_TOKENS");
            std::env::remove_var("DEEPSEEK_CONTEXT_WINDOW_TOKENS");
        }
    }

    #[test]
    fn new_models_are_appended_but_deprecated_or_non_tool_models_are_not() {
        let _guard = ENV_LOCK.lock().unwrap();
        let before = glm_models();
        {
            let _cache = CacheGuard::set(&remote());
            let after = glm_models();
            assert!(after.contains(&"glm-5.3".to_owned()));
            assert!(!after.contains(&"glm-legacy".to_owned()), "废弃模型不追加");
            assert!(
                !after.contains(&"glm-embed".to_owned()),
                "不支持工具的模型不追加"
            );
            assert!(
                !after.contains(&"glm-5.2".to_owned()),
                "当前端点条目之外的模型不追加"
            );
            assert!(
                !after.contains(&"gpt-9".to_owned()),
                "映射表之外的供应商不追加"
            );
            // 内置预设保持原有顺序，新模型只在末尾追加。
            assert_eq!(&after[..before.len()], &before[..]);
            // 新模型沿用供应商现有的思考模式，不从远端推导。
            let added = LlmBackend::from_label("GLM", "glm-5.3").unwrap();
            assert_eq!(added.thought_levels(), &["low", "high", "max"]);
        }
        // 缓存被清空后目录立即回到内置状态。
        assert_eq!(glm_models(), before);
    }

    #[test]
    fn offline_falls_back_to_builtin_catalog() {
        let _guard = ENV_LOCK.lock().unwrap();
        let builtin = glm_models();
        replace_for_tests(None);
        assert_eq!(glm_models(), builtin);
        assert_eq!(glm(None, "glm-5.4").context_window_tokens(), 1_000_000);
        // 损坏、缺少映射条目或没有可用模型的缓存与缺失等价。
        for broken in [
            "not json",
            "[]",
            "{}",
            "{\"openai\":{\"api\":\"x\",\"models\":{}}}",
        ] {
            replace_for_tests(Some(broken));
            assert_eq!(glm_models(), builtin, "{broken}");
        }
        // 磁盘缓存经 `load` 读取后与直接替换等价；损坏或超限的文件同样被忽略。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        let good = parse(remote().to_string().as_bytes()).unwrap();
        std::fs::write(&path, serde_json::to_string(&good).unwrap()).unwrap();
        load(dir.path());
        assert!(glm_models().contains(&"glm-5.3".to_owned()));
        for broken in [
            "not json".to_owned(),
            "{}".to_owned(),
            serde_json::to_string(&Cache {
                providers: [(
                    "deepseek".to_owned(),
                    RemoteProvider {
                        api: String::new(),
                        models: (0..MAX_MODELS + 1)
                            .map(|i| {
                                (
                                    format!("m{i}"),
                                    DiscoveredModel {
                                        tool_call: true,
                                        ..Default::default()
                                    },
                                )
                            })
                            .collect(),
                    },
                )]
                .into_iter()
                .collect(),
            })
            .unwrap(),
        ] {
            std::fs::write(&path, broken).unwrap();
            load(dir.path());
            assert_eq!(glm_models(), builtin);
        }
    }

    // 测试运行在单线程 runtime；环境变量在 await 期间必须保持不变，而后台任务不读取它们。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn refresh_failure_keeps_the_last_good_cache_and_reports_typed_errors() {
        let _guard = ENV_LOCK.lock().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api.json", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            for (status, body) in [
                ("200 OK", remote().to_string()),
                ("503 Service Unavailable", "private-body".to_owned()),
                ("200 OK", "private-body".to_owned()),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let base = "https://open.bigmodel.cn/api/coding/paas/v4";
        {
            let _cache = CacheGuard::set(&remote());
            replace_for_tests(None);
            // 刷新成功：按当前端点统计可用模型并原子落盘。
            let count = fetch_and_store("GLM", base, &url, &client, dir.path())
                .await
                .unwrap();
            assert_eq!(count, 2);
            assert!(glm_models().contains(&"glm-5.3".to_owned()));
            let saved = std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap();
            assert!(saved.contains("glm-5.3") && !saved.contains("openai"));
            // HTTP 失败：类型化错误，不泄露响应体，磁盘与内存都保留上一次结果。
            let error = fetch_and_store("GLM", base, &url, &client, dir.path())
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<ModelRefreshError>(),
                Some(&ModelRefreshError::Status(503))
            );
            assert!(!error.to_string().contains("private-body"));
            assert!(glm_models().contains(&"glm-5.3".to_owned()));
            assert_eq!(
                std::fs::read_to_string(dir.path().join(CACHE_FILE)).unwrap(),
                saved
            );
            // 2xx 但内容无法解析：同样保留上一次结果。
            let error = fetch_and_store("GLM", base, &url, &client, dir.path())
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<ModelRefreshError>(),
                Some(&ModelRefreshError::InvalidResponse)
            );
            assert!(glm_models().contains(&"glm-5.3".to_owned()));
            // MiMo 共享同一 models.dev 缓存：只追加支持工具且未废弃的新模型。
            let mimo_models: Vec<_> = LlmBackend::session_models()
                .into_iter()
                .filter(|m| m.backend_label() == "Mimo")
                .map(|m| m.model_name().to_owned())
                .collect();
            assert!(mimo_models.contains(&"mimo-v3-pro".to_owned()));
            assert!(!mimo_models.contains(&"mimo-v2-old".to_owned()));
            assert!(!mimo_models.contains(&"mimo-v3-tts".to_owned()));
            let mimo = LlmBackend::from_label("Mimo", "mimo-v3-pro").unwrap();
            assert_eq!(mimo.context_window_tokens(), 512_000);
            assert_eq!(mimo.max_output_tokens(), Some(65_536));
            assert!(mimo.thought_levels().is_empty() && !mimo.supports_images());
        }
        server.join().unwrap();
    }

    #[test]
    fn every_builtin_provider_uses_models_dev_and_unknown_labels_cannot_refresh() {
        for &(label, _) in crate::agent::provider::BACKEND_PRESETS {
            assert!(super::super::can_refresh_models(label), "{label}");
            let provider = crate::agent::provider::Provider::from_label(label).unwrap();
            assert_eq!(
                provider.spec().refresh_source,
                crate::agent::provider::RefreshSource::ModelsDev,
                "{label}"
            );
        }
        assert!(!super::super::can_refresh_models("unknown"));
    }
}
