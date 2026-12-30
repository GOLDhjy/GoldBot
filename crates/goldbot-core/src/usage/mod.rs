//! 以模型请求为单位的本地用量。只有协议适配层能判断哪一帧提供了可信终值。
//! 日历与上下文估算独立。子任务可订阅所属请求的终值，不接触日历数据。

mod report;
mod store;

use std::{path::Path, sync::Arc};

use chrono::{Local, NaiveDate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use report::{Counts, DayUsage, UsageReport};
pub(crate) use store::Journal;

/// 传入会话的规范工作区路径。仅返回摘要，显示名由宿主从已知项目映射。
pub fn project_key(cwd: &Path) -> String {
    crate::paths::sha256_hex(
        crate::paths::display_path(cwd)
            .as_os_str()
            .as_encoded_bytes(),
    )
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    id: String,
    date: String,
    project: String,
    model: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    tokens: Option<u64>,
}

trait Sink: Send + Sync {
    fn today(&self) -> NaiveDate {
        Local::now().date_naive()
    }
    fn begin(&self) {}
    fn finish(&self, entry: Entry);
}

/// 克隆后仍绑定到原始工作区和数据目录。无会话的独立协议测试默认不落盘。
#[derive(Default, Clone)]
pub(crate) struct Meter {
    project: Arc<str>,
    sink: Option<Arc<dyn Sink>>,
    observer: Option<Arc<dyn Fn(Option<u64>) + Send + Sync>>,
}

impl std::fmt::Debug for Meter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Meter").finish_non_exhaustive()
    }
}

impl Meter {
    fn new(cwd: &Path, sink: Arc<dyn Sink>) -> Self {
        Self {
            project: project_key(cwd).into(),
            sink: Some(sink),
            observer: None,
        }
    }

    /// 仅作用于当前副本及其后代，不替换全局写入端，也无需为任务再写一次日历。
    pub(crate) fn observe(&mut self, observer: impl Fn(Option<u64>) + Send + Sync + 'static) {
        self.observer = Some(Arc::new(observer));
    }

    /// 每次实际发送前单独调用。只接受注册的服务商和模型标识，不传地址或请求体。
    pub(crate) fn start(&self, provider: &str, model: &str) -> Attempt {
        let id = Uuid::new_v4();
        // 部分自定义端点把路径或地址当作模型标识。保留可区分的摘要，避免复制敏感值。
        let identifier = if model.starts_with(['/', '.', '\\'])
            || model.contains(":/")
            || model.starts_with("sk-")
            || !model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:@+".contains(c))
        {
            format!(
                "model-{}",
                &crate::paths::sha256_hex(model.as_bytes())[..16]
            )
        } else {
            model.to_owned()
        };
        let model = format!("{}/{identifier}", provider.to_ascii_lowercase());
        if let Some(sink) = &self.sink {
            sink.begin();
        }
        Attempt {
            meter: self.clone(),
            id,
            model,
            tokens: None,
        }
    }
}

/// 单一所有者，覆盖同一请求的累计帧。正常返回、错误和被取消时均只提交一次。
pub(crate) struct Attempt {
    meter: Meter,
    id: Uuid,
    model: String,
    tokens: Option<u64>,
}

impl Attempt {
    pub(crate) fn report(&mut self, tokens: Option<u64>) {
        self.tokens = tokens;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(observer) = &self.meter.observer {
            observer(self.tokens);
        }
        if let Some(sink) = &self.meter.sink {
            sink.finish(Entry {
                id: self.id.to_string(),
                date: sink.today().to_string(),
                project: self.meter.project.to_string(),
                model: std::mem::take(&mut self.model),
                tokens: self.tokens,
            });
        }
    }
}

#[cfg(test)]
mod tests;
