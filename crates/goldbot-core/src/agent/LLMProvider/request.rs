//! 所有 Chat Completions 后端共用的消息和工具协议。各供应商只通过 spec 提供生成参数与回放策略。

use serde::Serialize;
use serde_json::Value;

use super::{LlmBackend, Message, ReasoningReplay, Role, ThinkingMode, ToolCall};

#[derive(Serialize)]
pub(crate) struct ThinkingParam {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

impl ThinkingParam {
    pub fn new(enabled: bool) -> Self {
        Self {
            kind: if enabled { "enabled" } else { "disabled" },
        }
    }
}

/// 各端点接受的输出限制字段，两个字段不能同时发送。
#[derive(Clone, Copy)]
pub(crate) enum OutputField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Serialize, Default)]
pub(crate) struct GenerationParams {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_split: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Content<'a> {
    Text(&'a str),
    Parts(Vec<Part<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: DataUrl },
}

#[derive(Serialize)]
struct DataUrl {
    url: String,
}

impl<'a> From<&'a Message> for Content<'a> {
    fn from(message: &'a Message) -> Self {
        if !message.has_images() {
            return Self::Text(&message.content);
        }
        let mut parts = Vec::new();
        // 与估算共用文字边界，永远不取用客户端提供的 URI。
        let mut text_parts = message.text_parts();
        for (item, text) in message.images.iter().zip(&mut text_parts) {
            if !text.is_empty() {
                parts.push(Part::Text { text });
            }
            let url = format!("data:{};base64,{}", item.image.mime_type, item.image.data);
            parts.push(Part::ImageUrl {
                image_url: DataUrl { url },
            });
        }
        if let Some(text) = text_parts.next().filter(|s| !s.is_empty()) {
            parts.push(Part::Text { text });
        }
        Self::Parts(parts)
    }
}

#[derive(Serialize)]
struct ApiMessage<'a> {
    role: &'a Role,
    content: Content<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: &'a Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_details: Option<&'a [Value]>,
}

#[derive(Serialize)]
pub(super) struct ApiRequest<'a> {
    #[serde(flatten)]
    params: GenerationParams,
    messages: Vec<ApiMessage<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [Value]>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Default)]
pub(crate) struct ChatOptions<'a> {
    pub meter: crate::usage::Meter,
    pub input_tokens: u32,
    pub manual_recovery: bool,
    pub show_thinking: bool,
    pub retry_preface: Option<&'a Message>,
    pub retry_instruction: Option<&'a Message>,
    pub step_instruction: Option<&'a Message>,
    pub non_streaming: bool,
    pub debug_log_dir: Option<&'a std::path::Path>,
    /// 发送 HTTP 请求前的领域无关预检钩子（由上层按需注入授权或状态校验）。
    pub before_send: Option<&'a (dyn Fn() -> anyhow::Result<()> + Send + Sync)>,
}

impl GenerationParams {
    fn replay_enabled(&self, with_tools: bool) -> bool {
        with_tools && self.thinking.as_ref().is_none_or(|p| p.kind == "enabled")
    }
}

impl LlmBackend {
    pub(in crate::agent) fn budget_params(
        &self,
        show_thinking: bool,
        with_tools: bool,
    ) -> (Option<u32>, Option<&super::Provider>) {
        let (params, output) = self.generation_params(show_thinking, 0);
        (
            output,
            params.replay_enabled(with_tools).then_some(self.provider()),
        )
    }

    /// 预算和序列化共用同一套生成参数，包含最终的思考开关与强度。
    fn generation_params(
        &self,
        show_thinking: bool,
        input_tokens: u32,
    ) -> (GenerationParams, Option<u32>) {
        let spec = self.provider.spec();
        let thinking = self.request_thinking(show_thinking);
        let model = &self.model;
        let mut params = (spec.generation_params)(model, thinking);
        let mode = self.thinking_mode();
        // 内置供应商的请求构造器已固定各自的思考字段，只在 models.toml 明确指定模式时覆盖；
        // 通用供应商没有专属构造器，思考参数一律按声明的模式生成。
        if self.profile.thinking.is_some() || self.provider.is_custom() {
            let level = self.thought_level();
            let enabled =
                mode == ThinkingMode::Effort || level.map_or(show_thinking, |level| level != "off");
            params.thinking = (mode != ThinkingMode::Server).then(|| ThinkingParam::new(enabled));
            let graded = matches!(
                mode,
                ThinkingMode::Effort | ThinkingMode::EffortWithOff | ThinkingMode::Graded
            );
            params.reasoning_effort =
                (enabled && graded).then(|| level.unwrap_or("high").to_owned());
        }
        let output = self.apply_output_limit(&mut params, input_tokens);
        (params, output)
    }

