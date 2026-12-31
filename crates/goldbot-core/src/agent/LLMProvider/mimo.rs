use std::sync::OnceLock;

use super::{
    ProviderSpec, ReasoningReplay, RequestThinking, ThinkingMode, WireProtocol, builtin,
    request::{GenerationParams, ThinkingParam},
    spec::{keep_model, no_extra_headers},
    valid_model_id,
};
use crate::credentials::resolve_env;

const DEFAULT_MODEL: &str = "mimo-v2.6-pro";

pub(super) fn normalize(model: &str) -> &str {
    builtin::canonical("Mimo", model.trim())
}

pub(super) fn default_model() -> String {
    let model = resolve_env("MIMO_MODEL").unwrap_or_default();
    let model = normalize(&model);
    if model.is_empty() {
        DEFAULT_MODEL
    } else {
        model
    }
    .to_owned()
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

// 保留 MIMO_MODEL 兼容网关原有的思考开关。通过本地目录追加或未识别的 MiMo 型号
// 没有声明思考方式时交由服务端决定。此规则不参与窗口、输出或图片能力查找。
fn unknown_model_thinking(model: &str, configured: bool) -> Option<ThinkingMode> {
    (configured
        || model.to_ascii_lowercase().starts_with("mimo-")
        || extra_models().iter().any(|id| id == model))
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
        declared_context_window_tokens: None,
        default_base_url: "https://api.xiaomimimo.com/v1".to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::ToolCalls,
        default_thinking: ThinkingMode::Toggle,
        fixed_thinking_is_server: false,
        presets: builtin::presets("Mimo").into(),
        fallback_model: Some(DEFAULT_MODEL.to_string()),
        resolve_base_url,
        default_model: default_model_of,
        session_presets: super::spec::declared_presets,
        prepare_session_model: keep_model,
        unknown_model_thinking,
        // 环境变量追加的型号。
        extra_models: |_| extra_models(),
        output_field: super::request::OutputField::MaxCompletionTokens,
        generation_params: request_params,
        extra_headers: no_extra_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_aliases_preserve_the_model_version_and_unknown_ids_keep_their_case() {
        for (raw, expected) in [
            ("MiMo-V2.6-Pro", "mimo-v2.6-pro"),
            ("mimo-v2-6-flash", "mimo-v2.6-flash"),
            ("MiMo-V2-5-Pro", "mimo-v2.5-pro"),
            ("mimo-v2-pro", "mimo-v2-pro"),
            (" Gateway/Next ", "Gateway/Next"),
        ] {
            assert_eq!(normalize(raw), expected);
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
}
