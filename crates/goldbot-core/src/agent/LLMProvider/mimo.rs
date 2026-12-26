use std::sync::{Arc, OnceLock};

use super::{
    ProviderSpec, ReasoningReplay, RefreshSource, RequestThinking, ThinkingMode, WireProtocol,
    request::{GenerationParams, ThinkingParam},
    spec::{keep_model, no_extra_headers},
    valid_model_id,
};
use crate::agent::credentials::resolve_env;

/// 当前官方聊天模型均支持 1M 上下文和图片。第一项是未指定模型时的默认值。
pub(super) const PRESETS: &[&str] = &[
    "mimo-v2.6-pro",
    "mimo-v2.6-flash",
    "mimo-v2.6-pro-ultraspeed",
];

// 旧网关仍可能提供这些 ID。只规范拼写，不能把历史选择改成另一款模型。
const LEGACY: &[&str] = &[
    "mimo-v2.5-pro",
    "mimo-v2.5",
    "mimo-v2-pro",
    "mimo-v2-flash",
    "mimo-v2-omni",
];

pub(super) fn known_model(model: &str) -> bool {
    PRESETS.contains(&model) || LEGACY.contains(&model)
}

pub(super) fn normalize(model: &str) -> &str {
    let model = model.trim();
    if known_model(model) {
        return model;
    }
    PRESETS
        .iter()
        .chain(LEGACY)
        .copied()
        .find(|id| {
            model.eq_ignore_ascii_case(id)
                || (id.contains('.') && model.eq_ignore_ascii_case(&id.replace('.', "-")))
        })
        .unwrap_or(model)
}

pub(super) fn default_model() -> String {
    let model = resolve_env("MIMO_MODEL").unwrap_or_default();
    let model = normalize(&model);
    if model.is_empty() { PRESETS[0] } else { model }.to_owned()
}

pub(super) fn base_url() -> String {
    resolve_env("MIMO_BASE_URL")
        .unwrap_or_else(|| "https://api.xiaomimimo.com/v1".to_string())
        .trim_end_matches('/')
        .to_owned()
}

pub(super) fn extra_models() -> Vec<String> {
    resolve_env("MIMO_MODELS")
        .unwrap_or_default()
        .split(',')
        .map(normalize)
        .filter(|id| valid_model_id(id))
        .map(str::to_owned)
        .collect()
}

/// 模型列表混有语音等专用接口。未识别的网关别名可由本机显式添加。
pub(super) fn chat_id(raw: &str) -> Option<&str> {
    let id = normalize(raw);
    let lower = id.to_ascii_lowercase();
    (valid_model_id(id)
        && id.len() > "mimo-".len()
        && lower.starts_with("mimo-")
        && !LEGACY.contains(&id)
        && !lower.split(['-', '_', '.']).any(|word| {
            matches!(
                word,
                "tts" | "asr" | "speech" | "audio" | "embedding" | "embeddings" | "rerank"
            )
        }))
    .then_some(id)
}

pub(super) fn supports_images(model: &str) -> bool {
    PRESETS.contains(&normalize(model))
}

pub(super) fn context_window(model: &str) -> u32 {
    let id = normalize(model);
    if PRESETS.contains(&id) || id == "mimo-v2.5-pro" {
        1_000_000
    } else {
        256_000
    }
}

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    GenerationParams {
        model: normalize(model).to_owned(),
        // 思考模式由接口固定采样参数，非思考模式也使用服务端默认值。
        thinking: Some(ThinkingParam::new(thinking.enabled)),
        ..Default::default()
    }
}

fn resolve_base_url(_spec: &ProviderSpec) -> String {
    base_url()
}

fn default_model_of(_spec: &ProviderSpec) -> String {
    default_model()
}

fn normalize_model(model: &str) -> String {
    normalize(model).to_owned()
}

/// 列表接口不提供能力。未识别的网关型号若被本机显式添加，按服务端模式处理。
fn unknown_model_thinking(
    _spec: &ProviderSpec,
    model: &str,
    configured: bool,
) -> Option<ThinkingMode> {
    (!known_model(model)
        && (configured || chat_id(model).is_some() || extra_models().iter().any(|id| id == model)))
    .then_some(ThinkingMode::Server)
}

pub(super) fn spec() -> &'static ProviderSpec {
    static SPEC: OnceLock<ProviderSpec> = OnceLock::new();
    SPEC.get_or_init(|| ProviderSpec {
        id: "Mimo",
        aliases: &[],
        key_env: "MIMO_API_KEY",
        base_url_env: "MIMO_BASE_URL",
        model_env: Some("MIMO_MODEL"),
        effort_env: Some("MIMO_EFFORT"),
        context_window_env: &["MIMO_CONTEXT_WINDOW_TOKENS"],
        builtin_context_window_tokens: None,
        default_base_url: "https://api.xiaomimimo.com/v1".to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::ToolCalls,
        refresh_source: RefreshSource::EndpointList,
        default_thinking: ThinkingMode::Toggle,
        fixed_thinking_is_server: false,
        presets: Arc::from(PRESETS.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
        fallback_model: Some(PRESETS[0].to_string()),
        resolve_base_url,
        default_model: default_model_of,
        session_presets: super::spec::declared_presets,
        prepare_session_model: keep_model,
        normalize_model,
        context_window_tokens: |_, model| context_window(model),
        supports_images,
        unknown_model_thinking,
        // 环境变量追加的型号与端点列表缓存都在目录层维护。
        extra_models: super::catalog::mimo_extra_models,
        generation_params: request_params,
        extra_headers: no_extra_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_aliases_preserve_the_model_version_and_unknown_ids_keep_their_case() {
        for (raw, expected, window) in [
            ("MiMo-V2.6-Pro", "mimo-v2.6-pro", 1_000_000),
            ("mimo-v2-6-flash", "mimo-v2.6-flash", 1_000_000),
            (
                "mimo-v2.6-pro-ultraspeed",
                "mimo-v2.6-pro-ultraspeed",
                1_000_000,
            ),
            ("MiMo-V2-5-Pro", "mimo-v2.5-pro", 1_000_000),
            ("mimo-v2-pro", "mimo-v2-pro", 256_000),
            (" Gateway/Next ", "Gateway/Next", 256_000),
        ] {
            assert_eq!(normalize(raw), expected);
            assert_eq!(context_window(raw), window);
        }
    }

    #[test]
    fn uses_the_session_thinking_switch_and_server_sampling_defaults() {
        for (enabled, kind) in [(true, "enabled"), (false, "disabled")] {
            let params = request_params(
                "MiMo-V2-6-Pro",
                RequestThinking {
                    enabled,
                    effort: None,
                },
            );
            assert_eq!(
                serde_json::to_value(params).unwrap(),
                serde_json::json!({"model":"mimo-v2.6-pro","thinking":{"type":kind}})
            );
        }
    }

    #[test]
    fn only_explicitly_added_unknown_models_use_server_thinking() {
        assert_eq!(unknown_model_thinking(spec(), "mimo-v2.6-pro", false), None);
        assert_eq!(
            unknown_model_thinking(spec(), "Team/Next", true),
            Some(ThinkingMode::Server)
        );
        assert_eq!(
            unknown_model_thinking(spec(), "mimo-v9-pro", false),
            Some(ThinkingMode::Server)
        );
    }
}
