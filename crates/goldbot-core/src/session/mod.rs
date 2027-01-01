//! GoldBot 的会话核心。存储与状态转换不依赖终端、ACP SDK 或具体前端。
//! 每个入口通过同一个 Session 管理轮次、配置、消息快照和可见历史。

mod history;
mod legacy;
mod modes;
pub mod settings;
mod store;

#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use tokio::sync::watch;

use crate::cancel::TurnCancel;
use crate::types::{SessionSettings, TodoItem, TodoStatus, ToolResult};
use history::Record;
pub use history::{
    ActivityState, EmbeddedText, HistoryEvent, SessionContext, SessionInfo, Turn, TurnInput,
    TurnStatus, WorkerEvent, WorkerFailure, WorkerMessageKind, WorkerPhase, WorkerReport,
};
pub use store::ConversationWatcher;
use store::{Lease, Revision, SessionStore};

pub type Result<T> = std::result::Result<T, SessionError>;

#[derive(Debug)]
pub enum SessionError {
    NotFound,
    Busy,
    Stale,
    Storage,
    Corrupt,
    Invalid(&'static str),
    NotReady(String),
    Operation(String),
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
            Self::Operation(message) => message,
        })
    }
}

impl std::error::Error for SessionError {}

pub fn workspace(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(SessionError::Invalid("cwd 必须是存在的绝对目录"));
    }
    path.canonicalize()
        .map_err(|_| SessionError::Invalid("工作区无法访问"))
}

#[derive(Clone)]
pub struct SessionManager {
    store: SessionStore,
    pub(crate) usage: crate::usage::Journal,
}

/// 区分无条件改名与要求会话仍未命名的情况。
#[derive(Clone)]
pub(crate) enum TitleGuard {
    Any,
    Matches(Option<String>),
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new(crate::paths::data_dir())
    }
}

impl SessionManager {
    pub fn new(base: PathBuf) -> Self {
        let store = SessionStore::new(base);
        Self {
            usage: crate::usage::Journal::new(store.base()),
            store,
        }
    }

    pub fn data_dir(&self) -> &Path {
        self.store.base()
    }

    pub(crate) fn watch(&self, runtime: tokio::runtime::Handle) -> Result<ConversationWatcher> {
        self.store.watch(runtime)
    }

    /// 终端启动时不立即写入空会话。显式新建和第一轮输入会将它落盘。
    pub fn draft(&self, cwd: PathBuf, settings: SessionSettings) -> Result<Session> {
        let record = Record::new(workspace(&cwd)?, &settings);
        Ok(Session::new(self.clone(), record, Revision::New, settings))
    }

    #[cfg(test)]
    pub fn create(&self, cwd: PathBuf, settings: SessionSettings) -> Result<Session> {
        let session = self.draft(cwd, settings)?;
        session.activate(session.settings())?;
        Ok(session)
    }

    /// 预览和异步加载阶段只读取，确认接管时再验证版本并提交初始选项。
    pub fn inspect(&self, cwd: &Path, id: &str) -> Result<Session> {
        let (record, revision) = self.store.load(Some(&workspace(cwd)?), id)?;
        let settings = SessionSettings::restore(&record.info)?;
        Ok(Session::new(self.clone(), record, revision, settings))
    }

    /// 仅按保存时的工作区和会话 ID 读取已提交的历史。原目录可能已移除，不重新解析或激活它。
    pub(crate) fn read_saved_history(&self, cwd: &Path, id: &str) -> Result<Vec<Turn>> {
        if !cwd.is_absolute() {
            return Err(SessionError::Invalid("回放历史需要原工作区的绝对路径"));
        }
        let (record, _) = self.store.load(Some(cwd), id)?;
        Ok(record.history)
    }

    /// 从列表直接改名时不激活会话，也不依赖原模型或工作区仍然可用。
    pub fn set_title(&self, id: &str, title: &str, guard: TitleGuard) -> Result<String> {
        let (record, revision) = self.store.load(None, id)?;
        State::new(record, revision).set_title(&self.store, title, guard)
    }

