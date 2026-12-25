use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod deepseek;
mod glm;
mod kimi;
mod mimo;
mod minimax;
mod request;
mod response;
mod vision;

use request::ApiRequest;
pub(super) use request::ChatOptions;
pub(crate) use response::incomplete_reason;
pub use vision::{IMAGE_LABEL, ImageError, ImageInput, ImageLimits};

// ── Debug context logger ──────────────────────────────────────────────────────
/// 若 `GOLDBOT_DEBUG_LOG` 非空，则将每次 LLM 调用前的完整消息列表追加写入
/// `~/.goldbot/llm_context.log`，方便排查 Sub-Agent / skill 上下文传递问题。
fn maybe_write_debug_log(messages: &[Message]) {
    if crate::agent::credentials::resolve_env("GOLDBOT_DEBUG_LOG")
        .unwrap_or_default()
        .is_empty()
    {
        return;
    }
    let log_path = crate::paths::data_dir().join("llm_context.log");
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut out = format!("\n\n=== LLM CALL @ {timestamp} ===\n");
    for (i, msg) in messages.iter().enumerate() {
        let role = match msg.role {
            Role::System => "SYSTEM",
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        out.push_str(&format!("--- [{i}] {role} ---\n{}\n", msg.content));
    }
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(out.as_bytes())
        });
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// 只允许把模型明确提供的公开摘要转发给外部客户端。
pub(super) enum ThinkingDelta<'a> {
    Private(&'a str),
    Summary(&'a str),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolType {
    Function,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    kind: ToolType,
    pub function: FunctionCall,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            kind: ToolType::Function,
            function: FunctionCall {
                name: name.into(),
                arguments: arguments.into(),
            },
        }
    }
}

/// 思考数据仅在同一后端的后续请求中回传，不进入会话快照或日志。
#[derive(Clone, Default)]
struct Reasoning {
    provider: Option<Provider>,
    content: String,
    details: Vec<Value>,
}

impl std::fmt::Debug for Reasoning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reasoning(..)")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<vision::InlineImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip)]
    reasoning: Reasoning,
}

impl Message {
    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: Reasoning::default(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    pub fn tool(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tool_call_id: Some(id.into()),
            ..Self::new(Role::Tool, content)
        }
    }

    /// 内存中的会话快照也只保留可持久化字段，避免回滚时重新带入私有思考内容。
    pub(crate) fn session_snapshot(&self) -> Self {
        Self {
            role: self.role.clone(),
            content: self.content.clone(),
            images: self.images.clone(),
            tool_calls: self.tool_calls.clone(),
            tool_call_id: self.tool_call_id.clone(),
            reasoning: Reasoning::default(),
        }
    }

    pub(crate) fn reasoning_len(&self) -> usize {
        self.reasoning.content.len()
            + self
                .reasoning
                .details
                .iter()
                .filter_map(|detail| detail["text"].as_str())
                .map(str::len)
                .sum::<usize>()
    }
}

// ── Stream UTF-8 incremental decoder ─────────────────────────────────────────

/// 流式 UTF-8 增量解码器，解决网络分包（chunk）截断多字节 UTF-8 字符（如中文）导致的乱码问题。
#[derive(Default, Debug)]
pub(crate) struct Utf8StreamDecoder {
    buf: Vec<u8>,
    invalid: bool,
}

impl Utf8StreamDecoder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 将新的网络分包字节追加并增量解码为有效 UTF-8 字符串追加到 target。
    /// 若末尾包含不完整的多字节序列，则缓存在内部 buffer 中等待下一次输入。
    pub(crate) fn decode_chunk(&mut self, chunk: &[u8], target: &mut String) {
        self.buf.extend_from_slice(chunk);
        loop {
            match std::str::from_utf8(&self.buf) {
                Ok(valid) => {
                    target.push_str(valid);
                    self.buf.clear();
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        let valid_str =
                            std::str::from_utf8(&self.buf[..valid_up_to]).unwrap_or_default();
                        target.push_str(valid_str);
                        self.buf.drain(..valid_up_to);
                    }
                    match e.error_len() {
                        Some(err_len) => {
                            self.invalid = true;
                            // 遇到明确非法的字节序列，替换为 Unicode 替换字符，跳过错误字节继续
                            target.push('\u{FFFD}');
                            self.buf.drain(..err_len);
                        }
                        None => {
                            // 末尾是不完整的多字节 UTF-8 序列，保留在 buf 中等待下一个 chunk
                            break;
                        }
                    }
                }
            }
        }
    }

    /// 流结束时调用，将缓冲区中剩余的字节（若有不完整残留）以 lossy 方式刷入 target。
    pub(crate) fn finish(&mut self, target: &mut String) {
        if !self.buf.is_empty() {
            self.invalid = true;
            target.push_str(&String::from_utf8_lossy(&self.buf));
            self.buf.clear();
        }
    }
}

