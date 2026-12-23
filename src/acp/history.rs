use std::{fs, path::PathBuf};

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, ListSessionsRequest, ListSessionsResponse, SessionId, SessionInfo,
        SessionNotification, SessionUpdate,
    },
};
use chrono::Utc;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use uuid::Uuid;

use super::{Connection, invalid, missing_session};
use crate::{
    agent::provider::Message, memory::store::default_memory_base_dir, tools::atomic_file,
    types::SessionSettings,
};

/// 只存协议中可回放的内容。模型思考、审批应答和 MCP 启动配置不进入记录。
#[derive(Serialize, Deserialize)]
pub(super) struct History<Updates = Vec<SessionUpdate>> {
    pub id: SessionId,
    pub cwd: PathBuf,
    pub mode: String,
    // 旧记录缺省这两项时，序列化必须保持原样以通过磁盘版本校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_level: Option<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    updates: Updates,
}

fn directory() -> PathBuf {
    default_memory_base_dir().join("acp").join("sessions")
}

fn path(id: &SessionId) -> Result<PathBuf> {
    let uuid = Uuid::parse_str(&id.0).map_err(|_| missing_session(id))?;
    Ok(directory().join(format!("{uuid}.json")))
}

fn storage_error() -> Error {
    Error::new(
        -32603,
        "无法保存 ACP 会话，请检查存储目录或是否有其他进程正在修改会话",
    )
}

/// 会话文件通过原子替换更新，锁放在同名的固定文件上，跨进程持有到本轮结束。
pub(super) struct WriteGuard {
    _lock: fs::File,
    previous: String,
}

impl History {
    pub fn load(cwd: &std::path::Path, id: &SessionId) -> Result<Self> {
        let path = path(id)?;
        if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(missing_session(id));
        }
        let data = fs::read(path).map_err(|_| missing_session(id))?;
        let history: Self = serde_json::from_slice(&data).map_err(|_| missing_session(id))?;
        if &history.id != id || history.cwd != cwd {
            return Err(missing_session(id));
        }
        Ok(history)
    }

    pub fn create(cwd: PathBuf, settings: &SessionSettings) -> Result<Self> {
        let history = Self {
            id: SessionId::new(Uuid::new_v4().to_string()),
            cwd,
            mode: settings.mode.display_name().into(),
            model: Some(settings.model_id()),
            thought_level: settings.backend.thought_level().map(str::to_owned),
            updated_at: Utc::now().to_rfc3339(),
            title: None,
            updates: Vec::new(),
        };
        let data = serde_json::to_string(&history).map_err(|_| storage_error())?;
        atomic_file::create_private(&path(&history.id)?, &data).map_err(|_| storage_error())?;
        Ok(history)
    }

    pub fn begin_write(&self) -> Result<WriteGuard> {
        let path = path(&self.id)?;
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .map_err(|_| storage_error())?;
        lock.try_lock()
            .map_err(|_| Error::new(-32600, "会话正由其他进程使用，请稍后重试"))?;
        // 先检查磁盘版本，再向模型发请求或执行工具，防止基于过期对话重复操作。
        let previous = serde_json::to_string(&self).map_err(|_| storage_error())?;
        if fs::read(&path).map_err(|_| storage_error())? != previous.as_bytes() {
            return Err(Error::new(-32600, "会话已在其他进程更新，请重新加载"));
        }
        Ok(WriteGuard {
            _lock: lock,
            previous,
        })
    }

    pub fn save(
        &mut self,
        guard: &mut WriteGuard,
        settings: &SessionSettings,
        updates: Vec<SessionUpdate>,
    ) -> Result<()> {
        let path = path(&self.id)?;
        // 长会话可能包含大段文件差异。只追加新事件，保存失败时回滚元数据和长度。
        let len = self.updates.len();
        let old_mode = std::mem::replace(&mut self.mode, settings.mode.display_name().into());
        let old_model = self.model.replace(settings.model_id());
        let level = settings.backend.thought_level().map(str::to_owned);
        let old_level = std::mem::replace(&mut self.thought_level, level);
        let old_time = std::mem::replace(&mut self.updated_at, Utc::now().to_rfc3339());
        let old_title = self.title.clone();
        if self.title.is_none() {
            self.title = title(&updates);
        }
        self.updates.extend(updates);
        let result = serde_json::to_string(&self)
            .map_err(|_| storage_error())
            .and_then(|data| {
                atomic_file::replace(&path, Some(&guard.previous), &data)
                    .map_err(|_| storage_error())?;
                guard.previous = data;
                Ok(())
            });
        if let Err(error) = result {
            self.updates.truncate(len);
            self.mode = old_mode;
            self.model = old_model;
            self.thought_level = old_level;
            self.updated_at = old_time;
            self.title = old_title;
            return Err(error);
        }
        Ok(())
    }

    pub fn replay(&self, cx: &Connection) -> Result<()> {
        for update in &self.updates {
            cx.send_notification(SessionNotification::new(self.id.clone(), update.clone()))?;
        }
        Ok(())
    }

    pub fn restore(&self, messages: &mut Vec<Message>) {
        // 恢复对话文本，不把历史工具调用作为新的执行指令。
        for update in &self.updates {
            match update {
                SessionUpdate::UserMessageChunk(chunk) => {
                    if let Ok(text) =
                        super::session::prompt_text(std::slice::from_ref(&chunk.content))
                    {
                        messages.push(Message::user(text));
                    }
                }
                SessionUpdate::AgentMessageChunk(chunk) => {
                    if let ContentBlock::Text(text) = &chunk.content {
                        messages.push(Message::assistant(format!("<final>{}</final>", text.text)));
                    }
                }
                _ => {}
            }
        }
    }
}

fn title(updates: &[SessionUpdate]) -> Option<String> {
    updates.iter().find_map(|event| {
        let SessionUpdate::UserMessageChunk(chunk) = event else {
            return None;
        };
        let ContentBlock::Text(text) = &chunk.content else {
            return None;
        };
        Some(text.text.trim().lines().next()?.chars().take(72).collect())
    })
}

pub(super) fn list(req: ListSessionsRequest) -> Result<ListSessionsResponse> {
    if req.cursor.is_some() {
        return Err(invalid("未知的会话游标"));
    }
    let cwd = req
        .cwd
        .as_deref()
        .map(super::session::workspace)
        .transpose()?;
    let mut sessions = Vec::new();
    if let Ok(entries) = fs::read_dir(directory()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension() != Some("json".as_ref())
                || !entry.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            // 列表只读取元数据，跳过每条对话和工具事件的反序列化。
            if let Ok(data) = fs::read(&path)
                && let Ok(history) = serde_json::from_slice::<History<IgnoredAny>>(&data)
                && path.file_stem().and_then(|s| s.to_str()) == Some(&*history.id.0)
                && cwd.as_ref().is_none_or(|root| root == &history.cwd)
            {
                sessions.push(
                    SessionInfo::new(history.id, super::protocol_path(&history.cwd))
                        .title(history.title)
                        .updated_at(history.updated_at),
                );
            }
        }
    }
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(ListSessionsResponse::new(sessions))
}
