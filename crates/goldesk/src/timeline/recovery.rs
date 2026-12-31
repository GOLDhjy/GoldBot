//! 失败展示与活动时间线上的单条恢复动作建模。

use goldbot_core::LlmError;

pub use goldbot_core::FailureSeverity as FailureLevel;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryAction {
    Configure(String),
    SelectModel,
    Compact,
    Network(Option<goldbot_core::ModelRetry>),
}

/// 只有活动时间线保留一个恢复入口。行号用于虚拟列表，随机标识区分重开后的同名会话。
pub struct Recovery {
    pub id: uuid::Uuid,
    pub line: usize,
    pub action: RecoveryAction,
    pub input: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDisplay {
    pub level: FailureLevel,
    pub message: String,
    pub retry_after_secs: Option<u64>,
    pub request_id: Option<String>,
    retry_at: Option<String>,
}

impl FailureDisplay {
    pub fn from_event(message: String, llm_error: Option<LlmError>) -> Self {
        let Some(err) = llm_error else {
            return Self {
                level: FailureLevel::ActionRequired,
                message,
                retry_after_secs: None,
                request_id: None,
                retry_at: None,
            };
        };
        let wait = err.retry_after();
        let retry_at = wait
            .and_then(|d| chrono::TimeDelta::from_std(d).ok())
            .and_then(|d| chrono::Local::now().checked_add_signed(d))
            .map(|at| at.format("%m 月 %d 日 %H:%M:%S").to_string());
        // 服务端可能回显整个请求。恢复卡只引用本机登记的服务商名和可验证的元数据。
        let text = match &err {
            LlmError::MissingCredential { provider, .. } => {
                format!("{provider} 尚未配置 API Key。")
            }
            LlmError::InvalidCredential { provider, .. } => {
                format!("{provider} 拒绝了当前 API Key，请检查密钥。")
            }
            LlmError::UnknownModel { .. } => "当前模型不可用，请为此对话选择其他模型。".into(),
            LlmError::ContextWindowExceeded { .. } => {
                "对话超出模型的上下文上限。可将较早的消息压缩为摘要。".into()
            }
            LlmError::RateLimited { .. } if retry_at.is_some() => {
                "请求过于频繁，服务商暂时限制了访问。".into()
            }
            LlmError::RateLimited { .. } => "请求过于频繁，请稍后重试。".into(),
            LlmError::Transport { kind, .. } => format!("{}，未收到完整答复。", kind.as_str()),
            LlmError::StreamRead { .. } => "网络连接中断，未收到完整答复。".into(),
            _ => err.user_message(),
        };
        Self {
            level: err.severity(),
            message: if text.is_empty() { message } else { text },
            retry_after_secs: wait
                .map(|d| d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0))),
            request_id: err.request_id().map(str::to_owned),
            retry_at,
        }
    }

    /// 展示结构化诊断元数据（如 `retry_after` 与 `request_id`）。
    pub fn metadata_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let (Some(secs), Some(at)) = (self.retry_after_secs, &self.retry_at) {
            if secs == 0 {
                parts.push("服务端建议可立即重试".to_owned());
            } else {
                parts.push(format!("预计 {at} 可重试（服务端建议等待 {secs} 秒）"));
            }
        }
        if let Some(id) = &self.request_id {
            parts.push(format!("request_id: {id}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

pub(super) fn recovery_action_for(
    llm_error: Option<&LlmError>,
    retrying: bool,
) -> Option<RecoveryAction> {
    match llm_error {
        Some(
            LlmError::MissingCredential { provider, .. }
            | LlmError::InvalidCredential { provider, .. },
        ) => Some(RecoveryAction::Configure(provider.clone())),
        Some(LlmError::UnknownModel { .. } | LlmError::RateLimited { .. }) => {
            Some(RecoveryAction::SelectModel)
        }
        Some(LlmError::ContextWindowExceeded { .. }) => Some(RecoveryAction::Compact),
        Some(err) if err.is_network_error() => Some(RecoveryAction::Network(None)),
        // 例如纯文字重试被服务端再次返回的工具调用阻断，只提供手动取回。
        None if retrying => Some(RecoveryAction::Network(None)),
        _ => None,
    }
}