    #[cfg(test)]
    pub fn open(&self, cwd: &Path, id: &str) -> Result<Session> {
        let session = self.inspect(cwd, id)?;
        session.activate(session.settings())?;
        Ok(session)
    }

    pub fn list(&self, cwd: Option<&Path>) -> Vec<SessionInfo> {
        match cwd {
            Some(path) => workspace(path)
                .map(|root| self.store.list(Some(&root), false))
                .unwrap_or_default(),
            None => self.store.list(None, false),
        }
    }

    /// 归档跨工作区列出，不包含已删除的会话。
    pub fn list_archived(&self) -> Vec<SessionInfo> {
        self.store.list(None, true)
    }

    pub fn archive(&self, id: &str) -> Result<()> {
        let (record, revision) = self.store.load(None, id)?;
        State::new(record, revision).set_archived(&self.store, true)
    }

    pub fn restore(&self, id: &str) -> Result<()> {
        let (record, revision) = self.store.load_matching(None, id, true)?;
        State::new(record, revision).set_archived(&self.store, false)
    }

    /// 只在发现对话时跳过仅保存了设置的空记录。完整列表和按 ID 打开均不受影响。
    pub(crate) fn list_conversations(&self) -> Vec<SessionInfo> {
        let mut sessions = self.list(None);
        sessions.retain(|info| {
            // 有标题时只读元数据。旧的无标题会话也可能有历史、待答问题或上下文。
            info.title.is_some()
                || !self.store.load(None, &info.id).is_ok_and(|(record, _)| {
                    record.info.title.is_none()
                        && record.history.is_empty()
                        && record.context.messages.is_empty()
                        && record.context.question.is_none()
                        && record.context.task.is_empty()
                })
        });
        sessions
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.store.delete(id, None)
    }
}

/// 短时互斥锁保护可变数据。模型、工具、审批和网络等待期间只持有跨进程文件锁。
#[derive(Clone)]
pub struct Session {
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

impl State {
    fn new(record: Record, revision: Revision) -> Self {
        Self {
            record,
            revision,
            runtime: SessionRuntime::Idle,
        }
    }

    fn set_title(
        &mut self,
        store: &SessionStore,
        title: &str,
        guard: TitleGuard,
    ) -> Result<String> {
        // 活动会话在同一状态锁内比对和写入。磁盘并发变更仍由 write_info 按原修订号复核。
        if let TitleGuard::Matches(expected) = guard
            && self.record.info.title != expected
        {
            return Err(SessionError::Stale);
        }
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() || title.chars().any(char::is_control) {
            return Err(SessionError::Invalid("会话标题不能为空或含有控制字符"));
        }
        let mut info = self.record.info.clone();
        info.title = Some(title.clone());
        info.updated_at = chrono::Utc::now().to_rfc3339();
        self.write_info(store, Some(info))?;
        Ok(title)
    }

    fn set_archived(&mut self, store: &SessionStore, archived: bool) -> Result<()> {
        self.runtime.ensure_idle()?;
        if matches!(self.revision, Revision::New) {
            return Err(SessionError::NotFound);
        }
        let mut info = self.record.info.clone();
        info.archived = archived;
        if !archived {
            // 恢复后排在最近会话中，同时让归档前的旧句柄继续保持过期。
            info.updated_at = chrono::Utc::now().to_rfc3339();
        }
        self.write_info(store, Some(info))
    }

