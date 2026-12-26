use super::{
    RequestThinking,
    request::{GenerationParams, ThinkingParam},
    valid_model_id,
};
use crate::agent::credentials::resolve_env;

/// 当前官方聊天模型均支持 1M 上下文和图片。第一项是未指定模型时的默认值。
pub(super) const PRESETS: &[&str] = &[
    "mimo-v2.6-pro",
    "mimo-v2.6-flash",
    "mimo-v2.6-pro-ultraspeed",
];

// 旧网关仍可能提供这些 ID。只规范拼写，不能把历史选择改成另一款模型。
const LEGACY: &[&str] = &[
    "mimo-v2.5-pro",
    "mimo-v2.5",
    "mimo-v2-pro",
    "mimo-v2-flash",
    "mimo-v2-omni",
];

pub(super) fn known_model(model: &str) -> bool {
    PRESETS.contains(&model) || LEGACY.contains(&model)
}

pub(super) fn normalize(model: &str) -> &str {
    let model = model.trim();
    if known_model(model) {
        return model;
    }
    PRESETS
        .iter()
        .chain(LEGACY)
        .copied()
        .find(|id| {
            model.eq_ignore_ascii_case(id)
                || (id.contains('.') && model.eq_ignore_ascii_case(&id.replace('.', "-")))
        })
        .unwrap_or(model)
}

pub(super) fn default_model() -> String {
    let model = resolve_env("MIMO_MODEL").unwrap_or_default();
    let model = normalize(&model);
    if model.is_empty() { PRESETS[0] } else { model }.to_owned()
}

pub(super) fn base_url() -> String {
    resolve_env("MIMO_BASE_URL")
        .unwrap_or_else(|| "https://api.xiaomimimo.com/v1".to_string())
        .trim_end_matches('/')
        .to_owned()
}

pub(super) fn extra_models() -> Vec<String> {
    resolve_env("MIMO_MODELS")
        .unwrap_or_default()
        .split(',')
        .map(normalize)
        .filter(|id| valid_model_id(id))
        .map(str::to_owned)
        .collect()
}

/// 模型列表混有语音等专用接口。未识别的网关别名可由本机显式添加。
pub(super) fn chat_id(raw: &str) -> Option<&str> {
    let id = normalize(raw);
    let lower = id.to_ascii_lowercase();
    (valid_model_id(id)
        && id.len() > "mimo-".len()
        && lower.starts_with("mimo-")
        && !LEGACY.contains(&id)
        && !lower.split(['-', '_', '.']).any(|word| {
            matches!(
                word,
                "tts" | "asr" | "speech" | "audio" | "embedding" | "embeddings" | "rerank"
            )
        }))
    .then_some(id)
}

pub(super) fn supports_images(model: &str) -> bool {
    PRESETS.contains(&normalize(model))
}

pub(super) fn context_window(model: &str) -> u32 {
    let id = normalize(model);
    if PRESETS.contains(&id) || id == "mimo-v2.5-pro" {
        1_000_000
    } else {
        256_000
    }
}

pub(super) fn request_params(model: &str, thinking: RequestThinking) -> GenerationParams {
    GenerationParams {
        model: normalize(model).to_owned(),
        // 思考模式由接口固定采样参数，非思考模式也使用服务端默认值。
        thinking: Some(ThinkingParam::new(thinking.enabled)),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_aliases_preserve_the_model_version_and_unknown_ids_keep_their_case() {
        for (raw, expected, window) in [
            ("MiMo-V2.6-Pro", "mimo-v2.6-pro", 1_000_000),
            ("mimo-v2-6-flash", "mimo-v2.6-flash", 1_000_000),
            (
                "mimo-v2.6-pro-ultraspeed",
                "mimo-v2.6-pro-ultraspeed",
                1_000_000,
            ),
            ("MiMo-V2-5-Pro", "mimo-v2.5-pro", 1_000_000),
            ("mimo-v2-pro", "mimo-v2-pro", 256_000),
            (" Gateway/Next ", "Gateway/Next", 256_000),
        ] {
            assert_eq!(normalize(raw), expected);
            assert_eq!(context_window(raw), window);
        }
    }

    #[test]
    fn uses_the_session_thinking_switch_and_server_sampling_defaults() {
        for (enabled, kind) in [(true, "enabled"), (false, "disabled")] {
            let params = request_params(
                "MiMo-V2-6-Pro",
                RequestThinking {
                    enabled,
                    effort: None,
                },
            );
            assert_eq!(
                serde_json::to_value(params).unwrap(),
                serde_json::json!({"model":"mimo-v2.6-pro","thinking":{"type":kind}})
            );
        }
    }
}
