//! GoldBot 的会话核心。存储与状态转换不依赖终端、ACP SDK 或具体前端。
//! 每个入口通过同一个 Session 管理轮次、配置、消息快照和可见历史。

mod cancel;
mod history;
mod legacy;
pub(crate) mod settings;
mod store;

#[cfg(test)]
mod tests;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use tokio::sync::watch;

use crate::types::SessionSettings;
pub(crate) use cancel::TurnCancel;
use history::Record;
pub(crate) use history::{HistoryEvent, SessionContext, SessionInfo, Turn, TurnStatus};
use store::{Lease, Revision, SessionStore};

pub(crate) type Result<T> = std::result::Result<T, SessionError>;

#[derive(Debug)]
pub(crate) enum SessionError {
    NotFound,
    Busy,
    Stale,
    Storage,
    Corrupt,
    Invalid(&'static str),
    NotReady(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "当前工作区找不到该会话",
            Self::Busy => "会话正在使用中，请先取消或等待完成",
            Self::Stale => "会话已被其他进程更新，请重新加载",
            Self::Storage => "会话读写失败，请检查存储目录和文件权限",
            Self::Corrupt => "会话格式损坏或版本不受支持，已保留原文件",
            Self::Invalid(message) => message,
            Self::NotReady(message) => message,
        })
    }
}

impl std::error::Error for SessionError {}

pub(crate) fn workspace(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(SessionError::Invalid("cwd 必须是存在的绝对目录"));
    }
    path.canonicalize()
        .map_err(|_| SessionError::Invalid("工作区无法访问"))
}

#[derive(Clone)]
pub(crate) struct SessionManager {
    store: SessionStore,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new(crate::paths::data_dir())
    }
}

impl SessionManager {
    pub fn new(base: PathBuf) -> Self {
        Self {
            store: SessionStore::new(base),
        }
    }

    pub fn data_dir(&self) -> &Path {
        self.store.base()
    }

    /// 终端启动时不立即写入空会话。显式新建和第一轮输入会将它落盘。
    pub fn draft(&self, cwd: PathBuf, settings: SessionSettings) -> Result<Session> {
        let record = Record::new(workspace(&cwd)?, &settings);
        Ok(Session::new(self.clone(), record, Revision::New, settings))
    }

    pub fn create(&self, cwd: PathBuf, settings: SessionSettings) -> Result<Session> {
        let session = self.draft(cwd, settings)?;
        session.activate(session.settings())?;
        Ok(session)
    }

    /// 预览和异步加载阶段只读取，确认接管时再验证版本并提交初始选项。
    pub fn inspect(&self, cwd: &Path, id: &str) -> Result<Session> {
        let (record, revision) = self.store.load(&workspace(cwd)?, id)?;
        let settings = SessionSettings::restore(&record.info)?;
        Ok(Session::new(self.clone(), record, revision, settings))
    }

    pub fn open(&self, cwd: &Path, id: &str) -> Result<Session> {
        let session = self.inspect(cwd, id)?;
        session.activate(session.settings())?;
        Ok(session)
    }

    pub fn list(&self, cwd: Option<&Path>) -> Vec<SessionInfo> {
        match cwd {
            Some(path) => workspace(path)
                .map(|root| self.store.list(Some(&root)))
                .unwrap_or_default(),
            None => self.store.list(None),
        }
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.store.delete(id, None)
    }
}

/// 短时互斥锁保护可变数据。模型、工具、审批和网络等待期间只持有跨进程文件锁。
#[derive(Clone)]
pub(crate) struct Session {
    pub manager: SessionManager,
    id: String,
    cwd: PathBuf,
    inner: Arc<Mutex<State>>,
    settings: watch::Sender<SessionSettings>,
}

struct State {
    record: Record,
    revision: Revision,
    runtime: SessionRuntime,
}