    /// 配置和标题可在轮次中修改，复用同一把文件锁。仅激活时也必须校验版本。
    fn write_info(&mut self, store: &SessionStore, next: Option<SessionInfo>) -> Result<()> {
        let idle;
        let lease = match &self.runtime {
            SessionRuntime::Running(turn) => &turn.lease,
            SessionRuntime::Idle => {
                idle = store.checkout(&self.record.info.id, &self.revision)?;
                &idle
            }
            SessionRuntime::Closed => return Err(SessionError::NotFound),
        };
        if let Some(next) = next {
            let old = std::mem::replace(&mut self.record.info, next);
            if let Err(error) = store.save(lease, &mut self.revision, &self.record) {
                self.record.info = old;
                return Err(error);
            }
        }
        Ok(())
    }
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

struct PendingTool {
    index: usize,
    started: Option<Instant>,
}

struct ActiveTurn {
    tools: VecDeque<PendingTool>,
    lease: Lease,
    events: Vec<HistoryEvent>,
    cancel: TurnCancel,
}

/// 仅限制本次工具回执的可回放正文，模型上下文、结构化差异和旧记录保留原文。
fn replay_output(text: &str) -> Cow<'_, str> {
    const MAX_OUTPUT_BYTES: usize = 12_000;
    if text.len() <= MAX_OUTPUT_BYTES {
        return Cow::Borrowed(text);
    }
    let end = text.floor_char_boundary(MAX_OUTPUT_BYTES);
    Cow::Owned(format!("{}\n…（输出已截断）", &text[..end]))
}

impl ActiveTurn {
    fn push(&mut self, event: HistoryEvent) {
        if let HistoryEvent::Tool { extra, .. } = &event {
            let started = (extra.get("name").and_then(|v| v.as_str()) == Some("shell")
                && extra.get("status").and_then(|v| v.as_str()) == Some("in_progress"))
            .then(Instant::now);
            self.tools.push_back(PendingTool {
                index: self.events.len(),
                started,
            });
        }
        self.events.push(event);
    }

    /// 工具按调用顺序回执，穿插的文本、子任务和预览不影响配对。
    fn complete(&mut self, result: &ToolResult) -> HistoryEvent {
        if self.tools.is_empty() {
            self.push(HistoryEvent::tool("工具".into()));
        }
        let pending = self.tools.pop_front().expect("已登记工具调用");
        let HistoryEvent::Tool { id, extra, .. } = &self.events[pending.index] else {
            unreachable!()
        };
        let mut update = HistoryEvent::result(
            id.clone(),
            result.exit_code == 0,
            &replay_output(&result.output),
        );
        if let HistoryEvent::ToolUpdate { fields, .. } = &mut update {
            if let Some(metadata) = result.metadata() {
                fields.insert("rawOutput".into(), metadata);
            }
            // 成功的文件修改沿用审批时展示的结构化差异，失败只展示错误正文。
            if result.exit_code == 0
                && let Some(preview) = extra.get("content")
                && preview.as_array().is_some_and(|items| !items.is_empty())
            {
                fields.insert("content".into(), preview.clone());
            }
        }
        self.events.push(update.clone());
        update
    }

    fn interrupt_tools(&mut self, reason: &str) -> Vec<HistoryEvent> {
        let mut updates = Vec::new();
        while let Some(call) = self.tools.front() {
            let duration = call.started.map(|t| t.elapsed().as_millis() as u64);
            updates.push(self.complete(&ToolResult::interrupted(reason, duration)));
        }
        updates
    }
}

impl Drop for ActiveTurn {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// 独立压缩只修改内存中的候选上下文。宿主丢弃摘要请求时，释放本次操作的写锁。
#[must_use]
pub(crate) struct CompactionGuard {
    session: Session,
    pub cancel: TurnCancel,
}

impl Drop for CompactionGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.session.state()
            && let SessionRuntime::Running(turn) = &state.runtime
            && std::ptr::eq(turn.cancel.flag(), self.cancel.flag())
        {
            state.runtime = SessionRuntime::Idle;
        }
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
            inner: Arc::new(Mutex::new(State::new(record, revision))),
            settings: watch::channel(settings).0,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn meter(&self) -> crate::usage::Meter {
        self.manager.usage.meter(&self.cwd)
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
        let state = self.state()?;
        let mut context = state.record.context.clone();
        // 兼容旧快照。只剥离续聊副本中的自动前缀，保留显式粘贴相同格式的用户消息。
        for message in &mut context.messages {
            if message.role == crate::agent::provider::Role::User
                && let Some(bytes) = crate::memory::project::legacy_prefix_len(&message.content)
                && !state.record.history.iter().flat_map(|turn| &turn.events)
                    .any(|event| matches!(event, HistoryEvent::User { text } if text == &message.content))
            {
                message.strip_prefix_bytes(bytes);
            }
        }
        crate::agent::provider::Message::filter_memory(&mut context.messages, None);
        Ok(context)
    }

