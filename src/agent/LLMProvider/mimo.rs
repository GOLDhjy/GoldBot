use super::{
    RequestThinking,
    request::{GenerationParams, ThinkingParam},
};

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    GenerationParams {
        model: super::normalize_mimo_model_name(model),
        temperature: Some(1.0),
        top_p: Some(0.95),
        frequency_penalty: Some(0.0),
        presence_penalty: Some(0.0),
        thinking: Some(ThinkingParam::new(thinking.enabled)),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_param_enabled_serializes_correctly() {
        let json = serde_json::to_string(&ThinkingParam { kind: "enabled" }).unwrap();
        assert_eq!(json, r#"{"type":"enabled"}"#);
    }
}
