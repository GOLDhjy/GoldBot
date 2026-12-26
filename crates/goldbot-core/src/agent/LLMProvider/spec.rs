//! 供应商事实（端点、鉴权、目录）与线协议的单一来源。
//!
//! 新增一家供应商只需登记一份 [`ProviderSpec`]：请求构建与响应解析按
//! [`WireProtocol`] 分发，供应商差异全部收口在 spec 的字段与函数指针中，
//! `LlmBackend` 不再按供应商 `match`。

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, RwLock},
};

use anyhow::{Result, ensure};
use serde::Deserialize;

use super::RequestThinking;
use super::catalog::ThinkingMode;
use super::request::GenerationParams;
use super::valid_model_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireProtocol {
    /// `POST {base_url}/chat/completions`，Bearer 鉴权，SSE 或 JSON 回复。
    OpenAiChatCompletions,
    // 预留分发点：AnthropicMessages、OpenAiResponses、GeminiGenerateContent。
}

/// 协议层按此策略回放 `reasoning_content`，不感知具体供应商。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReasoningReplay {
    /// 只回放给原供应商且带内容的消息。
    Originating,
    /// 思考参数存在时所有助手消息都带字段，缺少时用空串占位。
    AllAssistant,
    /// 思考参数存在时工具调用消息都带字段，缺少时用空串占位。
    ToolCalls,
}

/// 刷新模型列表的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshSource {
    None,
    /// models.dev 公共目录。
    ModelsDev,
    /// 供应商自己的 `GET {base_url}/models`。
    EndpointList,
}

/// 单个供应商的全部事实与行为。字符串字段均为常量或已驻留的名称。
///
/// 对 crate 内可见：`core` 门面读取环境变量名与刷新来源，宿主不直接接触。
pub(crate) struct ProviderSpec {
    pub id: &'static str,
    /// `LLM_PROVIDER` 的小写别名。
    pub aliases: &'static [&'static str],
    pub key_env: &'static str,
    pub base_url_env: &'static str,
    pub model_env: Option<&'static str>,
    pub effort_env: Option<&'static str>,
    /// 按顺序探测的上下文窗口环境变量。
    pub context_window_env: &'static [&'static str],
    /// 没有模型级覆盖时的窗口常量；按模型变化的供应商留空。
    pub builtin_context_window_tokens: Option<u32>,
    pub default_base_url: String,
    pub protocol: WireProtocol,
    pub reasoning_replay: ReasoningReplay,
    pub refresh_source: RefreshSource,
    pub default_thinking: ThinkingMode,
    /// 思考由端点固定时按服务端模式处理（Kimi coding 端点）。
    pub fixed_thinking_is_server: bool,
    pub presets: Arc<[String]>,
    /// 会话指定空模型名时的回退；为空表示保持原样。
    pub fallback_model: Option<String>,
    pub resolve_base_url: fn(&ProviderSpec) -> String,
    pub default_model: fn(&ProviderSpec) -> String,
    /// 选择器中列出的预设，可随端点变化。
    pub session_presets: fn(&ProviderSpec) -> Vec<String>,
    /// 会话建立时按端点整理模型；返回值第二项表示思考由服务端固定。
    pub prepare_session_model: fn(&ProviderSpec, String) -> (String, bool),
    /// 构造后端时归一化模型 ID；大多数供应商原样保留。
    pub normalize_model: fn(&str) -> String,
    pub context_window_tokens: fn(&ProviderSpec, &str) -> u32,
    /// 内置的图片支持判定；`models.toml` 与 `GOLDBOT_IMAGE_MODELS` 仍优先。
    pub supports_images: fn(&str) -> bool,
    /// 未在 `models.toml` 中声明思考方式的模型是否按服务端模式处理。
    pub unknown_model_thinking: fn(&ProviderSpec, &str, bool) -> Option<ThinkingMode>,
    /// 供应商私有的额外模型来源（环境变量或端点列表缓存）。
    pub extra_models: fn(&ProviderSpec) -> Vec<String>,
    pub generation_params: fn(&str, RequestThinking) -> GenerationParams,
    /// 随请求发送的额外头，按当前基础地址决定。
    pub extra_headers: fn(&ProviderSpec) -> Vec<(&'static str, String)>,
}

