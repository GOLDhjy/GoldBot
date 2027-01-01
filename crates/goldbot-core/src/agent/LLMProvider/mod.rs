use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod builtin;
mod catalog;
mod deepseek;
mod error;
mod glm;
mod kimi;
mod mimo;
mod minimax;
pub(crate) mod receipt;
mod request;
mod response;
mod spec;
mod vision;

pub use catalog::load_model_config;
use catalog::{ModelProfile, ThinkingMode};
pub use error::{FailureSeverity, LlmError, TransportKind};
use request::ApiRequest;
pub(super) use request::ChatOptions;
pub(crate) use spec::{Provider, ProviderSpec, validate_base_url};
use spec::{ReasoningReplay, WireProtocol};
pub use vision::{IMAGE_LABEL, ImageError, ImageInput, ImageLimits};

// ── Debug context logger ──────────────────────────────────────────────────────
const DEBUG_LOG_ENV: &str = "GOLDBOT_DEBUG_LOG";
const DEBUG_LOG_FILE: &str = "llm_context.log";

/// 统一按运行期覆盖 → 进程环境变量 → `<data_dir>/.env` 判定是否启用上下文调试日志。
pub(crate) fn debug_log_enabled() -> bool {
    !crate::credentials::resolve_env(DEBUG_LOG_ENV)
        .unwrap_or_default()
        .trim()
        .is_empty()
}

/// 统一解析调试日志路径：优先归属引擎实例 `data_dir`，缺省回退默认 `paths::data_dir()`。
pub(crate) fn debug_log_path(data_dir: Option<&std::path::Path>) -> std::path::PathBuf {
    data_dir
        .map_or_else(crate::paths::data_dir, std::path::Path::to_path_buf)
        .join(DEBUG_LOG_FILE)
}

