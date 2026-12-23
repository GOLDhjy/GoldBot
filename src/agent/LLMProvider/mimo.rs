use anyhow::{Context, Result};
use serde::Serialize;

use crate::agent::provider::{
    LlmProvider, Message, RequestThinking, Role, Usage, normalize_mimo_model_name,
    response::read_response,
};

#[derive(Clone, Copy)]
pub(crate) struct MimoProvider;

// ── Wire types ────────────────────────────────────────────────────────────────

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

#[derive(Serialize)]
struct ApiRequest {
    model: String,
    messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presence_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingParam>,
}

// ── Implementation ────────────────────────────────────────────────────────────

impl LlmProvider for MimoProvider {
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
        let (base_url, api_key, body) = build_request(messages, model, true, thinking.enabled)?;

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
    show_thinking: bool,
) -> Result<(String, String, ApiRequest)> {
    const BASE_URL: &str = "https://api.xiaomimimo.com/v1";

    let base_url = std::env::var("MIMO_BASE_URL").unwrap_or_else(|_| BASE_URL.to_string());
    let api_key = std::env::var("MIMO_API_KEY").context("MIMO_API_KEY env var not set")?;
    let model = normalize_mimo_model_name(model);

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
        // 先不强行限制输出长度，避免和不同模型的上限策略冲突。
        max_completion_tokens: None,
        stream: if stream { Some(true) } else { None },
        temperature: Some(1.0),
        top_p: Some(0.95),
        frequency_penalty: Some(0.0),
        presence_penalty: Some(0.0),
        thinking: Some(ThinkingParam {
            kind: if show_thinking { "enabled" } else { "disabled" },
        }),
    };

    Ok((base_url, api_key, body))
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
