//! 本地宿主使用的模型配置。只返回非敏感展示字段，密钥仅写入。
use anyhow::{Context, Result, ensure};

use super::{CoreEngine, ModelCatalog, events::NoticeKind};
use crate::{
    agent::{
        credentials,
        provider::{self, LlmBackend, Provider, valid_model_id},
    },
    types::SessionSettings,
};

#[derive(Debug, Clone)]
pub struct ProviderSettings {
    pub name: &'static str,
    pub model: String,
    pub models: Vec<String>,
    pub can_refresh: bool,
    pub base_url: String,
    pub configured: bool,
    pub is_default: bool,
    pub environment_override: bool,
    /// 内置供应商可在设置表单中修改；`models.toml` 声明的通用供应商只读，宿主据此跳过表单。
    pub editable: bool,
}

/// 内置供应商的模型与地址环境变量名。通用供应商由 `models.toml` 声明，没有环境变量表单。
fn variable_names(name: &str) -> Option<(&'static str, &'static str)> {
    let provider = Provider::from_label(name)?;
    let spec = provider.spec();
    Some((spec.model_env?, spec.base_url_env))
}

pub(crate) fn endpoint(value: &str) -> Result<String> {
    provider::validate_base_url(value)
}

/// 目录中出现的全部供应商，含 `models.toml` 声明的通用供应商；顺序与目录一致。
fn provider_list(catalog: &ModelCatalog) -> Vec<ProviderSettings> {
    let default = SessionSettings::defaults();
    let mut list: Vec<ProviderSettings> = vec![];
    for entry in &catalog.models {
        if let Some(current) = list.iter_mut().find(|v| v.name == entry.provider) {
            current.models.push(entry.model.clone());
            continue;
        }
        let Some(backend) = LlmBackend::from_label(entry.provider, &entry.model) else {
            continue;
        };
        let mut overrides = vec![entry.required_key_name, "LLM_PROVIDER"];
        if let Some((model, url)) = variable_names(entry.provider) {
            overrides.extend([model, url]);
        }
        list.push(ProviderSettings {
            name: entry.provider,
            model: entry.model.clone(),
            models: vec![entry.model.clone()],
            can_refresh: provider::can_refresh_models(entry.provider),
            base_url: endpoint(&backend.display_info().1).unwrap_or_default(),
            configured: entry.configured,
            is_default: entry.provider == default.backend.backend_label(),
            environment_override: overrides.iter().any(|key| std::env::var_os(key).is_some()),
            editable: !backend.provider().is_custom(),
        });
    }
    list
}

impl CoreEngine {
    pub fn provider_settings(&self) -> Vec<ProviderSettings> {
        provider_list(&self.catalog())
    }

    /// 非 Tokio 宿主也可等待刷新。宿主取消等待时随 JoinSet 一起取消网络请求。
    /// 失败时内置目录与上一次缓存均保留，错误可经 [`refresh_failure_notice`] 结构化分流。
    pub async fn refresh_models(&self, provider: &str) -> Result<usize> {
        let mut tasks = tokio::task::JoinSet::new();
        let client = self.inner.http.clone();
        let data_dir = self.data_dir().to_owned();
        let provider = provider.to_owned();
        tasks.spawn_on(
            async move { provider::refresh_models(&provider, &client, &data_dir).await },
            &self.inner.runtime,
        );
        tasks
            .join_next()
            .await
            .context("未启动模型刷新任务")?
            .map_err(|_| anyhow::anyhow!("模型刷新任务中止"))?
    }

