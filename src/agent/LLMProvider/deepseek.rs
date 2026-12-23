use super::{
    RequestThinking,
    request::{GenerationParams, ThinkingParam},
};

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    // 沿用默认采样参数，思考关闭时不发送强度。
    GenerationParams {
        model: normalize_deepseek_model(model),
        thinking: Some(ThinkingParam::new(thinking.enabled)),
        reasoning_effort: thinking.enabled.then_some(thinking.effort).flatten(),
        ..Default::default()
    }
}

/// 归一化模型名：仅接受官方模型，未知值回落默认模型。
fn normalize_deepseek_model(model: &str) -> String {
    super::normalize_deepseek_model_name(model).unwrap_or_else(super::default_deepseek_model)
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
    fn unknown_model_falls_back_to_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("DEEPSEEK_MODEL", "deepseek-v4-pro");
        }
        assert_eq!(normalize_deepseek_model("gpt-4o"), "deepseek-v4-pro");
        unsafe {
            std::env::remove_var("DEEPSEEK_MODEL");
        }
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
