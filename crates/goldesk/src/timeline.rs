//! 用同一套规则把历史回放和实时事件转为对话行。此模块不持久化会话。
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use gpui_kit::{Entity, Image, ImageFormat, Pixels, component::diff::DiffState};

use goldbot_core::{
    ActivityState, ApprovalId, ApprovalRequest, CompactionDetails, CoreEvent, HistoryItem,
    ImageInput, LlmError, McpConsentId, McpConsentRequest, NoticeKind, QuestionId, QuestionRequest,
    ToolCallRecord, ToolName, ToolStatus, TurnHistory, TurnStatus, WorkerEvent, WorkerMessageKind,
    WorkerPhase, WorkerReport, tool_action_verb,
    types::{TodoItem, TodoStatus},
};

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

/// 侧栏复用聊天原文，按公开事件区分工具、结果与上下文，不解析文本。
#[derive(Clone, Copy)]
pub enum WorkerStep {
    Tool,
    Receipt(bool),
    Message,
    Compaction,
}

#[derive(Default)]
pub struct WorkerView {
    pub id: String,
    /// 答复只引用原文位置。旧消息和压缩提示始终作为过程展示。
    pub reply: Option<(usize, WorkerMessageKind)>,
    /// 新派发重置过程折叠状态，普通进度刷新不覆盖用户的手动选择。
    pub steps_expanded: bool,
    pub group_head: usize,
    pub report: Option<Box<WorkerReport>>,
    /// 缺少终态时保留分组与公开步骤，不能把启动快照当作最终用量。
    pub interrupted: bool,
    pub current: String,
    pub context: Option<(u32, u32)>,
    pub steps: Vec<(usize, WorkerStep)>,
    since: Option<Instant>,
    elapsed: Option<Duration>,
    pub latest: Option<usize>,
    pub expanded: bool,
}