// ── HTTP client ───────────────────────────────────────────────────────────────

pub fn build_http_client() -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();

    if let Some(proxy_url) = crate::agent::credentials::resolve_env("HTTP_PROXY")
        && !proxy_url.trim().is_empty()
    {
        builder = builder.proxy(reqwest::Proxy::all(&proxy_url)?);
    }

    if let Some(ms) = crate::agent::credentials::resolve_env("API_TIMEOUT_MS")
        && let Ok(ms) = ms.parse::<u64>()
    {
        builder = builder
            .timeout(std::time::Duration::from_millis(ms))
            .connect_timeout(std::time::Duration::from_secs(10));
    }

    builder.build().map_err(Into::into)
}

// ── Backend / model presets ───────────────────────────────────────────────────

/// 所有可用后端及其模型列表，用于 /model 选择器。
/// 格式：(backend_label, &[model_name, ...])
const GLM_MODEL_PRESETS: &[&str] = &["glm-5.4"];
const DEFAULT_DEEPSEEK_MODEL: &str = "deepseek-flash";
const DEFAULT_MIMO_MODEL: &str = "mimo-v2.5-pro";
const DEFAULT_MINIMAX_MODEL: &str = "MiniMax-M2.5";
const MIMO_MODEL_PRESETS: &[&str] = &[
    DEFAULT_MIMO_MODEL,
    "mimo-v2-pro",
    "mimo-v2-flash",
    "mimo-v2-omni",
];

pub const BACKEND_PRESETS: &[(&str, &[&str])] = &[
    ("GLM", GLM_MODEL_PRESETS),
    ("Kimi", &["kimi-for-coding"]),
    ("Mimo", MIMO_MODEL_PRESETS),
    ("DeepSeek", &[DEFAULT_DEEPSEEK_MODEL, "deepseek-v4-pro"]),
    (
        "MiniMax",
        &[
            "MiniMax-M2.7",
            "MiniMax-M2.7-highspeed",
            DEFAULT_MINIMAX_MODEL,
            "MiniMax-M2.5-highspeed",
        ],
    ),
];

// GLM-5.4 官方上下文窗口为 1M（实测 coding 端点可接受 ~990K prompt tokens，无需 [1m] 后缀）。
const DEFAULT_GLM_CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;
const DEFAULT_KIMI_CONTEXT_WINDOW_TOKENS: u32 = 256_000;
const DEFAULT_MIMO_CONTEXT_WINDOW_TOKENS: u32 = 256_000;
const MIMO_V2_5_PRO_CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;
const DEFAULT_DEEPSEEK_CONTEXT_WINDOW_TOKENS: u32 = 1_000_000;
const DEFAULT_MINIMAX_CONTEXT_WINDOW_TOKENS: u32 = 204_800;

fn default_kimi_model() -> String {
    if kimi::coding_endpoint_from_env() {
        return "kimi-for-coding".to_string();
    }
    "kimi-k2.5".to_string()
}

fn default_glm_model() -> String {
    crate::agent::credentials::resolve_env("BIGMODEL_MODEL")
        .or_else(|| crate::agent::credentials::resolve_env("BIGMODEL_CODING_MODEL"))
        .and_then(|model| normalize_glm_model_name(&model))
        .unwrap_or_else(|| "glm-5.4".to_string())
}

fn normalize_glm_model_name(model: &str) -> Option<String> {
    match model.trim().to_ascii_lowercase().as_str() {
        // 当前仅接受 GLM-5.4 官方模型名。
        "glm-5.4" => Some("glm-5.4".to_string()),
        _ => None,
    }
}

fn default_mimo_model() -> String {
    crate::agent::credentials::resolve_env("MIMO_MODEL")
        .map(|model| normalize_mimo_model_name(&model))
        .unwrap_or_else(|| DEFAULT_MIMO_MODEL.to_string())
}

/// DeepSeek 默认模型：`DEEPSEEK_MODEL` 或最新版 Flash（当前为 V4.1-Flash-1017）。
pub(crate) fn default_deepseek_model() -> String {
    crate::agent::credentials::resolve_env("DEEPSEEK_MODEL")
        .and_then(|model| normalize_deepseek_model_name(&model))
        .unwrap_or_else(|| DEFAULT_DEEPSEEK_MODEL.to_string())
}

