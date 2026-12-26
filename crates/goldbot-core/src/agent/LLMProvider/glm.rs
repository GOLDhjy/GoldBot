use std::sync::{Arc, OnceLock};

use super::{
    ProviderSpec, ReasoningReplay, RefreshSource, RequestThinking, WireProtocol,
    request::{GenerationParams, ThinkingParam},
    spec::{
        declared_presets, fixed_context_window, identity, keep_model, no_extra_headers,
        no_extra_models, no_unknown_thinking,
    },
};

const DEFAULT_BASE_URL: &str = "https://open.bigmodel.cn/api/coding/paas/v4";
const DEFAULT_MODEL: &str = "glm-5.4";
const CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;
pub(super) const PRESETS: &[&str] = &[DEFAULT_MODEL];

/// GLM-5.4 禁止关闭思考，终端开关仅影响本地显示。
pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    GenerationParams {
        model: normalize_glm_model(model),
        thinking: Some(ThinkingParam::new(true)),
        reasoning_effort: thinking.effort,
        ..Default::default()
    }
}

/// 只认 coding 端点变量；通用端点的 `BIGMODEL_BASE_URL` 不再生效。
pub(super) fn base_url_from_env() -> String {
    crate::agent::credentials::resolve_env("BIGMODEL_CODING_BASE_URL")
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
}

fn resolve_base_url(_spec: &ProviderSpec) -> String {
    base_url_from_env()
}

pub(super) fn normalize_glm_model_name(model: &str) -> Option<String> {
    let model = model.trim();
    if model.eq_ignore_ascii_case(DEFAULT_MODEL) {
        Some(DEFAULT_MODEL.to_string())
    } else {
        super::valid_model_id(model).then(|| model.to_owned())
    }
}

pub(super) fn default_glm_model() -> String {
    ["BIGMODEL_MODEL", "BIGMODEL_CODING_MODEL"]
        .iter()
        .filter_map(|name| crate::agent::credentials::resolve_env(name))
        .find_map(|model| normalize_glm_model_name(&model))
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

fn normalize_glm_model(model: &str) -> String {
    normalize_glm_model_name(model).unwrap_or_else(default_glm_model)
}

fn default_model(_spec: &ProviderSpec) -> String {
    default_glm_model()
}

pub(super) fn spec() -> &'static ProviderSpec {
    static SPEC: OnceLock<ProviderSpec> = OnceLock::new();
    SPEC.get_or_init(|| ProviderSpec {
        id: "GLM",
        aliases: &["glm-coding", "glm_coding", "glmcoding"],
        key_env: "BIGMODEL_API_KEY",
        base_url_env: "BIGMODEL_CODING_BASE_URL",
        model_env: Some("BIGMODEL_MODEL"),
        effort_env: Some("BIGMODEL_EFFORT"),
        context_window_env: &[
            "BIGMODEL_CONTEXT_WINDOW_TOKENS",
            "BIGMODEL_CODING_CONTEXT_WINDOW_TOKENS",
        ],
        builtin_context_window_tokens: Some(CONTEXT_WINDOW_TOKENS),
        default_base_url: DEFAULT_BASE_URL.to_string(),
        protocol: WireProtocol::OpenAiChatCompletions,
        reasoning_replay: ReasoningReplay::Originating,
        refresh_source: RefreshSource::ModelsDev,
        default_thinking: super::ThinkingMode::Effort,
        fixed_thinking_is_server: false,
        presets: Arc::from(PRESETS.iter().map(|m| m.to_string()).collect::<Vec<_>>()),
        fallback_model: None,
        resolve_base_url,
        default_model,
        session_presets: declared_presets,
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
    use crate::agent::provider::{ENV_LOCK, LlmBackend, effort_from_env};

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
    fn glm_defaults_to_coding_endpoint() {
        assert_eq!(
            DEFAULT_BASE_URL,
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
    }

    #[test]
    fn glm_ignores_legacy_base_url_override() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_BASE_URL", "https://open.bigmodel.cn/api/paas/v4");
            std::env::remove_var("BIGMODEL_CODING_BASE_URL");
        }

        assert_eq!(base_url_from_env(), DEFAULT_BASE_URL);

        unsafe {
            std::env::remove_var("BIGMODEL_BASE_URL");
        }
    }

    #[test]
    fn glm_uses_coding_base_url_override_when_present() {
        let _guard = ENV_LOCK.lock().unwrap();

        let custom = "https://example.com/custom/coding";
        unsafe {
            std::env::set_var("BIGMODEL_BASE_URL", "https://open.bigmodel.cn/api/paas/v4");
            std::env::set_var("BIGMODEL_CODING_BASE_URL", custom);
        }

        assert_eq!(base_url_from_env(), custom);

        unsafe {
            std::env::remove_var("BIGMODEL_BASE_URL");
            std::env::remove_var("BIGMODEL_CODING_BASE_URL");
        }
    }

    #[test]
    fn glm_normalizes_the_preset_but_preserves_other_model_ids() {
        assert_eq!(normalize_glm_model("glm-5.4"), "glm-5.4");
        assert_eq!(normalize_glm_model("GLM-5.4"), "glm-5.4");
        assert_eq!(normalize_glm_model("glm-5.3"), "glm-5.3");
        assert_eq!(
            normalize_glm_model(" Gateway/GLM:Next "),
            "Gateway/GLM:Next"
        );
    }

    #[test]
    fn effort_from_env_accepts_valid_levels() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", "high");
        }
        assert_eq!(effort_from_env("BIGMODEL_EFFORT", false), Some("high"));

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", " LOW ");
        }
        assert_eq!(effort_from_env("BIGMODEL_EFFORT", false), Some("low"));

        unsafe {
            std::env::remove_var("BIGMODEL_EFFORT");
        }
    }

    #[test]
    fn effort_from_env_ignores_invalid_levels() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", "ultra");
        }
        assert_eq!(effort_from_env("BIGMODEL_EFFORT", false), None);

        unsafe {
            std::env::remove_var("BIGMODEL_EFFORT");
        }
    }

    #[test]
    fn build_request_includes_reasoning_effort_and_enabled_thinking() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", "max");
        }

        let backend = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        let body = request_params("glm-5.4", backend.request_thinking(false));
        assert_eq!(body.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(body.thinking.as_ref().unwrap().kind, "enabled");

        let mut session = backend.clone();
        session.use_session_defaults();
        assert_eq!(session.thought_level(), Some("max"));
        assert!(session.set_thought_level("low"));
        assert!(!session.set_thought_level("off"));
        let body = request_params("glm-5.4", session.request_thinking(false));
        assert_eq!(body.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(body.thinking.as_ref().unwrap().kind, "enabled");
        assert_eq!(
            backend.request_thinking(true).effort.as_deref(),
            Some("max")
        );

        unsafe {
            std::env::remove_var("BIGMODEL_EFFORT");
        }
    }
}