impl WorkerView {
    pub fn kind(&self) -> &'static str {
        match self.report.as_deref() {
            Some(r) if r.node.is_some() => "任务图",
            Some(r) if !r.group_id.is_empty() => "子智能体",
            _ => "子任务",
        }
    }

    pub fn dynamic(&self) -> bool {
        self.report
            .as_ref()
            .is_some_and(|r| r.dispatch > 0 && r.node.is_none() && !r.group_id.is_empty())
    }

    fn dispatch(&self) -> u32 {
        self.report.as_ref().map_or(0, |r| r.dispatch)
    }

    fn transition(&mut self, state: ActivityState, report: Option<Box<WorkerReport>>, live: bool) {
        self.current.clear();
        if let Some(report) = report {
            if matches!(state, ActivityState::Running)
                && self.report.as_ref().is_some_and(|old| {
                    !old.phase.is_running()
                        && !matches!(old.phase, WorkerPhase::Waiting | WorkerPhase::Queued)
                })
            {
                self.latest = None;
            }
            // 累计时长已含本段。只在实际运行时从收到的快照向前计时。
            self.since =
                (live && matches!(state, ActivityState::Running) && report.phase.is_running())
                    .then(Instant::now);
            self.elapsed = Some(Duration::from_millis(report.elapsed_ms));
            self.report = Some(report);
        } else if matches!(state, ActivityState::Running) {
            // 兼容没有报告的旧事件，回放时绝不补算。
            if live && self.since.is_none() {
                self.since = Some(Instant::now());
                self.latest = None;
            }
        } else if let Some(start) = self.since.take() {
            *self.elapsed.get_or_insert(Duration::ZERO) += start.elapsed();
        }
    }

    fn interrupt(&mut self, state: ActivityState) {
        self.transition(state, None, false);
        self.interrupted = true;
        if let Some(report) = &mut self.report {
            self.elapsed = None;
            report.phase = if matches!(state, ActivityState::Failed) {
                WorkerPhase::Failed
            } else {
                WorkerPhase::Cancelled
            };
        }
    }

    pub fn duration(&self) -> Option<Duration> {
        match self.since {
            Some(start) => Some(self.elapsed.unwrap_or_default() + start.elapsed()),
            None => self.elapsed,
        }
    }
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

    pub fn latest_worker(&self, line: usize) -> usize {
        match &self.lines[line] {
            Line::Worker { view, .. } if view.dynamic() => {
                self.latest_members.get(&view.id).copied().unwrap_or(line)
            }
            _ => line,
        }
    }

    pub fn active_workers(&self) -> usize {
        self.workers
            .values()
            .filter(|&&i| {
                matches!(
                    self.lines[i],
                    Line::Worker {
                        state: ActivityState::Running,
                        ..
                    }
                )
            })
            .count()
    }

    /// 仅改变展示位置，保留原行用于查找、回放、归位和侧栏定位。
    pub fn live_worker_group(&self, head: usize) -> bool {
        self.started.is_some()
            && head >= self.turn_start
            && self.worker_groups.get(&head).is_some_and(|members| {
                members.iter().any(|&i| {
                    matches!(
                        &self.lines[i],
                        Line::Worker { state: ActivityState::Running, view, .. }
                            if view.dynamic() && self.latest_worker(i) == i
                    )
                })
            })
    }

    pub fn live_worker_heads(&self) -> impl Iterator<Item = usize> + '_ {
        self.worker_groups
            .range(self.turn_start..)
            .map(|(&head, _)| head)
            .filter(|&head| self.live_worker_group(head))
    }

    pub fn worker_open(&self, head: usize) -> bool {
        self.expanded.contains(&head)
            || (self.live_worker_group(head) && !self.collapsed_workers.contains(&head))
    }

    pub fn toggle_worker(&mut self, head: usize) -> bool {
        if self.worker_open(head) {
            self.expanded.remove(&head);
            if self.live_worker_group(head) {
                self.collapsed_workers.insert(head);
            }
            false
        } else {
            self.collapsed_workers.remove(&head);
            self.expanded.insert(head)
        }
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

    // 旧历史或被中断的轮次可能没有最后一条子任务回执，不能留下永远运行的行。
    fn stop_workers(&mut self, status: TurnStatus) {
        self.active_groups.clear();
        self.collapsed_workers.clear();
        self.worker_commands.clear();
        for (_, i) in self.workers.drain() {
            if let Line::Worker { state, view, .. } = &mut self.lines[i]
                && matches!(*state, ActivityState::Running)
            {
                *state = match status {
                    TurnStatus::Failed | TurnStatus::LimitReached => ActivityState::Failed,
                    _ => ActivityState::Cancelled,
                };
                view.interrupt(*state);
            }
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

    fn finish(&mut self, status: TurnStatus, duration_ms: Option<u64>) {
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

    fn worker_head(&self, id: &str) -> Option<usize> {
        match self.lines.get(*self.workers.get(id)?)? {
            Line::Worker { view, .. } => Some(view.group_head),
            _ => None,
        }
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
                // 派发和等待回执包含调度协议和结果原文，公开的子任务事件已提供展示内容。
                if !call.is_mcp()
                    && let Some(name) = call.name.as_deref()
                    && matches!(
                        name,
                        ToolName::SPAWN_AGENT
                            | ToolName::SUB_AGENT
                            | ToolName::SEND_MESSAGE
                            | ToolName::RESUME_AGENT
                            | ToolName::LIST_AGENTS
                            | ToolName::WAIT_AGENT
                            | ToolName::CANCEL_AGENT
                    )
                {
                    let count = match name {
                        ToolName::SUB_AGENT => Some(self.workers.len()),
                        ToolName::WAIT_AGENT => Some(0),
                        _ => None,
                    };
                    self.worker_commands.insert(call.id, count);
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
                if let Some(status @ (ToolStatus::Failed | ToolStatus::Completed)) = update.status
                    && let Some(previous) = self.worker_commands.remove(&update.id)
                {
                    // 无对应节点的失败仍需反馈，例如任务图校验未通过。
                    if status == ToolStatus::Failed
                        && previous.is_none_or(|n| self.workers.len() == n)
                    {
                        self.push(Line::Note("子任务操作失败".into()));
                    }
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
            } => {
                let live = self.started.is_some();
                let dispatch = report.as_ref().map_or(0, |r| r.dispatch);
                if let Some(&i) = self.workers.get(&id)
                    && let Line::Worker {
                        state: old, view, ..
                    } = &mut self.lines[i]
                    && dispatch <= view.dispatch()
                {
                    // 旧派发的迟到状态不得覆盖新派发。
                    if dispatch == view.dispatch()
                        && (dispatch == 0 || matches!(*old, ActivityState::Running))
                    {
                        view.transition(state, report, live);
                        *old = state;
                    }
                    return;
                }
                // 重开时也按核心派发序号择新，跨轮迟到状态不能占据新一轮的入口。
                if let Some(&last) = self.latest_members.get(&id)
                    && let Line::Worker { view: previous, .. } = &self.lines[last]
                    && dispatch <= previous.dispatch()
                {
                    return;
                }
                let index = self.lines.len();
                let head = report
                    .as_ref()
                    .filter(|r| !r.group_id.is_empty())
                    .map_or(index, |r| {
                        *self
                            .active_groups
                            .entry(r.group_id.clone())
                            .or_insert(index)
                    });
                let mut view = Box::new(WorkerView {
                    id: id.clone(),
                    group_head: head,
                    ..Default::default()
                });
                view.transition(state, report, live);
                if view.dynamic() {
                    if let Some(&last) = self.latest_members.get(&id)
                        && let Line::Worker { view: previous, .. } = &self.lines[last]
                    {
                        view.expanded = previous.expanded;
                    }
                    self.latest_members.insert(id.clone(), index);
                }
                self.workers.insert(id, index);
                self.worker_rows.push(index);
                self.worker_groups.entry(head).or_default().push(index);
                if head == index {
                    self.rows.push(Row::Line(index));
                }
                self.lines.push(Line::Worker {
                    title,
                    state,
                    details: vec![],
                    view,
                });
            }
            HistoryItem::WorkerDetail {
                id,
                dispatch,
                detail,
            } => {
                if let Some(&i) = self.workers.get(&id)
                    && let Line::Worker { details, view, .. } = &mut self.lines[i]
                    && dispatch == view.dispatch()
                {
                    let step = match &detail {
                        WorkerEvent::ToolStarted { .. } => Some(WorkerStep::Tool),
                        WorkerEvent::ToolFinished { exit_code, .. } => {
                            Some(WorkerStep::Receipt(*exit_code == 0))
                        }
                        WorkerEvent::Message { kind, text } => match kind {
                            WorkerMessageKind::Progress => Some(WorkerStep::Message),
                            WorkerMessageKind::Compaction => Some(WorkerStep::Compaction),
                            WorkerMessageKind::Final | WorkerMessageKind::Incomplete => {
                                if !text.trim().is_empty() {
                                    view.reply = Some((details.len(), *kind));
                                }
                                view.current.clear();
                                None
                            }
                        },
                        WorkerEvent::Usage { used, size } => {
                            view.context = Some((*used, *size));
                            None
                        }
                    };
                    if let Some(step) = step {
                        view.latest = Some(details.len());
                        view.steps.push((details.len(), step));
                        view.current.clear();
                    }
                    details.push(match detail {
                        WorkerEvent::ToolStarted { name, target, .. } => {
                            let verb = tool_action_verb(&name).unwrap_or(name.as_str());
                            match target {
                                Some(target) => format!("{verb} {target}"),
                                None => verb.to_owned(),
                            }
                        }
                        WorkerEvent::ToolFinished {
                            exit_code: 0,
                            summary,
                            ..
                        } => summary,
                        WorkerEvent::ToolFinished {
                            exit_code, summary, ..
                        } => {
                            format!("{summary} · 退出码 {exit_code}")
                        }
                        WorkerEvent::Message { text, .. } => text,
                        WorkerEvent::Usage { used, size } => format!("上下文 {used} / {size}"),
                    });
                }
            }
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
                let action = match llm_error.as_ref() {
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
                    None if self.retrying => Some(RecoveryAction::Network(None)),
                    _ => None,
                };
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
            CoreEvent::Notice {
                kind: NoticeKind::ModelCatalogRefreshFailed,
                message,
                ..
            } => {
                self.notice_kind = NoticeKind::ModelCatalogRefreshFailed;
                self.notice = Some(message);
            }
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
            CoreEvent::AgentsChanged(agents) => {
                // 实时进度只更新本轮已登记的任务。结束回执和跨轮记录不可被迟到的快照覆盖。
                for agent in agents {
                    if agent.active
                        && let Some(&i) = self.workers.get(&agent.worker_id)
                        && let Line::Worker {
                            state: ActivityState::Running,
                            view,
                            ..
                        } = &mut self.lines[i]
                    {
                        if agent.report.as_ref().map_or(0, |r| r.dispatch) != view.dispatch() {
                            continue;
                        }
                        if let Some(report) = agent.report {
                            view.transition(ActivityState::Running, Some(report), true);
                        }
                        view.current = agent.current;
                        view.context = agent.context_usage.or(view.context);
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::{NoticeLevel, ToolOrigin, ToolOutputPart, ToolUpdateRecord};
    fn call() -> HistoryItem {
        HistoryItem::ToolCall(ToolCallRecord {
            id: "0".into(),
            name: None,
            title: "读取文件".into(),
            status: ToolStatus::InProgress,
            category: None,
            origin: ToolOrigin::Builtin,
            input: None,
            locations: vec![],
            outputs: vec![],
        })
    }
    fn update() -> HistoryItem {
        HistoryItem::ToolUpdate(ToolUpdateRecord {
            id: "0".into(),
            status: Some(ToolStatus::Completed),
            outputs: vec![ToolOutputPart::Text("完成".into())],
            exit_code: Some(0),
            timing: None,
            raw_output: None,
        })
    }

    fn worker(state: ActivityState) -> HistoryItem {
        HistoryItem::Worker {
            id: "same".into(),
            title: "检查 · 运行测试".into(),
            state,
            report: None,
        }
    }

    fn detail(detail: WorkerEvent) -> HistoryItem {
        HistoryItem::WorkerDetail {
            dispatch: 0,
            id: "same".into(),
            detail,
        }
    }

    fn assistant(text: &str) -> HistoryItem {
        HistoryItem::AssistantText { text: text.into() }
    }

    #[test]
    fn compaction_replay_tracks_one_status_per_activity_and_forgets_it_on_clear() {
        let activity = |state| HistoryItem::Compaction {
            id: "image-pressure".into(),
            state,
            dropped: 5,
            details: Some(CompactionDetails {
                reason: goldbot_core::CompactionReason::Images,
                before: 12345,
                after: 9500,
                fallback: true,
                over_limit: true,
            }),
        };
        let mut log = Timeline::replay(vec![TurnHistory {
            status: TurnStatus::Completed,
            duration_ms: None,
            items: vec![
                activity(ActivityState::Running),
                activity(ActivityState::Completed),
            ],
        }]);
        assert_eq!(log.rows, [Row::Line(0)]);
        let label = log.compaction_status().unwrap();
        for part in [
            "历史图片",
            "已压缩 5 条",
            "估算 12345 → 9500",
            "本地摘录",
            "仍超限",
        ] {
            assert!(label.contains(part), "{label}");
        }
        assert!(!label.contains("正在"));
        for (id, state, outcome) in [
            ("legacy", ActivityState::Completed, "已压缩 4 条记录"),
            ("cancel", ActivityState::Cancelled, "已取消压缩"),
            ("failure", ActivityState::Failed, "未能压缩，已保留原上下文"),
        ] {
            log.apply(CoreEvent::HistoryAppended(HistoryItem::Compaction {
                id: id.into(),
                state,
                dropped: 4,
                details: None,
            }));
            assert_eq!(log.compaction_status(), Some(outcome));
        }
        log.apply(CoreEvent::HistoryAppended(HistoryItem::ContextCleared));
        assert!(log.compaction_status().is_none());
        assert_eq!(log.rows.len(), 5);
    }

    #[test]
    fn replay_folds_each_process_without_hiding_user_input_or_merging_turns() {
        let mut log = Timeline::replay(vec![
            TurnHistory {
                duration_ms: Some(505_000),
                status: TurnStatus::Completed,
                items: vec![
                    HistoryItem::UserText {
                        text: "检查".into(),
                    },
                    call(),
                    update(),
                    assistant("已定位"),
                    HistoryItem::UserResource {
                        name: "说明".into(),
                        uri: "file:///说明".into(),
                    },
                    HistoryItem::UserText {
                        text: "再核实一下".into(),
                    },
                    assistant("继续复核"),
                    worker(ActivityState::Completed),
                    HistoryItem::Compaction {
                        id: "1".into(),
                        state: ActivityState::Completed,
                        dropped: 1,
                        details: None,
                    },
                    assistant("第一轮结论"),
                ],
            },
            TurnHistory {
                duration_ms: None,
                status: TurnStatus::Completed,
                items: vec![assistant("第二轮结论")],
            },
        ]);
        assert_eq!(
            log.rows,
            [
                Row::Line(0),
                Row::Process {
                    start: 1,
                    end: 3,
                    open: false
                },
                Row::Line(3),
                Row::Line(4),
                Row::Process {
                    start: 5,
                    end: 8,
                    open: false
                },
                Row::Line(8),
                Row::Line(9),
            ]
        );
        let source = log.source_rows[0].0;
        assert_eq!(
            log.turn_durations,
            HashMap::from([(5, Duration::from_secs(505))])
        );
        assert_eq!(log.row_for_line(source), Some(2));
        assert_eq!(log.row_for_line(1), None);
        assert_eq!(log.toggle_process(1), Some((true, 2)));
        assert_eq!(log.row_for_line(1), Some(2));
        assert_eq!(log.row_for_line(source), Some(4));
        assert_eq!(log.toggle_process(6), Some((true, 3)));
        assert_eq!(log.toggle_process(1), Some((false, 2)));
        assert_eq!(log.row_for_line(log.worker_rows[0]), Some(6));
        assert_eq!(log.row_for_line(8), Some(8));
    }

    #[test]
    fn unfinished_turns_and_turns_without_an_answer_keep_their_progress() {
        for status in [
            TurnStatus::Cancelled,
            TurnStatus::Failed,
            TurnStatus::LimitReached,
            TurnStatus::WaitingForAnswer,
            TurnStatus::Completed,
        ] {
            let mut items = vec![assistant("继续排查"), call(), update()];
            if status != TurnStatus::Completed {
                items.push(assistant("部分输出"));
            }
            let log = Timeline::replay(vec![TurnHistory {
                status,
                duration_ms: None,
                items,
            }]);
            assert!(log.rows.iter().all(|row| matches!(row, Row::Line(_))));
        }
    }

    #[test]
    fn replay_keeps_workers_in_their_turn_without_restarting_the_clock() {
        let mut log = Timeline::replay(vec![
            TurnHistory {
                duration_ms: None,
                status: TurnStatus::Completed,
                items: vec![
                    worker(ActivityState::Running),
                    detail(WorkerEvent::Message {
                        kind: goldbot_core::WorkerMessageKind::Progress,
                        text: "测试通过".into(),
                    }),
                    worker(ActivityState::Completed),
                ],
            },
            TurnHistory {
                duration_ms: None,
                status: TurnStatus::Failed,
                items: vec![worker(ActivityState::Running)],
            },
        ]);
        assert_eq!(log.active_workers(), 0);
        assert_eq!(log.worker_rows, [0, 1]);
        let Line::Worker {
            state: ActivityState::Completed,
            details,
            view,
            ..
        } = &log.lines[0]
        else {
            panic!("首轮的结果不应被下一轮覆盖")
        };
        assert_eq!(details, &["测试通过"]);
        assert_eq!(view.duration(), None);
        assert!(matches!(
            log.lines[1],
            Line::Worker {
                state: ActivityState::Failed,
                ..
            }
        ));
        log.apply(CoreEvent::TurnStarted { input: vec![] });
        log.apply(CoreEvent::HistoryAppended(worker(ActivityState::Running)));
        assert_eq!(log.active_workers(), 1);
        assert_eq!(log.worker_rows.len(), 3);
    }

    #[test]
    fn resumed_worker_preserves_details_and_stops_on_parent_cancellation() {
        let mut log = Timeline::default();
        log.apply(CoreEvent::TurnStarted { input: vec![] });
        for item in [
            worker(ActivityState::Running),
            detail(WorkerEvent::Message {
                kind: goldbot_core::WorkerMessageKind::Progress,
                text: "完成初查".into(),
            }),
            worker(ActivityState::Completed),
            worker(ActivityState::Running),
        ] {
            log.apply(CoreEvent::HistoryAppended(item));
        }
        assert_eq!(log.active_workers(), 1);
        assert_eq!(log.worker_rows, [0]);
        let Line::Worker { view, .. } = &log.lines[0] else {
            unreachable!()
        };
        assert!(view.duration().is_some() && view.since.is_some() && view.latest.is_none());
        let update = CoreEvent::HistoryAppended(detail(WorkerEvent::ToolStarted {
            call_id: "read".into(),
            name: "read".into(),
            category: Some(goldbot_core::ToolCategory::Read),
            target: Some("test.rs".into()),
        }));
        assert_eq!(log.updated_row(&update), Some(0));
        log.apply(update);
        log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Usage {
            used: 4,
            size: 30,
        })));
        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Cancelled,
        });
        log.apply(CoreEvent::HistoryAppended(detail(WorkerEvent::Message {
            kind: goldbot_core::WorkerMessageKind::Progress,
            text: "晚到".into(),
        })));
        assert_eq!(log.active_workers(), 0);
        let Line::Worker {
            state: ActivityState::Cancelled,
            details,
            view,
            ..
        } = &log.lines[0]
        else {
            panic!("取消后不应保留运行状态")
        };
        assert!(view.since.is_none() && view.duration().is_some());
        assert_eq!(details.len(), 3);
        assert_eq!(details[view.latest.unwrap()], "读取文件 test.rs");
    }
    #[test]
    fn switching_focus_cannot_route_another_threads_text_or_cancel_to_this_view() {
        let mut a = Timeline::replay(vec![]);
        let mut b = Timeline::replay(vec![]);
        for (target, message) in [(&mut a, "项目 A"), (&mut b, "项目 B")] {
            target.apply(CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: message.into(),
                }],
            });
        }
        b.apply(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Cancelled,
        });
        a.apply(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
            text: "成功".into(),
        }));
        a.apply(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Completed,
        });
        assert!(matches!(&a.lines[..],[Line::User(_),Line::Assistant(s)] if s=="成功"));
        assert!(matches!(&b.lines[..],[Line::User(_),Line::Note(s)] if s.contains("取消")));
    }
    #[test]
    fn transient_preview_and_summary_never_become_history() {
        let mut log = Timeline::replay(vec![]);
        log.apply(CoreEvent::ThoughtSummary("公开进度".into()));
        log.apply(CoreEvent::ShellOutput {
            id: "missing".into(),
            text: "临时".into(),
        });
        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Completed,
        });
        assert!(log.lines.is_empty() && log.summary.is_empty());
    }

    #[test]
    fn replay_splits_groups_at_text_and_new_turns_and_routes_late_receipts() {
        let HistoryItem::ToolCall(mut another) = call() else {
            unreachable!()
        };
        another.id = "other".into();
        let log = Timeline::replay(vec![
            TurnHistory {
                duration_ms: None,
                status: TurnStatus::Completed,
                items: vec![
                    call(),
                    HistoryItem::AssistantText {
                        text: "接着看配置".into(),
                    },
                    HistoryItem::ToolCall(another),
                    update(),
                ],
            },
            TurnHistory {
                duration_ms: None,
                status: TurnStatus::Completed,
                items: vec![call(), update()],
            },
        ]);
        let [
            Line::Tools(first),
            Line::Assistant(_),
            Line::Tools(second),
            Line::Tools(last),
        ] = log.lines.as_slice()
        else {
            panic!("正文和轮次之间的工具需要分别展示");
        };
        assert_eq!(first[0].call.status, ToolStatus::Completed);
        assert!(!first[0].interrupted);
        assert!(second[0].interrupted && !second[0].running());
        assert_eq!(last[0].call.status, ToolStatus::Completed);
        assert!(log.expanded.is_empty() && log.started.is_none());
    }

    #[test]
    fn cancelling_a_running_tool_stops_progress_and_drops_the_live_preview() {
        let mut log = Timeline::default();
        log.apply(CoreEvent::TurnStarted { input: vec![] });
        log.apply(CoreEvent::HistoryAppended(call()));
        log.apply(CoreEvent::ShellOutput {
            id: "0".into(),
            text: "部分输出".into(),
        });
        assert!(log.started.is_some());
        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            duration_ms: None,
            status: TurnStatus::Cancelled,
        });
        log.apply(CoreEvent::ShellOutput {
            id: "0".into(),
            text: "延迟预览".into(),
        });
        let Line::Tools(steps) = &log.lines[0] else {
            panic!("取消后仍应展示工具组");
        };
        assert!(steps[0].interrupted && !steps[0].running());
        assert!(steps[0].preview.is_empty() && !steps[0].expanded);
        assert!(log.started.is_none());
    }

    #[test]
    fn replay_merges_stream_and_keeps_reused_ids_in_their_turn() {
        let mut log = Timeline::replay(vec![TurnHistory {
            duration_ms: None,
            status: TurnStatus::Completed,
            items: vec![call(), update()],
        }]);
        log.apply(CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "继续".into(),
            }],
        });
        for t in ["我", "来了"] {
            log.apply(CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                text: t.into(),
            }));
        }
        log.apply(CoreEvent::HistoryAppended(call()));
        log.apply(CoreEvent::ShellOutput {
            id: "0".into(),
            text: "临时".into(),
        });
        assert!(
            matches!(&log.lines[0],Line::Tools(steps) if steps[0].call.status == ToolStatus::Completed)
        );
        assert!(matches!(&log.lines[2],Line::Assistant(s) if s=="我来了"));
        assert!(matches!(&log.lines[3],Line::Tools(steps) if steps[0].preview == "临时"));
        log.apply(CoreEvent::HistoryAppended(update()));
        assert!(
            matches!(&log.lines[3],Line::Tools(steps) if steps[0].preview.is_empty() && steps[0].call.outputs.len()==1)
        );
    }

    #[test]
    fn mcp_discovery_notice_is_filtered_by_structured_kind_not_message_prefix() {
        let mut log = Timeline::default();
        log.apply(CoreEvent::Notice {
            level: NoticeLevel::Warning,
            kind: NoticeKind::McpDiscoveryFailed,
            message: "任意中文或英文 MCP 连接失败告警".into(),
        });
        assert_eq!(log.notice, None);

        log.apply(CoreEvent::Notice {
            level: NoticeLevel::Warning,
            kind: NoticeKind::General,
            message: "Failed to load MCP tools from `demo`".into(),
        });
        assert_eq!(
            log.notice.as_deref(),
            Some("Failed to load MCP tools from `demo`")
        );
        assert_eq!(log.notice_kind, NoticeKind::General);
    }

    #[test]
    fn model_catalog_refresh_failure_notice_routes_to_structured_kind() {
        let mut log = Timeline::default();
        log.apply(CoreEvent::Notice {
            level: NoticeLevel::Warning,
            kind: NoticeKind::ModelCatalogRefreshFailed,
            message: "刷新 GLM 模型目录失败，内置目录仍可用".into(),
        });
        assert_eq!(log.notice_kind, NoticeKind::ModelCatalogRefreshFailed);
        assert_eq!(
            log.notice.as_deref(),
            Some("刷新 GLM 模型目录失败，内置目录仍可用")
        );
    }

    #[test]
    fn structured_llm_errors_distinguish_severity_and_surface_metadata() {
        use goldbot_core::TransportKind;

        let action_required = [
            LlmError::MissingCredential {
                provider: "GLM".into(),
                env_var: "BIGMODEL_API_KEY".into(),
            },
            LlmError::InvalidCredential {
                provider: "Kimi".into(),
                detail: "invalid api key".into(),
            },
            LlmError::QuotaExhausted {
                detail: "insufficient_quota".into(),
            },
            LlmError::ContextWindowExceeded {
                detail: "max context exceeded".into(),
            },
            LlmError::UnknownModel {
                provider: "GLM".into(),
                model: "glm-99".into(),
                detail: "not found".into(),
            },
            LlmError::Http {
                status: 400,
                detail: "bad request".into(),
                request_id: Some("req-400".into()),
            },
        ];
        for err in action_required {
            let mut log = Timeline::default();
            log.apply(CoreEvent::Failed {
                message: "fallback".into(),
                llm_error: Some(err),
            });
            let Some(Line::Error(display)) = log.lines.pop() else {
                panic!("expected Line::Error");
            };
            assert_eq!(display.level, FailureLevel::ActionRequired);
        }

        let transient = [
            LlmError::RateLimited {
                retry_after: Some(Duration::from_secs(15)),
                request_id: Some("req-rate-1".into()),
                detail: "slow down".into(),
            },
            LlmError::Transport {
                kind: TransportKind::Timeout,
                message: "timed out".into(),
            },
            LlmError::Http {
                status: 503,
                detail: "upstream busy".into(),
                request_id: Some("req-503".into()),
            },
            LlmError::StreamRead {
                message: "reset".into(),
            },
            LlmError::Incomplete("流中断"),
        ];
        for err in transient {
            let mut log = Timeline::default();
            log.apply(CoreEvent::Failed {
                message: "fallback".into(),
                llm_error: Some(err),
            });
            let Some(Line::Error(display)) = log.lines.pop() else {
                panic!("expected Line::Error");
            };
            assert_eq!(display.level, FailureLevel::Transient);
        }

        // 验证 retry_after 与 request_id 展示以及纯字符串回退。
        let rate_limited = FailureDisplay::from_event(
            "fallback".into(),
            Some(LlmError::RateLimited {
                retry_after: Some(Duration::from_secs(20)),
                request_id: Some("req-abc".into()),
                detail: "too many requests".into(),
            }),
        );
        assert_eq!(rate_limited.level, FailureLevel::Transient);
        assert_eq!(rate_limited.retry_after_secs, Some(20));
        assert_eq!(rate_limited.request_id.as_deref(), Some("req-abc"));
        let meta = rate_limited.metadata_line().unwrap();
        assert!(meta.contains("20 秒") && meta.contains("req-abc"), "{meta}");

        let http_502 = FailureDisplay::from_event(
            "fallback".into(),
            Some(LlmError::Http {
                status: 502,
                detail: "bad gateway".into(),
                request_id: Some("req-gw".into()),
            }),
        );
        assert_eq!(http_502.retry_after_secs, None);
        assert_eq!(
            http_502.metadata_line().as_deref(),
            Some("request_id: req-gw")
        );

        let plain = FailureDisplay::from_event("纯文本失败".into(), None);
        assert_eq!(plain.level, FailureLevel::ActionRequired);
        assert_eq!(plain.message, "纯文本失败");
        assert_eq!(plain.metadata_line(), None);
    }

    #[test]
    fn todo_updates_in_place_without_polluting_lines_and_replays_consistently() {
        let todo = |label: &str, status| TodoItem {
            label: label.into(),
            status,
        };
        let mut log = Timeline::default();
        log.apply(CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "重构待办".into(),
            }],
        });
        log.apply(CoreEvent::TodosChanged(vec![
            todo("梳理事件", TodoStatus::Running),
            todo("实现固定面板", TodoStatus::Pending),
        ]));
        assert_eq!(log.lines.len(), 1);
        assert_eq!(log.todos.len(), 2);
        assert!(log.todo_expanded);

        // 用户手动折叠后，后续原地更新不应强行重新展开。
        log.toggle_todo();
        assert!(!log.todo_expanded);
        log.apply(CoreEvent::TodosChanged(vec![
            todo("梳理事件", TodoStatus::Done),
            todo("实现固定面板", TodoStatus::Running),
        ]));
        assert_eq!(log.lines.len(), 1);
        assert!(!log.todo_expanded);
        assert_eq!(log.todos[0].status, TodoStatus::Done);
        assert_eq!(log.todos[1].status, TodoStatus::Running);

        // 等待回答跨轮续聊时，待办清单保留。
        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::WaitingForAnswer,
            duration_ms: None,
        });
        log.apply(CoreEvent::TurnStarted {
            input: vec![HistoryItem::UserText {
                text: "继续".into(),
            }],
        });
        assert_eq!(log.todos.len(), 2);

        // 正常完成且全部完成时，未手动折叠的面板自动收起为单行摘要。
        let mut done_log = Timeline::default();
        done_log.apply(CoreEvent::TurnStarted { input: vec![] });
        done_log.apply(CoreEvent::TodosChanged(vec![
            todo("一步", TodoStatus::Done),
            todo("二步", TodoStatus::Done),
        ]));
        assert!(done_log.todo_expanded);
        done_log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::Completed,
            duration_ms: Some(1200),
        });
        assert_eq!(done_log.todos.len(), 2);
        assert!(!done_log.todo_expanded);

        // 开启下一轮新任务时清空上一轮待办。
        done_log.apply(CoreEvent::TurnStarted { input: vec![] });
        assert!(done_log.todos.is_empty());

        // 中断轮次回放时将运行中的条目归回待办，并保持展开以便查看剩余项。
        let replayed = Timeline::replay(vec![TurnHistory {
            status: TurnStatus::Cancelled,
            duration_ms: None,
            items: vec![
                HistoryItem::UserText {
                    text: "检查".into(),
                },
                HistoryItem::Todo {
                    items: vec![
                        todo("步骤一", TodoStatus::Done),
                        todo("步骤二", TodoStatus::Running),
                    ],
                },
            ],
        }]);
        assert_eq!(replayed.lines.len(), 2); // 用户输入 + 中断提示，无 todo 消息行
        assert!(replayed.todo_expanded);
        assert_eq!(replayed.todos[0].status, TodoStatus::Done);
        assert_eq!(replayed.todos[1].status, TodoStatus::Pending);
    }

    #[test]
    fn duplicate_requests_and_spurious_finish_are_idempotent_in_timeline() {
        use goldbot_core::{ApprovalKind, Question};

        let approval = ApprovalRequest {
            id: ApprovalId(uuid::Uuid::new_v4()),
            kind: ApprovalKind::ShellCommand("cargo test".into()),
            worker_id: None,
            tool_call: ToolCallRecord {
                id: "call-1".into(),
                name: Some("shell".into()),
                title: "执行命令".into(),
                status: ToolStatus::InProgress,
                category: None,
                origin: ToolOrigin::Builtin,
                input: None,
                locations: vec![],
                outputs: vec![],
            },
        };
        let first_q = QuestionRequest {
            id: QuestionId(uuid::Uuid::new_v4()),
            question: Question {
                text: "问题 1".into(),
                options: vec!["甲".into()],
                allow_custom: false,
                recommended: false,
            },
        };
        let second_q = QuestionRequest {
            id: QuestionId(uuid::Uuid::new_v4()),
            question: Question {
                text: "问题 2".into(),
                options: vec!["乙".into()],
                allow_custom: false,
                recommended: false,
            },
        };
        let consent = McpConsentRequest {
            id: McpConsentId(uuid::Uuid::new_v4()),
            workspace: std::path::PathBuf::from("."),
            servers: vec!["demo".into()],
            config_paths: vec![],
        };

        let mut log = Timeline::default();
        // 轮次外忽略审批与提问，但保留会话级 MCP 授权请求且按 ID 去重。
        log.apply(CoreEvent::ApprovalRequested(approval.clone()));
        log.apply(CoreEvent::QuestionRequested(first_q.clone()));
        log.apply(CoreEvent::McpConsentRequested(consent.clone()));
        assert!(log.approvals.is_empty());
        assert!(log.question.is_none());
        assert_eq!(log.consent.as_ref().map(|c| c.id), Some(consent.id));
        log.consent = None;
        log.apply(CoreEvent::McpConsentRequested(consent));
        assert!(log.consent.is_none());

        log.apply(CoreEvent::TurnStarted { input: vec![] });
        log.apply(CoreEvent::ApprovalRequested(approval.clone()));
        log.apply(CoreEvent::ApprovalRequested(approval.clone()));
        assert_eq!(log.approvals.len(), 1);
        log.apply(CoreEvent::ApprovalCancelled { id: approval.id });
        log.apply(CoreEvent::ApprovalRequested(approval));
        assert!(log.approvals.is_empty());

        log.apply(CoreEvent::QuestionRequested(first_q.clone()));
        log.apply(CoreEvent::QuestionCancelled { id: first_q.id });
        log.apply(CoreEvent::QuestionRequested(second_q.clone()));
        log.apply(CoreEvent::QuestionRequested(first_q));
        assert_eq!(log.question.as_ref().map(|q| q.id), Some(second_q.id));

        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::Failed,
            duration_ms: None,
        });
        log.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::Failed,
            duration_ms: None,
        });
        assert_eq!(log.lines.len(), 1);
    }

    #[test]
    fn context_cleared_uses_structured_item_without_duplicate_note() {
        let structured = Timeline::replay(vec![TurnHistory {
            status: TurnStatus::ContextCleared,
            duration_ms: None,
            items: vec![HistoryItem::ContextCleared],
        }]);
        assert_eq!(structured.lines.len(), 1);
        assert!(matches!(&structured.lines[0], Line::Note(text) if text == "上下文已清空"));

        let bare = Timeline::replay(vec![TurnHistory {
            status: TurnStatus::ContextCleared,
            duration_ms: None,
            items: vec![],
        }]);
        assert_eq!(bare.lines.len(), 1);
        assert!(matches!(&bare.lines[0], Line::Note(text) if text == "上下文已清空"));

        let mut live = Timeline::default();
        live.apply(CoreEvent::HistoryAppended(HistoryItem::ContextCleared));
        live.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::ContextCleared,
            duration_ms: None,
        });
        assert_eq!(live.lines.len(), 1);
        assert!(matches!(&live.lines[0], Line::Note(text) if text == "上下文已清空"));

        live.apply(CoreEvent::TurnFinished {
            final_reply: None,
            status: TurnStatus::ContextCleared,
            duration_ms: None,
        });
        assert_eq!(live.lines.len(), 2);
        assert!(matches!(&live.lines[1], Line::Note(text) if text == "上下文已清空"));
    }
}