pub(crate) fn deepseek_base_url() -> String {
    crate::agent::credentials::resolve_env("DEEPSEEK_BASE_URL")
        .unwrap_or_else(|| "https://api.deepseek.com".to_string())
}

fn normalize_deepseek_model_name(model: &str) -> Option<String> {
    match model.trim().to_ascii_lowercase().as_str() {
        DEFAULT_DEEPSEEK_MODEL | "deepseek-v4-flash" => Some(DEFAULT_DEEPSEEK_MODEL.to_string()),
        "deepseek-v4-pro" => Some("deepseek-v4-pro".to_string()),
        _ => None,
    }
}

fn normalize_mimo_model_name(model: &str) -> String {
    let trimmed = model.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "mimo-v2.5-pro" | "mimo-v2-5-pro" => DEFAULT_MIMO_MODEL.to_string(),
        "mimo-v2-pro" => "mimo-v2-pro".to_string(),
        "mimo-v2-flash" => "mimo-v2-flash".to_string(),
        "mimo-v2-omni" => "mimo-v2-omni".to_string(),
        _ => trimmed.to_string(),
    }
}

fn default_mimo_context_window_tokens(model: &str) -> u32 {
    match normalize_mimo_model_name(model).as_str() {
        DEFAULT_MIMO_MODEL => MIMO_V2_5_PRO_CONTEXT_WINDOW_TOKENS,
        _ => DEFAULT_MIMO_CONTEXT_WINDOW_TOKENS,
    }
}

// ── 后端选择与会话设置 ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Glm,
    Kimi,
    Mimo,
    DeepSeek,
    MiniMax,
}

impl Provider {
    fn from_label(label: &str) -> Option<Self> {
        match label {
            "GLM" => Some(Self::Glm),
            "Kimi" => Some(Self::Kimi),
            "Mimo" => Some(Self::Mimo),
            "DeepSeek" => Some(Self::DeepSeek),
            "MiniMax" => Some(Self::MiniMax),
            _ => None,
        }
    }

    fn from_env() -> Self {
        let provider = crate::agent::credentials::resolve_env("LLM_PROVIDER")
            .unwrap_or_default()
            .to_lowercase();
        match provider.as_str() {
            "glm" | "glm-coding" | "glm_coding" | "glmcoding" => Self::Glm,
            "kimi" => Self::Kimi,
            "mimo" => Self::Mimo,
            "deepseek" => Self::DeepSeek,
            "minimax" => Self::MiniMax,
            _ if crate::agent::credentials::resolve_key("KIMI_API_KEY").is_some() => Self::Kimi,
            _ if crate::agent::credentials::resolve_key("BIGMODEL_API_KEY").is_some() => Self::Glm,
            _ if crate::agent::credentials::resolve_key("DEEPSEEK_API_KEY").is_some() => {
                Self::DeepSeek
            }
            _ if crate::agent::credentials::resolve_key("MINIMAX_API_KEY").is_some() => {
                Self::MiniMax
            }
            _ if crate::agent::credentials::resolve_key("MIMO_API_KEY").is_some() => Self::Mimo,
            _ => Self::Glm,
        }
    }

    fn default_model(self) -> String {
        match self {
            Self::Glm => default_glm_model(),
            Self::Kimi => crate::agent::credentials::resolve_env("KIMI_MODEL")
                .unwrap_or_else(default_kimi_model),
            Self::Mimo => default_mimo_model(),
            Self::DeepSeek => default_deepseek_model(),
            Self::MiniMax => crate::agent::credentials::resolve_env("MINIMAX_MODEL")
                .unwrap_or_else(|| DEFAULT_MINIMAX_MODEL.into()),
        }
    }
}

/// 终端跟随 Tab 和全局偏好。外部会话在创建时取得独立快照，后续请求只使用快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thinking {
    Terminal,
    Fixed,
    Selected(&'static str),
}

/// 在模型请求发出前确定开关和强度，避免各个请求构造器重复读取全局偏好。
#[derive(Debug, PartialEq, Eq)]
struct RequestThinking {
    enabled: bool,
    effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmBackend {
    provider: Provider,
    model: String,
    thinking: Thinking,
}

impl LlmBackend {
    fn new(provider: Provider, model: String) -> Self {
        Self {
            provider,
            model,
            thinking: Thinking::Terminal,
        }
    }

    pub fn from_env() -> Self {
        let provider = Provider::from_env();
        Self::new(provider, provider.default_model())
    }