    /// 保存本机默认模型。已有会话的模型仍需宿主明确选择。
    pub fn save_provider(
        &self,
        name: &str,
        model: &str,
        base_url: &str,
        key: Option<&str>,
    ) -> Result<String> {
        let provider = self
            .provider_settings()
            .into_iter()
            .find(|v| v.name == name)
            .context("未知模型供应商")?;
        ensure!(
            provider.editable,
            "此供应商由 models.toml 声明，请直接编辑该文件"
        );
        let (model_var, url_var) = variable_names(name).context("未知模型供应商")?;
        let model = model.trim();
        ensure!(valid_model_id(model), "请填写有效的模型 ID");
        let remote = endpoint(base_url)?;
        ensure!(
            !remote.ends_with("/chat/completions"),
            "请填写基础地址，去掉 /chat/completions"
        );
        let label = name.to_ascii_lowercase();
        let mut fields = vec![("LLM_PROVIDER", label.as_str()), (model_var, model)];
        // 保留未覆盖的默认地址，例如 Kimi 允许按密钥自动选择端点。
        if remote != provider.base_url || credentials::resolve_env(url_var).is_some() {
            fields.push((url_var, &remote));
        }
        let backend = LlmBackend::from_label(name, model).context("未知模型供应商")?;
        let key_name = backend.required_key_name();
        let new_key;
        if let Some(value) = key {
            new_key = credentials::normalize_api_key_value(key_name, value)
                .context("请输入有效的 API Key")?;
            ensure!(
                new_key.len() <= 8192 && !new_key.chars().any(char::is_whitespace),
                "API Key 格式无效"
            );
            fields.push((key_name, &new_key));
        } else {
            ensure!(provider.configured, "请先配置此供应商的 API Key");
        }
        credentials::persist_fields(self.data_dir(), &fields)?;
        self.refresh_credentials();
        Ok(SessionSettings::defaults().model_id())
    }
}

/// 刷新失败的原因已由核心类型化。宿主按 `NoticeKind` 分流即可，内置目录仍可用，
/// 不需要匹配错误文案。文案带完整错误链，最外层上下文与 HTTP 状态都可见。
pub fn refresh_failure_notice(error: &anyhow::Error) -> Option<(NoticeKind, String)> {
    error
        .downcast_ref::<provider::ModelRefreshError>()
        .map(|_| (NoticeKind::ModelCatalogRefreshFailed, format!("{error:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoints_do_not_expose_embedded_credentials() {
        assert_eq!(
            endpoint("https://example.invalid/v1/").unwrap(),
            "https://example.invalid/v1"
        );
        assert_eq!(
            endpoint("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        for bad in [
            "file:///abc",
            "https://user:pwd@example.invalid",
            "https://example.invalid/?key=token",
            "http://a/\nBAD",
            "https://example.invalid/#secret",
        ] {
            assert!(endpoint(bad).is_err());
        }
        assert!(variable_names("GOLDBOT_MEMORY_DIR").is_none());
    }

    #[test]
    fn provider_list_marks_declared_providers_read_only() {
        let _guard = crate::agent::provider::ENV_LOCK.lock().unwrap();
        let list = provider_list(&ModelCatalog::current());
        assert!(!list.is_empty());
        for entry in &list {
            let declared = Provider::from_label(entry.name).is_some_and(|p| p.is_custom());
            assert_eq!(entry.editable, !declared, "{}", entry.name);
            assert_eq!(entry.can_refresh, !declared, "通用供应商没有目录刷新来源");
        }
        let names: Vec<_> = list.iter().map(|p| p.name).collect();
        for builtin in ["GLM", "Kimi", "Mimo", "DeepSeek", "MiniMax"] {
            assert!(names.contains(&builtin), "{builtin}");
        }
    }

    #[test]
    fn refresh_failures_are_classified_by_type_not_by_message() {
        let error = anyhow::Error::new(provider::ModelRefreshError::Status(401))
            .context("刷新 GLM 模型失败");
        assert_eq!(
            refresh_failure_notice(&error),
            Some((
                NoticeKind::ModelCatalogRefreshFailed,
                "刷新 GLM 模型失败: 获取模型列表失败，HTTP 401".to_owned()
            ))
        );
        // 同样的文案若不是核心产生的类型化错误，不得被误判为目录刷新失败。
        let plain = anyhow::anyhow!("获取模型列表失败，HTTP 401");
        assert_eq!(refresh_failure_notice(&plain), None);
        assert_eq!(
            refresh_failure_notice(&anyhow::Error::new(provider::ModelRefreshError::Network))
                .map(|(kind, _)| kind),
            Some(NoticeKind::ModelCatalogRefreshFailed)
        );
    }
}
