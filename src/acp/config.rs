//! 配置由客户端选择，模型密钥和服务地址只从 GoldBot 本机配置读取。

use std::collections::HashSet;

use agent_client_protocol::{
    Result,
    v1::schema::{
        InitialSessionConfigOption, SessionConfigOption, SessionConfigOptionCategory as Category,
        SessionConfigSelectOption as Choice, SessionMode, SessionModeState,
    },
};

use goldbot_core::{
    session::settings::{available_models, configured, model_id},
    types::{AssistMode, SessionSettings},
};

use super::invalid;

pub(super) trait SessionSettingsExt {
    fn modes(&self) -> SessionModeState;
    fn options(&self) -> Vec<SessionConfigOption>;
    fn apply_initial(&mut self, initial: &[InitialSessionConfigOption]) -> Result<()>;
}

impl SessionSettingsExt for SessionSettings {
    fn modes(&self) -> SessionModeState {
        SessionModeState::new(
            self.mode.id(),
            vec![
                SessionMode::new(AssistMode::Yolo.id(), "Yolo")
                    .description("自动批准常规工具，自定义项目验证仍需确认"),
                SessionMode::new(AssistMode::Off.id(), "Agent")
                    .description("修改文件和执行命令前请求确认"),
                SessionMode::new(AssistMode::Plan.id(), "Plan").description("只读分析并制定计划"),
            ],
        )
    }

    fn options(&self) -> Vec<SessionConfigOption> {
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
            SessionConfigOption::select("mode", "工作模式", self.mode.id(), modes)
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
                        "off" => "关闭思考",
                        "on" => "深度思考",
                        "low" => "低",
                        "medium" => "中",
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

    fn apply_initial(&mut self, initial: &[InitialSessionConfigOption]) -> Result<()> {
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
