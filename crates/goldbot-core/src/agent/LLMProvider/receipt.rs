//! Chat Completions 回执，供普通对话、摘要与独立的模型搜索共用。

use serde::Deserialize;
use serde_json::Value;

use super::Usage;
use crate::usage::Attempt;

/// 服务商可能省略任意一项，或发送不支持的字段类型。统计异常不应触发模型重试。
#[derive(Clone, Copy, Deserialize)]
#[serde(from = "Value")]
pub(super) struct UsageParam {
    prompt: Option<u64>,
    completion: Option<u64>,
    total: Option<u64>,
}

impl From<Value> for UsageParam {
    fn from(value: Value) -> Self {
        Self {
            prompt: value["prompt_tokens"].as_u64(),
            completion: value["completion_tokens"].as_u64(),
            total: value["total_tokens"].as_u64(),
        }
    }
}

impl UsageParam {
    pub(super) fn tokens(self) -> Option<u64> {
        // 缓存和推理明细属于已有分项。禁止把缺失分项当成零，或跨帧拼接。
        self.total
            // 部分网关用零占位。与已知正分项矛盾时，不能把这个零作为可信终值。
            .filter(|&total| {
                total != 0 || self.prompt.unwrap_or(0) == 0 && self.completion.unwrap_or(0) == 0
            })
            .or_else(|| self.prompt?.checked_add(self.completion?))
    }
}

pub(super) fn usage_field<'de, D: serde::Deserializer<'de>>(
    reader: D,
) -> Result<Option<UsageParam>, D::Error> {
    UsageParam::deserialize(reader).map(Some)
}

/// 保留原上下文校准和终端摘要的定宽字段。计量独立保留缺失状态。
impl From<UsageParam> for Usage {
    fn from(value: UsageParam) -> Self {
        let legacy = |n: Option<u64>| n.and_then(|v| u32::try_from(v).ok()).unwrap_or_default();
        Self {
            prompt_tokens: legacy(value.prompt),
            completion_tokens: legacy(value.completion),
            total_tokens: legacy(value.tokens()),
        }
    }
}

/// 仅解析顶层用量。搜索、非 2xx 和业务报文结构错误时仍能独立保留整次回执。
pub(crate) fn observe_json(bytes: &[u8], attempt: &mut Attempt) {
    #[derive(Deserialize)]
    struct Envelope {
        usage: Option<UsageParam>,
    }
    if let Ok(envelope) = serde_json::from_slice::<Envelope>(bytes) {
        attempt.report(envelope.usage.and_then(UsageParam::tokens));
    }
}

/// 正文或工具字段损坏时，独立核对外层帧的结束信号，不将中途累计帧计为终值。
pub(super) fn failed_frame_tokens(data: &str) -> Option<u64> {
    let Value::Object(mut frame) = serde_json::from_str(data).ok()? else {
        return None;
    };
    let terminal = frame
        .get("choices")
        .and_then(Value::as_array)
        .is_some_and(|choices| {
            choices.is_empty() || choices.iter().any(|c| c["finish_reason"].is_string())
        })
        || frame.get("error").is_some_and(|v| !v.is_null());
    if !terminal {
        return None;
    }
    UsageParam::from(frame.remove("usage")?).tokens()
}

/// 非 2xx 只读取有界摘录。不能从截断的 JSON 猜测用量。
pub(crate) async fn error_body(mut resp: reqwest::Response, attempt: &mut Attempt) -> Vec<u8> {
    const LIMIT: usize = 8 * 1024;
    let length = resp.content_length();
    let mut bytes = Vec::new();
    while bytes.len() < LIMIT {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                bytes.extend_from_slice(&chunk[..chunk.len().min(LIMIT - bytes.len())])
            }
            Ok(None) => {
                observe_json(&bytes, attempt);
                break;
            }
            Err(_) => break,
        }
    }
    if length == Some(LIMIT as u64) && bytes.len() == LIMIT {
        observe_json(&bytes, attempt);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_complete_counts_are_reported_and_subtotals_are_never_added_twice() {
        for (value, expected) in [
            (json!({"total_tokens":0}), Some(0)),
            (json!({"total_tokens":0,"prompt_tokens":9}), None),
            (
                json!({"total_tokens":0,"prompt_tokens":9,"completion_tokens":1}),
                Some(10),
            ),
            (json!({"prompt_tokens":0,"completion_tokens":0}), Some(0)),
            (
                json!({"prompt_tokens":9,"completion_tokens":4,"total_tokens":15}),
                Some(15),
            ),
            (
                json!({
                    "prompt_tokens":9, "completion_tokens":4,
                    "prompt_cache_hit_tokens":8, "prompt_tokens_details":{"cached_tokens":8},
                    "completion_tokens_details":{"reasoning_tokens":3}
                }),
                Some(13),
            ),
            (
                json!({"total_tokens":11,"completion_tokens":"unavailable"}),
                Some(11),
            ),
            (json!({"prompt_tokens":9}), None),
            (json!({"completion_tokens":4}), None),
            (json!({"total_tokens":-1}), None),
            (json!({"total_tokens":"unknown"}), None),
            (
                json!({"prompt_tokens":u64::MAX,"completion_tokens":1}),
                None,
            ),
            (json!({}), None),
            (json!(null), None),
        ] {
            assert_eq!(UsageParam::from(value).tokens(), expected);
        }
    }
}
