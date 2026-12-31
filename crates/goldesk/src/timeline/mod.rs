//! 用同一套规则把历史回放和实时事件转为对话行。此模块不持久化会话。

mod recovery;
#[cfg(test)]
mod tests;
mod worker_state;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use goldbot_core::{
    ActivityState, ApprovalId, ApprovalRequest, CompactionDetails, CoreEvent, HistoryItem,
    ImageInput, McpConsentId, McpConsentRequest, MemoryMessage, MemorySource, NoticeKind,
    QuestionId, QuestionRequest, ToolCallRecord, ToolStatus, TurnHistory, TurnStatus,
    types::{TodoItem, TodoStatus},
};
use gpui_kit::{Entity, Image, ImageFormat, Pixels, component::diff::DiffState};

pub use recovery::{FailureDisplay, FailureLevel, Recovery, RecoveryAction};
pub use worker_state::{WorkerStep, WorkerView};

// 核心保存压缩图片。只有进入可见范围的附件才需要解码，重复渲染复用同一个句柄。
pub struct Picture {
    source: ImageInput,
    decoded: OnceLock<Option<Arc<Image>>>,
}

impl Picture {
    pub fn preview(&self) -> Option<Arc<Image>> {
        self.decoded
            .get_or_init(|| {
                let format = match self.source.mime_type() {
                    "image/png" => ImageFormat::Png,
                    "image/jpeg" => ImageFormat::Jpeg,
                    "image/webp" => ImageFormat::Webp,
                    _ => return None,
                };
                Some(Arc::new(Image::from_bytes(
                    format,
                    self.source.decode_bytes().ok()?,
                )))
            })
            .clone()
    }
}

pub enum Line {
    Picture(Picture),
    Resource(String),
    User(String),
    Assistant(String),
    Tools(Vec<ToolStep>),
    Compaction(String),
    Worker {
        title: String,
        state: ActivityState,
        details: Vec<String>,
        view: Box<WorkerView>,
    },
    Note(String),
    Error(FailureDisplay),
}

fn compaction_label(
    state: ActivityState,
    dropped: usize,
    details: Option<CompactionDetails>,
) -> String {
    let outcome = match state {
        ActivityState::Running => "正在压缩上下文".to_owned(),
        ActivityState::Completed => format!("已压缩 {dropped} 条记录"),
        ActivityState::Cancelled => "已取消压缩".into(),
        ActivityState::Failed => "未能压缩，已保留原上下文".into(),
    };
    let Some(info) = details else {
        return outcome;
    };
    let mut parts = vec![info.reason.label().to_owned(), outcome];
    if info.fallback {
        parts.push("本地摘录".into());
    }
    if matches!(state, ActivityState::Completed) {
        parts.push(format!("估算 {} → {} tokens", info.before, info.after));
    }
    if info.over_limit && !matches!(state, ActivityState::Running) {
        parts.push("估算仍超限，请缩短输入或切换模型".into());
    }
    parts.join(" · ")
}

/// 首次展开编辑记录时才解析差异。普通文本和多个文件保留原来的顺序。
pub enum ToolDetail {
    Text(String),
    Edit {
        path: String,
        patch: String,
        view: Option<Entity<DiffState>>,
        height: Pixels,
    },
}

/// 展开状态只属于当前窗口。回执和实时预览都按调用 ID 更新同一步。
pub struct ToolStep {
    pub call: ToolCallRecord,
    pub preview: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub expanded: bool,
    pub stat: OnceLock<Option<(usize, usize)>>,
    pub details: OnceLock<Vec<ToolDetail>>,
    pub interrupted: bool,
}

impl ToolStep {
    pub fn running(&self) -> bool {
        !self.interrupted
            && matches!(
                self.call.status,
                ToolStatus::Pending | ToolStatus::InProgress
            )
    }
}

/// 列表只保存原文索引。展开过程时明细仍按行虚拟化，工具、附件和子任务的索引不变。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Line(usize),
    Process {
        start: usize,
        end: usize,
        open: bool,
    },
    Step(usize),
}