    /// 重开时跳过历史里曾分配的短编号。重复派发多占一个编号也安全，不加载私有上下文。
    pub(crate) fn worker_id_floor(&self) -> Result<u64> {
        Ok(self
            .state()?
            .record
            .history
            .iter()
            .flat_map(|turn| &turn.events)
            .filter(|event| {
                matches!(
                    event,
                    HistoryEvent::Worker {
                        state: ActivityState::Running,
                        ..
                    }
                )
            })
            .count() as u64)
    }

    pub fn history(&self) -> Result<Vec<Turn>> {
        Ok(self.state()?.record.history.clone())
    }

    /// 返回当前任务关联的最新待办清单；跨待答补答延续上一轮，遇到新任务或清空则止步。
    pub fn latest_todos(&self) -> Result<Vec<TodoItem>> {
        let state = self.state()?;
        let history = &state.record.history;
        for index in (0..history.len()).rev() {
            let turn = &history[index];
            if turn.status == TurnStatus::ContextCleared {
                return Ok(Vec::new());
            }
            if let Some(HistoryEvent::Todo { items }) = turn
                .events
                .iter()
                .rev()
                .find(|event| matches!(event, HistoryEvent::Todo { .. }))
            {
                let mut items = items.clone();
                if turn.status.interruption().is_some() {
                    for item in &mut items {
                        if item.status == TodoStatus::Running {
                            item.status = TodoStatus::Pending;
                        }
                    }
                }
                return Ok(items);
            }
            if index == 0 || history[index - 1].status != TurnStatus::WaitingForAnswer {
                break;
            }
        }
        Ok(Vec::new())
    }

    pub fn info(&self) -> Result<SessionInfo> {
        Ok(self.state()?.record.info.clone())
    }

    /// 当前轮次尚未写入历史。诊断只取序号，避免为此复制整份会话。
    pub fn active_turn_number(&self) -> Option<usize> {
        let state = self.state().ok()?;
        matches!(state.runtime, SessionRuntime::Running(_)).then(|| state.record.history.len() + 1)
    }

    pub fn activate(&self, settings: SessionSettings) -> Result<()> {
        let mut state = self.state()?;
        state.runtime.ensure_idle()?;
        // 宿主只覆盖本次打开的权限时，仍校验版本和占用，但不改动历史时间和其他句柄的版本。
        let current = self.settings();
        if matches!(state.revision, Revision::Saved(_))
            && settings.mode != current.mode
            && settings.persisted_mode() == current.persisted_mode()
            && settings.backend == current.backend
        {
            state.write_info(&self.manager.store, None)?;
            self.settings.send_replace(settings);
            return Ok(());
        }
        self.change_locked(&mut state, settings)
    }

    pub fn set_title(&self, title: &str, guard: TitleGuard) -> Result<String> {
        self.state()?.set_title(&self.manager.store, title, guard)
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
        if next.backend != self.settings().backend {
            let events = match &state.runtime {
                SessionRuntime::Running(turn) => turn.events.as_slice(),
                _ => &[],
            };
            state.record.context.check_images(&next, events)?;
        }
        let store = &self.manager.store;
        if next == self.settings() && matches!(state.revision, Revision::Saved(_)) {
            return state.write_info(store, None);
        }
        let mut info = state.record.info.clone();
        info.update(&next);
        state.write_info(store, Some(info))?;
        self.settings.send_replace(next);
        Ok(())
    }

    pub(crate) fn has_external_changes(&self) -> Result<bool> {
        self.manager
            .store
            .has_external_changes(&self.id, &self.state()?.revision)
    }

    /// 预先排除其他进程正在执行的会话，避免白白启动 MCP。真正接管时再次校验。
    pub fn check_idle(&self) -> Result<()> {
        let state = self.state()?;
        state.runtime.ensure_idle()?;
        self.manager.store.checkout(&self.id, &state.revision)?;
        Ok(())
    }