/// 若 `GOLDBOT_DEBUG_LOG` 非空，则将每次 LLM 调用前的完整消息列表追加写入
/// `<data_dir>/llm_context.log`，方便排查 Sub-Agent / skill 上下文传递问题。
pub(crate) fn maybe_write_debug_log(data_dir: Option<&std::path::Path>, messages: &[Message]) {
    if !debug_log_enabled() {
        return;
    }
    let log_path = debug_log_path(data_dir);
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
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

/// 在引擎退出时按与写入完全一致的开关与路径语义清理 `llm_context.log`。
pub(crate) fn cleanup_debug_log(data_dir: Option<&std::path::Path>) {
    if !debug_log_enabled() {
        return;
    }
    let _ = std::fs::remove_file(debug_log_path(data_dir));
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

impl Usage {
    /// 保持旧版单任务摘要的字段宽度，异常大回执不能中断对话。
    pub(super) fn accumulate(&mut self, other: &Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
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

/// 仅随会话保存来源。模型请求使用 ApiMessage，用户输入无法伪造摘要预览。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SummarySource {
    Model,
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// 仅在请求完成到引擎接收之间传递，随后取走，不进入历史或回放。
    #[serde(skip)]
    pub(super) estimate: Option<Box<super::context::RequestEstimate>>,
    #[serde(skip)]
    pub(crate) memory_target: bool,
    #[serde(skip)]
    pub(crate) memory_epoch: Option<uuid::Uuid>,
    #[serde(skip)]
    pub(crate) memory_writable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) compaction: Option<SummarySource>,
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
            estimate: None,
            compaction: None,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            memory_target: false,
            memory_epoch: None,
            memory_writable: false,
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
            estimate: None,
            compaction: self.compaction,
            content: self.content.clone(),
            images: self.images.clone(),
            tool_calls: self.tool_calls.clone(),
            tool_call_id: self.tool_call_id.clone(),
            memory_target: false,
            memory_epoch: None,
            memory_writable: false,
            reasoning: Reasoning::default(),
        }
    }

    /// 仅在同一次开启、当前任务中保留专用工具对。按批次匹配，允许不同批次复用调用 ID。
    pub(crate) fn filter_memory(messages: &mut Vec<Self>, epoch: Option<uuid::Uuid>) {
        let mut hidden = std::collections::HashSet::new();
        let latest = messages.iter().rposition(|m| m.memory_target).unwrap_or(0);
        let mut index = 0;
        messages.retain_mut(|message| {
            let current = index;
            index += 1;
            if message.role == Role::Tool {
                return !message
                    .tool_call_id
                    .as_ref()
                    .is_some_and(|id| hidden.remove(id));
            }
            hidden.clear();
            if message.compaction.is_some()
                && (message.content.contains("memory") || message.content.contains("## Memory"))
            {
                message.clean_legacy_summary();
            }
            if message.role != Role::Assistant {
                return true;
            }
            let keep = epoch.is_some() && message.memory_epoch == epoch && current >= latest;
            if !keep {
                if message.memory_epoch.is_some() {
                    message.reasoning = Reasoning::default();
                }
                message.tool_calls.retain(|call| {
                    if crate::ToolName::is_memory(&call.function.name) {
                        hidden.insert(call.id.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            hidden.is_empty()
                || !message.tool_calls.is_empty()
                || !message.content.trim().is_empty()
        });
    }

    /// 旧本地摘要以一行调用名称和随后按序的回执表示一批工具。只处理可识别的系统摘要。
    fn clean_legacy_summary(&mut self) {
        let mut pending = std::collections::VecDeque::new();
        let mut out = Vec::new();
        for line in self.content.lines() {
            // 旧本地压缩会把用户消息压成一行，前缀可能在分隔符前就已截断。
            if let Some(notes) = line.strip_prefix(
                "- user: ## Memory On conflict, follow the latest user instruction. ### Project Memory - ",
            ) {
                pending.clear();
                if let Some((_, input)) = notes.split_once(" --- ") {
                    out.push(format!("- user: {input}"));
                }
                continue;
            }
            if let Some(names) = line.strip_prefix("- calls: ") {
                pending = names.split(", ").map(crate::ToolName::is_memory).collect();
                let visible: Vec<_> = names
                    .split(", ")
                    .filter(|name| !crate::ToolName::is_memory(name))
                    .collect();
                if !visible.is_empty() {
                    out.push(format!("- calls: {}", visible.join(", ")));
                }
            } else if line.starts_with("- tool: ") && pending.pop_front() == Some(true) {
                continue;
            } else {
                if !line.starts_with("- tool: ") {
                    pending.clear();
                }
                out.push(line.to_owned());
            }
        }
        self.content = out.join("\n");
    }

    pub(super) fn replays_to(&self, target: Option<&Provider>) -> bool {
        self.role == Role::Assistant
            && target.is_some()
            && self.reasoning.provider.as_ref() == target
    }

    pub(crate) fn reasoning_len(&self) -> usize {
        // details 也可能是嵌套的摘要或不透明数据。按实际回传的字符串值计长，
        // 不为估算再序列化一份私有内容，字段封装沿用协议粗估。
        fn string_bytes(value: &Value) -> usize {
            match value {
                Value::String(s) => s.len(),
                Value::Array(items) => items.iter().map(string_bytes).sum(),
                Value::Object(fields) => fields.values().map(string_bytes).sum(),
                _ => 0,
            }
        }
        self.reasoning.content.len()
            + self
                .reasoning
                .details
                .iter()
                .map(string_bytes)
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

    if let Some(proxy_url) = crate::credentials::resolve_env("HTTP_PROXY")
        && !proxy_url.trim().is_empty()
    {
        builder = builder.proxy(reqwest::Proxy::all(&proxy_url)?);
    }

    if let Some(ms) = crate::credentials::resolve_env("API_TIMEOUT_MS")
        && let Ok(ms) = ms.parse::<u64>()
    {
        builder = builder
            .timeout(std::time::Duration::from_millis(ms))
            .connect_timeout(std::time::Duration::from_secs(10));
    }

    builder.build().map_err(Into::into)
}

// ── Backend / model presets ───────────────────────────────────────────────────

#[cfg(test)]
fn backend_presets() -> impl Iterator<Item = (&'static str, Vec<String>)> {
    builtin::providers().map(|label| (label, builtin::presets(label)))
}

/// 面向界面的模型展示名称映射（TUI 与 GUI 共用同一真相来源；协议请求仍使用原始 `model_name()`）。
pub fn model_display_name<'a>(backend_label: &str, model_name: &'a str) -> &'a str {
    builtin::lookup(backend_label, model_name)
        .and_then(|m| m.display_name.as_deref())
        .unwrap_or(model_name)
}

/// DeepSeek 的当前基础地址。联网搜索固定走它的端点。
pub(crate) fn deepseek_base_url() -> String {
    Provider::DeepSeek.base_url()
}

/// 本机设置和模型列表共用的模型 ID 校验。网关名可以包含命名空间。
pub(crate) fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 256
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c))
}

// ── 后端选择与会话设置 ────────────────────────────────────────────────────────

/// 终端跟随 Tab 和全局偏好。外部会话在创建时取得独立快照，后续请求只使用快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thinking {
    Terminal,
    Fixed,
    Selected(&'static str),
}

/// 在模型请求发出前确定开关和强度，避免各个请求构造器重复读取全局偏好。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestThinking {
    pub(crate) enabled: bool,
    pub(crate) effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmBackend {
    provider: Provider,
    model: String,
    thinking: Thinking,
    profile: ModelProfile,
}

impl LlmBackend {
    fn new(provider: Provider, model: String) -> Self {
        let spec = provider.spec();
        let id = model.trim();
        let id = if id.is_empty() {
            spec.fallback_model.as_deref().unwrap_or(id)
        } else {
            id
        };
        let canonical = builtin::canonical(spec.id, id);
        let (model, fixed) = (spec.prepare_session_model)(spec, canonical.to_owned());
        Self {
            profile: catalog::profile(&provider, &model),
            model,
            provider,
            thinking: if fixed {
                Thinking::Fixed
            } else {
                Thinking::Terminal
            },
        }
    }

    pub fn from_env() -> Self {
        let provider = Provider::from_env();
        let model = (provider.spec().default_model)(provider.spec());
        Self::new(provider, model)
    }

    pub fn from_label(label: &str, model: &str) -> Option<Self> {
        Some(Self::new(Provider::from_label(label)?, model.to_owned()))
    }

    /// 子代理换模型时只保留兼容的思考等级。历史恢复同样按目标模型校验。
    pub fn with_model(&self, model: &str) -> Self {
        let mut next = Self::new(self.provider.clone(), model.to_owned());
        if self.thinking != Thinking::Terminal {
            next.use_session_defaults();
            if let Some(level) = self.thought_level() {
                next.set_thought_level(level);
            }
        }
        next
    }

    /// 只允许客户端从已知模型及本机明确配置的模型中选择。
    pub fn session_models() -> Vec<Self> {
        let mut models = Vec::<Self>::new();
        for provider in Provider::all() {
            let spec = provider.spec();
            // 自动回退到其他可用后端时，也要优先使用该后端的本机默认模型。
            let configured = (spec.default_model)(spec);
            let presets = (spec.session_presets)(spec);
            let extra = catalog::extra_models(&provider);
            for model in std::iter::once(configured.as_str())
                .chain(presets.iter().map(String::as_str))
                .chain(extra.iter().map(String::as_str))
            {
                let mut backend = Self::new(provider.clone(), model.to_owned());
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
        let spec = self.provider.spec();
        let mode = self.thinking_mode();
        let levels = mode.levels();
        let configured = spec
            .effort_env
            .and_then(crate::credentials::resolve_env)
            .and_then(|raw| {
                levels
                    .iter()
                    .copied()
                    .find(|level| level.eq_ignore_ascii_case(raw.trim()))
            });
        self.thinking = match mode {
            ThinkingMode::Server => Thinking::Fixed,
            ThinkingMode::Toggle => Thinking::Selected(configured.unwrap_or("off")),
            ThinkingMode::Effort | ThinkingMode::EffortWithOff | ThinkingMode::Graded => {
                Thinking::Selected(configured.unwrap_or("high"))
            }
        };
    }

    fn thinking_mode(&self) -> ThinkingMode {
        let spec = self.provider.spec();
        self.profile.thinking.unwrap_or(
            if self.thinking == Thinking::Fixed && spec.fixed_thinking_is_server {
                ThinkingMode::Server
            } else {
                spec.default_thinking
            },
        )
    }

    pub fn thought_levels(&self) -> &'static [&'static str] {
        self.thinking_mode().levels()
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
        let spec = self.provider.spec();
        match self.thinking {
            Thinking::Terminal => RequestThinking {
                enabled: show_thinking,
                // 终端态沿用厂商的强度环境变量；只有分档思考的供应商会发送 reasoning_effort。
                effort: matches!(
                    spec.default_thinking,
                    ThinkingMode::Effort | ThinkingMode::EffortWithOff | ThinkingMode::Graded
                )
                .then_some(spec.effort_env)
                .flatten()
                .and_then(|name| effort_from_env(name, false))
                .map(str::to_owned),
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
        self.provider.label()
    }

    pub(crate) fn provider(&self) -> &Provider {
        &self.provider
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    pub fn display_name(&self) -> &str {
        model_display_name(self.backend_label(), self.model_name())
    }

    pub(crate) fn context_window_tokens(&self) -> u32 {
        self.context_window().0
    }

    pub(super) fn context_window(&self) -> (u32, bool) {
        let spec = self.provider.spec();
        env_u32("GOLDBOT_CONTEXT_WINDOW_TOKENS")
            .or(self.profile.context_window_tokens)
            .or_else(|| {
                spec.context_window_env
                    .iter()
                    .find_map(|name| env_u32(name))
            })
            .or_else(|| self.builtin()?.context_window_tokens)
            .or(spec.declared_context_window_tokens)
            .map_or((spec::FALLBACK_CONTEXT_WINDOW_TOKENS, true), |n| (n, false))
    }

    fn builtin(&self) -> Option<&'static builtin::Model> {
        builtin::lookup(self.backend_label(), &self.model)
    }

    pub(super) fn max_input_tokens(&self) -> Option<u32> {
        self.profile
            .max_input_tokens
            .or_else(|| self.builtin()?.max_input_tokens)
    }

    pub fn max_output_tokens(&self) -> Option<u32> {
        self.profile
            .max_output_tokens
            .or_else(|| self.builtin()?.max_output_tokens)
    }

    pub fn is_deprecated(&self) -> bool {
        self.builtin().is_some_and(|m| m.deprecated)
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
        maybe_write_debug_log(options.debug_log_dir, messages);
        let spec = self.provider.spec();
        let key = spec.key_env;
        let api_key =
            crate::credentials::resolve_key(key).ok_or_else(|| LlmError::MissingCredential {
                provider: spec.id.to_owned(),
                env_var: key.to_owned(),
            })?;
        let base_url = (spec.resolve_base_url)(spec);
        // 协议分发点：端点、鉴权与额外头都来自同一份 spec，新增协议时在此增加分支。
        match spec.protocol {
            WireProtocol::OpenAiChatCompletions => {
                let mut request = client
                    .post(format!("{base_url}/chat/completions"))
                    .header("Authorization", format!("Bearer {api_key}"));
                for (name, value) in (spec.extra_headers)(spec) {
                    request = request.header(name, value);
                }
                let memory_guard = options.memory_guard;
                let manual_recovery = options.manual_recovery;
                let meter = options.meter.clone();
                let body = ApiRequest::new(self, messages, tools, options).for_endpoint(&base_url);
                let request = request.json(&body).build().map_err(error::transport)?;
                // 请求体已完成模型别名归一化。预检及构建失败没有发出请求。
                // 图片和工具序列化可能耗时，在交给 HTTP 客户端前最后复核一次。
                if memory_guard.is_some_and(|(store, id)| store.epoch() != Some(id)) {
                    return Err(anyhow::Error::new(super::engine::MemoryRevoked));
                }
                let mut attempt = meter.start(spec.id, body.model());
                let resp = client.execute(request).await.map_err(error::transport)?;
                if !resp.status().is_success() {
                    let mut failure = response::read_error(
                        spec.protocol,
                        resp,
                        spec,
                        &self.model,
                        &api_key,
                        &mut attempt,
                    )
                    .await;
                    // 旧宿主自动退避沿用 60 秒上限。手动恢复必须知道完整的服务端等待时间。
                    if !manual_recovery
                        && let LlmError::RateLimited {
                            retry_after: Some(wait),
                            ..
                        } = &mut failure
                    {
                        *wait = (*wait).min(std::time::Duration::from_secs(60));
                    }
                    return Err(failure.into());
                }
                let (mut message, usage) = response::read_response(
                    spec.protocol,
                    resp,
                    &mut attempt,
                    manual_recovery,
                    on_delta,
                    on_thinking_delta,
                )
                .await?;
                // 仅为当前后端需要的多轮工具对话保留思考数据。
                if tools.is_empty()
                    || (spec.reasoning_replay != ReasoningReplay::AllAssistant
                        && message.tool_calls.is_empty())
                {
                    message.reasoning = Reasoning::default();
                } else {
                    message.reasoning.provider = Some(self.provider.clone());
                }
                Ok((message, usage))
            }
        }
    }

    fn base_url(&self) -> String {
        let spec = self.provider.spec();
        (spec.resolve_base_url)(spec)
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

    /// 返回当前服务端点的展示主机名（含非默认端口），忽略 URL 中的凭据、路径与查询参数。
    pub fn display_host(&self) -> Option<String> {
        extract_display_host(&self.base_url())
    }

    /// 当前后端所需密钥的环境变量名。
    pub fn required_key_name(&self) -> &'static str {
        self.provider.spec().key_env
    }
}

fn extract_display_host(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let mut host = parsed.host_str()?.to_owned();
    if let Some(port) = parsed.port() {
        host.push_str(&format!(":{port}"));
    }
    Some(host)
}

fn env_u32(name: &str) -> Option<u32> {
    crate::credentials::resolve_env(name)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
}

pub(super) fn effort_from_env(name: &str, allow_off: bool) -> Option<&'static str> {
    match crate::credentials::resolve_env(name)?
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

/// 仅返回解析器标注的固定原因，供纠错重试说明；不暴露底层网络错误或响应体。
pub(crate) fn incomplete_reason(error: &anyhow::Error) -> Option<&'static str> {
    error
        .downcast_ref::<LlmError>()
        .and_then(LlmError::incomplete_reason)
}

/// 全局环境变量测试锁，防止并行测试读写同一环境变量时互相干扰。
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::LlmError;
    use super::glm::default_glm_model;
    use super::{LlmBackend, Provider, Utf8StreamDecoder, backend_presets};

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
                "Mimo" if backend.profile.thinking == Some(super::ThinkingMode::Server) => &[],
                "Kimi" | "Mimo" => &["off", "on"],
                // 通用供应商由 models.toml 声明，思考档位随声明变化，在 spec 测试中单独覆盖。
                _ => continue,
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
        for (label, presets) in backend_presets() {
            let provider = Provider::from_label(label).unwrap();
            let spec = provider.spec();
            let mut configured = LlmBackend::new(provider.clone(), (spec.default_model)(spec));
            configured.use_session_defaults();
            assert_eq!(
                models.iter().find(|m| m.backend_label() == label),
                Some(&configured)
            );
            if label != "Kimi" {
                assert!(
                    presets
                        .iter()
                        .all(|model| unique.contains(&(label, model.as_str())))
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
        let glm_models = super::builtin::presets("GLM");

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
        let kimi_models = super::builtin::presets("Kimi");

        assert_eq!(kimi_models, ["kimi-for-coding", "kimi-k2.5"]);
    }

    #[test]
    fn deepseek_backend_presets_only_include_latest_flash_and_pro() {
        let models = super::builtin::presets("DeepSeek");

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
            (Some(" Gateway/DeepSeek:Next "), "Gateway/DeepSeek:Next"),
            (Some("bad model"), "deepseek-flash"),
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
        let minimax_models = super::builtin::presets("MiniMax");

        assert!(minimax_models.iter().any(|id| id == "MiniMax-M2.7"));
        assert!(
            minimax_models
                .iter()
                .any(|id| id == "MiniMax-M2.7-highspeed")
        );
        assert!(minimax_models.iter().any(|id| id == "MiniMax-M2.5"));
        assert!(
            minimax_models
                .iter()
                .any(|id| id == "MiniMax-M2.5-highspeed")
        );
        assert!(!minimax_models.iter().any(|id| id == "MiniMax-M2.1"));
        assert!(
            !minimax_models
                .iter()
                .any(|id| id == "MiniMax-M2.1-highspeed")
        );
        assert!(!minimax_models.iter().any(|id| id == "MiniMax-M2"));
    }

    #[test]
    fn mimo_backend_presets_include_current_models() {
        let mimo_models = super::builtin::presets("Mimo");

        assert_eq!(
            mimo_models,
            [
                "mimo-v2.6-pro",
                "mimo-v2.6-flash",
                "mimo-v2.6-pro-ultraspeed"
            ]
        );
    }

    /// 本地 HTTP 服务器：按顺序返回预设的状态行、头与响应体，并记录收到的 Authorization。
    fn serve_errors(
        responses: Vec<(&'static str, &'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<Option<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut authorized = Vec::new();
            for (status, headers, body) in responses {
                let (mut socket, _) = listener.accept().unwrap();
                let mut auth = None;
                for line in BufReader::new(&socket).lines() {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("authorization")
                    {
                        auth = Some(value.trim().to_owned());
                    }
                }
                authorized.push(auth);
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            authorized
        });
        (url, handle)
    }

    // 测试运行在单线程 runtime；环境变量与运行期密钥在 await 期间必须保持不变。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn chat_with_reports_structured_errors_without_leaking_the_key() {
        let _guard = ENV_LOCK.lock().unwrap();
        const KEY: &str = "sk-test-secret-1234567890";
        let body = format!(
            r#"{{"error":{{"message":"rate limited for key {KEY}","code":"rate_limit_exceeded"}},"usage":{{"total_tokens":3}}}}"#
        );
        let (url, server) = serve_errors(vec![
            (
                "429 Too Many Requests",
                "Retry-After: 7\r\nx-request-id: req-abc\r\n",
                body,
            ),
            (
                "401 Unauthorized",
                "",
                r#"{"error":{"message":"Invalid API key"}}"#.to_owned(),
            ),
            (
                "400 Bad Request",
                "",
                r#"{"error":{"code":"context_length_exceeded","message":"too many tokens"}}"#
                    .to_owned(),
            ),
            (
                "402 Payment Required",
                "",
                r#"{"error":{"message":"Insufficient balance"}}"#.to_owned(),
            ),
            (
                "403 Forbidden",
                "x-request-id: waf-1\r\n",
                "<html>403 Forbidden</html>".to_owned(),
            ),
            (
                "200 OK",
                "",
                r#"{"choices":[{"finish_reason":"length"}],"usage":{"prompt_tokens":5,"completion_tokens":6}}"#.to_owned(),
            ),
            (
                "200 OK",
                "",
                r#"{"choices":"malformed","usage":{"total_tokens":20}}"#.to_owned(),
            ),
        ]);
        let previous = std::env::var_os("BIGMODEL_CODING_BASE_URL");
        unsafe { std::env::set_var("BIGMODEL_CODING_BASE_URL", &url) }
        let backend = LlmBackend::from_label("GLM", "glm-5.4").unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        crate::credentials::set_runtime_key("BIGMODEL_API_KEY", KEY);

        let dir = tempfile::tempdir().unwrap();
        let journal = crate::usage::Journal::new(dir.path());
        let call = || {
            backend.chat_with(
                &client,
                &[],
                &[],
                super::ChatOptions {
                    meter: journal.meter(dir.path()),
                    ..Default::default()
                },
                |_| {},
                |_| {},
            )
        };
        let limited = call().await.unwrap_err();
        let limited = limited.downcast_ref::<LlmError>().unwrap();
        assert!(
            matches!(limited, LlmError::RateLimited { retry_after: Some(d), request_id: Some(id), .. } if *d == std::time::Duration::from_secs(7) && id == "req-abc")
        );
        assert!(limited.is_retryable());
        assert!(!limited.to_string().contains(KEY), "{}", limited);
        assert!(limited.to_string().contains("[redacted]"));

        let rejected = call().await.unwrap_err();
        assert!(matches!(
            rejected.downcast_ref::<LlmError>(),
            Some(LlmError::InvalidCredential { .. })
        ));
        assert!(!rejected.downcast_ref::<LlmError>().unwrap().is_retryable());

        let too_long = call().await.unwrap_err();
        assert!(matches!(
            too_long.downcast_ref::<LlmError>(),
            Some(LlmError::ContextWindowExceeded { .. })
        ));
        assert!(too_long.to_string().contains("上下文"));

        let quota = call().await.unwrap_err();
        assert!(matches!(
            quota.downcast_ref::<LlmError>(),
            Some(LlmError::QuotaExhausted { .. })
        ));

        let waf = call().await.unwrap_err();
        let waf = waf.downcast_ref::<LlmError>().unwrap();
        assert!(
            matches!(waf, LlmError::Http { status: 403, request_id: Some(id), .. } if id == "waf-1")
        );
        assert!(waf.is_retryable(), "WAF 瞬时拦截保持可重试");
        assert!(call().await.is_err());
        assert!(call().await.is_err());

        // 429 的 3、达到长度上限的 5+6、错误格式回复的 20 均已消费；其余四次未报告。
        let report = journal.query().await;
        let totals = report
            .days
            .values()
            .fold((0, 0, 0), |(tokens, reported, missing), day| {
                (
                    tokens + day.total.tokens,
                    reported + day.total.reported,
                    missing + day.total.missing,
                )
            });
        assert_eq!(totals, (34, 3, 4));

        unsafe {
            match previous {
                Some(value) => std::env::set_var("BIGMODEL_CODING_BASE_URL", value),
                None => std::env::remove_var("BIGMODEL_CODING_BASE_URL"),
            }
        }
        crate::credentials::set_runtime_key("BIGMODEL_API_KEY", "");
        drop(server);
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn missing_key_is_a_structured_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        let previous = std::env::var_os("GOLDBOT_TEST_MISSING_KEY");
        unsafe { std::env::remove_var("GOLDBOT_TEST_MISSING_KEY") }
        let provider = crate::agent::provider::spec::CustomProviderDecl {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key_env: "GOLDBOT_TEST_MISSING_KEY".into(),
            models: vec!["m".into()],
            context_window_tokens: 1000,
            default_model: None,
            thinking: None,
        };
        let custom = crate::agent::provider::spec::prepare_custom_providers(
            [("missing".to_owned(), provider)].into_iter().collect(),
        )
        .unwrap();
        let backend = LlmBackend::new(Provider::Custom(custom[0].clone()), "m".to_owned());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let journal = crate::usage::Journal::new(dir.path());
        let options = super::ChatOptions {
            meter: journal.meter(dir.path()),
            ..Default::default()
        };
        let error = backend
            .chat_with(&client, &[], &[], options, |_| {}, |_| {})
            .await
            .unwrap_err();
        assert!(journal.query().await.days.is_empty());
        assert!(matches!(
            error.downcast_ref::<LlmError>(),
            Some(LlmError::MissingCredential { env_var, provider }) if env_var == "GOLDBOT_TEST_MISSING_KEY" && provider == "missing"
        ));
        assert!(!error.downcast_ref::<LlmError>().unwrap().is_retryable());
        unsafe {
            if let Some(value) = previous {
                std::env::set_var("GOLDBOT_TEST_MISSING_KEY", value);
            }
        }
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

    #[test]
    fn display_host_extracts_host_and_port_without_credentials_or_query() {
        assert_eq!(
            super::extract_display_host("https://api.example.com/v1"),
            Some("api.example.com".into())
        );
        assert_eq!(
            super::extract_display_host("http://127.0.0.1:8080/v1/chat"),
            Some("127.0.0.1:8080".into())
        );
        assert_eq!(
            super::extract_display_host(
                "https://user:secret@gateway.example.com:8443/v1?token=abc#frag"
            ),
            Some("gateway.example.com:8443".into())
        );
        assert_eq!(super::extract_display_host("not a url"), None);
        assert_eq!(super::extract_display_host("file:///tmp/local"), None);

        let provider = crate::agent::provider::spec::CustomProviderDecl {
            base_url: "http://127.0.0.1:9090/v1".into(),
            api_key_env: "LOCAL_GW_KEY".into(),
            models: vec!["demo".into()],
            context_window_tokens: 1000,
            default_model: None,
            thinking: None,
        };
        let custom = crate::agent::provider::spec::prepare_custom_providers(
            [("local-gw".to_owned(), provider)].into_iter().collect(),
        )
        .unwrap();
        let backend = LlmBackend::new(Provider::Custom(custom[0].clone()), "demo".into());
        assert_eq!(backend.display_host().as_deref(), Some("127.0.0.1:9090"));
    }

    #[test]
    fn debug_log_write_and_cleanup_follow_dotenv_and_env_consistently() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_env = std::env::var_os(super::DEBUG_LOG_ENV);
        let dir = tempfile::tempdir().unwrap();
        let data_a = dir.path().join("data_a");
        let data_b = dir.path().join("data_b");
        std::fs::create_dir_all(&data_a).unwrap();
        std::fs::create_dir_all(&data_b).unwrap();
        let empty_env = dir.path().join("empty.env");
        std::fs::write(&empty_env, "").unwrap();
        let dotenv = data_a.join(".env");
        std::fs::write(&dotenv, "GOLDBOT_DEBUG_LOG=1\n").unwrap();

        let messages = [super::Message::user("hello debug log")];

        // 1. 仅在 .env 中启用时，写入与清理同样生效，且只作用于对应 data_dir。
        unsafe {
            std::env::remove_var(super::DEBUG_LOG_ENV);
        }
        crate::credentials::load_dotenv(&dotenv);
        assert!(super::debug_log_enabled());
        let log_a = super::debug_log_path(Some(&data_a));
        let log_b = super::debug_log_path(Some(&data_b));
        std::fs::write(&log_b, "sibling").unwrap();
        super::maybe_write_debug_log(Some(&data_a), &messages);
        assert!(log_a.is_file());
        assert!(
            std::fs::read_to_string(&log_a)
                .unwrap()
                .contains("hello debug log")
        );
        super::cleanup_debug_log(Some(&data_a));
        assert!(!log_a.exists());
        assert_eq!(std::fs::read_to_string(&log_b).unwrap(), "sibling");

        // 2. 进程环境变量为空字符串时覆盖 .env，写入与清理均保持关闭语义。
        unsafe {
            std::env::set_var(super::DEBUG_LOG_ENV, "");
        }
        assert!(!super::debug_log_enabled());
        std::fs::write(&log_a, "manual").unwrap();
        super::maybe_write_debug_log(Some(&data_a), &messages);
        assert_eq!(std::fs::read_to_string(&log_a).unwrap(), "manual");
        super::cleanup_debug_log(Some(&data_a));
        assert!(log_a.exists());

        // 3. 进程环境变量启用时同样成对写入与清理。
        crate::credentials::load_dotenv(&empty_env);
        unsafe {
            std::env::set_var(super::DEBUG_LOG_ENV, "1");
        }
        assert!(super::debug_log_enabled());
        super::maybe_write_debug_log(Some(&data_a), &messages);
        assert!(
            std::fs::read_to_string(&log_a)
                .unwrap()
                .contains("hello debug log")
        );
        super::cleanup_debug_log(Some(&data_a));
        assert!(!log_a.exists());

        // 恢复测试前状态，避免污染同进程其他用例。
        crate::credentials::load_dotenv(&empty_env);
        unsafe {
            if let Some(value) = prev_env {
                std::env::set_var(super::DEBUG_LOG_ENV, value);
            } else {
                std::env::remove_var(super::DEBUG_LOG_ENV);
            }
        }
    }
}
