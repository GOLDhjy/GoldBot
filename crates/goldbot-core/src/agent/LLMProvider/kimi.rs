use std::sync::{Arc, OnceLock};

use super::{
    ProviderSpec, ReasoningReplay, RefreshSource, RequestThinking, ThinkingMode, WireProtocol,
    request::{GenerationParams, ThinkingParam},
    spec::{fixed_context_window, identity, no_extra_models, no_unknown_thinking},
};

const DEFAULT_CODING_BASE_URL: &str = "https://api.kimi.com/coding/v1";
const DEFAULT_BASE_URL: &str = "https://api.moonshot.cn/v1";
const DEFAULT_MODEL: &str = "kimi-k2.5";
const CONTEXT_WINDOW_TOKENS: u32 = 256_000;
const MAX_COMPLETION_TOKENS: u32 = 32768;
pub(super) const PRESETS: &[&str] = &["kimi-for-coding"];

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    kimi_params(model, thinking.enabled, coding_endpoint_from_env())
}

fn kimi_params(model: &str, enabled: bool, coding: bool) -> GenerationParams {
    // K2.5 的采样参数固定。Coding 端点自行控制思考开关。
    GenerationParams {
        model: normalize_model_for_endpoint(model, coding),
        max_completion_tokens: Some(MAX_COMPLETION_TOKENS),
        thinking: (!coding).then_some(ThinkingParam::new(enabled)),
        ..Default::default()
    }
}

/// 显式 `KIMI_BASE_URL` 优先；否则按密钥前缀区分 coding 与通用端点。
pub(super) fn base_url_from_env() -> String {
    crate::agent::credentials::resolve_env("KIMI_BASE_URL").unwrap_or_else(|| {
        if crate::agent::credentials::resolve_key("KIMI_API_KEY")
            .is_some_and(|key| key.starts_with("sk-kimi-"))
        {
            DEFAULT_CODING_BASE_URL.to_string()
        } else {
            DEFAULT_BASE_URL.to_string()
        }
    })
}

pub(super) fn coding_endpoint_from_env() -> bool {
    base_url_from_env().contains("api.kimi.com/coding")
}