    /// 预检本轮输入、图片模型兼容性、密钥配置及会话空闲状态（不修改状态或获取写锁）。
    pub fn check_turn_ready(
        &self,
        input: Option<&TurnInput>,
        report: impl FnOnce(crate::LlmError),
    ) -> Result<()> {
        if input.is_some_and(TurnInput::is_blank) {
            return Err(SessionError::Invalid("请输入任务内容"));
        }
        let state = self.state()?;
        state.runtime.ensure_idle()?;
        let settings = self.settings();
        state
            .record
            .context
            .check_images(&settings, input.map_or(&[], TurnInput::events))?;
        settings.check_model(report)?;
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

    pub(crate) fn begin_compaction(&self, needs_model: bool) -> Result<CompactionGuard> {
        Ok(CompactionGuard {
            session: self.clone(),
            cancel: self.start_locked(vec![], needs_model)?,
        })
    }

    fn start_locked(&self, events: Vec<HistoryEvent>, needs_model: bool) -> Result<TurnCancel> {
        let mut state = self.state()?;
        state.runtime.ensure_idle()?;
        if needs_model {
            // 开始轮次与切换模型共享状态锁，避免图片通过校验后、轮次登记前切入纯文本模型。
            let settings = self.settings();
            state.record.context.check_images(&settings, &events)?;
            settings.check_ready()?;
        }
        let lease = self.manager.store.checkout(&self.id, &state.revision)?;
        let cancel = TurnCancel::default();
        let mut turn = ActiveTurn {
            lease,
            events: Vec::with_capacity(events.len()),
            tools: VecDeque::new(),
            cancel: cancel.clone(),
        };
        for event in events {
            turn.push(event);
        }
        state.runtime = SessionRuntime::Running(turn);
        Ok(cancel)
    }

    pub fn is_active(&self) -> bool {
        self.state()
            .is_ok_and(|state| matches!(state.runtime, SessionRuntime::Running(_)))
    }

    pub fn record(&self, event: HistoryEvent) -> Result<()> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        active.push(event);
        Ok(())
    }

    /// 只取活动轮最后一条用户文字，排除附件、技能展开、工具回执和助手生成的内容。
    fn with_latest_user_text<T>(&self, f: impl FnOnce(&str) -> T) -> Result<T> {
        let mut state = self.state()?;
        let turn = state.runtime.current()?;
        let user = turn
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                HistoryEvent::User { text } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        Ok(f(user))
    }

    /// 只使用本轮最后一次实际用户输入，来源在会话提交后才能由界面定位。
    pub(crate) fn memory_evidence(&self) -> Result<(String, crate::MemorySource)> {
        let mut state = self.state()?;
        let index = state.record.history.len();
        let active = state.runtime.current()?;
        let (ordinal, text) = active
            .events
            .iter()
            .filter_map(|event| match event {
                HistoryEvent::User { text } => Some(text),
                _ => None,
            })
            .enumerate()
            .last()
            .ok_or(SessionError::Invalid("没有用户决定"))?;
        Ok((
            text.clone(),
            crate::MemorySource::new(self.id(), index, crate::MemoryMessage::User(ordinal), text),
        ))
    }

    pub(crate) fn memory_query(&self) -> String {
        self.with_latest_user_text(|text| text.chars().take(4096).collect())
            .unwrap_or_default()
    }

    /// 与切换模型共用会话锁。整条输入通过图片兼容性检查后再追加，避免只写入部分附件。
    pub(crate) fn record_interjection(&self, input: &TurnInput) -> Result<()> {
        let mut state = self.state()?;
        state
            .record
            .context
            .check_images(&self.settings(), input.events())?;
        let active = state.runtime.current()?;
        for event in input.events() {
            active.push(event.clone());
        }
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
            active.push(event);
        }
        Ok(())
    }

