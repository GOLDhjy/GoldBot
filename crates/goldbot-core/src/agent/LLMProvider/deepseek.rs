use std::sync::{Arc, OnceLock};

use super::{
    ProviderSpec, ReasoningReplay, RefreshSource, RequestThinking, ThinkingMode, WireProtocol,
    request::{GenerationParams, ThinkingParam},
    spec::{
        env_or_default_base_url, fixed_context_window, identity, keep_model, no_extra_headers,
        no_extra_models, no_unknown_thinking,
    },
    valid_model_id,
};

pub(super) const DEFAULT_MODEL: &str = "deepseek-flash";
pub(super) const PRO_MODEL: &str = "deepseek-v4-pro";
pub(super) const PRESETS: &[&str] = &[DEFAULT_MODEL, PRO_MODEL];
const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
const CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    // 沿用默认采样参数，思考关闭时不发送强度。
    GenerationParams {
        model: normalize_deepseek_model(model),
        thinking: Some(ThinkingParam::new(thinking.enabled)),
        reasoning_effort: thinking.enabled.then_some(thinking.effort).flatten(),
        ..Default::default()
    }
}

pub(super) fn normalize_deepseek_model_name(model: &str) -> Option<String> {
    let model = model.trim();
    match model.to_ascii_lowercase().as_str() {
        DEFAULT_MODEL | "deepseek-v4-flash" => Some(DEFAULT_MODEL.to_string()),
        PRO_MODEL => Some(PRO_MODEL.to_string()),
        _ => valid_model_id(model).then(|| model.to_owned()),
    }
}

/// `DEEPSEEK_MODEL` 或最新版 Flash。
pub(super) fn default_deepseek_model() -> String {
    crate::agent::credentials::resolve_env("DEEPSEEK_MODEL")
        .and_then(|model| normalize_deepseek_model_name(&model))
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

fn normalize_deepseek_model(model: &str) -> String {
    normalize_deepseek_model_name(model).unwrap_or_else(default_deepseek_model)
}

fn default_model(_spec: &ProviderSpec) -> String {
    default_deepseek_model()
}

pub(super) fn spec() -> &'static ProviderSpec {
    static SPEC: OnceLock<ProviderSpec> = OnceLock::new();
    SPEC.get_or_init(|| ProviderSpec {
        id: "DeepSeek",
        aliases: &[],
        key_env: "DEEPSEEK_API_KEY",
        base_url_env: "DEEPSEEK_BASE_URL",
        model_env: Some("DEEPSEEK_MODEL"),
        effort_env: Some("DEEPSEEK_EFFORT"),
        context_window_env: &["DEEPSEEK_CONTEXT_WINDOW_TOKENS"],
        builtin_context_window_tokens: Some(CONTEXT_WINDOW_TOKENS),
        default_base_url: DEFAULT_BASE_URL.to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        // 思考模式下 DeepSeek 要求所有助手消息都带 reasoning_content。
        reasoning_replay: ReasoningReplay::AllAssistant,
        refresh_source: RefreshSource::ModelsDev,
        default_thinking: ThinkingMode::EffortWithOff,
        fixed_thinking_is_server: false,
        presets: Arc::from(PRESETS.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
        fallback_model: None,
        resolve_base_url: env_or_default_base_url,
        default_model,
        session_presets: super::spec::declared_presets,
        prepare_session_model: keep_model,
        normalize_model: identity,
        context_window_tokens: fixed_context_window,
        supports_images: |model| model == DEFAULT_MODEL,
        unknown_model_thinking: no_unknown_thinking,
        extra_models: no_extra_models,
        generation_params: request_params,
        extra_headers: no_extra_headers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::ENV_LOCK;

    #[test]
    fn thinking_param_enabled_serializes_correctly() {
        let json = serde_json::to_string(&ThinkingParam { kind: "enabled" }).unwrap();
        assert_eq!(json, r#"{"type":"enabled"}"#);
    }

    #[test]
    fn thinking_param_disabled_serializes_correctly() {
        let json = serde_json::to_string(&ThinkingParam { kind: "disabled" }).unwrap();
        assert_eq!(json, r#"{"type":"disabled"}"#);
    }

    #[test]
    fn request_body_only_sends_thinking_fields() {
        // 沿用 API 默认采样参数，确保 Flash 的请求不会混入其他 provider 的配置。
        let body = request_params(
            "deepseek-flash",
            RequestThinking {
                enabled: true,
                effort: Some("high".to_string()),
            },
        );
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("temperature").is_none());
        assert!(json.get("top_p").is_none());
        assert!(json.get("presence_penalty").is_none());
        assert!(json.get("frequency_penalty").is_none());
        assert_eq!(json["model"], "deepseek-flash");
        assert_eq!(json["thinking"]["type"], "enabled");
        assert_eq!(json["reasoning_effort"], "high");
    }

    #[test]
    fn model_aliases_normalize_to_official_names() {
        assert_eq!(normalize_deepseek_model("deepseek-flash"), "deepseek-flash");
        assert_eq!(
            normalize_deepseek_model(" DeepSeek-Flash "),
            "deepseek-flash"
        );
        assert_eq!(
            normalize_deepseek_model("deepseek-v4-pro"),
            "deepseek-v4-pro"
        );
        assert_eq!(
            normalize_deepseek_model("DeepSeek-V4-Pro"),
            "deepseek-v4-pro"
        );
        assert_eq!(
            normalize_deepseek_model("deepseek-v4-flash"),
            "deepseek-flash"
        );
    }

    #[test]
    fn build_request_includes_effort_and_thinking_switch() {
        let _guard = ENV_LOCK.lock().unwrap();
        let previous_model = std::env::var_os("DEEPSEEK_MODEL");
        let previous_effort = std::env::var_os("DEEPSEEK_EFFORT");

        unsafe {
            std::env::set_var("DEEPSEEK_MODEL", "deepseek-v4-pro");
            std::env::set_var("DEEPSEEK_EFFORT", "max");
        }

        let backend =
            crate::agent::provider::LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let custom = request_params("Gateway/DeepSeek:Next", backend.request_thinking(true));
        assert_eq!(custom.model, "Gateway/DeepSeek:Next");
        let body = request_params(" DeepSeek-Flash ", backend.request_thinking(true));
        assert_eq!(body.model, "deepseek-flash");
        assert_eq!(body.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(body.thinking.as_ref().unwrap().kind, "enabled");

        let body = request_params("deepseek-flash", backend.request_thinking(false));
        assert!(body.reasoning_effort.is_none());
        assert_eq!(body.model, "deepseek-flash");
        assert_eq!(body.thinking.as_ref().unwrap().kind, "disabled");

        let mut session = backend.clone();
        session.use_session_defaults();
        assert_eq!(session.thought_level(), Some("max"));
        assert!(session.set_thought_level("low"));
        let build = |backend: &crate::agent::provider::LlmBackend| {
            request_params(backend.model_name(), backend.request_thinking(false))
        };
        let low = build(&session);
        assert_eq!(low.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(low.thinking.unwrap().kind, "enabled");
        assert!(session.set_thought_level("off"));
        let off = serde_json::to_value(build(&session)).unwrap();
        assert_eq!(off["thinking"]["type"], "disabled");
        assert!(off.get("reasoning_effort").is_none());
        assert_eq!(
            backend.request_thinking(true).effort.as_deref(),
            Some("max")
        );

        for (name, previous) in [
            ("DEEPSEEK_MODEL", previous_model),
            ("DEEPSEEK_EFFORT", previous_effort),
        ] {
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}
