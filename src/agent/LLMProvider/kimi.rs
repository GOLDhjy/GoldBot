use anyhow::{Context, Result};
use serde::Serialize;

use crate::agent::provider::{
    LlmProvider, Message, RequestThinking, Role, Usage, response::read_response,
};

#[derive(Clone, Copy)]
pub(crate) struct KimiProvider;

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

/// Kimi K2.5 请求体。
///
/// 根据官方文档，kimi-k2.5 的 temperature / top_p / n / presence_penalty /
/// frequency_penalty 均为固定值且**不可修改**，因此不应发送这些字段（服务端有默认值）。
/// `max_tokens` 已废弃，改用 `max_completion_tokens`。
#[derive(Serialize)]
struct ApiRequest {
    model: String,
    messages: Vec<ApiMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingParam>,
}

// ── Implementation ────────────────────────────────────────────────────────────

impl LlmProvider for KimiProvider {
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

        let mut req = client
            .post(format!("{base_url}/chat/completions"))
            .header("Authorization", format!("Bearer {api_key}"));

        // Kimi for Coding 端点要求 Coding Agent 标识
        if base_url.contains("api.kimi.com") {
            req = req.header("X-Kimi-Coding-Agent", "GoldBot");
        }

        let resp = req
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
    let api_key = std::env::var("KIMI_API_KEY").context("KIMI_API_KEY env var not set")?;

    let base_url = base_url_from_env();
    let coding_endpoint = is_kimi_coding_endpoint(&base_url);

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

    // kimi-k2.5：thinking 参数控制是否启用思考，默认 enabled。
    // temperature / top_p / n / presence_penalty / frequency_penalty 均不可修改，不发送。
    let normalized_model = normalize_model_for_endpoint(model, coding_endpoint);
    let body = ApiRequest {
        model: normalized_model,
        messages: api_messages,
        max_completion_tokens: Some(32768),
        stream: if stream { Some(true) } else { None },
        // Kimi for Coding endpoint follows a different compatibility profile.
        // Avoid forcing `thinking` field there to reduce invalid_request failures.
        thinking: if coding_endpoint {
            None
        } else {
            Some(ThinkingParam {
                kind: if show_thinking { "enabled" } else { "disabled" },
            })
        },
    };

    Ok((base_url, api_key, body))
}

pub(super) fn base_url_from_env() -> String {
    std::env::var("KIMI_BASE_URL").unwrap_or_else(|_| {
        if std::env::var("KIMI_API_KEY").is_ok_and(|key| key.starts_with("sk-kimi-")) {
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
        let body = ApiRequest {
            model: "kimi-k2.5".to_string(),
            messages: vec![ApiMessage {
                role: "user",
                content: "Hi".to_string(),
            }],
            max_completion_tokens: Some(32768),
            stream: Some(true),
            thinking: Some(ThinkingParam { kind: "enabled" }),
        };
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
        assert_eq!(json["stream"], true);
        assert_eq!(json["thinking"]["type"], "enabled");
    }

    #[test]
    fn thinking_disabled_serializes_correctly() {
        let body = ApiRequest {
            model: "kimi-k2.5".to_string(),
            messages: vec![],
            max_completion_tokens: None,
            stream: None,
            thinking: Some(ThinkingParam { kind: "disabled" }),
        };
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["thinking"]["type"], "disabled");
    }

    #[test]
    fn coding_endpoint_normalizes_model_aliases() {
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
