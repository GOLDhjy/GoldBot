//! 配置由客户端选择，模型密钥和服务地址只从 GoldBot 本机配置读取。

use std::collections::HashSet;

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        InitialSessionConfigOption, SessionConfigOption, SessionConfigOptionCategory as Category,
        SessionConfigSelectOption as Choice, SessionMode, SessionModeState,
    },
};

use super::{history::History, invalid};
use crate::{
    agent::{credentials::normalize_api_key_value, provider::LlmBackend},
    types::{AssistMode, SessionSettings},
};

fn model_id(backend: &LlmBackend) -> String {
    format!(
        "{}/{}",
        backend.backend_label().to_ascii_lowercase(),
        backend.model_name()
    )
}

fn configured(backend: &LlmBackend) -> bool {
    let key = backend.required_key_name();
    std::env::var(key).is_ok_and(|value| normalize_api_key_value(key, &value).is_some())
}

fn available_models() -> Vec<LlmBackend> {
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
            && std::env::var("LLM_PROVIDER")
                .unwrap_or_default()
                .trim()
                .is_empty()
            && let Some(first) = available_models().into_iter().next()
        {
            backend = first;
        }
        Self {
            mode: AssistMode::Off,
            backend,
        }
    }

    pub(super) fn restore(history: &History) -> Result<Self> {
        let mut settings = Self::defaults();
        if history.mode == "plan" {
            settings.mode = AssistMode::Plan;
        }
        if let Some(saved) = &history.model {
            // 本机移除自定义模型后仍允许查看历史。发起请求前再校验，避免静默换用其他模型。
            let (provider, model) = saved
                .split_once('/')
                .ok_or_else(|| invalid("历史模型标识无效"))?;
            settings.backend = LlmBackend::session_models()
                .into_iter()
                .find(|b| b.backend_label().eq_ignore_ascii_case(provider))
                .ok_or_else(|| invalid("未知的历史模型供应商"))?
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

    pub fn check_ready(&self) -> Result<()> {
        if !configured(&self.backend) {
            return Err(Error::new(
                -32603,
                format!(
                    "请在 GoldBot 本机配置中设置 {} 并重启 Agent，或切换到已配置的模型",
                    self.backend.required_key_name()
                ),
            ));
        }
        let current = self.model_id();
        if !LlmBackend::session_models()
            .iter()
            .any(|m| model_id(m) == current)
        {
            return Err(invalid("历史模型已不在本机配置中，请先切换到可用模型"));
        }
        Ok(())
    }

    pub fn modes(&self) -> SessionModeState {
        SessionModeState::new(
            self.mode.display_name(),
            vec![
                SessionMode::new("agent", "Agent").description("修改文件和执行命令前请求确认"),
                SessionMode::new("plan", "Plan").description("只读分析并制定计划"),
            ],
        )
    }

    pub fn options(&self) -> Vec<SessionConfigOption> {
        let modes = self.modes();
        let modes = modes
            .available_modes
            .into_iter()
            .map(|m| Choice::new(m.id.0.to_string(), m.name).description(m.description))
            .collect::<Vec<_>>();
        let current = self.model_id();
        let mut models = available_models()
            .into_iter()
            .map(|m| {
                let name = format!("{} / {}", m.backend_label(), m.model_name());
                Choice::new(model_id(&m), name)
            })
            .collect::<Vec<_>>();
        if !models
            .iter()
            .any(|choice| choice.value.0.as_ref() == current)
        {
            let reason = if configured(&self.backend) {
                "本机已移除"
            } else {
                "未配置密钥"
            };
            models.push(Choice::new(
                current.clone(),
                format!("{current}（{reason}）"),
            ));
        }
        let mut options = vec![
            SessionConfigOption::select("mode", "工作模式", self.mode.display_name(), modes)
                .category(Category::Mode),
            SessionConfigOption::select("model", "模型", current, models).category(Category::Model),
        ];
        if let Some(current) = self.backend.thought_level() {
            let choices = self
                .backend
                .thought_levels()
                .iter()
                .map(|&value| {
                    let label = match value {
                        "off" => "关闭",
                        "on" => "开启",
                        "low" => "低",
                        "high" => "高",
                        "max" => "最高",
                        _ => value,
                    };
                    Choice::new(value, label)
                })
                .collect::<Vec<_>>();
            options.push(
                SessionConfigOption::select("thought_level", "思考等级", current, choices)
                    .category(Category::ThoughtLevel),
            );
        }
        options
    }

    pub fn set(&mut self, id: &str, value: &str) -> Result<()> {
        match id {
            "mode" => {
                self.mode = match value {
                    "agent" => AssistMode::Off,
                    "plan" => AssistMode::Plan,
                    _ => return Err(invalid("未知的会话模式")),
                }
            }
            "model" if value == self.model_id() => {}
            "model" => {
                let mut selected = available_models()
                    .into_iter()
                    .find(|b| model_id(b) == value)
                    .ok_or_else(|| invalid("请选择当前会话可用的模型"))?;
                // 同一会话切换模型时保留兼容的等级，否则采用新模型的本机默认值。
                if let Some(level) = self.backend.thought_level() {
                    selected.set_thought_level(level);
                }
                self.backend = selected;
            }
            "thought_level" => {
                if !self.backend.set_thought_level(value) {
                    return Err(invalid("当前模型不支持该思考等级"));
                }
            }
            _ => return Err(invalid("未知的会话配置项")),
        }
        Ok(())
    }

    pub fn apply_initial(&mut self, initial: &[InitialSessionConfigOption]) -> Result<()> {
        let mut seen = HashSet::new();
        for item in initial {
            if !seen.insert(&item.config_id) {
                return Err(invalid("同一会话配置项不能重复指定"));
            }
            // ACP 要求依次处理初始值，忽略未知或与当前模型不兼容的选项。
            if let Some(value) = item.value.as_value_id() {
                let _ = self.set(&item.config_id.0, &value.0);
            }
        }
        Ok(())
    }
}
