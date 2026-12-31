//! 时间线中的子智能体 / 任务图状态机：派发去重、分组收展、实时进度与调度工具拦截。

use std::time::{Duration, Instant};

use goldbot_core::{
    ActivityState, AgentView, ToolCallRecord, ToolName, ToolStatus, ToolUpdateRecord, TurnStatus,
    WorkerEvent, WorkerMessageKind, WorkerPhase, WorkerReport, tool_action_verb,
};

use super::{Line, Row, Timeline};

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
    pub(super) since: Option<Instant>,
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

    pub(super) fn dispatch(&self) -> u32 {
        self.report.as_ref().map_or(0, |r| r.dispatch)
    }

    pub(super) fn transition(
        &mut self,
        state: ActivityState,
        report: Option<Box<WorkerReport>>,
        live: bool,
    ) {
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

    pub(super) fn interrupt(&mut self, state: ActivityState) {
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

impl Timeline {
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

    // 旧历史或被中断的轮次可能没有最后一条子任务回执，不能留下永远运行的行。
    pub(super) fn stop_workers(&mut self, status: TurnStatus) {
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

    pub(super) fn worker_head(&self, id: &str) -> Option<usize> {
        match self.lines.get(*self.workers.get(id)?)? {
            Line::Worker { view, .. } => Some(view.group_head),
            _ => None,
        }
    }

    /// 派发和等待回执包含调度协议和结果原文，公开的子任务事件已提供展示内容。
    pub(super) fn try_record_worker_command(&mut self, call: &ToolCallRecord) -> bool {
        if call.is_mcp() {
            return false;
        }
        let Some(name) = call.name.as_deref() else {
            return false;
        };
        if !ToolName::is_worker_control(name) {
            return false;
        }
        let count = match name {
            ToolName::SUB_AGENT => Some(self.workers.len()),
            ToolName::WAIT_AGENT => Some(0),
            _ => None,
        };
        self.worker_commands.insert(call.id.clone(), count);
        true
    }

    pub(super) fn try_finish_worker_command(&mut self, update: &ToolUpdateRecord) -> bool {
        if let Some(status @ (ToolStatus::Failed | ToolStatus::Completed)) = update.status
            && let Some(previous) = self.worker_commands.remove(&update.id)
        {
            // 无对应节点的失败仍需反馈，例如任务图校验未通过。
            if status == ToolStatus::Failed && previous.is_none_or(|n| self.workers.len() == n) {
                self.push(Line::Note("子任务操作失败".into()));
            }
            return true;
        }
        false
    }

    pub(super) fn append_worker(
        &mut self,
        id: String,
        title: String,
        state: ActivityState,
        report: Option<Box<WorkerReport>>,
    ) {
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

    pub(super) fn append_worker_detail(&mut self, id: String, dispatch: u32, detail: WorkerEvent) {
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

    pub(super) fn apply_agents_changed(&mut self, agents: Vec<AgentView>) {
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
}