    #[cfg(test)]
    pub(in crate::agent) fn request_output_tokens(&self, show_thinking: bool) -> Option<u32> {
        self.budget_params(show_thinking, false).0
    }

    fn apply_output_limit(&self, params: &mut GenerationParams, input_tokens: u32) -> Option<u32> {
        let requested = params.max_completion_tokens.or(params.max_tokens);
        let default = self.builtin().and_then(|m| {
            // 服务端控制思考时取保守值。DeepSeek 默认开启思考。
            if params
                .thinking
                .as_ref()
                .is_some_and(|t| t.kind == "disabled")
            {
                return m.default_output_tokens;
            }
            if params.reasoning_effort.as_deref() == Some("max")
                && m.max_effort_output_tokens.is_some()
            {
                return m.max_effort_output_tokens;
            }
            m.thinking_output_tokens.or(m.default_output_tokens)
        });
        let limit = self.max_output_tokens();
        let planned = requested.or(default).or(limit)?;
        let mut output = planned.min(limit.unwrap_or(u32::MAX));
        let window = self.context_window_tokens();
        // 显式缩小窗口后，若原预算连最小输入区都放不下，沿用小窗口四分之一保护。
        // 同步降低请求参数，不能只减预留而仍发出原来的大请求。
        if output > window.saturating_sub(1_024) {
            output = output.min((window / 4).max(1));
        }
        // 历史不可再压缩或重试临时增加内容时，只对最终请求收窄预算。
        // 自动压缩检查必须使用收窄前的值，否则恰好占满窗口的历史会掩盖输出需求。
        output = output.min(window.saturating_sub(input_tokens).max(1));
        // 未调整的服务端默认值继续省略，避免给兼容网关增加非必需字段。
        if requested.is_some() || output != planned || self.profile.max_output_tokens.is_some() {
            match self.provider.spec().output_field {
                OutputField::MaxTokens => params.max_tokens = Some(output),
                OutputField::MaxCompletionTokens => params.max_completion_tokens = Some(output),
            }
        }
        Some(output)
    }
}

impl<'a> ApiRequest<'a> {
    /// 按 spec 声明的协议构建请求。供应商差异只来自 `reasoning_replay` 与
    /// `generation_params`，这里不再按供应商分支。
    pub fn new(
        backend: &LlmBackend,
        messages: &'a [Message],
        tools: &'a [Value],
        options: ChatOptions<'a>,
    ) -> Self {
        let spec = backend.provider.spec();
        let (params, _) = backend.generation_params(options.show_thinking, options.input_tokens);
        let replay = params.replay_enabled(!tools.is_empty());
        let same_origin =
            |message: &Message| message.replays_to(replay.then_some(backend.provider()));
        // 思考模式下 DeepSeek 要求所有助手消息、MiMo 要求工具调用消息带此字段。
        // 旧快照不保存私有思考，切换后端时也不得借用其他模型的内容。
        let placeholder = |message: &Message| match spec.reasoning_replay {
            ReasoningReplay::Originating => false,
            ReasoningReplay::AllAssistant => replay && message.role == Role::Assistant,
            ReasoningReplay::ToolCalls => {
                replay && params.thinking.is_some() && !message.tool_calls.is_empty()
            }
        };
        let messages = messages
            .iter()
            .chain(options.retry_preface)
            .chain(options.retry_instruction)
            .chain(options.step_instruction)
            .map(|message| {
                let same_provider = same_origin(message);
                let reasoning = &message.reasoning;
                let reasoning_content = if same_provider && !reasoning.content.is_empty() {
                    Some(reasoning.content.as_str())
                } else if placeholder(message) {
                    Some("")
                } else {
                    None
                };
                ApiMessage {
                    role: &message.role,
                    content: Content::from(message),
                    tool_calls: &message.tool_calls,
                    tool_call_id: message.tool_call_id.as_deref(),
                    reasoning_content,
                    reasoning_details: (same_provider && !reasoning.details.is_empty())
                        .then_some(reasoning.details.as_slice()),
                }
            })
            .collect();
        Self {
            params,
            messages,
            tools: (!tools.is_empty()).then_some(tools),
            stream: !options.non_streaming,
            stream_options: None,
        }
    }