pub(super) fn normalize_model_for_endpoint(model: &str, coding_endpoint: bool) -> String {
    if !coding_endpoint {
        return model.to_string();
    }
    match model {
        "kimi-k2.5"
        | "k2p5"
        | "kimi-latest"
        | "kimi-thinking-preview"
        | "kimi-k2-0711-preview"
        | "kimi-k2-0905-preview"
        | "kimi-k2-turbo-preview" => "kimi-for-coding".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn default_kimi_model() -> String {
    if coding_endpoint_from_env() {
        "kimi-for-coding".to_string()
    } else {
        DEFAULT_MODEL.to_string()
    }
}

fn resolve_base_url(_spec: &ProviderSpec) -> String {
    base_url_from_env()
}

fn default_model(_spec: &ProviderSpec) -> String {
    crate::agent::credentials::resolve_env("KIMI_MODEL").unwrap_or_else(default_kimi_model)
}

/// 预设随端点变化；自定义网关明确指定的模型名仍由 `models.toml` 保留。
fn session_presets(spec: &ProviderSpec) -> Vec<String> {
    if coding_endpoint_from_env() {
        spec.presets.to_vec()
    } else {
        vec![DEFAULT_MODEL.to_string()]
    }
}

/// Coding 端点自行控制思考开关，并把旧别名归一到 `kimi-for-coding`。
fn prepare_session_model(_spec: &ProviderSpec, model: String) -> (String, bool) {
    if coding_endpoint_from_env() {
        (normalize_model_for_endpoint(&model, true), true)
    } else {
        (model, false)
    }
}

fn extra_headers(spec: &ProviderSpec) -> Vec<(&'static str, String)> {
    (resolve_base_url(spec).contains("api.kimi.com"))
        .then(|| ("X-Kimi-Coding-Agent", "GoldBot".to_string()))
        .into_iter()
        .collect()
}

pub(super) fn spec() -> &'static ProviderSpec {
    static SPEC: OnceLock<ProviderSpec> = OnceLock::new();
    SPEC.get_or_init(|| ProviderSpec {
        id: "Kimi",
        aliases: &[],
        key_env: "KIMI_API_KEY",
        base_url_env: "KIMI_BASE_URL",
        model_env: Some("KIMI_MODEL"),
        effort_env: None,
        context_window_env: &["KIMI_CONTEXT_WINDOW_TOKENS"],
        builtin_context_window_tokens: Some(CONTEXT_WINDOW_TOKENS),
        default_base_url: DEFAULT_BASE_URL.to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::Originating,
        refresh_source: RefreshSource::ModelsDev,
        default_thinking: ThinkingMode::Toggle,
        fixed_thinking_is_server: true,
        presets: Arc::from(PRESETS.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
        fallback_model: Some(DEFAULT_MODEL.to_string()),
        resolve_base_url,
        default_model,
        session_presets,
        prepare_session_model,
        normalize_model: identity,
        context_window_tokens: fixed_context_window,
        supports_images: |model| matches!(model, "kimi-k2.5" | "kimi-for-coding"),
        unknown_model_thinking: no_unknown_thinking,
        extra_models: no_extra_models,
        generation_params: request_params,
        extra_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_body_only_sends_required_fields() {
        // 验证 K2.5 请求体不包含 temperature/top_p/n 等不可修改字段
        let body = kimi_params("kimi-k2.5", true, false);
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("temperature").is_none());
        assert!(json.get("top_p").is_none());
        assert!(json.get("n").is_none());
        assert!(json.get("presence_penalty").is_none());
        assert!(json.get("frequency_penalty").is_none());
        assert!(json.get("max_tokens").is_none());
        // 应该包含的字段
        assert_eq!(json["model"], "kimi-k2.5");
        assert_eq!(json["max_completion_tokens"], 32768);
        assert_eq!(json["thinking"]["type"], "enabled");
    }

    #[test]
    fn thinking_disabled_serializes_correctly() {
        let body = kimi_params("kimi-k2.5", false, false);
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["thinking"]["type"], "disabled");
    }

    #[test]
    fn coding_endpoint_normalizes_model_aliases() {
        assert!(kimi_params("kimi-k2.5", true, true).thinking.is_none());
        assert_eq!(
            normalize_model_for_endpoint("kimi-k2.5", true),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_model_for_endpoint("k2p5", true),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_model_for_endpoint("kimi-latest", true),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_model_for_endpoint("kimi-thinking-preview", true),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_model_for_endpoint("kimi-k2-0905-preview", true),
            "kimi-for-coding"
        );
        assert_eq!(
            normalize_model_for_endpoint("kimi-k2-turbo-preview", true),
            "kimi-for-coding"
        );
    }

    #[test]
    fn moonshot_endpoint_keeps_model_name() {
        assert_eq!(
            normalize_model_for_endpoint("kimi-k2.5", false),
            "kimi-k2.5"
        );
    }

    #[test]
    fn coding_header_is_only_sent_to_kimi_coding_hosts() {
        let _guard = crate::agent::provider::ENV_LOCK.lock().unwrap();
        let previous = std::env::var_os("KIMI_BASE_URL");
        let spec = spec();
        unsafe {
            std::env::set_var("KIMI_BASE_URL", "https://api.kimi.com/coding/v1");
        }
        assert_eq!(
            extra_headers(spec),
            vec![("X-Kimi-Coding-Agent", "GoldBot".to_string())]
        );
        unsafe {
            std::env::set_var("KIMI_BASE_URL", "https://gateway.invalid/v1");
        }
        assert!(extra_headers(spec).is_empty());
        unsafe {
            match previous {
                Some(value) => std::env::set_var("KIMI_BASE_URL", value),
                None => std::env::remove_var("KIMI_BASE_URL"),
            }
        }
    }
}