#[derive(Default)]
pub struct Timeline {
    pub recovery: Option<Recovery>,
    last_input: Option<usize>,
    retrying: bool,
    pub lines: Vec<Line>,
    pub rows: Vec<Row>,
    turn_start: usize,
    committed_turns: usize,
    // 仅保存定位信息，不复制正文。按轮结束登记，避免流式预览和中间步骤被当作最终回答。
    pub memory_lines: HashMap<usize, (usize, MemoryMessage)>,
    pub memory_highlight: Option<usize>,
    // 以原文索引定位计时，展开其他轮次不影响归属。
    pub turn_durations: HashMap<usize, Duration>,
    calls: HashMap<String, (usize, usize)>,
    // 同一会话串行压缩。按活动 ID 更新原行，圆环只引用最近一次状态。
    last_compaction: Option<(String, usize)>,
    workers: HashMap<String, usize>,
    /// 只按核心持有的动态成员身份归并。旧记录和任务图只展示本行。
    latest_members: HashMap<String, usize>,
    active_groups: HashMap<String, usize>,
    worker_commands: HashMap<String, Option<usize>>,
    /// 两处视图共用的原文索引，保留派发顺序，只有组首占据聊天行。
    pub worker_groups: BTreeMap<usize, Vec<usize>>,
    // 面板按创建顺序索引全部轮次，活动事件只查当前轮的 ID。
    pub worker_rows: Vec<usize>,
    // 索引来源行与附件名，不复制图片或内嵌正文，也不从用户消息推断附件。
    pub source_rows: Vec<(usize, String)>,
    pub extra_sources: usize,
    pub expanded: HashSet<usize>,
    // 动态组默认随生命周期收展。显式展开沿用 expanded，手动收起只需记到本轮结束。
    collapsed_workers: HashSet<usize>,
    pub summary: String,
    pub approvals: Vec<ApprovalRequest>,
    pub question: Option<QuestionRequest>,
    pub consent: Option<McpConsentRequest>,
    seen_approvals: HashSet<ApprovalId>,
    seen_questions: HashSet<QuestionId>,
    seen_consents: HashSet<McpConsentId>,
    pub notice: Option<String>,
    pub notice_kind: NoticeKind,
    /// 当前会话最新一轮完成时顺带预测的下一步追问建议，仅保留在内存中。
    pub followup: Option<String>,
    /// 固定展示在输入框上方的任务待办清单，原地更新，不混入对话消息流。
    pub todos: Vec<TodoItem>,
    pub todo_expanded: bool,
    todo_toggled: bool,
    last_status: Option<TurnStatus>,
    turn_context_cleared: bool,
    pub submitting: bool,
    pub started: Option<Instant>,
}

impl Timeline {
    pub fn compaction_status(&self) -> Option<&str> {
        let (_, index) = self.last_compaction.as_ref()?;
        match &self.lines[*index] {
            Line::Compaction(label) => Some(label),
            _ => None,
        }
    }

    pub fn push(&mut self, line: Line) {
        self.rows.push(Row::Line(self.lines.len()));
        self.lines.push(line);
    }

    fn row_position(&self, index: usize) -> usize {
        self.rows.partition_point(|row| match *row {
            Row::Process { start, .. } => start <= index,
            Row::Line(i) | Row::Step(i) => i < index,
        })
    }

    pub fn collapsed_process(&self, index: usize) -> Option<usize> {
        let row = self.row_position(index).checked_sub(1)?;
        matches!(self.rows[row], Row::Process { end, open: false, .. } if index < end)
            .then_some(row)
    }

    pub fn row_for_line(&self, index: usize) -> Option<usize> {
        let index = match self.lines.get(index) {
            Some(Line::Worker { view, .. }) => view.group_head,
            _ => index,
        };
        let row = self.row_position(index);
        matches!(self.rows.get(row), Some(Row::Line(i) | Row::Step(i)) if *i == index)
            .then_some(row)
    }

