use std::sync::{Arc, OnceLock};

use super::{
    ProviderSpec, ReasoningReplay, RefreshSource, RequestThinking, ThinkingMode, WireProtocol,
    request::GenerationParams,
    spec::{
        declared_presets, env_or_default_base_url, fixed_context_window, identity, keep_model,
        never, no_extra_headers, no_extra_models, no_unknown_thinking,
    },
};

const DEFAULT_BASE_URL: &str = "https://api.minimaxi.com/v1";
/// 未指定模型时使用 M2.5；预设列表按从新到旧排列。
const DEFAULT_MODEL: &str = "MiniMax-M2.5";
const CONTEXT_WINDOW_TOKENS: u32 = 204_800;
pub(super) const PRESETS: &[&str] = &[
    "MiniMax-M2.7",
    "MiniMax-M2.7-highspeed",
    DEFAULT_MODEL,
    "MiniMax-M2.5-highspeed",
];

pub(super) fn request_params(model: &str, _thinking: RequestThinking) -> GenerationParams {
    GenerationParams {
        model: model.to_owned(),
        // 始终分流思考内容，避免关闭终端预览时将思考混入答复。
        reasoning_split: Some(true),
        temperature: Some(1.0),
        ..Default::default()
    }
}

fn default_model(spec: &ProviderSpec) -> String {
    super::spec::env_model_or_fallback(spec)
}

pub(super) fn spec() -> &'static ProviderSpec {
    static SPEC: OnceLock<ProviderSpec> = OnceLock::new();
    SPEC.get_or_init(|| ProviderSpec {
        id: "MiniMax",
        aliases: &[],
        key_env: "MINIMAX_API_KEY",
        base_url_env: "MINIMAX_BASE_URL",
        model_env: Some("MINIMAX_MODEL"),
        effort_env: None,
        context_window_env: &["MINIMAX_CONTEXT_WINDOW_TOKENS"],
        builtin_context_window_tokens: Some(CONTEXT_WINDOW_TOKENS),
        default_base_url: DEFAULT_BASE_URL.to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::Originating,
        refresh_source: RefreshSource::ModelsDev,
        // 思考开关仅控制是否分流，客户端总是将它与正文分开。
        default_thinking: ThinkingMode::Server,
        fixed_thinking_is_server: false,
        presets: Arc::from(PRESETS.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
        fallback_model: Some(DEFAULT_MODEL.to_string()),
        resolve_base_url: env_or_default_base_url,
        default_model,
        session_presets: declared_presets,
        prepare_session_model: keep_model,
        normalize_model: identity,
        context_window_tokens: fixed_context_window,
        supports_images: never,
        unknown_model_thinking: no_unknown_thinking,
        extra_models: no_extra_models,
        generation_params: request_params,
        extra_headers: no_extra_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_only_sends_split_and_sampling_fields() {
        let body = request_params(
            "MiniMax-M2.7",
            RequestThinking {
                enabled: true,
                effort: Some("max".into()),
            },
        );
        assert_eq!(
            serde_json::to_value(body).unwrap(),
            serde_json::json!({"model":"MiniMax-M2.7","reasoning_split":true,"temperature":1.0})
        );
    }
}