    pub fn from_label(label: &str, model: &str) -> Option<Self> {
        Some(Self::new(Provider::from_label(label)?, model.to_owned()))
    }

    /// 子代理覆盖同一后端的模型时，保留调用会话的思考设置。
    pub fn with_model(&self, model: &str) -> Self {
        Self {
            model: model.to_owned(),
            ..*self
        }
    }

    /// 只允许客户端从已知模型及本机明确配置的模型中选择。
    pub fn session_models() -> Vec<Self> {
        let mut models = Vec::<Self>::new();
        for &(label, presets) in BACKEND_PRESETS {
            let provider = Provider::from_label(label).expect("模型预设与后端标签不一致");
            let configured = provider.default_model();
            // Kimi 预设随端点变化，自定义网关明确指定的模型名仍应保留。
            let presets: &[&str] =
                if provider == Provider::Kimi && !kimi::coding_endpoint_from_env() {
                    &["kimi-k2.5"]
                } else {
                    presets
                };
            // 自动回退到其他可用后端时，也要优先使用该后端的本机默认模型。
            for model in std::iter::once(configured.as_str()).chain(presets.iter().copied()) {
                let mut backend = Self::new(provider, model.to_owned());
                backend.use_session_defaults();
                if !models
                    .iter()
                    .any(|m| m.provider == provider && m.model == backend.model)
                {
                    models.push(backend);
                }
            }
        }
        models
    }

    pub(crate) fn use_session_defaults(&mut self) {
        self.model = match (self.provider, self.model.trim()) {
            (Provider::Mimo, "") => DEFAULT_MIMO_MODEL,
            (Provider::MiniMax, "") => DEFAULT_MINIMAX_MODEL,
            (Provider::Kimi, "") => "kimi-k2.5",
            (_, model) => model,
        }
        .to_owned();
        self.thinking = match self.provider {
            Provider::Glm => {
                Thinking::Selected(effort_from_env("BIGMODEL_EFFORT", false).unwrap_or("high"))
            }
            Provider::DeepSeek => {
                Thinking::Selected(effort_from_env("DEEPSEEK_EFFORT", true).unwrap_or("high"))
            }
            Provider::Kimi if kimi::coding_endpoint_from_env() => {
                self.model = kimi::normalize_model_for_endpoint(&self.model, true);
                Thinking::Fixed
            }
            Provider::Kimi | Provider::Mimo => Thinking::Selected("off"),
            Provider::MiniMax => Thinking::Fixed,
        };
    }

    pub fn thought_levels(&self) -> &'static [&'static str] {
        match self.provider {
            Provider::Glm => &["low", "high", "max"],
            Provider::DeepSeek => &["off", "low", "high", "max"],
            Provider::Kimi if self.thinking == Thinking::Fixed => &[],
            Provider::Kimi | Provider::Mimo => &["off", "on"],
            Provider::MiniMax => &[],
        }
    }