    pub(super) fn model(&self) -> &str {
        &self.params.model
    }

    /// 兼容网关可能拒绝未知参数。只向已知支持此选项的实际地址发送，不为用量重试。
    pub(super) fn for_endpoint(mut self, base_url: &str) -> Self {
        if self.stream
            && matches!(
                base_url.trim_end_matches('/'),
                "https://api.deepseek.com"
                    | "https://api.deepseek.com/v1"
                    | "https://api.openai.com/v1"
            )
        {
            self.stream_options = Some(StreamOptions {
                include_usage: true,
            });
        }
        self
    }
}
#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::provider::{ENV_LOCK, Provider, backend_presets};

    fn options(show_thinking: bool) -> ChatOptions<'static> {
        ChatOptions {
            show_thinking,
            ..Default::default()
        }
    }

    fn tools() -> [Value; 1] {
        [json!({"type": "function", "function": {
            "name": "glob",
            "parameters": {"type": "object", "properties": {"pattern": {"type": "string"}}}
        }})]
    }

    fn call_message() -> Message {
        let mut message = Message::assistant("");
        message
            .tool_calls
            .push(ToolCall::new("call_1", "glob", r#"{"pattern":"*.rs"}"#));
        message
    }

    #[test]
    fn stream_usage_only_for_known_endpoints_and_streaming_requests() {
        let _guard = ENV_LOCK.lock().unwrap();
        let backend = LlmBackend::from_label("DeepSeek", "deepseek-v4-flash").unwrap();
        let body = |url: &str, non_streaming| {
            let options = ChatOptions {
                non_streaming,
                ..Default::default()
            };
            let request = ApiRequest::new(&backend, &[], &[], options).for_endpoint(url);
            assert_eq!(request.model(), "deepseek-flash");
            serde_json::to_value(request).unwrap()
        };
        for url in [
            "https://api.deepseek.com",
            "https://api.deepseek.com/v1/",
            "https://api.openai.com/v1",
        ] {
            assert_eq!(
                body(url, false)["stream_options"],
                json!({"include_usage": true})
            );
            assert!(body(url, true).get("stream_options").is_none());
        }
        for url in [
            "https://api.deepseek.com.proxy.test",
            "https://proxy.test/v1",
            "http://127.0.0.1",
        ] {
            assert!(body(url, false).get("stream_options").is_none());
        }
    }

    #[test]
    fn wire_limits_and_reservations_follow_the_same_request() {
        let _guard = ENV_LOCK.lock().unwrap();
        let body = |b: &LlmBackend| {
            serde_json::to_value(ApiRequest::new(b, &[], &[], options(false))).unwrap()
        };
        let mut kimi = LlmBackend::from_label("Kimi", "kimi-for-coding").unwrap();
        for (limit, expected) in [(None, 32768), (Some(131072), 32768), (Some(12000), 12000)] {
            kimi.profile.max_output_tokens = limit;
            assert_eq!(kimi.request_output_tokens(false), Some(expected));
            assert_eq!(body(&kimi)["max_completion_tokens"], expected);
            assert!(body(&kimi).get("max_tokens").is_none());
        }
        let mut deepseek = LlmBackend::from_label("DeepSeek", "deepseek-v4-flash").unwrap();
        assert_eq!(deepseek.max_output_tokens(), Some(393_216));
        for (level, default) in [("off", 8192), ("high", 65536), ("max", 131072)] {
            assert!(deepseek.set_thought_level(level));
            assert_eq!(deepseek.request_output_tokens(false), Some(default));
            let json = body(&deepseek);
            assert_eq!(json["model"], "deepseek-flash");
            assert!(
                json.get("max_tokens").is_none() && json.get("max_completion_tokens").is_none()
            );
        }
        deepseek.profile.max_output_tokens = Some(24000);
        assert_eq!(body(&deepseek)["max_tokens"], 24000);
        assert_eq!(deepseek.request_output_tokens(true), Some(24000));
        let mut mimo = LlmBackend::from_label("Mimo", "mimo-v2-6-pro").unwrap();
        assert_eq!(mimo.request_output_tokens(false), Some(131072));
        assert!(body(&mimo).get("max_completion_tokens").is_none());
        mimo.profile.context_window_tokens = Some(32768);
        assert_eq!(body(&mimo)["max_completion_tokens"], 8192);
        assert_eq!(mimo.request_output_tokens(false), Some(8192));
        let unknown = mimo.with_model("Team/Next");
        assert_eq!(unknown.request_output_tokens(false), None);
        assert_eq!(body(&unknown)["model"], "Team/Next");
        assert!(body(&unknown).get("max_completion_tokens").is_none());
        assert!(body(&unknown).get("thinking").is_some());
        let future = mimo.with_model("mimo-v9-pro");
        assert!(body(&future).get("thinking").is_none());
        assert_eq!(future.max_output_tokens(), None);
    }

    #[test]
    fn every_provider_preserves_the_custom_model_id_in_requests() {
        let _guard = ENV_LOCK.lock().unwrap();
        let custom = "Gateway/Next-Model:V2";
        for (label, _) in backend_presets() {
            let mut backend = LlmBackend::from_label(label, custom).unwrap();
            backend.use_session_defaults();
            let request = ApiRequest::new(&backend, &[], &[], options(false));
            let body = serde_json::to_value(request).unwrap();
            assert_eq!(body["model"], custom, "{label}");
        }
    }

    #[test]
    fn backends_share_function_calls_and_omit_tools_for_summaries() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tools = tools();
        let messages = [
            Message::system("rules"),
            Message::user("find"),
            call_message(),
            Message::tool("call_1", "main.rs"),
        ];
        for (label, models) in backend_presets() {
            let backend = LlmBackend::from_label(label, &models[0]).unwrap();
            let body =
                serde_json::to_value(ApiRequest::new(&backend, &messages, &tools, options(false)))
                    .unwrap();
            assert_eq!(body["tools"], json!(tools));
            assert_eq!(body["stream"], true);
            assert_eq!(
                body["messages"][0],
                json!({"role":"system","content":"rules"})
            );
            assert_eq!(body["messages"][1], json!({"role":"user","content":"find"}));
            assert_eq!(body["messages"][2]["role"], "assistant");
            assert_eq!(
                body["messages"][2]["tool_calls"],
                json!([{
                    "id":"call_1", "type":"function",
                    "function":{"name":"glob","arguments":r#"{"pattern":"*.rs"}"#}
                }])
            );
            assert_eq!(
                body["messages"][3],
                json!({
                    "role":"tool","tool_call_id":"call_1","content":"main.rs"
                })
            );
            let summary = serde_json::to_value(ApiRequest::new(
                &backend,
                &messages[..2],
                &[],
                options(false),
            ))
            .unwrap();
            assert!(summary.get("tools").is_none());
        }
    }

    #[test]
    fn reasoning_is_only_replayed_to_the_originating_backend_and_never_persisted() {
        let _guard = ENV_LOCK.lock().unwrap();
        let deepseek = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let glm = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        let mut messages = [
            call_message(),
            Message::tool("call_1", "main.rs"),
            Message::assistant("done"),
        ];
        for i in [0, 2] {
            messages[i].reasoning.provider = Some(Provider::DeepSeek);
            messages[i].reasoning.content = "hidden".into();
        }
        messages[0]
            .reasoning
            .details
            .push(json!({"summary":["detail"], "nested":{"data":"1234"}}));
        let request = |backend: &LlmBackend, tools: &[Value], enabled| {
            serde_json::to_value(ApiRequest::new(backend, &messages, tools, options(enabled)))
                .unwrap()
        };
        let mut meter = crate::agent::context::TokenMeter::default();
        meter.set_tools(&tools());
        let overhead = |backend: &LlmBackend, enabled, with_tools| {
            meter
                .request_input(&messages, backend, enabled, with_tools)
                .parts
                .overhead
        };
        let base = overhead(&deepseek, false, true);
        assert_eq!(overhead(&glm, true, true), base);
        assert_eq!(overhead(&deepseek, true, false), base);
        assert_eq!(overhead(&deepseek, true, true), base + 6);
        let body = request(&deepseek, &tools(), true);
        assert_eq!(
            body["messages"][0]["reasoning_details"][0]["summary"][0],
            "detail"
        );
        assert_eq!(body["messages"][0]["reasoning_content"], "hidden");
        assert_eq!(body["messages"][2]["reasoning_content"], "hidden");
        assert!(
            !request(&deepseek, &tools(), false)
                .to_string()
                .contains("hidden")
        );
        assert!(!request(&glm, &tools(), true).to_string().contains("hidden"));
        assert!(!request(&deepseek, &[], true).to_string().contains("hidden"));
        assert!(!format!("{messages:?}").contains("hidden"));

        let snapshot = serde_json::to_string(&messages).unwrap();
        assert!(!snapshot.contains("hidden"));
        let context = crate::session::SessionContext::capture(&messages, None, "");
        assert!(context.messages.iter().all(|m| m.reasoning_len() == 0));
        assert_eq!(serde_json::to_string(&context.messages).unwrap(), snapshot);
        assert!(messages[0].reasoning_len() > 0);
        let loaded: Vec<Message> = serde_json::from_str(&snapshot).unwrap();
        assert_eq!(loaded[0].reasoning_len(), 0);
        assert_eq!(loaded[0].tool_calls[0].id, "call_1");
        assert_eq!(loaded[1].tool_call_id.as_deref(), Some("call_1"));
        let body =
            serde_json::to_value(ApiRequest::new(&deepseek, &loaded, &tools(), options(true)))
                .unwrap();
        assert_eq!(body["messages"][0]["reasoning_content"], "");
    }

    #[test]
    fn mimo_replays_tool_reasoning_only_when_available_and_enabled() {
        let backend = LlmBackend::from_label("Mimo", "mimo-v2.6-pro").unwrap();
        let mut call = call_message();
        call.reasoning.provider = Some(Provider::Mimo);
        call.reasoning.content = "private".into();
        let request = |call: Message, enabled| {
            let messages = [
                call,
                Message::tool("call_1", "main.rs"),
                Message::assistant("done"),
            ];
            serde_json::to_value(ApiRequest::new(
                &backend,
                &messages,
                &tools(),
                options(enabled),
            ))
            .unwrap()
        };
        let body = request(call.clone(), true);
        assert_eq!(body["messages"][0]["reasoning_content"], "private");
        assert!(body["messages"][2].get("reasoning_content").is_none());
        assert!(
            request(call.clone(), false)["messages"][0]
                .get("reasoning_content")
                .is_none()
        );
        assert_eq!(
            request(call.session_snapshot(), true)["messages"][0]["reasoning_content"],
            ""
        );
        call.reasoning.provider = Some(Provider::DeepSeek);
        assert_eq!(request(call, true)["messages"][0]["reasoning_content"], "");
    }

    #[test]
    fn old_message_snapshots_still_round_trip() {
        let legacy = json!({"role":"assistant","content":"<final>old answer</final>"});
        let message = serde_json::from_value::<Message>(legacy.clone()).unwrap();
        assert!(message.tool_calls.is_empty());
        assert!(message.tool_call_id.is_none());
        assert_eq!(serde_json::to_value(message).unwrap(), legacy);
    }

    #[test]
    fn retry_preface_precedes_retry_instruction_with_provider_reasoning_placeholder() {
        let _guard = ENV_LOCK.lock().unwrap();
        let deepseek = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let messages = [Message::user("升级版本")];
        let preface = Message::assistant("先改配置。");
        let instruction = Message::user("第 1 次回复校验失败");
        let body = serde_json::to_value(ApiRequest::new(
            &deepseek,
            &messages,
            &tools(),
            ChatOptions {
                meter: Default::default(),
                before_send: None,
                input_tokens: 1_040_000,
                manual_recovery: false,
                show_thinking: true,
                retry_preface: Some(&preface),
                retry_instruction: Some(&instruction),
                step_instruction: None,
                non_streaming: true,
                debug_log_dir: None,
            },
        ))
        .unwrap();
        let wire = body["messages"].as_array().unwrap();
        assert_eq!(body["max_tokens"], 8576);
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[1]["role"], "assistant");
        assert_eq!(wire[1]["content"], "先改配置。");
        assert_eq!(wire[1]["reasoning_content"], "");
        assert_eq!(wire[2]["role"], "user");
        assert_eq!(wire[2]["content"], "第 1 次回复校验失败");
        assert_eq!(body["stream"], false);
    }
}