    pub fn toggle_process(&mut self, row: usize) -> Option<(bool, usize)> {
        let Row::Process { start, end, open } = self.rows.get_mut(row)? else {
            return None;
        };
        *open = !*open;
        let (open, range) = (*open, *start..*end);
        let count = range.len();
        let next = row + 1;
        if open {
            self.rows.splice(next..next, range.map(Row::Step));
        } else {
            self.rows.drain(next..next + count);
        }
        Some((open, count))
    }

    pub fn replay(turns: Vec<TurnHistory>) -> Self {
        let mut history = Self::default();
        for turn in turns {
            history.start_turn();
            for item in turn.items {
                history.append(item);
            }
            history.finish(turn.status, turn.duration_ms);
        }
        history
    }

    pub fn last_failed(&self) -> bool {
        matches!(
            self.last_status,
            Some(TurnStatus::Failed | TurnStatus::LimitReached)
        )
    }

    pub fn waiting(&self) -> Option<&'static str> {
        if !self.approvals.is_empty() {
            Some("等待你的批准")
        } else if self.question.is_some() {
            Some("等待你的回答")
        } else if self.consent.is_some() {
            Some("等待确认 MCP 服务")
        } else {
            None
        }
    }

    pub fn needs_attention(&self) -> bool {
        self.waiting().is_some()
    }

    pub fn awaiting_approval(&self, step: &ToolStep) -> bool {
        step.running()
            && self
                .approvals
                .iter()
                .any(|req| req.tool_call.id == step.call.id)
    }

    pub fn toggle_todo(&mut self) {
        self.todo_expanded = !self.todo_expanded;
        self.todo_toggled = true;
    }

    fn set_todos(&mut self, items: Vec<TodoItem>) {
        let was_empty = self.todos.is_empty();
        self.todos = items;
        if self.todos.is_empty() {
            self.todo_expanded = false;
            self.todo_toggled = false;
        } else if was_empty && !self.todo_toggled {
            self.todo_expanded = true;
        }
    }

    fn clear_todos(&mut self) {
        self.todos.clear();
        self.todo_expanded = false;
        self.todo_toggled = false;
    }

    fn start_turn(&mut self) {
        self.memory_highlight = None;
        self.recovery = None;
        self.turn_start = self.lines.len();
        self.turn_context_cleared = false;
        self.calls.clear();
        self.seen_approvals.clear();
        self.seen_questions.clear();
        self.stop_workers(TurnStatus::Cancelled);
        self.summary.clear();
        self.notice = None;
        self.notice_kind = NoticeKind::General;
        self.followup = None;
        if !self.retrying && self.last_status != Some(TurnStatus::WaitingForAnswer) {
            self.clear_todos();
        }
    }

    // 同批任务共用一行，不能再按原文数量倒推轮首。
    pub fn turn_row(&self) -> usize {
        self.row_position(self.turn_start)
    }

    fn fold_process(&mut self, duration_ms: Option<u64>) {
        // 独立压缩会追加在已提交的答复后，不改变原轮次的折叠和计时。
        let Some(last) = self.lines[self.turn_start..]
            .iter()
            .rposition(|line| !matches!(line, Line::Compaction(_)))
        else {
            return;
        };
        let answer = self.turn_start + last;
        if last == 0
            || !matches!(&self.lines[answer], Line::Assistant(text) if !text.trim().is_empty())
        {
            return;
        }
        self.rows.truncate(self.turn_row());
        let mut start = self.turn_start;
        let mut last_process = None;
        // 插话、附件和错误保留在原位，过程不能跨过这些消息。
        for end in self.turn_start..=answer {
            // 已有批次摘要的任务单独展示，避免套进执行过程后隐藏失败或重置用户的展开选择。
            let grouped =
                matches!(&self.lines[end], Line::Worker { view, .. } if view.report.is_some());
            if end != answer
                && !grouped
                && matches!(
                    self.lines[end],
                    Line::Assistant(_) | Line::Tools(_) | Line::Worker { .. } | Line::Compaction(_)
                )
            {
                continue;
            }
            if start < end {
                last_process = Some(start);
            }
            match &self.lines[start..end] {
                [] => {}
                [Line::Assistant(_)] if grouped => self.rows.push(Row::Line(start)),
                // 单组工具或子任务已有自己的摘要，避免再套一层。
                [Line::Tools(_) | Line::Worker { .. }] => {
                    self.expanded.remove(&start);
                    self.rows.push(Row::Line(start));
                }
                _ => self.rows.push(Row::Process {
                    start,
                    end,
                    open: false,
                }),
            }
            if !matches!(&self.lines[end], Line::Worker { view, .. } if view.group_head != end) {
                self.rows.push(Row::Line(end));
            }
            start = end + 1;
        }
        self.rows
            .extend((answer + 1..self.lines.len()).map(Row::Line));
        // 同轮插话会把过程分段。整轮用时只在最后一段展示一次。
        if let (Some(index), Some(ms)) = (last_process, duration_ms) {
            self.turn_durations.insert(index, Duration::from_millis(ms));
        }
    }

    fn index_memory_lines(&mut self, status: TurnStatus) {
        let mut user = 0;
        let mut last = None;
        for i in self.turn_start..self.lines.len() {
            match &self.lines[i] {
                Line::User(text) => {
                    if !text.trim().is_empty() {
                        self.memory_lines
                            .insert(i, (self.committed_turns, MemoryMessage::User(user)));
                    }
                    user += 1;
                    last = None;
                }
                Line::Compaction(_) => {}
                Line::Assistant(text) if !text.trim().is_empty() => last = Some(i),
                _ => last = None,
            }
        }
        if status == TurnStatus::Completed
            && let Some(i) = last
        {
            self.memory_lines
                .insert(i, (self.committed_turns, MemoryMessage::Final));
        }
        self.committed_turns += 1;
    }

    pub fn memory_line(&self, source: &MemorySource) -> Option<usize> {
        self.memory_lines.iter().find_map(|(&i, &key)| {
            if key != (source.turn, source.message) {
                return None;
            }
            match &self.lines[i] {
                Line::User(text) | Line::Assistant(text) if source.matches(text) => Some(i),
                _ => None,
            }
        })
    }

    fn finish(&mut self, status: TurnStatus, duration_ms: Option<u64>) {
        self.index_memory_lines(status);
        self.retrying = false;
        if status != TurnStatus::Failed {
            self.recovery = None;
        }
        for &(row, step) in self.calls.values() {
            if let Line::Tools(steps) = &mut self.lines[row] {
                let item = &mut steps[step];
                item.interrupted |= item.running();
                item.preview.clear();
            }
        }
        self.calls.clear();
        self.stop_workers(status);
        self.started = None;
        self.approvals.clear();
        self.question = None;
        self.seen_approvals.clear();
        self.seen_questions.clear();
        self.summary.clear();
        self.last_status = Some(status);
        if status == TurnStatus::ContextCleared {
            self.last_compaction = None;
            self.clear_todos();
        } else if !self.todos.is_empty() {
            if status.interruption().is_some() {
                for item in &mut self.todos {
                    if item.status == TodoStatus::Running {
                        item.status = TodoStatus::Pending;
                    }
                }
            }
            if !self.todo_toggled {
                let all_done = self
                    .todos
                    .iter()
                    .all(|item| item.status == TodoStatus::Done);
                self.todo_expanded = !(status == TurnStatus::Completed && all_done);
            }
        }
        if status == TurnStatus::Completed {
            self.fold_process(duration_ms);
        } else {
            self.followup = None;
            if let Some(message) = status.interruption() {
                self.push(Line::Note(message.into()));
            } else if status == TurnStatus::ContextCleared && !self.turn_context_cleared {
                self.push(Line::Note("上下文已清空".into()));
            }
        }
        self.turn_context_cleared = false;
        self.turn_start = self.lines.len();
    }

    fn tool_mut(&mut self, id: &str) -> Option<&mut ToolStep> {
        let &(row, step) = self.calls.get(id)?;
        let Line::Tools(steps) = self.lines.get_mut(row)? else {
            return None;
        };
        steps.get_mut(step)
    }

    // 回执可能晚于后续正文。展开的工具行需要单独重算高度。
    pub fn updated_row(&self, event: &CoreEvent) -> Option<usize> {
        let id = match event {
            CoreEvent::HistoryAppended(HistoryItem::Worker { id, report, .. }) => {
                return self
                    .worker_head(id)
                    .or_else(|| self.active_groups.get(&report.as_ref()?.group_id).copied());
            }
            CoreEvent::HistoryAppended(HistoryItem::WorkerDetail { id, .. }) => {
                return self.worker_head(id);
            }
            CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(update)) => &update.id,
            CoreEvent::ShellOutput { id, .. } => id,
            _ => return None,
        };
        self.calls.get(id).map(|&(row, _)| row)
    }

    fn add_resource(&mut self, name: &str) {
        self.source_rows.push((self.lines.len(), name.to_owned()));
        self.push(Line::Resource(format!("附件 · {name}")));
    }

    fn append(&mut self, item: HistoryItem) {
        match item {
            HistoryItem::UserText { text } => {
                self.last_input = Some(self.lines.len());
                self.push(Line::User(text));
            }
            HistoryItem::UserImage { image } => {
                self.source_rows.push((self.lines.len(), "图片附件".into()));
                self.push(Line::Picture(Picture {
                    source: image,
                    decoded: OnceLock::new(),
                }));
            }
            HistoryItem::UserResource { name, .. } => self.add_resource(&name),
            HistoryItem::UserEmbeddedResource { resource } => self.add_resource(resource.uri()),
            HistoryItem::AssistantText { text } => {
                if self.lines.len() > self.turn_start
                    && let Some(Line::Assistant(last)) = self.lines.last_mut()
                {
                    last.push_str(&text)
                } else {
                    self.push(Line::Assistant(text))
                }
            }
            HistoryItem::ToolCall(call) => {
                if self.try_record_worker_command(&call) {
                    return;
                }
                // 仅合并当前轮的相邻工具。正文、计划、子任务和新轮次都会开启新组。
                if self.calls.is_empty() || !matches!(self.lines.last(), Some(Line::Tools(_))) {
                    self.push(Line::Tools(Vec::new()));
                }
                let row = self.lines.len() - 1;
                if let Line::Tools(steps) = &mut self.lines[row] {
                    self.calls.insert(call.id.clone(), (row, steps.len()));
                    steps.push(ToolStep {
                        call,
                        preview: String::new(),
                        exit_code: None,
                        duration_ms: None,
                        expanded: false,
                        stat: OnceLock::new(),
                        details: OnceLock::new(),
                        interrupted: false,
                    });
                }
            }
            HistoryItem::ToolUpdate(update) => {
                if self.try_finish_worker_command(&update) {
                    return;
                }
                if let Some(step) = self.tool_mut(&update.id) {
                    if let Some(status) = update.status {
                        step.call.status = status;
                    }
                    if !update.outputs.is_empty() {
                        step.call.outputs = update.outputs;
                        step.stat.take();
                        step.details.take();
                    }
                    if let Some(timing) = update.timing {
                        step.duration_ms = Some(timing.duration_ms);
                        step.interrupted = timing.interrupted;
                    }
                    if !step.running() {
                        step.preview.clear();
                    }
                    step.exit_code = update.exit_code.or(step.exit_code);
                }
            }
            HistoryItem::Todo { items } => self.set_todos(items),
            HistoryItem::Worker {
                id,
                title,
                state,
                report,
            } => self.append_worker(id, title, state, report),
            HistoryItem::WorkerDetail {
                id,
                dispatch,
                detail,
            } => self.append_worker_detail(id, dispatch, detail),
            HistoryItem::Compaction {
                id,
                state,
                dropped,
                details,
            } => {
                if matches!(state, ActivityState::Completed) {
                    self.recovery = None;
                }
                let line = Line::Compaction(compaction_label(state, dropped, details));
                if let Some((active, index)) = &self.last_compaction
                    && *active == id
                {
                    self.lines[*index] = line;
                } else {
                    self.last_compaction = Some((id, self.lines.len()));
                    self.push(line);
                }
            }
            HistoryItem::ContextCleared => {
                self.last_compaction = None;
                self.recovery = None;
                self.last_input = None;
                self.turn_context_cleared = true;
                self.push(Line::Note("上下文已清空".into()));
            }
        }
    }

    pub fn apply(&mut self, event: CoreEvent) {
        match event {
            CoreEvent::TurnStarted { input } => {
                self.retrying = input.is_empty() && self.last_input.is_some();
                // 手动重试携带空输入，仍指向同一份原文。纯附件新任务不能借用上一轮文字。
                if !input.is_empty() {
                    self.last_input = None;
                }
                self.start_turn();
                self.started = Some(Instant::now());
                for item in input {
                    self.append(item);
                }
            }
            CoreEvent::HistoryAppended(item) => {
                if matches!(
                    item,
                    HistoryItem::UserText { .. }
                        | HistoryItem::UserImage { .. }
                        | HistoryItem::UserEmbeddedResource { .. }
                        | HistoryItem::UserResource { .. }
                ) {
                    self.summary.clear();
                }
                self.append(item);
            }
            CoreEvent::TurnFinished {
                status,
                duration_ms,
                ..
            } => {
                if self.started.is_some() || status == TurnStatus::ContextCleared {
                    self.finish(status, duration_ms);
                } else {
                    self.summary.clear();
                }
            }
            CoreEvent::FollowUpSuggestion(text) => self.followup = text,
            CoreEvent::TodosChanged(items) => self.set_todos(items),
            CoreEvent::ThoughtSummary(text) | CoreEvent::WorkerProgress(text) => {
                self.summary = text
            }
            CoreEvent::ShellOutput { id, text } => {
                if let Some(step) = self.tool_mut(&id)
                    && step.running()
                {
                    step.preview = text;
                }
            }
            CoreEvent::Failed { message, llm_error } => {
                let action = recovery::recovery_action_for(llm_error.as_ref(), self.retrying);
                self.recovery = action.map(|action| Recovery {
                    id: uuid::Uuid::new_v4(),
                    line: self.lines.len(),
                    action,
                    input: self.last_input,
                });
                self.push(Line::Error(FailureDisplay::from_event(message, llm_error)));
            }
            // 连接失败已经由快照的 mcp_status 逐项呈现。不要把服务启动命令和参数回显到输入区。
            CoreEvent::Notice {
                kind: NoticeKind::McpDiscoveryFailed,
                ..
            } => {}
            CoreEvent::Notice { kind, message, .. } => {
                self.notice_kind = kind;
                self.notice = Some(message);
            }
            CoreEvent::ApprovalRequested(req) => {
                if self.started.is_some() && self.seen_approvals.insert(req.id) {
                    self.approvals.push(req);
                }
            }
            CoreEvent::ApprovalCancelled { id } => self.approvals.retain(|r| r.id != id),
            CoreEvent::QuestionRequested(req) => {
                if self.started.is_some() && self.seen_questions.insert(req.id) {
                    self.question = Some(req);
                }
            }
            CoreEvent::QuestionCancelled { id } => {
                if self.question.as_ref().is_some_and(|q| q.id == id) {
                    self.question = None;
                }
            }
            CoreEvent::McpConsentRequested(req) => {
                if self.seen_consents.insert(req.id) {
                    self.consent = Some(req);
                }
            }
            CoreEvent::AgentsChanged(agents) => self.apply_agents_changed(agents),
            // 队列从快照展示，退回的草稿由所属 Chat 接收，不写入时间线。
            CoreEvent::QueuedMessagesReturned(_) | CoreEvent::QueueChanged(_) => {}
            CoreEvent::SettingsChanged(_) => self.recovery = None,
            // 设置、模型用量、实时状态与 MCP 状态以核心快照为准。
            CoreEvent::ModelStarted
            | CoreEvent::ModelProgress(_)
            | CoreEvent::Status(_)
            | CoreEvent::TitleChanged(_)
            | CoreEvent::ContextUsage(_)
            | CoreEvent::McpStatusChanged(_) => {}
        }
    }
}
