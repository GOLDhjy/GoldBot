use super::{
    RequestThinking,
    request::{GenerationParams, ThinkingParam},
};

const DEFAULT_BASE_URL: &str = "https://open.bigmodel.cn/api/coding/paas/v4";

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    // GLM-5.4 禁止关闭思考，终端开关仅影响本地显示。
    GenerationParams {
        model: normalize_glm_model(model),
        thinking: Some(ThinkingParam::new(true)),
        reasoning_effort: thinking.effort,
        ..Default::default()
    }
}

pub(crate) fn base_url_from_env() -> String {
    if let Some(value) = crate::agent::credentials::resolve_env("BIGMODEL_CODING_BASE_URL")
        && !value.trim().is_empty()
    {
        return value;
    }
    DEFAULT_BASE_URL.to_string()
}

fn normalize_glm_model(model: &str) -> String {
    match model {
        "glm-5.4" | "GLM-5.4" => "glm-5.4".to_string(),
        // 仅支持 GLM-5.4，其他值统一回落到默认模型。
        _ => "glm-5.4".to_string(),
    }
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
    fn glm_model_aliases_normalize_to_official_names() {
        assert_eq!(normalize_glm_model("glm-5.4"), "glm-5.4");
        assert_eq!(normalize_glm_model("GLM-5.4"), "glm-5.4");
        // 旧别名统一回落到最新默认模型。
        assert_eq!(normalize_glm_model("glm-5.3"), "glm-5.4");
        assert_eq!(normalize_glm_model("GLM-5.3"), "glm-5.4");
        assert_eq!(normalize_glm_model("glm-5.1"), "glm-5.4");
        assert_eq!(normalize_glm_model("glm-5"), "glm-5.4");
        assert_eq!(normalize_glm_model("glm-5v-turbo"), "glm-5.4");
        assert_eq!(normalize_glm_model("glm-4.7"), "glm-5.4");
    }

    #[test]
    fn effort_from_env_accepts_valid_levels() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", "high");
        }
        assert_eq!(
            crate::agent::provider::glm_effort_from_env(),
            Some("high".to_string())
        );

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", " LOW ");
        }
        assert_eq!(
            crate::agent::provider::glm_effort_from_env(),
            Some("low".to_string())
        );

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
        assert_eq!(crate::agent::provider::glm_effort_from_env(), None);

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

        let backend = crate::agent::provider::LlmBackend::from_label("GLM", "glm-5.4").unwrap();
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
