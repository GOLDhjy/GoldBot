//! 模型调用的结构化错误。HTTP 状态、响应体措辞与传输层异常在边界一次分类，
//! 重试与纠错只看枚举，不再反解析错误文案。
//!
//! 响应体只保留有界摘录并脱敏：去掉本次请求的密钥、Bearer 令牌与常见密钥字段。

use std::{fmt, time::Duration};

use serde_json::Value;

/// 响应体摘录上限。超过部分截断，避免把整页 HTML 或长 JSON 塞进错误链。
const MAX_DETAIL_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// 建立连接失败（DNS、拒绝、TLS）。
    Connect,
    Timeout,
    /// 连接被重置或中途关闭。
    Reset,
    /// 读取响应体或流分片失败。
    Body,
    Other,
}

impl TransportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "连接失败",
            Self::Timeout => "请求超时",
            Self::Reset => "连接中断",
            Self::Body => "读取响应失败",
            Self::Other => "网络错误",
        }
    }
}

/// 模型或请求失败的处理级别：区分需要用户介入修复的错误与可稍后重试的瞬时故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureSeverity {
    ActionRequired,
    Transient,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmError {
    /// 当前后端所需的密钥未配置或仍是占位符。
    MissingCredential { provider: String, env_var: String },
    /// 服务端明确拒绝凭据：401，或 403 且响应体是鉴权失败措辞。
    InvalidCredential { provider: String, detail: String },
    /// 服务端不认识请求中的模型。
    UnknownModel {
        provider: String,
        model: String,
        detail: String,
    },
    RateLimited {
        retry_after: Option<Duration>,
        request_id: Option<String>,
        detail: String,
    },
    /// 402 或明确的额度措辞。重试无济于事。
    QuotaExhausted { detail: String },
    /// 413 或"上下文超长"措辞。需要压缩或换模型。
    ContextWindowExceeded { detail: String },
    /// 发送或读取时的网络异常。`message` 来自 reqwest 的文案，已去掉 URL 中的凭据。
    Transport {
        kind: TransportKind,
        message: String,
    },
    /// 回复中没有可用内容。`reason` 来自解析器的固定措辞，供纠错重试说明原因。
    EmptyResponse { reason: &'static str },
    /// 其余 HTTP 错误。`detail` 已脱敏且有界。
    Http {
        status: u16,
        detail: String,
        request_id: Option<String>,
    },
    /// 读取流分片失败。首块前可直接重试，否则交给纠错重试降级为非流式。
    StreamRead { message: String },
    /// 模型回复不完整，不能把已显示的片段交给工具执行器。
    Incomplete(&'static str),
}

impl LlmError {
    /// 仅连接、传输和读取失败属于网络中断。协议或工具参数错误不在此列。
    pub fn is_network_error(&self) -> bool {
        matches!(self, Self::Transport { .. } | Self::StreamRead { .. })
    }

    /// 传输层重试的依据：限流、瞬时服务端故障与连接类错误可在尚未流出内容时重试。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Transport { .. } | Self::StreamRead { .. } => true,
            Self::Http { status, .. } => {
                (500..600).contains(status) || *status == 408 || *status == 403
            }
            Self::Incomplete(_)
            | Self::EmptyResponse { .. }
            | Self::MissingCredential { .. }
            | Self::InvalidCredential { .. }
            | Self::UnknownModel { .. }
            | Self::QuotaExhausted { .. }
            | Self::ContextWindowExceeded { .. } => false,
        }
    }

    /// 限流时服务端建议的等待时长。
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// 服务端返回的请求追踪 ID（如有），便于定位网关或上游故障。
    pub fn request_id(&self) -> Option<&str> {
        match self {
            Self::RateLimited { request_id, .. } | Self::Http { request_id, .. } => {
                request_id.as_deref().filter(|id| !id.is_empty())
            }
            _ => None,
        }
    }

    /// 仅返回解析器标注的固定原因，供纠错重试向模型说明；不暴露底层网络错误。
    pub fn incomplete_reason(&self) -> Option<&'static str> {
        match self {
            Self::Incomplete(reason) | Self::EmptyResponse { reason } => Some(reason),
            Self::StreamRead { .. } => Some("读取流数据失败"),
            _ => None,
        }
    }

    /// 是否为服务端明确指出凭据无效。宿主可据此提示用户更新密钥。
    pub fn is_credential_error(&self) -> bool {
        matches!(
            self,
            Self::MissingCredential { .. } | Self::InvalidCredential { .. }
        )
    }

    /// 权威错误分级：区分需用户介入（配置/额度/上下文/模型/非瞬时 HTTP）与可重试瞬时故障。
    pub fn severity(&self) -> FailureSeverity {
        match self {
            Self::MissingCredential { .. }
            | Self::InvalidCredential { .. }
            | Self::QuotaExhausted { .. }
            | Self::ContextWindowExceeded { .. }
            | Self::UnknownModel { .. } => FailureSeverity::ActionRequired,
            Self::RateLimited { .. }
            | Self::Transport { .. }
            | Self::StreamRead { .. }
            | Self::EmptyResponse { .. }
            | Self::Incomplete(_) => FailureSeverity::Transient,
            Self::Http { .. } if self.is_retryable() => FailureSeverity::Transient,
            Self::Http { .. } => FailureSeverity::ActionRequired,
        }
    }

    /// 是否需要用户介入处理，而非等待后重试即可恢复。
    pub fn is_action_required(&self) -> bool {
        self.severity() == FailureSeverity::ActionRequired
    }

    /// 面向各端一致展示的用户友好中文诊断文案（已脱敏，不含 `retry_after`/`request_id` 元数据）。
    pub fn user_message(&self) -> String {
        let detail_suffix = |detail: &str| {
            if detail.is_empty() {
                String::new()
            } else {
                format!("：{detail}")
            }
        };
        match self {
            Self::MissingCredential { provider, env_var } => {
                format!("需要配置凭据：{provider} 的 {env_var} 未配置或仍是占位符")
            }
            Self::InvalidCredential { provider, detail } => {
                format!(
                    "鉴权失败：{provider} 拒绝了当前密钥，请检查或更新凭据{}",
                    detail_suffix(detail)
                )
            }
            Self::QuotaExhausted { detail } => {
                format!(
                    "账户额度已耗尽，重试无法恢复，请检查余额或配额{}",
                    detail_suffix(detail)
                )
            }
            Self::ContextWindowExceeded { detail } => {
                format!(
                    "上下文超出模型窗口上限，请压缩上下文、新建会话或更换模型{}",
                    detail_suffix(detail)
                )
            }
            Self::UnknownModel {
                provider,
                model,
                detail,
            } => {
                format!(
                    "模型不可用：{provider} 服务端不认识模型 {model}，请切换或核对模型 ID{}",
                    detail_suffix(detail)
                )
            }
            Self::RateLimited { detail, .. } => {
                format!("请求被限流，可稍后重试{}", detail_suffix(detail))
            }
            Self::Transport { kind, message } => {
                format!("{}（{message}），可稍后重试", kind.as_str())
            }
            Self::Http { status, detail, .. } if self.is_retryable() => {
                format!(
                    "服务端瞬时异常（HTTP {status}），可稍后重试{}",
                    detail_suffix(detail)
                )
            }
            Self::Http { status, detail, .. } => {
                format!("服务端拒绝请求（HTTP {status}）{}", detail_suffix(detail))
            }
            Self::StreamRead { message } => {
                format!("流式响应中断（{message}），可稍后重试")
            }
            Self::EmptyResponse { reason } | Self::Incomplete(reason) => {
                format!("模型回复不完整（{reason}），可稍后重试")
            }
        }
    }

    /// 结构化诊断元数据摘要（`retry_after` 与 `request_id`），供单行或副行展示复用。
    pub fn metadata_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(duration) = self.retry_after() {
            let secs = duration.as_secs();
            if secs == 0 {
                parts.push("服务端建议可立即重试".to_owned());
            } else {
                parts.push(format!("建议 {secs} 秒后重试"));
            }
        }
        if let Some(id) = self.request_id() {
            parts.push(format!("request_id: {id}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// 供终端、ACP 等单行错误入口直接展示的完整用户诊断文案。
    pub fn diagnostic(&self) -> String {
        match self.metadata_summary() {
            Some(meta) => format!("{}（{meta}）", self.user_message()),
            None => self.user_message(),
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredential { provider, env_var } => {
                write!(f, "{provider} 的 {env_var} 未配置或仍是占位符")
            }
            Self::InvalidCredential { provider, detail } => {
                write!(f, "{provider} 拒绝了当前密钥")?;
                write_detail(f, detail)
            }
            Self::UnknownModel { model, detail, .. } => {
                write!(f, "服务端不认识模型 {model}")?;
                write_detail(f, detail)
            }
            Self::RateLimited {
                retry_after,
                request_id,
                detail,
            } => {
                f.write_str("请求被限流")?;
                if let Some(duration) = retry_after {
                    write!(f, "，服务端建议 {} 秒后重试", duration.as_secs())?;
                }
                write_request_id(f, request_id)?;
                write_detail(f, detail)
            }
            Self::QuotaExhausted { detail } => {
                f.write_str("账户额度已耗尽")?;
                write_detail(f, detail)
            }
            Self::ContextWindowExceeded { detail } => {
                f.write_str("请求超出模型上下文窗口，请压缩或新建会话")?;
                write_detail(f, detail)
            }
            Self::Transport { kind, message } => write!(f, "{}（{message}）", kind.as_str()),
            Self::EmptyResponse { reason } => write!(f, "模型回复不完整：{reason}"),
            Self::Http {
                status,
                detail,
                request_id,
            } => {
                write!(f, "API error {status}")?;
                write_request_id(f, request_id)?;
                write_detail(f, detail)
            }
            Self::StreamRead { message } => {
                write!(f, "模型回复不完整：读取流数据失败（{message}）")
            }
            Self::Incomplete(reason) => write!(f, "模型回复不完整：{reason}"),
        }
    }
}

fn write_detail(f: &mut fmt::Formatter<'_>, detail: &str) -> fmt::Result {
    if detail.is_empty() {
        Ok(())
    } else {
        write!(f, "：{detail}")
    }
}

fn write_request_id(f: &mut fmt::Formatter<'_>, request_id: &Option<String>) -> fmt::Result {
    match request_id {
        Some(id) if !id.is_empty() => write!(f, "（request id: {id}）"),
        _ => Ok(()),
    }
}

impl std::error::Error for LlmError {}

// ── 响应体脱敏与分类 ─────────────────────────────────────────────────────────

/// 去掉本次请求的密钥、Bearer 令牌、常见密钥字段的值，并截断到有界长度。
pub(super) fn redact_detail(body: &str, secret: Option<&str>) -> String {
    let mut text = String::with_capacity(body.len().min(MAX_DETAIL_BYTES * 2));
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        text.push_str(&body.replace(secret, "[redacted]"));
    } else {
        text.push_str(body);
    }
    // 压缩空白，让摘录在有限长度内保留更多信息。
    let mut compact = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !compact.is_empty();
        } else {
            if pending_space {
                compact.push(' ');
            }
            compact.push(ch);
            pending_space = false;
        }
    }
    let mut out = compact;
    for pattern in [
        r"(?i)bearer\s+[A-Za-z0-9._\-]+",
        r"\bsk-[A-Za-z0-9_\-]{6,}",
        r#"(?i)("(?:api[_-]?key|token|authorization|secret|password)"\s*:\s*")[^"]*(")"#,
    ] {
        let Ok(regex) = regex::Regex::new(pattern) else {
            continue;
        };
        let replacement = if pattern.contains("api[_-]?key") {
            "$1[redacted]$2"
        } else {
            "[redacted]"
        };
        out = regex.replace_all(&out, replacement).into_owned();
    }
    truncate_detail(&out)
}