    pub fn thought_level(&self) -> Option<&'static str> {
        match self.thinking {
            Thinking::Selected(level) => Some(level),
            Thinking::Terminal | Thinking::Fixed => None,
        }
    }

    pub fn set_thought_level(&mut self, level: &str) -> bool {
        let Some(&value) = self.thought_levels().iter().find(|&&v| v == level) else {
            return false;
        };
        self.thinking = Thinking::Selected(value);
        true
    }

    fn request_thinking(&self, show_thinking: bool) -> RequestThinking {
        match self.thinking {
            Thinking::Terminal => RequestThinking {
                enabled: show_thinking,
                effort: match self.provider {
                    Provider::Glm => glm_effort_from_env(),
                    Provider::DeepSeek => deepseek_effort_from_env(),
                    _ => None,
                },
            },
            Thinking::Selected("off") => RequestThinking {
                enabled: false,
                effort: None,
            },
            // MiniMax 的开关仅控制思考是否分流，客户端总是将它与正文分开。
            Thinking::Selected("on") | Thinking::Fixed => RequestThinking {
                enabled: true,
                effort: None,
            },
            Thinking::Selected(level) => RequestThinking {
                enabled: true,
                effort: Some(level.into()),
            },
        }
    }

    pub fn backend_label(&self) -> &'static str {
        match self.provider {
            Provider::Glm => "GLM",
            Provider::Kimi => "Kimi",
            Provider::Mimo => "Mimo",
            Provider::DeepSeek => "DeepSeek",
            Provider::MiniMax => "MiniMax",
        }
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    pub(crate) fn context_window_tokens(&self) -> u32 {
        env_u32("GOLDBOT_CONTEXT_WINDOW_TOKENS")
            .or_else(|| match self.provider {
                Provider::Glm => env_u32("BIGMODEL_CONTEXT_WINDOW_TOKENS")
                    .or_else(|| env_u32("BIGMODEL_CODING_CONTEXT_WINDOW_TOKENS")),
                Provider::Kimi => env_u32("KIMI_CONTEXT_WINDOW_TOKENS"),
                Provider::Mimo => env_u32("MIMO_CONTEXT_WINDOW_TOKENS"),
                Provider::DeepSeek => env_u32("DEEPSEEK_CONTEXT_WINDOW_TOKENS"),
                Provider::MiniMax => env_u32("MINIMAX_CONTEXT_WINDOW_TOKENS"),
            })
            .unwrap_or_else(|| match self.provider {
                Provider::Glm => DEFAULT_GLM_CONTEXT_WINDOW_TOKENS,
                Provider::Kimi => DEFAULT_KIMI_CONTEXT_WINDOW_TOKENS,
                Provider::Mimo => default_mimo_context_window_tokens(&self.model),
                Provider::DeepSeek => DEFAULT_DEEPSEEK_CONTEXT_WINDOW_TOKENS,
                Provider::MiniMax => DEFAULT_MINIMAX_CONTEXT_WINDOW_TOKENS,
            })
    }

    /// 工具定义由调用方按本轮权限提供，摘要等纯文本请求传空切片。
    pub(super) async fn chat_with<F, G>(
        &self,
        client: &reqwest::Client,
        messages: &[Message],
        tools: &[Value],
        options: ChatOptions<'_>,
        on_delta: F,
        on_thinking_delta: G,
    ) -> Result<(Message, Usage)>
    where
        F: FnMut(&str),
        G: FnMut(ThinkingDelta<'_>),
    {
        // 会话可在同一轮中切换模型，实际发出请求时也必须校验。
        self.check_image_context(messages)?;
        maybe_write_debug_log(messages);
        let key = self.required_key_name();
        let api_key = crate::agent::credentials::resolve_key(key)
            .with_context(|| format!("{key} is not configured or is a placeholder"))?;
        let base_url = self.base_url();
        let mut request = client
            .post(format!("{base_url}/chat/completions"))
            .header("Authorization", format!("Bearer {api_key}"));
        if self.provider == Provider::Kimi && base_url.contains("api.kimi.com") {
            request = request.header("X-Kimi-Coding-Agent", "GoldBot");
        }
        let body = ApiRequest::new(self, messages, tools, options);
        let resp = request
            .json(&body)
            .send()
            .await
            .context("HTTP request failed")?;
        let (mut message, usage) =
            response::read_response(resp, on_delta, on_thinking_delta).await?;
        // 仅为当前后端需要的多轮工具对话保留思考数据。
        if tools.is_empty()
            || (self.provider != Provider::DeepSeek && message.tool_calls.is_empty())
        {
            message.reasoning = Reasoning::default();
        } else {
            message.reasoning.provider = Some(self.provider);
        }
        Ok((message, usage))
    }

    fn base_url(&self) -> String {
        match self.provider {
            Provider::Glm => glm::base_url_from_env(),
            Provider::Kimi => kimi::base_url_from_env(),
            Provider::MiniMax => crate::agent::credentials::resolve_env("MINIMAX_BASE_URL")
                .unwrap_or_else(|| "https://api.minimaxi.com/v1".to_string()),
            Provider::Mimo => crate::agent::credentials::resolve_env("MIMO_BASE_URL")
                .unwrap_or_else(|| "https://api.xiaomimimo.com/v1".to_string()),
            Provider::DeepSeek => deepseek_base_url(),
        }
    }

    /// 返回模型名和服务主机，供终端启动信息展示。
    pub fn display_info(&self) -> (String, String) {
        let base = self.base_url();
        let label = match self
            .thought_level()
            .map(str::to_owned)
            .or_else(|| self.request_thinking(true).effort)
        {
            Some(e) => format!("{} · {e}", self.model),
            None => self.model.clone(),
        };
        (label, base)
    }

    /// 当前后端所需密钥的环境变量名。
    pub fn required_key_name(&self) -> &'static str {
        match self.provider {
            Provider::Glm => "BIGMODEL_API_KEY",
            Provider::Kimi => "KIMI_API_KEY",
            Provider::Mimo => "MIMO_API_KEY",
            Provider::DeepSeek => "DEEPSEEK_API_KEY",
            Provider::MiniMax => "MINIMAX_API_KEY",
        }
    }
}

