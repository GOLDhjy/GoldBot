use std::sync::OnceLock;

use super::{
    ProviderSpec, ReasoningReplay, RequestThinking, ThinkingMode, WireProtocol, builtin,
    request::GenerationParams,
    spec::{
        declared_presets, env_or_default_base_url, keep_model, no_extra_headers, no_extra_models,
    },
};

const DEFAULT_BASE_URL: &str = "https://api.minimaxi.com/v1";
const DEFAULT_MODEL: &str = "MiniMax-M2.5";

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
        declared_context_window_tokens: None,
        default_base_url: DEFAULT_BASE_URL.to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::Originating,
        // 思考开关仅控制是否分流，客户端总是将它与正文分开。
        default_thinking: ThinkingMode::Server,
        fixed_thinking_is_server: false,
        presets: builtin::presets("MiniMax").into(),
        fallback_model: Some(DEFAULT_MODEL.to_string()),
        resolve_base_url: env_or_default_base_url,
        default_model,
        session_presets: declared_presets,
        prepare_session_model: keep_model,
        unknown_model_thinking: |_, _| None,
        extra_models: no_extra_models,
        output_field: super::request::OutputField::MaxCompletionTokens,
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