impl std::fmt::Debug for ProviderSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderSpec")
            .field("id", &self.id)
            .field("protocol", &self.protocol)
            .finish()
    }
}

/// 用户在 `models.toml` 中声明的通用 OpenAI 兼容供应商。
#[derive(Debug, Clone)]
pub(crate) struct CustomProvider {
    pub name: &'static str,
    pub spec: Arc<ProviderSpec>,
}

// 名称在驻留表中唯一，相等性只看名称，避免比较 spec 中的函数指针。
impl PartialEq for CustomProvider {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for CustomProvider {}

impl std::hash::Hash for CustomProvider {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Provider {
    Glm,
    Kimi,
    Mimo,
    DeepSeek,
    MiniMax,
    Custom(Arc<CustomProvider>),
}

// 自定义供应商只在加载 `models.toml` 时整体替换；名称驻留后进程内不变。
static CUSTOM: RwLock<Vec<Arc<CustomProvider>>> = RwLock::new(Vec::new());
static LABELS: RwLock<BTreeSet<&'static str>> = RwLock::new(BTreeSet::new());

fn intern(label: &str) -> &'static str {
    let mut labels = LABELS.write().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = labels.get(label) {
        return found;
    }
    let leaked: &'static str = Box::leak(label.to_owned().into_boxed_str());
    labels.insert(leaked);
    leaked
}

fn custom_providers() -> Vec<Arc<CustomProvider>> {
    CUSTOM.read().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Provider {
    /// 枚举到事实的唯一映射点。其余代码只通过 spec 读取供应商差异。
    pub(crate) fn spec(&self) -> &ProviderSpec {
        match self {
            Self::Glm => super::glm::spec(),
            Self::Kimi => super::kimi::spec(),
            Self::Mimo => super::mimo::spec(),
            Self::DeepSeek => super::deepseek::spec(),
            Self::MiniMax => super::minimax::spec(),
            Self::Custom(custom) => &custom.spec,
        }
    }

    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Custom(custom) => custom.name,
            _ => self.spec().id,
        }
    }

    pub(crate) fn from_label(label: &str) -> Option<Self> {
        match label {
            "GLM" => return Some(Self::Glm),
            "Kimi" => return Some(Self::Kimi),
            "Mimo" => return Some(Self::Mimo),
            "DeepSeek" => return Some(Self::DeepSeek),
            "MiniMax" => return Some(Self::MiniMax),
            _ => {}
        }
        custom_providers()
            .into_iter()
            .find(|custom| custom.name == label)
            .map(Self::Custom)
    }

    /// 内置五家加上本机声明的通用供应商，顺序稳定。
    pub(crate) fn all() -> Vec<Self> {
        custom_providers().into_iter().fold(
            vec![
                Self::Glm,
                Self::Kimi,
                Self::Mimo,
                Self::DeepSeek,
                Self::MiniMax,
            ],
            |mut all, custom| {
                all.push(Self::Custom(custom));
                all
            },
        )
    }

    /// 显式 `LLM_PROVIDER` 优先，否则按已有密钥探测；都没有时回退到 GLM。
    pub(crate) fn from_env() -> Self {
        let explicit = crate::agent::credentials::resolve_env("LLM_PROVIDER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !explicit.is_empty()
            && let Some(provider) = Self::all().into_iter().find(|provider| {
                let spec = provider.spec();
                spec.id.eq_ignore_ascii_case(&explicit) || spec.aliases.contains(&explicit.as_str())
            })
        {
            return provider;
        }
        [
            Self::Kimi,
            Self::Glm,
            Self::DeepSeek,
            Self::MiniMax,
            Self::Mimo,
        ]
        .into_iter()
        .chain(custom_providers().into_iter().map(Self::Custom))
        .find(|provider| crate::agent::credentials::resolve_key(provider.spec().key_env).is_some())
        .unwrap_or(Self::Glm)
    }

    pub(crate) fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }

    /// 当前生效的基础地址，不含 `/chat/completions`。目录叠加也按它匹配远端条目。
    pub(crate) fn base_url(&self) -> String {
        let spec = self.spec();
        (spec.resolve_base_url)(spec)
    }
}

// ── 通用行为 ─────────────────────────────────────────────────────────────────

const FALLBACK_CONTEXT_WINDOW_TOKENS: u32 = 128_000;

pub(super) fn identity(model: &str) -> String {
    model.to_owned()
}

pub(super) fn never(_model: &str) -> bool {
    false
}

pub(super) fn no_extra_headers(_spec: &ProviderSpec) -> Vec<(&'static str, String)> {
    Vec::new()
}

pub(super) fn no_extra_models(_spec: &ProviderSpec) -> Vec<String> {
    Vec::new()
}

pub(super) fn no_unknown_thinking(
    _spec: &ProviderSpec,
    _model: &str,
    _configured: bool,
) -> Option<ThinkingMode> {
    None
}

pub(super) fn keep_model(_spec: &ProviderSpec, model: String) -> (String, bool) {
    (model, false)
}

/// 没有环境变量时使用声明或内置的默认地址。
pub(super) fn env_or_default_base_url(spec: &ProviderSpec) -> String {
    crate::agent::credentials::resolve_env(spec.base_url_env)
        .unwrap_or_else(|| spec.default_base_url.clone())
}

pub(super) fn first_preset(spec: &ProviderSpec) -> String {
    spec.presets.first().cloned().unwrap_or_default()
}

/// `model_env` 未设置时退回会话回退模型，再退回首个预设。
pub(super) fn env_model_or_fallback(spec: &ProviderSpec) -> String {
    spec.model_env
        .and_then(crate::agent::credentials::resolve_env)
        .unwrap_or_else(|| {
            spec.fallback_model
                .clone()
                .unwrap_or_else(|| first_preset(spec))
        })
}

pub(super) fn declared_presets(spec: &ProviderSpec) -> Vec<String> {
    spec.presets.to_vec()
}

pub(super) fn fixed_context_window(spec: &ProviderSpec, _model: &str) -> u32 {
    spec.builtin_context_window_tokens
        .unwrap_or(FALLBACK_CONTEXT_WINDOW_TOKENS)
}

// ── 通用 OpenAI 兼容供应商 ────────────────────────────────────────────────────

const MAX_CUSTOM_PROVIDERS: usize = 16;
const MAX_NAME_LEN: usize = 32;
const MAX_CUSTOM_MODELS: usize = 64;

/// `models.toml` 中 `[providers.<名称>]` 的声明。字段严格，未知键即报错。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustomProviderDecl {
    pub base_url: String,
    pub api_key_env: String,
    pub models: Vec<String>,
    /// 所有模型共用的上下文窗口；`models.toml` 的模型条目仍可覆盖。
    pub context_window_tokens: u32,
    #[serde(default)]
    pub default_model: Option<String>,
    /// 未声明时由服务端决定，不发送思考参数。
    #[serde(default)]
    pub thinking: Option<ThinkingMode>,
}