fn truncate_detail(text: &str) -> String {
    if text.len() <= MAX_DETAIL_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_DETAIL_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// 解析 `Retry-After`：秒数或 HTTP 日期（RFC 2822 / RFC 3339）。无效值视为未提供。
pub(crate) fn parse_retry_after(
    value: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    let value = value.trim();
    let wait = if value.bytes().all(|b| b.is_ascii_digit()) {
        Duration::from_secs(value.parse().ok()?)
    } else {
        let until = chrono::DateTime::parse_from_rfc2822(value)
            .map(chrono::DateTime::<chrono::Utc>::from)
            .or_else(|_| chrono::DateTime::parse_from_rfc3339(value).map(Into::into))
            .ok()?;
        (until - now).to_std().unwrap_or_default()
    };
    // 只有自动退避受本地上限约束，交互端需要服务端给出的完整等候时间。
    Some(wait)
}

fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    ["x-request-id", "request-id", "x-ms-request-id", "trace-id"]
        .iter()
        .filter_map(|name| headers.get(*name))
        .filter_map(|value| value.to_str().ok())
        .map(str::trim)
        // 空值或异常长的值跳过，继续看下一个头。
        .find(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()
        .and_then(|value| parse_retry_after(value, chrono::Utc::now()))
}

/// 从 JSON 错误体中提取 `error.message` 或 `message`，没有时退回原文。
fn message_of(body: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    let message = value["error"]["message"]
        .as_str()
        .or_else(|| value["message"].as_str())
        .or_else(|| value["error"].as_str())
        .or_else(|| value["msg"].as_str());
    // 额外带上错误码，便于区分 insufficient_quota 等明确信号。
    let code = value["error"]["code"]
        .as_str()
        .or_else(|| value["code"].as_str());
    match (message, code) {
        (Some(message), Some(code)) if !code.is_empty() && !message.contains(code) => {
            format!("{message}（{code}）")
        }
        (Some(message), _) => message.to_owned(),
        (None, _) => body.to_owned(),
    }
}

/// 只收录明确指向凭据的措辞。`Forbidden`、`Unauthorized` 这类 HTTP reason phrase
/// 本身不足以判定鉴权失败，WAF 拦截页同样会返回它们。
fn credential_rejected(text: &str) -> bool {
    [
        "invalid api key",
        "incorrect api key",
        "invalid api-key",
        "api key is invalid",
        "api key not",
        "api key expired",
        "api key does not exist",
        "api key",
        "invalid token",
        "token has expired",
        "token is invalid",
        "authentication failed",
        "authentication_error",
        "permission denied",
        "access denied",
        "no permission",
        "密钥",
        "鉴权",
        "认证失败",
        "无权限",
        "令牌",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn quota_exhausted(text: &str) -> bool {
    text.contains("insufficient_quota")
        || text.contains("insufficient quota")
        || text.contains("quota")
        || text.contains("exceeded your credit")
        || text.contains("billing")
        || text.contains("余额不足")
        || text.contains("额度")
}

fn context_exceeded(text: &str) -> bool {
    [
        "context length exceeded",
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "prompt is too long",
        "too many tokens",
        "max_tokens",
        "input length",
        "request too large",
        "上下文长度",
        "超出上下文",
        "过长",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

fn model_unknown(text: &str) -> bool {
    [
        "model not found",
        "model_not_found",
        "does not exist",
        "unknown model",
        "no such model",
        "invalid model",
        "模型不存在",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// 按 HTTP 状态与响应体措辞分类。429 一律视为限流以保留多账号中转站的换号重试，
/// 但带 `insufficient_quota` 错误码的除外；403 默认沿用瞬时拦截的可重试语义，
/// 只有响应体明确是鉴权失败措辞时才归为凭据被拒。
pub(super) fn classify(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &str,
    secret: Option<&str>,
    provider: &str,
    model: &str,
) -> LlmError {
    let code = status.as_u16();
    let detail = redact_detail(&message_of(body), secret);
    let lower = body.to_ascii_lowercase();
    let request_id = request_id(headers).filter(|id| {
        !secret.is_some_and(|key| !key.is_empty() && id.contains(key))
            && !id.to_ascii_lowercase().starts_with("bearer ")
    });
    if code == 401 || (code == 403 && credential_rejected(&lower)) {
        return LlmError::InvalidCredential {
            provider: provider.to_owned(),
            detail,
        };
    }
    if code == 429 {
        if lower.contains("insufficient_quota") {
            return LlmError::QuotaExhausted { detail };
        }
        return LlmError::RateLimited {
            retry_after: retry_after(headers),
            request_id,
            detail,
        };
    }
    if code == 402 || (!(400..500).contains(&code) && quota_exhausted(&lower)) {
        return LlmError::QuotaExhausted { detail };
    }
    if code == 413 || ((400..500).contains(&code) && context_exceeded(&lower)) {
        return LlmError::ContextWindowExceeded { detail };
    }
    if (400..500).contains(&code) && model_unknown(&lower) {
        return LlmError::UnknownModel {
            provider: provider.to_owned(),
            model: model.to_owned(),
            detail,
        };
    }
    LlmError::Http {
        status: code,
        detail,
        request_id,
    }
}

/// 去掉 reqwest 文案中 URL 可能携带的凭据。地址本身不含密钥，保留便于排查。
fn redact_url_credentials(message: &str) -> String {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"://[^/@\s:]+:[^/@\s]+@").unwrap())
        .replace_all(message, "://[redacted]@")
        .into_owned()
}

/// 把 reqwest 的发送异常归为传输错误。
pub(super) fn transport(error: reqwest::Error) -> LlmError {
    let kind = if error.is_timeout() {
        TransportKind::Timeout
    } else if error.is_connect() {
        TransportKind::Connect
    } else if error.is_body() {
        TransportKind::Body
    } else {
        TransportKind::Other
    };
    LlmError::Transport {
        kind,
        message: redact_url_credentials(&error.to_string()),
    }
}

/// 把 reqwest 的流分片读取异常归为可重试的流读取失败。
pub(super) fn stream_read(error: reqwest::Error) -> LlmError {
    LlmError::StreamRead {
        message: redact_url_credentials(&error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn classify_status(status: u16, body: &str) -> LlmError {
        classify(
            reqwest::StatusCode::from_u16(status).unwrap(),
            &reqwest::header::HeaderMap::new(),
            body,
            None,
            "GLM",
            "glm-5.4",
        )
    }

    #[test]
    fn quota_is_not_retried_but_rate_limits_are() {
        let quota = classify_status(
            402,
            r#"{"error":{"message":"Insufficient balance","code":"insufficient_balance"}}"#,
        );
        assert!(matches!(quota, LlmError::QuotaExhausted { .. }));
        assert!(!quota.is_retryable());
        assert!(quota.to_string().contains("额度"));
        assert!(quota.to_string().contains("Insufficient balance"));

        let quota_code = classify_status(
            429,
            r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#,
        );
        assert!(matches!(quota_code, LlmError::QuotaExhausted { .. }));
        assert!(
            !quota_code.is_retryable(),
            "OpenAI 明确的额度错误码不应重试"
        );

        // 多账号中转站的 429 往往只是当前上游账号额度用完，重试会路由到其他账号。
        let limited = classify_status(
            429,
            r#"{"error":{"message":"quota exceeded for this account","type":"rate_limit"}}"#,
        );
        assert!(matches!(limited, LlmError::RateLimited { .. }));
        assert!(limited.is_retryable());

        let generic = classify_status(500, r#"{"error":{"message":"Insufficient quota"}}"#);
        assert!(
            matches!(generic, LlmError::QuotaExhausted { .. }),
            "5xx 不按额度措辞分类"
        );
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = chrono::Utc::now();
        assert_eq!(parse_retry_after("30", now), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after(" 7 ", now), Some(Duration::from_secs(7)));
        // 保留完整等待信息，只有自动退避使用上限。
        assert_eq!(
            parse_retry_after("3600", now),
            Some(Duration::from_secs(3600))
        );
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
        assert_eq!(parse_retry_after("+5", now), None);
        let date = (now + chrono::Duration::seconds(45))
            .to_rfc2822()
            .replace("+0000", "GMT");
        let parsed = parse_retry_after(&date, now).unwrap();
        assert!(parsed >= Duration::from_secs(40) && parsed <= Duration::from_secs(45));
        // 过去的日期视为立即可重试，而不是负等待。
        let past = (now - chrono::Duration::seconds(3600)).to_rfc2822();
        assert_eq!(parse_retry_after(&past, now), Some(Duration::ZERO));
    }

    #[test]
    fn rate_limit_carries_retry_after_and_request_id() {
        let map = headers(&[
            ("retry-after", "12"),
            ("x-request-id", "req-123"),
            ("content-type", "application/json"),
        ]);
        let error = classify(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &map,
            r#"{"error":{"message":"slow down"}}"#,
            None,
            "Kimi",
            "kimi-k2.5",
        );
        assert_eq!(error.retry_after(), Some(Duration::from_secs(12)));
        let echoed = classify(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &headers(&[("x-request-id", "prefix-test-secret")]),
            "",
            Some("test-secret"),
            "Kimi",
            "kimi-k2.5",
        );
        assert_eq!(echoed.request_id(), None);
        let text = error.to_string();
        assert!(
            text.contains("req-123") && text.contains("slow down") && text.contains("12"),
            "{text}"
        );
        // 同时存在多个请求 ID 头时取第一个非空的。
        let map = headers(&[("request-id", ""), ("x-ms-request-id", "ms-1")]);
        let error = classify(
            reqwest::StatusCode::BAD_GATEWAY,
            &map,
            "upstream down",
            None,
            "GLM",
            "glm-5.4",
        );
        assert!(
            matches!(error, LlmError::Http { status: 502, request_id: Some(ref id), .. } if id == "ms-1")
        );
        assert!(error.is_retryable());
    }

    #[test]
    fn context_overflow_is_detected_from_status_or_wording() {
        for (status, body) in [
            (413, "Payload Too Large"),
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens"}}"#,
            ),
            (
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"prompt too long"}}"#,
            ),
            (400, "请求的上下文长度超出限制"),
        ] {
            let error = classify_status(status, body);
            assert!(
                matches!(error, LlmError::ContextWindowExceeded { .. }),
                "{status} {body}"
            );
            assert!(!error.is_retryable());
        }
    }

    #[test]
    fn transient_forbidden_stays_retryable_but_credential_rejection_does_not() {
        // 国内厂商 WAF 的瞬时 403：响应体是通用拦截页或为空，沿用现有可重试语义。
        for body in [
            "",
            "Forbidden",
            "<html>403 Forbidden</html>",
            r#"{"error":{"message":"Request blocked by WAF"}}"#,
        ] {
            let error = classify_status(403, body);
            assert!(
                matches!(error, LlmError::Http { status: 403, .. }),
                "{body}"
            );
            assert!(error.is_retryable(), "{body}");
        }
        // 响应体明确是鉴权失败时不再盲目重试。
        for body in [
            r#"{"error":{"message":"Invalid API key provided"}}"#,
            r#"{"error":{"code":"authentication_error","message":"Incorrect API key"}}"#,
            "Permission denied: api key expired",
            "密钥无效",
        ] {
            let error = classify_status(403, body);
            assert!(
                matches!(error, LlmError::InvalidCredential { .. }),
                "{body}"
            );
            assert!(!error.is_retryable(), "{body}");
            assert!(error.is_credential_error());
        }
        let unauthorized = classify_status(401, r#"{"error":{"message":"invalid api key"}}"#);
        assert!(matches!(unauthorized, LlmError::InvalidCredential { .. }));
        assert!(!unauthorized.is_retryable());
    }

    #[test]
    fn other_statuses_follow_the_existing_retry_policy() {
        for status in [500, 502, 503, 504, 408] {
            let error = classify_status(status, "boom");
            assert!(matches!(error, LlmError::Http { status: s, .. } if s == status));
            assert!(error.is_retryable(), "{status}");
        }
        for status in [400, 404, 422] {
            assert!(!classify_status(status, "boom").is_retryable(), "{status}");
        }
        let unknown = classify_status(
            404,
            r#"{"error":{"message":"The model 'x' does not exist","code":"model_not_found"}}"#,
        );
        assert!(matches!(unknown, LlmError::UnknownModel { ref model, .. } if model == "glm-5.4"));
        assert!(!unknown.is_retryable());
        assert!(unknown.to_string().contains("glm-5.4"));
    }

    #[test]
    fn detail_is_bounded_and_redacted() {
        let secret = "sk-live-ABCDEFGHIJ1234567890";
        let long = "x".repeat(10_000);
        let error = classify_status(500, &long);
        let LlmError::Http { detail, .. } = error else {
            panic!()
        };
        assert!(detail.len() <= MAX_DETAIL_BYTES + '…'.len_utf8());
        assert!(detail.ends_with('…'));

        let body = format!(
            r#"{{"error":{{"message":"key {secret} rejected for Bearer abc.def-ghi and api_key":"{secret}"}},"token":"{secret}","other":"sk-abcdefghijklmnop"}}"#
        );
        let error = classify(
            reqwest::StatusCode::BAD_REQUEST,
            &reqwest::header::HeaderMap::new(),
            &body,
            Some(secret),
            "GLM",
            "glm-5.4",
        );
        let text = error.to_string();
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains("abc.def-ghi"), "{text}");
        assert!(!text.contains("sk-abcdefghijklmnop"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        // 即使没有拿到本次密钥，常见的 Bearer 与 sk- 前缀也会被去掉。
        let error = classify_status(401, "Authorization: Bearer sk-secret-value-123 rejected");
        assert!(!error.to_string().contains("sk-secret-value-123"));
        assert!(error.to_string().contains("redacted"));
        // 多字节字符在截断边界不会被切开。
        let error = classify_status(500, &"错".repeat(2000));
        let LlmError::Http { detail, .. } = error else {
            panic!()
        };
        assert!(detail.len() <= MAX_DETAIL_BYTES + '…'.len_utf8());
        assert!(detail.chars().all(|c| c == '错' || c == '…'));
    }

    #[test]
    fn transport_messages_keep_the_url_but_drop_credentials() {
        assert_eq!(
            redact_url_credentials(
                "error sending request for url (https://user:pw@example.invalid/v1)"
            ),
            "error sending request for url (https://[redacted]@example.invalid/v1)"
        );
        assert_eq!(
            redact_url_credentials("error sending request for url (https://example.invalid/v1)"),
            "error sending request for url (https://example.invalid/v1)"
        );
        let error = LlmError::Transport {
            kind: TransportKind::Timeout,
            message: "operation timed out".into(),
        };
        assert!(error.is_retryable());
        assert_eq!(error.to_string(), "请求超时（operation timed out）");
        assert_eq!(error.incomplete_reason(), None);
    }

    #[test]
    fn incomplete_reasons_come_only_from_parser_constants() {
        assert_eq!(
            LlmError::Incomplete("流在收到结束标记前中断").incomplete_reason(),
            Some("流在收到结束标记前中断")
        );
        assert_eq!(
            LlmError::EmptyResponse {
                reason: "缺少正文或工具调用"
            }
            .incomplete_reason(),
            Some("缺少正文或工具调用")
        );
        assert_eq!(
            LlmError::StreamRead {
                message: "connection reset".into()
            }
            .incomplete_reason(),
            Some("读取流数据失败")
        );
        assert_eq!(
            LlmError::Http {
                status: 500,
                detail: String::new(),
                request_id: None
            }
            .incomplete_reason(),
            None
        );
        assert!(
            !LlmError::Incomplete("流在收到结束标记前中断").is_retryable(),
            "其余不完整情形交给纠错重试"
        );
        assert!(
            LlmError::StreamRead {
                message: String::new()
            }
            .is_retryable()
        );
        let missing = LlmError::MissingCredential {
            provider: "GLM".into(),
            env_var: "BIGMODEL_API_KEY".into(),
        };
        assert!(missing.is_credential_error());
        assert_eq!(
            missing.to_string(),
            "GLM 的 BIGMODEL_API_KEY 未配置或仍是占位符"
        );
        assert_eq!(missing.incomplete_reason(), None);
    }

    #[test]
    fn severity_and_user_diagnostic_cover_all_variants() {
        let action_required = [
            LlmError::MissingCredential {
                provider: "GLM".into(),
                env_var: "BIGMODEL_API_KEY".into(),
            },
            LlmError::InvalidCredential {
                provider: "Kimi".into(),
                detail: "bad key".into(),
            },
            LlmError::QuotaExhausted {
                detail: "no credit".into(),
            },
            LlmError::ContextWindowExceeded {
                detail: "too long".into(),
            },
            LlmError::UnknownModel {
                provider: "GLM".into(),
                model: "glm-99".into(),
                detail: "not found".into(),
            },
            LlmError::Http {
                status: 400,
                detail: "bad request".into(),
                request_id: Some("req-400".into()),
            },
        ];
        for err in action_required {
            assert_eq!(err.severity(), FailureSeverity::ActionRequired);
            assert!(err.is_action_required());
            assert!(!err.user_message().is_empty());
        }

        let transient = [
            LlmError::RateLimited {
                retry_after: Some(Duration::from_secs(15)),
                request_id: Some("req-429".into()),
                detail: "slow down".into(),
            },
            LlmError::Transport {
                kind: TransportKind::Timeout,
                message: "timed out".into(),
            },
            LlmError::Http {
                status: 503,
                detail: "busy".into(),
                request_id: Some("req-503".into()),
            },
            LlmError::StreamRead {
                message: "reset".into(),
            },
            LlmError::EmptyResponse {
                reason: "无内容"
            },
            LlmError::Incomplete("中断"),
        ];
        for err in transient {
            assert_eq!(err.severity(), FailureSeverity::Transient);
            assert!(!err.is_action_required());
            assert!(!err.user_message().is_empty());
        }

        let limited = LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(20)),
            request_id: Some("req-abc".into()),
            detail: "too many requests".into(),
        };
        let diag = limited.diagnostic();
        assert!(diag.contains("请求被限流") && diag.contains("20 秒") && diag.contains("req-abc"));
    }
}