    /// 同一轮内的待办更新原地替换，避免在持久化历史中堆积多份快照，同时不移动已有工具索引。
    pub fn record_todo(&self, items: Vec<TodoItem>) -> Result<()> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        if let Some(HistoryEvent::Todo { items: existing }) = active
            .events
            .iter_mut()
            .rev()
            .find(|event| matches!(event, HistoryEvent::Todo { .. }))
        {
            *existing = items;
        } else {
            active.push(HistoryEvent::Todo { items });
        }
        Ok(())
    }

    pub fn tool_result(&self, result: &ToolResult) -> Result<HistoryEvent> {
        Ok(self.state()?.runtime.current()?.complete(result))
    }

    pub fn start_tool(
        &self,
        delayed_diff: Option<(&Path, &crate::tools::file_edits::Change)>,
    ) -> Result<HistoryEvent> {
        let mut state = self.state()?;
        let active = state.runtime.current()?;
        let pending = active.tools.back_mut().ok_or(SessionError::Corrupt)?;
        let event = &mut active.events[pending.index];
        // 工作区外的编辑获准后才有预览。成功回执仍沿用同一调用的结构化差异。
        if let Some((path, change)) = delayed_diff {
            event.set_target(path, Some(change));
        }
        let HistoryEvent::Tool { id, extra, .. } = event else {
            return Err(SessionError::Corrupt);
        };
        if extra.get("name").and_then(|v| v.as_str()) == Some("shell") {
            pending.started = Some(Instant::now());
        }
        let update = HistoryEvent::ToolUpdate {
            id: id.clone(),
            fields: serde_json::Map::from_iter([("status".into(), "in_progress".into())]),
        };
        active.events.push(update.clone());
        Ok(update)
    }

    pub fn active_shell(&self) -> Option<String> {
        let mut state = self.state().ok()?;
        let active = state.runtime.current().ok()?;
        let pending = active.tools.front()?;
        pending.started?;
        let HistoryEvent::Tool { id, .. } = &active.events[pending.index] else {
            return None;
        };
        Some(id.clone())
    }

    pub fn interrupt_tools(&self, reason: &str) -> Result<Vec<HistoryEvent>> {
        Ok(self.state()?.runtime.current()?.interrupt_tools(reason))
    }

    pub fn finish(&self, status: TurnStatus, context: SessionContext) -> Result<()> {
        self.finish_with_duration(status, context, None)
    }

    pub(crate) fn finish_with_duration(
        &self,
        status: TurnStatus,
        context: SessionContext,
        duration_ms: Option<u64>,
    ) -> Result<()> {
        let mut state = self.state()?;
        let State {
            record,
            revision,
            runtime,
        } = &mut *state;
        let turn = runtime.current()?;
        turn.interrupt_tools(status.interruption().unwrap_or("未获得工具结果"));
        let old_context = std::mem::replace(&mut record.context, context);
        let old_info = record.info.clone();
        record.info.update(&self.settings());
        let count = record.history.len();
        // 手动压缩只是维护上下文，保留它的时间线事件，不新增一次用户对话。
        let mut previous_len = None;
        if status == TurnStatus::Completed
            && !turn.events.is_empty()
            && turn
                .events
                .iter()
                .all(|e| matches!(e, HistoryEvent::Compaction { .. }))
            && let Some(last) = record.history.last_mut()
        {
            previous_len = Some(last.events.len());
            last.events.append(&mut turn.events);
        } else if !turn.events.is_empty() || status != TurnStatus::Completed {
            record.append(Turn {
                status,
                duration_ms,
                events: std::mem::take(&mut turn.events),
            });
        }
        let result = self.manager.store.save(&turn.lease, revision, record);
        *runtime = SessionRuntime::Idle;
        if result.is_err() {
            record.history.truncate(count);
            if let Some(len) = previous_len
                && let Some(last) = record.history.last_mut()
            {
                last.events.truncate(len);
            }
            record.context = old_context;
            record.info = old_info;
        }
        result
    }

    pub fn clear_context(&self) -> Result<()> {
        self.begin_edit(vec![HistoryEvent::ContextCleared])?;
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

    /// 归档提交成功后才关闭本组句柄。恢复后须按原 ID 重新打开。
    pub fn archive(&self) -> Result<()> {
        let mut state = self.state()?;
        state.set_archived(&self.manager.store, true)?;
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
