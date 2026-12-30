//! 各入口共用的模型目录、会话默认值与参数校验。

use super::{Result, SessionError, SessionInfo};
use crate::{
    agent::{
        credentials::resolve_key,
        provider::{LlmBackend, LlmError},
    },
    types::{AssistMode, LlmAction, SessionSettings},
};

pub fn model_id(backend: &LlmBackend) -> String {
    format!(
        "{}/{}",
        backend.backend_label().to_ascii_lowercase(),
        backend.model_name()
    )
}

pub fn configured(backend: &LlmBackend) -> bool {
    resolve_key(backend.required_key_name()).is_some()
}

pub fn available_models() -> Vec<LlmBackend> {
    LlmBackend::session_models()
        .into_iter()
        .filter(configured)
        .collect()
}

impl SessionSettings {
    pub fn defaults() -> Self {
        let mut backend = LlmBackend::from_env();
        backend.use_session_defaults();
        // 模板中的占位密钥不应盖过用户实际配置的其他后端。
        if !configured(&backend)
            && crate::agent::credentials::resolve_env("LLM_PROVIDER")
                .unwrap_or_default()
                .trim()
                .is_empty()
            && let Some(first) = available_models().into_iter().next()
        {
            backend = first;
        }
        Self {
            mode: AssistMode::default(),
            backend,
        }
    }

    pub(super) fn restore(history: &SessionInfo) -> Result<Self> {
        let mut settings = Self::defaults();
        // 新会话的默认授权不适用于历史会话，也不信任历史中的自动授权标记。
        settings.mode = if history.mode == "plan" {
            AssistMode::Plan
        } else {
            AssistMode::Off
        };
        if let Some(saved) = &history.model {
            // 本机移除自定义模型后仍允许查看历史。发起请求前再校验，避免静默换用其他模型。
            let (provider, model) = saved
                .split_once('/')
                .ok_or(SessionError::Invalid("历史模型标识无效"))?;
            settings.backend = LlmBackend::session_models()
                .into_iter()
                .find(|b| b.backend_label().eq_ignore_ascii_case(provider))
                .ok_or(SessionError::Invalid("未知的历史模型供应商"))?
                .with_model(model);
            if let Some(level) = &history.thought_level {
                settings.backend.set_thought_level(level);
            }
        }
        Ok(settings)
    }

    pub fn model_id(&self) -> String {
        model_id(&self.backend)
    }

    pub fn is_configured(&self) -> bool {
        configured(&self.backend)
    }

    pub fn check_ready(&self) -> Result<()> {
        self.check_model(|_| {})
    }

    /// 在产生原有会话错误的同一处提供模型诊断，避免宿主再次读取可能已经改变的配置。
    pub(super) fn check_model(&self, report: impl FnOnce(LlmError)) -> Result<()> {
        if !configured(&self.backend) {
            report(LlmError::MissingCredential {
                provider: self.backend.backend_label().into(),
                env_var: self.backend.required_key_name().into(),
            });
            return Err(SessionError::NotReady(format!(
                "请在 GoldBot 本机配置中设置 {} 并重启 Agent，或切换到已配置的模型",
                self.backend.required_key_name()
            )));
        }
        let current = self.model_id();
        if !LlmBackend::session_models()
            .iter()
            .any(|m| model_id(m) == current)
        {
            report(LlmError::UnknownModel {
                provider: self.backend.backend_label().into(),
                model: self.backend.model_name().into(),
                detail: String::new(),
            });
            return Err(SessionError::Invalid(
                "历史模型已不在本机配置中，请先切换到可用模型",
            ));
        }
        Ok(())
    }

    pub fn persisted_mode(&self) -> &'static str {
        if self.mode == AssistMode::Plan {
            "plan"
        } else {
            "agent"
        }
    }

    /// 所有入口执行模型动作前的共同限制。客户端可以进一步限制工具和请求授权。
    pub fn action_denial(&self, action: &LlmAction) -> Option<&'static str> {
        if let LlmAction::SetMode { mode } = action
            && *mode != self.mode
            && (self.mode == AssistMode::Plan || *mode == AssistMode::Yolo)
        {
            return Some("提高权限需要用户在客户端手动切换模式");
        }
        if self.mode != AssistMode::Plan {
            return None;
        }
        match action {
            LlmAction::Shell { .. }
            | LlmAction::WriteFile { .. }
            | LlmAction::UpdateFile { .. }
            | LlmAction::WebSearch { .. }
            | LlmAction::Memory { .. }
            | LlmAction::Mcp { .. }
            | LlmAction::CreateMcp { .. } => Some("计划模式仅允许工作区内的只读分析"),
            LlmAction::ReadFile { .. }
            | LlmAction::SearchFiles { .. }
            | LlmAction::GlobFiles { .. }
            | LlmAction::Skill { .. }
            | LlmAction::SubAgent { .. }
            | LlmAction::Agent(_)
            | LlmAction::SetMode { .. }
            | LlmAction::Plan { .. }
            | LlmAction::Question(_)
            | LlmAction::Todo { .. }
            | LlmAction::Final { .. } => None,
        }
    }

    pub fn select_model(&mut self, mut selected: LlmBackend) {
        // 切换模型时保留兼容的等级，否则采用新模型的本机默认值。
        if let Some(level) = self.backend.thought_level() {
            selected.set_thought_level(level);
        }
        self.backend = selected;
    }

    pub fn set(&mut self, id: &str, value: &str) -> Result<()> {
        match id {
            "mode" => {
                self.mode = match value {
                    "agent" => AssistMode::Off,
                    "yolo" => AssistMode::Yolo,
                    "plan" => AssistMode::Plan,
                    _ => return Err(SessionError::Invalid("未知的会话模式")),
                }
            }
            "model" if value == self.model_id() => {}
            "model" => {
                let selected = available_models()
                    .into_iter()
                    .find(|b| model_id(b) == value)
                    .ok_or(SessionError::Invalid("请选择当前会话可用的模型"))?;
                self.select_model(selected);
            }
            "thought_level" => {
                if !self.backend.set_thought_level(value) {
                    return Err(SessionError::Invalid("当前模型不支持该思考等级"));
                }
            }
            _ => return Err(SessionError::Invalid("未知的会话配置项")),
        }
        Ok(())
    }
}
