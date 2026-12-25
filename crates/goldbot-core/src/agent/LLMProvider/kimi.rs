use super::{
    RequestThinking,
    request::{GenerationParams, ThinkingParam},
};

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    kimi_params(model, thinking.enabled, coding_endpoint_from_env())
}

fn kimi_params(model: &str, enabled: bool, coding: bool) -> GenerationParams {
    // K2.5 的采样参数固定。Coding 端点自行控制思考开关。
    GenerationParams {
        model: normalize_model_for_endpoint(model, coding),
        max_completion_tokens: Some(32768),
        thinking: (!coding).then_some(ThinkingParam::new(enabled)),
        ..Default::default()
    }
}

pub(super) fn base_url_from_env() -> String {
    crate::agent::credentials::resolve_env("KIMI_BASE_URL").unwrap_or_else(|| {
        if crate::agent::credentials::resolve_key("KIMI_API_KEY")
            .is_some_and(|key| key.starts_with("sk-kimi-"))
        {
            "https://api.kimi.com/coding/v1".to_string()
        } else {
            "https://api.moonshot.cn/v1".to_string()
        }
    })
}

pub(super) fn coding_endpoint_from_env() -> bool {
    is_kimi_coding_endpoint(&base_url_from_env())
}

fn is_kimi_coding_endpoint(base_url: &str) -> bool {
    base_url.contains("api.kimi.com/coding")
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
}