/// 等待用户回答时没有执行中的轮次，问题保存在上下文里，可关闭后继续。
enum SessionRuntime {
    Idle,
    Running(ActiveTurn),
    Closed,
}

impl SessionRuntime {
    fn ensure_idle(&self) -> Result<()> {
        match self {
            Self::Idle => Ok(()),
            Self::Running(_) => Err(SessionError::Busy),
            Self::Closed => Err(SessionError::NotFound),
        }
    }

    fn current(&mut self) -> Result<&mut ActiveTurn> {
        match self {
            Self::Running(turn) => Ok(turn),
            Self::Idle => Err(SessionError::Invalid("会话没有正在执行的任务")),
            Self::Closed => Err(SessionError::NotFound),
        }
    }
}

struct ActiveTurn {
    lease: Lease,
    events: Vec<HistoryEvent>,
    cancel: TurnCancel,
}

impl ActiveTurn {
    /// 执行器按顺序处理工具。进度和文本可能穿插在开始和结束事件之间。
    fn pending_tool(&self) -> Option<&str> {
        for event in self.events.iter().rev() {
            match event {
                HistoryEvent::Tool { id, .. } => return Some(id),
                HistoryEvent::ToolUpdate { fields, .. }
                    if matches!(
                        fields.get("status").and_then(|s| s.as_str()),
                        Some("completed" | "failed")
                    ) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        None
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Session {
    fn new(
        manager: SessionManager,
        record: Record,
        revision: Revision,
        settings: SessionSettings,
    ) -> Self {
        Self {
            manager,
            id: record.info.id.clone(),
            cwd: record.info.cwd.clone(),
            inner: Arc::new(Mutex::new(State {
                record,
                revision,
                runtime: SessionRuntime::Idle,
            })),
            settings: watch::channel(settings).0,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn same_handle(&self, other: &Session) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn settings(&self) -> SessionSettings {
        self.settings.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SessionSettings> {
        self.settings.subscribe()
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>> {
        self.inner.lock().map_err(|_| SessionError::Storage)
    }

    pub fn context(&self) -> Result<SessionContext> {
        Ok(self.state()?.record.context.clone())
    }

    pub fn history(&self) -> Result<Vec<Turn>> {
        Ok(self.state()?.record.history.clone())
    }

    pub fn activate(&self, settings: SessionSettings) -> Result<()> {
        let mut state = self.state()?;
        state.runtime.ensure_idle()?;
        self.change_locked(&mut state, settings)
    }

    pub fn change(
        &self,
        edit: impl FnOnce(&mut SessionSettings) -> Result<()>,
    ) -> Result<SessionSettings> {
        let mut state = self.state()?;
        if matches!(state.runtime, SessionRuntime::Closed) {
            return Err(SessionError::NotFound);
        }
        let mut next = self.settings();
        edit(&mut next)?;
        self.change_locked(&mut state, next.clone())?;
        Ok(next)
    }

    fn change_locked(&self, state: &mut State, next: SessionSettings) -> Result<()> {
        let store = &self.manager.store;
        let idle;
        let lease = if let SessionRuntime::Running(turn) = &state.runtime {
            &turn.lease
        } else {
            idle = store.checkout(&self.id, &state.revision)?;
            &idle
        };
        if next != self.settings() || !matches!(state.revision, Revision::Saved(_)) {
            let old = state.record.info.clone();
            state.record.info.update(&next);
            if let Err(error) = store.save(lease, &mut state.revision, &state.record) {
                state.record.info = old;
                return Err(error);
            }
            self.settings.send_replace(next);
        }
        Ok(())
    }

    /// 预先排除其他进程正在执行的会话，避免白白启动 MCP。真正接管时再次校验。
    pub fn check_idle(&self) -> Result<()> {
        let state = self.state()?;
        state.runtime.ensure_idle()?;
        self.manager.store.checkout(&self.id, &state.revision)?;
        Ok(())
    }

    pub fn begin(&self, events: Vec<HistoryEvent>) -> Result<TurnCancel> {
        self.start_locked(events, true)
    }

    /// 清空、撤销和手动压缩也必须在动作开始前验证版本。
    pub fn begin_edit(&self, events: Vec<HistoryEvent>) -> Result<TurnCancel> {
        self.start_locked(events, false)
    }

    fn start_locked(&self, events: Vec<HistoryEvent>, needs_model: bool) -> Result<TurnCancel> {
        let mut state = self.state()?;
        state.runtime.ensure_idle()?;
        if needs_model {
            self.settings().check_ready()?;
        }
        let lease = self.manager.store.checkout(&self.id, &state.revision)?;
        let cancel = TurnCancel::default();
        state.runtime = SessionRuntime::Running(ActiveTurn {
            lease,
            events,
            cancel: cancel.clone(),
        });
        Ok(cancel)
    }

    pub fn is_active(&self) -> bool {
        self.state()
            .is_ok_and(|state| matches!(state.runtime, SessionRuntime::Running(_)))
    }

    pub fn record(&self, event: HistoryEvent) -> Result<()> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        active.events.push(event);
        Ok(())
    }

    pub fn record_chunk(&self, event: HistoryEvent) -> Result<()> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        if let HistoryEvent::Assistant { text } = &event
            && let Some(HistoryEvent::Assistant { text: previous }) = active.events.last_mut()
        {
            previous.push_str(text);
        } else {
            active.events.push(event);
        }
        Ok(())
    }

    pub fn tool_result(&self, exit_code: i32, text: &str) -> Result<()> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        let id = match active.pending_tool() {
            Some(id) => id.to_owned(),
            _ => {
                let call = HistoryEvent::tool("工具".into());
                let HistoryEvent::Tool { id, .. } = &call else {
                    unreachable!()
                };
                let id = id.clone();
                active.events.push(call);
                id
            }
        };
        active
            .events
            .push(HistoryEvent::result(id, exit_code == 0, text));
        Ok(())
    }

    pub fn finish(&self, status: TurnStatus, context: SessionContext) -> Result<()> {
        let mut state = self.state()?;
        let State {
            record,
            revision,
            runtime,
        } = &mut *state;
        let turn = runtime.current()?;
        if let Some(id) = turn.pending_tool().map(str::to_owned) {
            let reason = status.interruption().unwrap_or("未获得工具结果");
            turn.events.push(HistoryEvent::result(id, false, reason));
        }
        let old_context = std::mem::replace(&mut record.context, context);
        let old_info = record.info.clone();
        record.info.update(&self.settings());
        let count = record.history.len();
        if !turn.events.is_empty() || status != TurnStatus::Completed {
            record.append(Turn {
                status,
                events: std::mem::take(&mut turn.events),
            });
        }
        let result = self.manager.store.save(&turn.lease, revision, record);
        *runtime = SessionRuntime::Idle;
        if result.is_err() {
            record.history.truncate(count);
            record.context = old_context;
            record.info = old_info;
        }
        result
    }

    pub fn clear_context(&self) -> Result<()> {
        self.begin_edit(vec![HistoryEvent::assistant("[会话上下文已清空]")])?;
        self.finish(TurnStatus::ContextCleared, SessionContext::default())
    }

    /// 关闭只使这一组句柄失效，其他入口仍能用原 ID 重新打开。
    pub fn close(&self) -> Result<()> {
        let mut state = self.state()?;
        if matches!(state.runtime, SessionRuntime::Running(_)) {
            return Err(SessionError::Busy);
        }
        state.runtime = SessionRuntime::Closed;
        Ok(())
    }

    pub fn delete(&self) -> Result<()> {
        let mut state = self.state()?;
        state.runtime.ensure_idle()?;
        self.manager.store.delete(&self.id, Some(&state.revision))?;
        state.runtime = SessionRuntime::Closed;
        Ok(())
    }
}
