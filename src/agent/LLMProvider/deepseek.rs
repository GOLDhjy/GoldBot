use anyhow::{Context, Result};
use serde::Serialize;

use crate::agent::provider::{
    LlmProvider, Message, RequestThinking, Role, Usage, response::read_response,
};

#[derive(Clone, Copy)]
pub(crate) struct DeepSeekProvider;

// ── 请求类型 ──────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct ApiMessage {
    role: &'static str,
    content: String,
}

#[derive(Serialize)]
struct ThinkingParam {
    #[serde(rename = "type")]
    kind: &'static str,
}

/// DeepSeek 请求体。
///
/// 沿用 API 默认采样参数，不发送 `temperature` / `top_p` 等可选参数。
/// 思考强度由 `reasoning_effort`（low/high/max）控制，默认 high。
#[derive(Serialize)]
struct ApiRequest {
    model: String,
    messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingParam>,
    /// 思考强度（low/high/max），仅思考模式开启时生效。
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
}

// ── 接口实现 ──────────────────────────────────────────────────────────────────

impl LlmProvider for DeepSeekProvider {
    async fn chat_stream_with<F, G>(
        &self,
        client: &reqwest::Client,
        messages: &[Message],
        model: &str,
        thinking: RequestThinking,
        on_delta: F,
        on_thinking_delta: G,
    ) -> Result<(String, Usage)>
    where
        F: FnMut(&str),
        G: FnMut(&str),
    {
        let (base_url, api_key, body) = build_request(messages, model, true, thinking)?;

        let resp = client
            .post(format!("{base_url}/chat/completions"))
            .header("Authorization", format!("Bearer {api_key}"))
            .json(&body)
            .send()
            .await
            .context("HTTP request failed")?;

        read_response(resp, on_delta, on_thinking_delta).await
    }
}

fn build_request(
    messages: &[Message],
    model: &str,
    stream: bool,
    thinking: RequestThinking,
) -> Result<(String, String, ApiRequest)> {
    let api_key = std::env::var("DEEPSEEK_API_KEY").context("DEEPSEEK_API_KEY env var not set")?;
    let base_url = super::deepseek_base_url();
    let model = normalize_deepseek_model(model);

    let api_messages: Vec<ApiMessage> = messages
        .iter()
        .map(|m| ApiMessage {
            role: match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
            },
            content: m.content.clone(),
        })
        .collect();

    let body = ApiRequest {
        model,
        messages: api_messages,
        max_tokens: None,
        stream: if stream { Some(true) } else { None },
        thinking: Some(ThinkingParam {
            kind: if thinking.enabled {
                "enabled"
            } else {
                "disabled"
            },
        }),
        reasoning_effort: thinking.effort,
    };

    Ok((base_url, api_key, body))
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
        let body = ApiRequest {
            model: "deepseek-flash".to_string(),
            messages: vec![ApiMessage {
                role: "user",
                content: "Hi".to_string(),
            }],
            max_tokens: None,
            stream: Some(true),
            thinking: Some(ThinkingParam { kind: "enabled" }),
            reasoning_effort: Some("high".to_string()),
        };
        let json = serde_json::to_value(&body).unwrap();
        assert!(json.get("temperature").is_none());
        assert!(json.get("top_p").is_none());
        assert!(json.get("presence_penalty").is_none());
        assert!(json.get("frequency_penalty").is_none());
        assert_eq!(json["model"], "deepseek-flash");
        assert_eq!(json["stream"], true);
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
        let previous_key = std::env::var_os("DEEPSEEK_API_KEY");
        let previous_model = std::env::var_os("DEEPSEEK_MODEL");
        let previous_effort = std::env::var_os("DEEPSEEK_EFFORT");

        unsafe {
            std::env::set_var("DEEPSEEK_API_KEY", "test-key");
            std::env::set_var("DEEPSEEK_MODEL", "deepseek-v4-pro");
            std::env::set_var("DEEPSEEK_EFFORT", "max");
        }

        let messages = vec![Message::user("hi")];
        let backend =
            crate::agent::provider::LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let (_, _, body) = build_request(
            &messages,
            " DeepSeek-Flash ",
            true,
            backend.request_thinking(true),
        )
        .unwrap();
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["model"], "deepseek-flash");
        assert_eq!(json["messages"][0]["role"], "user");
        assert_eq!(json["messages"][0]["content"], "hi");
        assert_eq!(json["stream"], true);
        assert_eq!(body.reasoning_effort.as_deref(), Some("max"));
        assert_eq!(body.thinking.as_ref().unwrap().kind, "enabled");

        let (_, _, body) = build_request(
            &messages,
            "deepseek-flash",
            true,
            backend.request_thinking(false),
        )
        .unwrap();
        assert_eq!(body.model, "deepseek-flash");
        assert_eq!(body.thinking.as_ref().unwrap().kind, "disabled");

        let mut session = backend.clone();
        session.use_session_defaults();
        assert_eq!(session.thought_level(), Some("max"));
        assert!(session.set_thought_level("low"));
        let build = |backend: &crate::agent::provider::LlmBackend| {
            build_request(
                &messages,
                backend.model_name(),
                true,
                backend.request_thinking(false),
            )
            .unwrap()
            .2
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
            ("DEEPSEEK_API_KEY", previous_key),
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