/// 通用端点不固定采样参数。思考开关与强度由协议层按声明的模式统一生成，
/// 这里只负责模型 ID，避免把 toggle 的档位误发成 `reasoning_effort`。
pub(super) fn openai_compatible_params(
    model: &str,
    _thinking: RequestThinking,
) -> GenerationParams {
    GenerationParams {
        model: model.to_owned(),
        ..Default::default()
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= MAX_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 校验服务地址：必须是完整的 HTTP(S) 基础地址，不含凭据、查询或锚点。
pub fn validate_base_url(value: &str) -> Result<String> {
    let value = value.trim().trim_end_matches('/');
    ensure!(
        value.len() <= 2048 && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "服务地址无效"
    );
    let url = reqwest::Url::parse(value)
        .map_err(|_| anyhow::anyhow!("请填写完整的 HTTP 或 HTTPS 地址"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !value.contains(['\\', '\'', '"']),
        "地址必须为 HTTP(S)，不能包含凭据、查询参数或锚点"
    );
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

fn declared_base_url(spec: &ProviderSpec) -> String {
    spec.default_base_url.clone()
}

fn declared_default_model(spec: &ProviderSpec) -> String {
    spec.fallback_model.clone().unwrap_or_default()
}

fn validate(decls: &BTreeMap<String, CustomProviderDecl>) -> Result<()> {
    ensure!(
        decls.len() <= MAX_CUSTOM_PROVIDERS,
        "models.toml 中的通用供应商过多"
    );
    let mut lowered = BTreeSet::new();
    for (name, decl) in decls {
        // `model_id` 以小写名称为前缀，因此重名检查不区分大小写。
        let builtin = ["GLM", "Kimi", "Mimo", "DeepSeek", "MiniMax"];
        ensure!(
            valid_name(name)
                && !builtin.iter().any(|b| b.eq_ignore_ascii_case(name))
                && lowered.insert(name.to_ascii_lowercase()),
            "models.toml 中的通用供应商名称无效或与内置供应商重复"
        );
        ensure!(
            validate_base_url(&decl.base_url).is_ok_and(|url| !url.ends_with("/chat/completions")),
            "通用供应商 {name} 的 base_url 必须是不含 /chat/completions 的 HTTP(S) 基础地址"
        );
        ensure!(
            valid_env_name(&decl.api_key_env),
            "通用供应商 {name} 的 api_key_env 无效"
        );
        ensure!(
            decl.context_window_tokens > 0,
            "通用供应商 {name} 的 context_window_tokens 必须大于 0"
        );
        ensure!(
            !decl.models.is_empty()
                && decl.models.len() <= MAX_CUSTOM_MODELS
                && decl.models.iter().all(|m| valid_model_id(m))
                && decl.models.iter().collect::<BTreeSet<_>>().len() == decl.models.len(),
            "通用供应商 {name} 的模型列表为空、过多、重复或含无效 ID"
        );
        ensure!(
            decl.default_model
                .as_ref()
                .is_none_or(|model| decl.models.contains(model)),
            "通用供应商 {name} 的 default_model 必须在模型列表中"
        );
    }
    Ok(())
}

/// 校验并构造通用供应商，不改动进程内状态。名称经校验后驻留，随后
/// `backend_label()` 可返回 `&'static str`。
pub(crate) fn prepare_custom_providers(
    decls: BTreeMap<String, CustomProviderDecl>,
) -> Result<Vec<Arc<CustomProvider>>> {
    validate(&decls)?;
    decls
        .into_iter()
        .map(|(name, decl)| {
            let name = intern(&name);
            let default_model = decl
                .default_model
                .clone()
                .unwrap_or_else(|| decl.models[0].clone());
            Ok(Arc::new(CustomProvider {
                name,
                spec: Arc::new(ProviderSpec {
                    id: name,
                    aliases: &[],
                    key_env: intern(&decl.api_key_env),
                    base_url_env: "",
                    model_env: None,
                    effort_env: None,
                    context_window_env: &[],
                    builtin_context_window_tokens: Some(decl.context_window_tokens),
                    default_base_url: validate_base_url(&decl.base_url)?,
                    protocol: WireProtocol::OpenAiChatCompletions,
                    reasoning_replay: ReasoningReplay::Originating,
                    refresh_source: RefreshSource::None,
                    default_thinking: decl.thinking.unwrap_or(ThinkingMode::Server),
                    fixed_thinking_is_server: false,
                    presets: decl.models.clone().into(),
                    fallback_model: Some(default_model),
                    resolve_base_url: declared_base_url,
                    default_model: declared_default_model,
                    session_presets: declared_presets,
                    prepare_session_model: keep_model,
                    normalize_model: identity,
                    context_window_tokens: fixed_context_window,
                    supports_images: never,
                    unknown_model_thinking: no_unknown_thinking,
                    extra_models: no_extra_models,
                    generation_params: openai_compatible_params,
                    extra_headers: no_extra_headers,
                }),
            }))
        })
        .collect()
}

/// 整体替换进程内的通用供应商列表。
pub(crate) fn install_custom_providers(custom: Vec<Arc<CustomProvider>>) {
    *CUSTOM.write().unwrap_or_else(|e| e.into_inner()) = custom;
}