fn env_u32(name: &str) -> Option<u32> {
    crate::agent::credentials::resolve_env(name)?
        .trim()
        .parse::<u32>()
        .ok()
}

fn effort_from_env(name: &str, allow_off: bool) -> Option<&'static str> {
    match crate::agent::credentials::resolve_env(name)?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "low" => Some("low"),
        "high" => Some("high"),
        "max" => Some("max"),
        "off" if allow_off => Some("off"),
        _ => None,
    }
}

pub(crate) fn glm_effort_from_env() -> Option<String> {
    effort_from_env("BIGMODEL_EFFORT", false).map(str::to_owned)
}

pub(crate) fn deepseek_effort_from_env() -> Option<String> {
    effort_from_env("DEEPSEEK_EFFORT", false).map(str::to_owned)
}

/// 全局环境变量测试锁，防止并行测试读写同一环境变量时互相干扰。
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::{
        BACKEND_PRESETS, DEFAULT_MIMO_CONTEXT_WINDOW_TOKENS, DEFAULT_MIMO_MODEL, LlmBackend,
        MIMO_V2_5_PRO_CONTEXT_WINDOW_TOKENS, Utf8StreamDecoder, default_glm_model,
        default_mimo_context_window_tokens, normalize_mimo_model_name,
    };

    use super::ENV_LOCK;

    #[test]
    fn session_thinking_controls_match_provider_capabilities() {
        let _guard = ENV_LOCK.lock().unwrap();
        let models = LlmBackend::session_models();
        for backend in &models {
            let label = backend.backend_label();
            let levels: &[&str] = match label {
                "GLM" => &["low", "high", "max"],
                "DeepSeek" => &["off", "low", "high", "max"],
                "MiniMax" => &[],
                "Kimi" if super::kimi::coding_endpoint_from_env() => &[],
                "Kimi" | "Mimo" => &["off", "on"],
                _ => panic!("模型目录包含未知后端"),
            };
            assert_eq!(backend.thought_levels(), levels);
            assert_eq!(backend.thought_level().is_some(), !levels.is_empty());
            let mut selected = backend.clone();
            for &level in levels {
                assert!(selected.set_thought_level(level));
                assert_eq!(selected.thought_level(), Some(level));
                let request = selected.request_thinking(false);
                assert_eq!(request.enabled, level != "off");
                assert_eq!(
                    request.effort.as_deref(),
                    (!matches!(level, "on" | "off")).then_some(level)
                );
            }
            if levels.is_empty() {
                assert!(!selected.set_thought_level("high"));
                assert_eq!(selected.thought_level(), None);
            }
        }
    }

    #[test]
    fn session_catalog_is_unique_and_preserves_configured_defaults() {
        let _guard = ENV_LOCK.lock().unwrap();
        let models = LlmBackend::session_models();
        let mut unique = std::collections::HashSet::new();
        for backend in &models {
            assert!(!backend.model_name().is_empty());
            assert!(unique.insert((backend.backend_label(), backend.model_name())));
        }
        for &(label, presets) in BACKEND_PRESETS {
            let provider = super::Provider::from_label(label).unwrap();
            let mut configured = LlmBackend::new(provider, provider.default_model());
            configured.use_session_defaults();
            assert_eq!(
                models.iter().find(|m| m.backend_label() == label),
                Some(&configured)
            );
            if label != "Kimi" {
                assert!(
                    presets
                        .iter()
                        .all(|model| unique.contains(&(label, *model)))
                );
            }
        }
        assert!(LlmBackend::from_label("unknown", "glm-5.4").is_none());
    }

    #[test]
    fn cloned_backends_isolate_sessions_and_keep_effort_on_model_override() {
        let mut first = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        assert!(first.set_thought_level("max"));
        let mut second = first.clone();
        assert!(second.set_thought_level("off"));
        assert!(!second.set_thought_level("on"));
        assert!(!second.set_thought_level("unsupported"));
        assert_eq!(second.thought_level(), Some("off"));
        let disabled = second.request_thinking(true);
        assert!(!disabled.enabled);
        assert_eq!(disabled.effort, None);

        let child = first.with_model("deepseek-v4-pro");
        assert_eq!(first.model_name(), "deepseek-flash");
        assert_eq!(child.model_name(), "deepseek-v4-pro");
        assert_eq!(child.thought_level(), Some("max"));
        let enabled = first.request_thinking(false);
        assert!(enabled.enabled);
        assert_eq!(enabled.effort.as_deref(), Some("max"));
        assert_eq!(child.request_thinking(false), enabled);
    }

    #[test]
    fn glm_display_info_includes_effort_level() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::set_var("BIGMODEL_EFFORT", "high");
        }
        let backend = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        let (label, _) = backend.display_info();
        assert_eq!(label, "glm-5.4 · high");

        unsafe {
            std::env::remove_var("BIGMODEL_EFFORT");
        }
    }

    #[test]
    fn glm_display_info_without_effort_omits_suffix() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::remove_var("BIGMODEL_EFFORT");
        }
        let backend = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        let (label, _) = backend.display_info();
        assert_eq!(label, "glm-5.4");
    }

    #[test]
    fn glm_backend_presets_include_selectable_models() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::remove_var("BIGMODEL_MODEL");
            std::env::remove_var("BIGMODEL_CODING_MODEL");
        }
        let glm_models = BACKEND_PRESETS
            .iter()
            .find(|(label, _)| *label == "GLM")
            .map(|(_, models)| *models)
            .expect("GLM backend preset should exist");

        assert_eq!(glm_models.len(), 1);
        assert_eq!(glm_models[0], "glm-5.4");
        assert_eq!(default_glm_model(), "glm-5.4");
    }

    #[test]
    fn glm_context_window_defaults_to_1m_tokens() {
        let _guard = ENV_LOCK.lock().unwrap();

        unsafe {
            std::env::remove_var("GOLDBOT_CONTEXT_WINDOW_TOKENS");
            std::env::remove_var("BIGMODEL_CONTEXT_WINDOW_TOKENS");
            std::env::remove_var("BIGMODEL_CODING_CONTEXT_WINDOW_TOKENS");
        }
        let backend = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        assert_eq!(backend.context_window_tokens(), 1_000_000);
    }

    #[test]
    fn kimi_backend_presets_include_selectable_models() {
        let kimi_models = BACKEND_PRESETS
            .iter()
            .find(|(label, _)| *label == "Kimi")
            .map(|(_, models)| *models)
            .expect("Kimi backend preset should exist");

        assert_eq!(kimi_models.len(), 1);
        assert!(kimi_models.contains(&"kimi-for-coding"));
    }

    #[test]
    fn deepseek_backend_presets_only_include_latest_flash_and_pro() {
        let models = BACKEND_PRESETS
            .iter()
            .find(|(label, _)| *label == "DeepSeek")
            .map(|(_, models)| *models)
            .expect("DeepSeek backend preset should exist");

        assert_eq!(models, &["deepseek-flash", "deepseek-v4-pro"]);
    }

    #[test]
    fn deepseek_backend_from_env_uses_valid_model_or_latest_flash() {
        let _guard = ENV_LOCK.lock().unwrap();
        let previous_provider = std::env::var_os("LLM_PROVIDER");
        let previous_model = std::env::var_os("DEEPSEEK_MODEL");

        unsafe {
            std::env::set_var("LLM_PROVIDER", "deepseek");
        }
        for (configured, expected) in [
            (None, "deepseek-flash"),
            (Some(""), "deepseek-flash"),
            (Some("   "), "deepseek-flash"),
            (Some(" DeepSeek-Flash "), "deepseek-flash"),
            (Some("DeepSeek-V4-Pro"), "deepseek-v4-pro"),
            (Some("deepseek-v4-flash"), "deepseek-flash"),
            (Some("unknown-model"), "deepseek-flash"),
        ] {
            unsafe {
                match configured {
                    Some(model) => std::env::set_var("DEEPSEEK_MODEL", model),
                    None => std::env::remove_var("DEEPSEEK_MODEL"),
                }
            }
            let backend = LlmBackend::from_env();
            assert_eq!(backend.backend_label(), "DeepSeek");
            assert_eq!(backend.model_name(), expected);
            assert_eq!(backend.required_key_name(), "DEEPSEEK_API_KEY");
        }

        for (name, previous) in [
            ("LLM_PROVIDER", previous_provider),
            ("DEEPSEEK_MODEL", previous_model),
        ] {
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    #[test]
    fn minimax_backend_presets_include_current_models() {
        let minimax_models = BACKEND_PRESETS
            .iter()
            .find(|(label, _)| *label == "MiniMax")
            .map(|(_, models)| *models)
            .expect("MiniMax backend preset should exist");

        assert!(minimax_models.contains(&"MiniMax-M2.7"));
        assert!(minimax_models.contains(&"MiniMax-M2.7-highspeed"));
        assert!(minimax_models.contains(&"MiniMax-M2.5"));
        assert!(minimax_models.contains(&"MiniMax-M2.5-highspeed"));
        assert!(!minimax_models.contains(&"MiniMax-M2.1"));
        assert!(!minimax_models.contains(&"MiniMax-M2.1-highspeed"));
        assert!(!minimax_models.contains(&"MiniMax-M2"));
    }

    #[test]
    fn mimo_backend_presets_include_current_models() {
        let mimo_models = BACKEND_PRESETS
            .iter()
            .find(|(label, _)| *label == "Mimo")
            .map(|(_, models)| *models)
            .expect("Mimo backend preset should exist");

        assert_eq!(mimo_models.first(), Some(&DEFAULT_MIMO_MODEL));
        assert!(mimo_models.contains(&"mimo-v2.5-pro"));
        assert!(mimo_models.contains(&"mimo-v2-pro"));
        assert!(mimo_models.contains(&"mimo-v2-flash"));
        assert!(mimo_models.contains(&"mimo-v2-omni"));
    }

    #[test]
    fn mimo_model_aliases_normalize_to_api_tag() {
        assert_eq!(normalize_mimo_model_name("MiMo-V2.5-Pro"), "mimo-v2.5-pro");
        assert_eq!(normalize_mimo_model_name("mimo-v2-5-pro"), "mimo-v2.5-pro");
        assert_eq!(normalize_mimo_model_name("mimo-v2-pro"), "mimo-v2-pro");
        assert_eq!(
            normalize_mimo_model_name("custom-mimo-model"),
            "custom-mimo-model"
        );
    }

    #[test]
    fn mimo_context_window_defaults_follow_selected_model() {
        assert_eq!(
            default_mimo_context_window_tokens("mimo-v2.5-pro"),
            MIMO_V2_5_PRO_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(
            default_mimo_context_window_tokens("mimo-v2-5-pro"),
            MIMO_V2_5_PRO_CONTEXT_WINDOW_TOKENS
        );
        assert_eq!(
            default_mimo_context_window_tokens("mimo-v2-pro"),
            DEFAULT_MIMO_CONTEXT_WINDOW_TOKENS
        );
    }

    #[test]
    fn utf8_stream_decoder_handles_split_chinese_char() {
        let mut decoder = Utf8StreamDecoder::new();
        let mut out = String::new();

        // "文件搜索、或"：其中 "或" 的 UTF-8 编码为 [0xE6, 0x88, 0x96]
        let chunk1 = ["文件搜索、".as_bytes(), &[0xE6, 0x88]].concat();
        let chunk2 = [&[0x96][..], "其他终端操作。".as_bytes()].concat();

        decoder.decode_chunk(&chunk1, &mut out);
        // 第一分块末尾的截断汉字应缓存在内部，此时输出应只有完整前缀
        assert_eq!(out, "文件搜索、");

        decoder.decode_chunk(&chunk2, &mut out);
        decoder.finish(&mut out);
        assert!(!decoder.invalid);
        // 拼接第二个分块后，汉字应完整重组，不产生任何乱码或替换符
        assert_eq!(out, "文件搜索、或其他终端操作。");
    }

    #[test]
    fn utf8_stream_decoder_handles_split_emoji() {
        let mut decoder = Utf8StreamDecoder::new();
        let mut out = String::new();

        // 🦀 编码为 [0xF0, 0x9F, 0xA6, 0x80] (4字节)
        decoder.decode_chunk(&[0xF0], &mut out);
        assert_eq!(out, "");
        decoder.decode_chunk(&[0x9F, 0xA6], &mut out);
        assert_eq!(out, "");
        decoder.decode_chunk(&[0x80], &mut out);
        assert_eq!(out, "🦀");
        decoder.finish(&mut out);
        assert_eq!(out, "🦀");
    }

    #[test]
    fn utf8_stream_decoder_replaces_invalid_bytes_and_preserves_valid() {
        let mut decoder = Utf8StreamDecoder::new();
        let mut out = String::new();

        // 包含非法字节 0xFF 与有效 ASCII 'A'
        decoder.decode_chunk(&[0xFF, b'A'], &mut out);
        decoder.finish(&mut out);
        assert!(decoder.invalid);
        assert_eq!(out, "\u{FFFD}A");
    }

    #[test]
    fn utf8_stream_decoder_finish_flushes_dangling_bytes() {
        let mut decoder = Utf8StreamDecoder::new();
        let mut out = String::new();

        // 流结束时若残留不完整的 UTF-8 序列，finish 刷出替换符
        decoder.decode_chunk(&[0xE6, 0x88], &mut out);
        assert_eq!(out, "");
        decoder.finish(&mut out);
        assert!(decoder.invalid);
        assert_eq!(out, "\u{FFFD}");
    }
}
