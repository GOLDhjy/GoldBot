//! 执行器仅服务当前轮次，只有已收取的动态成员可留在同一会话中。

mod continuity;

use std::collections::{BTreeMap, HashMap, VecDeque};

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::{
    sync::mpsc,
    task::{Id, JoinError, JoinSet},
    time::Instant,
};

use super::{
    Activity, AgentView, Job, Mailbox, SubAgentResult, SubAgentStatus, WorkerConfig, WorkerRequest,
    WorkerReview, worker,
};
use crate::cancel::TurnCancel;
use crate::session::{
    ActivityState, HistoryEvent, WorkerEvent, WorkerFailure, WorkerMessageKind, WorkerPhase,
    WorkerReport,
};
use crate::types::{AgentIdentity, ToolName, tool_action_verb};

const DEFAULT_PARALLEL_AGENTS: usize = 8;
const MAX_PARALLEL_AGENTS: usize = 32;
const MAX_HISTORY: usize = 80;

struct Agent {
    runtime_id: uuid::Uuid,
    identity: AgentIdentity,
    /// 空闲轮数。None 表示属于当前轮，Some 表示仅保留待续派上下文。
    idle_turns: Option<u8>,
    report: WorkerReport,
    open_calls: Vec<String>,
    view: AgentView,
    dynamic: bool,
    claimed: bool,
    cancel: TurnCancel,
    mailbox: Option<Mailbox>,
    result: Option<SubAgentResult>,
    started: Instant,
    last_activity: Instant,
    tool_started: Option<Instant>,
    scanned_files: usize,
}

impl Agent {
    fn resumable(&self) -> bool {
        self.dynamic && self.result.as_ref().is_some_and(|r| !r.messages.is_empty())
    }

    fn set_phase(&mut self, phase: WorkerPhase) {
        self.report.phase = phase;
        self.view.phase = phase;
        self.view.status = phase.label();
    }

    fn start(&mut self) {
        self.started = Instant::now();
        self.last_activity = self.started;
        self.report.runs = self.report.runs.saturating_add(1);
        self.set_phase(WorkerPhase::Running);
    }

    fn elapsed_ms(&self) -> u64 {
        let mut total = self.report.elapsed_ms;
        if self.report.phase.is_running() {
            total = total.saturating_add(self.started.elapsed().as_millis() as u64);
        }
        total
    }

    fn snapshot(&self) -> AgentView {
        let mut view = self.view.clone();
        view.resumable = self.resumable();
        view.report = Some(Box::new(WorkerReport {
            elapsed_ms: self.elapsed_ms(),
            ..self.report.clone()
        }));
        view
    }

    fn detail(&mut self, detail: WorkerEvent) -> HistoryEvent {
        match &detail {
            WorkerEvent::ToolStarted { call_id, .. } => self.open_calls.push(call_id.clone()),
            WorkerEvent::ToolFinished { call_id, .. } => self.open_calls.retain(|id| id != call_id),
            _ => {}
        }
        HistoryEvent::WorkerDetail {
            id: self.runtime_id.to_string(),
            dispatch: self.report.dispatch,
            detail,
        }
    }

    fn activity(&self, state: ActivityState) -> HistoryEvent {
        HistoryEvent::Worker {
            id: self.runtime_id.to_string(),
            title: self.view.title.clone(),
            state,
            report: Some(Box::new(self.report.clone())),
        }
    }
}

impl AgentView {
    /// 只恢复最后一轮的面板快照，不重建任务、收件箱或模型上下文。
    pub fn from_history(events: &[HistoryEvent]) -> Vec<Self> {
        let mut indices = HashMap::new();
        let mut views = Vec::new();
        for event in events {
            let id = match event {
                HistoryEvent::Worker { id, .. } | HistoryEvent::WorkerDetail { id, .. } => id,
                _ => continue,
            };
            let index = *indices.entry(id).or_insert_with(|| {
                let index = views.len();
                views.push(Self {
                    id: index as u64 + 1,
                    worker_id: id.clone(),
                    title: "子任务".into(),
                    status: WorkerPhase::Incomplete.label(),
                    phase: WorkerPhase::Incomplete,
                    ..Self::default()
                });
                index
            });
            let view = &mut views[index];
            match event {
                HistoryEvent::Worker {
                    title,
                    state,
                    report,
                    ..
                } => {
                    view.title = Self::label(title, 120);
                    view.report = report.clone();
                    view.phase = match state {
                        ActivityState::Running => {
                            view.context_usage = None;
                            view.record(if view.history.is_empty() {
                                "开始工作"
                            } else {
                                "继续工作"
                            });
                            WorkerPhase::Incomplete
                        }
                        ActivityState::Completed => WorkerPhase::Completed,
                        ActivityState::Failed => WorkerPhase::Failed,
                        ActivityState::Cancelled => WorkerPhase::Cancelled,
                    };
                    if !matches!(state, ActivityState::Running) {
                        if let Some(report) = &view.report {
                            view.phase = report.phase;
                        }
                        view.status = view.phase.label();
                        view.record(view.status);
                    } else {
                        view.status = view.phase.label();
                        // 历史只有登记没有结束回执时，不能把初始零值当作最终统计。
                        view.report = None;
                    }
                }
                HistoryEvent::WorkerDetail { detail, .. } => match detail {
                    WorkerEvent::Usage { used, size } => view.context_usage = Some((*used, *size)),
                    WorkerEvent::ToolStarted { name, target, .. } => {
                        let target = target.as_deref().map(|s| Self::label(s, 36));
                        let line = view.tool_line(name, target.as_deref());
                        view.record(&line);
                    }
                    WorkerEvent::ToolFinished { .. } | WorkerEvent::Message { .. } => {}
                },
                _ => unreachable!(),
            }
        }
        views
    }

    fn label(text: &str, limit: usize) -> String {
        text.chars()
            .filter(|c| !c.is_control())
            .take(limit)
            .collect()
    }

    fn tool_line(&mut self, name: &str, target: Option<&str>) -> String {
        self.tools += 1;
        self.commands += usize::from(name == ToolName::SHELL);
        let verb = tool_action_verb(name).unwrap_or("调用工具");
        match target {
            Some(target) => format!("{verb} {target}"),
            None => verb.to_owned(),
        }
    }

    fn record(&mut self, line: &str) {
        if self.history.len() >= MAX_HISTORY {
            self.history.remove(0);
        }
        self.history.push(line.to_owned());
    }

    fn activity(&mut self, event: Activity) {
        let text = match event {
            Activity::Detail(_)
            | Activity::Review(_)
            | Activity::Scan(_)
            | Activity::Receipt(_) => return,
            Activity::Retrying => {
                self.current = "重试模型请求".into();
                return;
            }
            Activity::Thinking => {
                self.current = "等待模型响应".into();
                return;
            }
            Activity::Message => "已接收补充指令".to_owned(),
            Activity::Tool(name, target) => self.tool_line(name, target.as_deref()),
        };
        self.record(&text);
        self.current = text;
    }
}

struct Queued {
    id: u64,
    job: Job,
    inbox: mpsc::UnboundedReceiver<String>,
}

pub(crate) struct Manager {
    parallel_limit: usize,
    last_id: u64,
    agents: BTreeMap<u64, Agent>,
    queue: VecDeque<Queued>,
    workers: JoinSet<SubAgentResult>,
    pending_joined: VecDeque<Result<(Id, SubAgentResult), JoinError>>,
    running: HashMap<Id, u64>,
    completed: VecDeque<u64>,
    events: mpsc::UnboundedSender<(u64, Activity)>,
    receiver: mpsc::UnboundedReceiver<(u64, Activity)>,
    dirty: bool,
    notices: Vec<String>,
    transitions: Vec<HistoryEvent>,
    reviews: VecDeque<(uuid::Uuid, Box<WorkerReview>)>,
}

impl Default for Manager {
    fn default() -> Self {
        let value = crate::credentials::resolve_env("GOLDBOT_MAX_PARALLEL_AGENTS");
        Self::with_parallel_limit(value.as_deref())
    }
}

impl Manager {
    pub(in crate::agent) fn with_parallel_limit(value: Option<&str>) -> Self {
        // 同一轮的动态子代理和 DAG 节点共用名额，零值会导致队列永远无法启动。
        let parallel_limit = value
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_PARALLEL_AGENTS)
            .min(MAX_PARALLEL_AGENTS);
        let (events, receiver) = mpsc::unbounded_channel();
        Self {
            parallel_limit,
            last_id: 0,
            agents: BTreeMap::new(),
            queue: VecDeque::new(),
            workers: JoinSet::new(),
            pending_joined: VecDeque::new(),
            running: HashMap::new(),
            completed: VecDeque::new(),
            events,
            receiver,
            dirty: false,
            notices: Vec::new(),
            transitions: Vec::new(),
            reviews: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn reserve(&mut self, title: String, dynamic: bool) -> u64 {
        self.register(
            title,
            WorkerReport {
                group_id: uuid::Uuid::new_v4().to_string(),
                node: (!dynamic).then(|| "test".into()),
                ..Default::default()
            },
        )
    }

    pub(crate) fn register(&mut self, title: String, mut report: WorkerReport) -> u64 {
        self.last_id += 1;
        let id = self.last_id;
        report.dispatch = 1;
        let title = AgentView::label(&title, 120);
        let runtime_id = uuid::Uuid::new_v4();
        // 公开标签与原有标题采用相同的边界，不复制任务正文或指令。
        for name in report
            .node
            .iter_mut()
            .chain(&mut report.dependencies)
            .chain(&mut report.waiting_for)
        {
            *name = AgentView::label(name, 120);
        }
        report.role = report
            .role
            .map(|role| AgentView::label(&role, 120))
            .filter(|role| !role.is_empty());
        let view = AgentView {
            id,
            worker_id: runtime_id.to_string(),
            title,
            status: report.phase.label(),
            phase: report.phase,
            active: true,
            ..Default::default()
        };
        self.agents.insert(
            id,
            Agent {
                runtime_id,
                identity: AgentIdentity::default(),
                idle_turns: None,
                open_calls: Vec::new(),
                view,
                dynamic: report.node.is_none(),
                report,
                claimed: false,
                cancel: TurnCancel::default(),
                mailbox: None,
                result: None,
                started: Instant::now(),
                last_activity: Instant::now(),
                tool_started: None,
                scanned_files: 0,
            },
        );
        self.transitions
            .push(self.agents[&id].activity(ActivityState::Running));
        self.dirty = true;
        id
    }

    pub(crate) fn release_dependency(&mut self, id: u64, name: &str) {
        if let Some(agent) = self.agents.get_mut(&id) {
            let name = AgentView::label(name, 120);
            if let Some(i) = agent.report.waiting_for.iter().position(|dep| dep == &name) {
                agent.report.waiting_for.remove(i);
                self.dirty = true;
            }
        }
    }

    pub(crate) fn queue(&mut self, id: u64, job: Job) {
        let agent = self.agents.get_mut(&id).expect("子代理已登记");
        if agent.dynamic && job.context.is_empty() {
            agent.identity = job.identity.clone();
        }
        let (tx, inbox) = Mailbox::channel();
        agent.mailbox = Some(tx);
        agent.set_phase(WorkerPhase::Queued);
        agent.report.failure = None;
        agent.view.current.clear();
        if !agent.view.active {
            // 同轮续派同样要等待本次预算快照，不能沿用上一派发的上下文占用。
            agent.view.context_usage = None;
            agent.report.dispatch = agent.report.dispatch.saturating_add(1);
            self.transitions
                .push(agent.activity(ActivityState::Running));
        }
        agent.view.active = true;
        agent.started = Instant::now();
        agent.last_activity = agent.started;
        agent.claimed = false;
        agent.cancel = TurnCancel::default();
        self.queue.push_back(Queued { id, job, inbox });
        self.dirty = true;
    }

    pub(crate) fn busy(&self) -> bool {
        !self.queue.is_empty() || !self.workers.is_empty() || !self.pending_joined.is_empty()
    }

    pub(in crate::agent) fn has_running_workers(&self) -> bool {
        !self.workers.is_empty()
    }

    pub(in crate::agent) fn has_pending_joined(&self) -> bool {
        !self.pending_joined.is_empty()
    }

    pub(in crate::agent) fn has_pending_review(&self) -> bool {
        self.reviews.iter().any(|(_, review)| !review.expired())
    }

    pub(crate) fn can_start(&self) -> bool {
        !self.queue.is_empty() && self.workers.len() < self.parallel_limit
    }

    pub(crate) fn start_ready(&mut self, config: &WorkerConfig, parent: &TurnCancel) {
        while self.can_start() && !parent.is_cancelled() {
            let Some(Queued { id, job, inbox }) = self.queue.pop_front() else {
                break;
            };
            let agent = self.agents.get_mut(&id).expect("子代理已登记");
            agent.start();
            agent.view.record(if job.context.is_empty() {
                "开始工作"
            } else {
                "继续工作"
            });
            let request = WorkerRequest {
                id,
                job,
                cancel: agent.cancel.clone(),
                parent_cancel: parent.clone(),
                mailbox: agent.mailbox.clone().expect("排队时已创建收件箱"),
                inbox,
                events: self.events.clone(),
            };
            let mut config = config.clone();
            config.file_edits.scope_worker(agent.runtime_id);
            let handle = self.workers.spawn(worker::run(request, config));
            self.running.insert(handle.id(), id);
            self.dirty = true;
        }
    }

    fn apply_activity(&mut self, id: u64, event: Activity) {
        if let Some(agent) = self.agents.get_mut(&id) {
            agent.last_activity = Instant::now();
            // 进度只用于本轮监督，不写入回放，也不为每次计数复制整个活动面板。
            if let Activity::Scan(count) = event {
                agent.scanned_files = agent.scanned_files.max(count);
                return;
            }
            if agent.report.phase.is_running() && agent.report.phase != WorkerPhase::Cancelling {
                match event {
                    Activity::Retrying => agent.set_phase(WorkerPhase::Retrying),
                    Activity::Thinking | Activity::Detail(WorkerEvent::ToolStarted { .. }) => {
                        agent.set_phase(WorkerPhase::Running);
                    }
                    _ => {}
                }
            }
            if let Activity::Receipt(tokens) = event {
                agent.report.usage.record(tokens);
            } else if let Activity::Review(review) = event {
                agent.view.current = "等待工具确认".into();
                self.reviews.push_back((agent.runtime_id, review));
            } else if let Activity::Detail(detail) = event {
                match &detail {
                    WorkerEvent::Usage { used, size } => {
                        agent.view.context_usage = Some((*used, *size))
                    }
                    WorkerEvent::ToolStarted { .. } => {
                        agent.tool_started = Some(agent.last_activity);
                        agent.scanned_files = 0;
                    }
                    WorkerEvent::ToolFinished { .. } => {
                        agent.tool_started = None;
                        agent.scanned_files = 0;
                    }
                    WorkerEvent::Message { .. } => {}
                }
                self.transitions.push(agent.detail(detail));
            } else {
                agent.view.activity(event);
            }
            self.dirty = true;
        }
    }

    fn activities(&mut self) {
        while let Ok((id, event)) = self.receiver.try_recv() {
            self.apply_activity(id, event);
        }
    }

    /// 事件驱动等待子代理产生活动、审批请求或结束。全部分支取消安全。
    pub(in crate::agent) async fn wait_next(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            Some(joined) = self.workers.join_next_with_id() => {
                self.pending_joined.push_back(joined);
            }
            Some((id, event)) = self.receiver.recv() => {
                self.apply_activity(id, event);
            }
        }
    }

    pub(in crate::agent) fn next_review(&mut self) -> Option<(uuid::Uuid, Box<WorkerReview>)> {
        while let Some((id, review)) = self.reviews.pop_front() {
            if !review.expired() {
                return Some((id, review));
            }
        }
        None
    }

    fn joined(&mut self, joined: Result<(Id, SubAgentResult), JoinError>) -> u64 {
        // 已结束的任务不会再发送事件，先消费最后的工具计数再发布完成状态。
        self.activities();
        let (key, result) = joined.unwrap_or_else(|err| {
            let reason = "子代理异常退出";
            (
                err.id(),
                SubAgentResult::stopped(
                    SubAgentStatus::Failed(WorkerFailure::WorkerExit, reason.into()),
                    reason,
                ),
            )
        });
        let id = self.running.remove(&key).expect("后台任务已登记");
        self.finish(id, result);
        id
    }

    pub(super) fn poll(&mut self) -> Vec<u64> {
        self.activities();
        let mut finished = Vec::new();
        while let Some(joined) = self.pending_joined.pop_front() {
            finished.push(self.joined(joined));
        }
        while let Some(joined) = self.workers.try_join_next_with_id() {
            finished.push(self.joined(joined));
        }
        finished
    }

    pub(crate) fn finish(&mut self, id: u64, mut result: SubAgentResult) {
        let agent = self.agents.get_mut(&id).expect("子代理已登记");
        // 复用活动面板已过滤的记录，不向主代理转发原始命令、文件内容或模型错误。
        if matches!(
            result.status,
            SubAgentStatus::Incomplete(_) | SubAgentStatus::NoSummary
        ) && agent.view.tools > 0
        {
            let history = &agent.view.history;
            let recent = &history[history.len().saturating_sub(5)..];
            result.output.push_str("\n最近活动：");
            result.output.push_str(&recent.join("、"));
        }
        agent.mailbox = None;
        agent.view.active = false;
        agent.last_activity = Instant::now();
        agent.tool_started = None;
        agent.scanned_files = 0;
        agent.view.current.clear();
        agent.report.elapsed_ms = match result.duration {
            Some(elapsed) => agent
                .report
                .elapsed_ms
                .saturating_add(elapsed.as_millis() as u64),
            None => agent.elapsed_ms(),
        };
        agent.set_phase(result.status.phase());
        if let SubAgentStatus::Failed(cause, _) = result.status {
            agent.report.failure = Some(cause);
        }
        let state = match result.status {
            SubAgentStatus::Completed => ActivityState::Completed,
            SubAgentStatus::Cancelled | SubAgentStatus::Skipped => ActivityState::Cancelled,
            _ => ActivityState::Failed,
        };
        // 取消或异常退出也要配对所有已经展示的调用，再宣布子会话空闲。
        for call_id in std::mem::take(&mut agent.open_calls) {
            self.transitions
                .push(agent.detail(WorkerEvent::ToolFinished {
                    call_id,
                    exit_code: -1,
                    summary: format!("子任务{}", agent.view.status),
                }));
        }
        // 仅完整或主动标为未完成的模型正文进入答复区。给主代理的诊断与最近活动单独处理。
        let reply = match &result.status {
            SubAgentStatus::Completed => Some((WorkerMessageKind::Final, &result.output)),
            SubAgentStatus::Incomplete(text) => Some((WorkerMessageKind::Incomplete, text)),
            _ => None,
        };
        if let Some((kind, text)) = reply
            && !text.trim().is_empty()
        {
            self.transitions.push(agent.detail(WorkerEvent::Message {
                kind,
                text: text.clone(),
            }));
        }
        self.transitions.push(agent.activity(state));
        agent.view.record(agent.view.status);
        self.notices
            .push(format!("子任务 {} {}", agent.view.title, agent.view.status));
        if agent.dynamic {
            self.completed.push_back(id);
        } else {
            // DAG 节点不会恢复，立即释放工具上下文。
            result.messages = Vec::new();
        }
        agent.result = Some(result);
        self.dirty = true;
    }

    pub(crate) fn result(&self, id: u64) -> Option<&SubAgentResult> {
        self.agents.get(&id)?.result.as_ref()
    }

    pub(super) fn check_dynamic(&self, id: u64) -> Result<()> {
        ensure!(
            self.agents.get(&id).is_some_and(|a| a.dynamic),
            "当前会话没有该子智能体或其上下文已失效，请用 list_agents 确认可用成员"
        );
        Ok(())
    }

    pub(super) fn send(&self, id: u64, message: String) -> Result<()> {
        self.check_dynamic(id)?;
        let agent = &self.agents[&id];
        ensure!(!agent.cancel.is_cancelled(), "子代理正在停止或已停止");
        ensure!(
            agent
                .mailbox
                .as_ref()
                .is_some_and(|tx| tx.send(message).is_ok()),
            "子代理已结束或正在结束，请收到结果后使用 resume_agent"
        );
        Ok(())
    }

    pub(super) fn check_wait(&self, id: u64) -> Result<()> {
        self.check_dynamic(id)?;
        ensure!(
            !self.agents[&id].claimed,
            "该次结果已领取，后续任务请用 resume_agent"
        );
        Ok(())
    }

    pub(super) fn resume(
        &mut self,
        id: u64,
        prompt: String,
        group: String,
        description: Option<&str>,
    ) -> Result<()> {
        self.check_dynamic(id)?;
        let agent = self.agents.get_mut(&id).context("子代理不存在")?;
        let result = agent
            .result
            .as_mut()
            .context("子代理仍在运行，请使用 send_message")?;
        // 本批工具可能在成员刚结束时请求续派。先交付上一派发，不能覆盖待报结果。
        ensure!(
            agent.claimed,
            "本次结果将在工具批次结束后送达，请核对后再续派"
        );
        ensure!(!result.messages.is_empty(), "子代理没有可恢复的上下文");
        let context = std::mem::take(&mut result.messages);
        agent.result = None;
        agent.report.group_id = group;
        let refresh = agent.idle_turns.take().is_some();
        let identity = agent.identity.clone();
        if let Some(label) = description {
            agent.view.title = AgentView::label(&identity.title(label), 120);
        }
        self.queue(
            id,
            Job {
                prompt,
                context,
                identity,
                refresh,
                ..Default::default()
            },
        );
        Ok(())
    }

    pub(crate) fn has_unclaimed(&self) -> bool {
        self.agents.values().any(|a| a.dynamic && !a.claimed)
    }

    pub(super) fn next_completed(&self) -> Option<u64> {
        self.completed.front().copied()
    }

    pub(super) fn collect(&mut self, id: u64) -> Option<(bool, String)> {
        let agent = self.agents.get_mut(&id)?;
        if agent.claimed {
            return None;
        }
        let result = agent.result.as_ref()?;
        agent.claimed = true;
        if self.completed.front() == Some(&id) {
            self.completed.pop_front();
        } else {
            self.completed.retain(|v| *v != id);
        }
        Some((
            !result.success(),
            json!({
                "agent_id":id, "worker_id":agent.view.worker_id, "dispatch":agent.report.dispatch,
                "status":agent.view.status, "output":result.output,
            })
            .to_string(),
        ))
    }

    /// 与显式等待共用同一个领取点。图节点不进入完成队列。
    pub(in crate::agent) fn take_reports(&mut self) -> Option<String> {
        let mut reports = Vec::new();
        while let Some(id) = self.next_completed() {
            let (_, report) = self.collect(id).expect("完成队列只保存待领取的动态结果");
            reports.push(report);
        }
        (!reports.is_empty()).then(|| reports.join("\n"))
    }

    pub(crate) fn resumable_workers(&self) -> Vec<String> {
        self.agents
            .values()
            .filter(|a| a.resumable())
            .map(|a| a.view.worker_id.clone())
            .collect()
    }

    pub(super) fn list(&self) -> serde_json::Value {
        let now = Instant::now();
        self.agents
            .values()
            .filter(|a| a.dynamic)
            .map(|a| {
                let view = &a.view;
                let end = if view.active { now } else { a.last_activity };
                json!({
                    "agent_id":view.id, "description":view.title, "status":view.status,
                    "activity":view.current, "tools":view.tools, "commands":view.commands,
                    "collected":a.claimed, "resumable":a.resumable(),
                    "worker_id":view.worker_id, "dispatch":a.report.dispatch,
                    "elapsed_ms":(end - a.started).as_millis(),
                    "idle_ms":(end - a.last_activity).as_millis(),
                    "tool_ms":a.tool_started.map(|start| (end - start).as_millis()),
                    "scanned_files":a.scanned_files,
                })
            })
            .collect()
    }

    pub(super) fn waiting(&self) -> String {
        json!({"status":"waiting", "agents":self.list()}).to_string()
    }

    pub(crate) fn snapshot(&mut self) -> Option<Vec<AgentView>> {
        std::mem::take(&mut self.dirty).then(|| {
            self.agents
                .values()
                .filter(|a| a.idle_turns.is_none())
                .map(Agent::snapshot)
                .collect()
        })
    }

    pub(crate) fn notices(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notices)
    }

    pub(crate) fn transitions(&mut self) -> Vec<HistoryEvent> {
        std::mem::take(&mut self.transitions)
    }

    pub(super) fn cancel_one(&mut self, id: u64) -> Result<()> {
        self.check_dynamic(id)?;
        ensure!(self.agents[&id].view.active, "子代理已结束");
        self.queue.retain(|q| q.id != id);
        self.stop(id);
        Ok(())
    }

    fn stop(&mut self, id: u64) {
        let agent = self.agents.get_mut(&id).expect("子代理已登记");
        agent.cancel.cancel();
        if self.running.values().any(|v| *v == id) {
            agent.set_phase(WorkerPhase::Cancelling);
            self.dirty = true;
        } else {
            self.finish(
                id,
                SubAgentResult::stopped(SubAgentStatus::Cancelled, "子任务已取消"),
            );
        }
    }

    pub(super) fn cancel_all(&mut self) {
        self.queue.clear();
        self.reviews.clear();
        let active: Vec<_> = self
            .agents
            .values()
            .filter(|a| a.view.active)
            .map(|a| a.view.id)
            .collect();
        for id in active {
            self.stop(id);
        }
    }

    pub(crate) async fn drain(&mut self) {
        while let Some(joined) = self.pending_joined.pop_front() {
            self.joined(joined);
        }
        while let Some(joined) = self.workers.join_next_with_id().await {
            self.joined(joined);
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        for agent in self.agents.values() {
            agent.cancel.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::state::test_state;
    use crate::agent::sub_agent::WorkerPermit;
    use crate::agent::tool_runner::{poll_subagents, resolve_command};
    use crate::types::{AgentAction, AgentEvent, CommandReply, LlmAction};

    #[tokio::test]
    async fn terminal_confirmation_routes_only_to_the_waiting_worker() {
        let (_dir, mut app) = test_state();
        let mut events = VecDeque::new();
        let id = app.subagents.manager.reserve("运行检查".into(), true);
        app.subagents
            .manage(
                AgentAction::Wait {
                    agent_id: Some(id),
                    timeout_ms: None,
                },
                &mut app.batch,
            )
            .unwrap();
        for decision in [
            Some(CommandReply::Skip),
            Some(CommandReply::Run),
            Some(CommandReply::Revise("重新规划".into())),
            None,
        ] {
            let (reply, rx) = tokio::sync::oneshot::channel();
            let request = WorkerReview {
                action: LlmAction::Shell {
                    command: "echo test > report.txt".into(),
                },
                call_id: "worker".into(),
                cancel: TurnCancel::default(),
                files: app.file_edits.fork(),
                reply,
            };
            app.subagents
                .manager
                .events
                .send((id, Activity::Review(Box::new(request))))
                .unwrap();
            poll_subagents(&mut app, &mut events);
            assert!(
                matches!(events.back(), Some(AgentEvent::NeedsConfirmation { command, .. }) if command == "echo test > report.txt")
            );
            let Some(decision) = decision else {
                drop(rx);
                poll_subagents(&mut app, &mut events);
                assert!(app.pending_confirm.is_none() && app.subagents.pending_command.is_none());
                continue;
            };
            let allowed = matches!(decision, CommandReply::Run);
            let revised = matches!(decision, CommandReply::Revise(_));
            resolve_command(&mut app, &mut events, decision);
            let (_, permit) = rx.await.unwrap();
            assert_eq!(
                matches!(permit, Ok(WorkerPermit::Run { auto: false, .. })),
                allowed
            );
            assert_eq!(
                matches!(permit, Ok(WorkerPermit::Revise(note)) if note == "重新规划"),
                revised
            );
            assert!(!app.shell_task_running && app.pending_confirm.is_none());
        }
    }

    #[test]
    fn parallel_limit_defaults_to_eight_and_caps_valid_values_at_thirty_two() {
        for value in [None, Some(""), Some("0"), Some("-1"), Some("invalid")] {
            assert_eq!(Manager::with_parallel_limit(value).parallel_limit, 8);
        }
        for (value, expected) in [("1", 1), (" 12 ", 12), ("32", 32), ("33", 32)] {
            let manager = Manager::with_parallel_limit(Some(value));
            assert_eq!(manager.parallel_limit, expected);
        }
    }

    #[tokio::test]
    async fn queue_limits_parallelism_and_never_runs_a_cancelled_job() {
        let (_dir, app) = test_state();
        let mut config = WorkerConfig::new(
            reqwest::Client::new(),
            &app.session,
            Default::default(),
            app.file_edits.fork(),
            app.profile,
        );
        // 零步任务无需发起模型请求，但仍经过真实的任务调度与回收流程。
        config.max_steps = 0;
        let mut manager = Manager::with_parallel_limit(Some("3"));
        let mut ids = Vec::new();
        for i in 0..5 {
            let id = manager.reserve(format!("任务 {i}"), i % 2 != 0);
            manager.queue(id, Job::default());
            ids.push(id);
        }
        manager.start_ready(&config, &app.turn_cancel);
        assert_eq!(manager.workers.len(), 3);
        assert_eq!(manager.queue.len(), 2);
        let waiting = ids[3];
        let active = manager.snapshot().unwrap();
        let statuses: Vec<_> = active
            .iter()
            .map(|v| v.report.as_ref().unwrap().phase)
            .collect();
        assert_eq!(
            statuses,
            [
                WorkerPhase::Running,
                WorkerPhase::Running,
                WorkerPhase::Running,
                WorkerPhase::Queued,
                WorkerPhase::Queued
            ]
        );
        manager.send(waiting, "准备".into()).unwrap();
        manager.cancel_one(waiting).unwrap();
        assert!(manager.send(waiting, "迟到的消息".into()).is_err());
        assert!(!manager.can_start());
        manager.drain().await;
        assert!(manager.can_start());
        manager.start_ready(&config, &app.turn_cancel);
        assert_eq!(manager.workers.len(), 1);
        manager.drain().await;
        assert!(!manager.busy());
        let agent = &manager.agents[&waiting];
        assert_eq!(agent.view.status, "已取消");
        assert_eq!(agent.report.phase, WorkerPhase::Cancelled);
        assert_eq!((agent.report.runs, agent.report.elapsed_ms), (0, 0));
        assert!(!agent.view.history.iter().any(|text| text == "开始工作"));
        assert!(!app.turn_cancel.is_cancelled());
    }

    #[tokio::test]
    async fn worker_panic_is_reported_and_can_be_collected() {
        let mut manager = Manager::default();
        let id = manager.reserve("异常节点".into(), true);
        let task = manager.workers.spawn(async { panic!("模拟内部异常") });
        manager.running.insert(task.id(), id);
        manager.drain().await;
        assert_eq!(manager.next_completed(), Some(id));
        let (failed, output) = manager.collect(id).unwrap();
        assert!(failed && output.contains("异常退出"));
        assert!(!output.contains("模拟内部异常"));
        let saved = manager.transitions();
        assert!(
            matches!(saved.last(), Some(HistoryEvent::Worker { report: Some(report), .. }) if report.failure == Some(WorkerFailure::WorkerExit))
        );
        assert!(
            !serde_json::to_string(&saved)
                .unwrap()
                .contains("模拟内部异常")
        );
        assert!(!manager.has_unclaimed());
        assert_eq!(manager.next_completed(), None);
    }

    #[test]
    fn resumes_keep_one_id_and_only_sum_real_runs_and_receipts() {
        use crate::agent::provider::Message;
        use std::time::Duration;
        let mut manager = Manager::with_parallel_limit(None);
        let id = manager.reserve("检查".into(), true);
        manager.agents.get_mut(&id).unwrap().start();
        manager.apply_activity(id, Activity::Receipt(None));
        manager.apply_activity(id, Activity::Retrying);
        let view = manager.snapshot().unwrap().pop().unwrap();
        assert_eq!(view.report.unwrap().phase, WorkerPhase::Retrying);
        manager.apply_activity(id, Activity::Receipt(Some(19)));
        manager.apply_activity(
            id,
            Activity::Detail(WorkerEvent::Usage { used: 12, size: 20 }),
        );
        let mut partial =
            SubAgentResult::stopped(SubAgentStatus::Incomplete("部分".into()), "部分");
        partial.messages.push(Message::user("私有指令"));
        partial.duration = Some(Duration::from_millis(350));
        manager.finish(id, partial);
        assert!(
            manager
                .resume(id, "过早续派".into(), "第二批".into(), None)
                .is_err()
        );
        let first: serde_json::Value =
            serde_json::from_str(&manager.take_reports().unwrap()).unwrap();
        assert_eq!(first["dispatch"], 1);
        assert_eq!(first["output"], "部分");
        assert!(manager.collect(id).is_none());
        manager
            .resume(id, "私有补充".into(), "第二批".into(), Some("核对结果"))
            .unwrap();
        let resumed = manager.snapshot().unwrap().pop().unwrap();
        let report = resumed.report.unwrap();
        assert_eq!(resumed.worker_id, view.worker_id);
        assert_eq!(resumed.title, "核对结果");
        assert!(resumed.context_usage.is_none());
        assert_eq!(
            (report.phase, report.elapsed_ms),
            (WorkerPhase::Queued, 350)
        );
        manager.agents.get_mut(&id).unwrap().start();
        manager.apply_activity(id, Activity::Receipt(Some(4)));
        let mut result = SubAgentResult::stopped(SubAgentStatus::Completed, "公开结果");
        result.duration = Some(Duration::from_millis(17));
        manager.finish(id, result);
        let second: serde_json::Value =
            serde_json::from_str(&manager.take_reports().unwrap()).unwrap();
        assert_eq!(second["dispatch"], 2);
        assert_eq!(second["worker_id"], first["worker_id"]);
        assert_eq!(second["output"], "公开结果");
        assert!(manager.take_reports().is_none());
        let saved = serde_json::to_string(&manager.transitions()).unwrap();
        assert!(!saved.contains("私有"));
        let decoded: Vec<HistoryEvent> = serde_json::from_str(&saved).unwrap();
        let restored: Vec<_> = decoded
            .iter()
            .map(|event| crate::HistoryItem::from_event(event).to_history_event())
            .collect();
        let replies: Vec<_> = restored
            .iter()
            .filter_map(|event| match event {
                HistoryEvent::WorkerDetail {
                    detail: WorkerEvent::Message { kind, text },
                    dispatch,
                    ..
                } => Some((*dispatch, *kind, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            replies,
            [
                (1, WorkerMessageKind::Incomplete, "部分"),
                (2, WorkerMessageKind::Final, "公开结果")
            ]
        );
        let replay = AgentView::from_history(&restored);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].worker_id, view.worker_id);
        assert!(replay[0].context_usage.is_none());
        assert_eq!(replay[0].report.as_ref().unwrap().dispatch, 2);
        let report = replay[0].report.as_ref().unwrap();
        assert_eq!(
            (report.phase, report.runs, report.elapsed_ms),
            (WorkerPhase::Completed, 2, 367)
        );
        assert_eq!(
            report.usage,
            crate::usage::Counts {
                tokens: 23,
                reported: 2,
                missing: 1
            }
        );
    }

    #[test]
    fn legacy_worker_has_unknown_usage_and_no_guessed_group() {
        let event: HistoryEvent = serde_json::from_value(json!({
            "event":"worker","id":"old","title":"检查","state":"completed"
        }))
        .unwrap();
        assert!(AgentView::from_history(&[event])[0].report.is_none());
        let legacy: HistoryEvent = serde_json::from_value(json!({
            "event":"worker_detail", "id":"old","detail":{"type":"message","text":"旧记录"}
        }))
        .unwrap();
        assert!(matches!(
            legacy,
            HistoryEvent::WorkerDetail { dispatch: 0, .. }
        ));
        let message: WorkerEvent =
            serde_json::from_value(json!({"type":"message","text":"旧摘要"})).unwrap();
        assert!(matches!(
            message,
            WorkerEvent::Message {
                kind: WorkerMessageKind::Progress,
                ..
            }
        ));
    }

    #[test]
    fn replay_groups_resumed_workers_and_keeps_incomplete_snapshots_inactive() {
        let state = |id: &str, state| HistoryEvent::Worker {
            id: id.into(),
            report: None,
            title: format!("检查\x1b{id}"),
            state,
        };
        let tool = |name: &str| HistoryEvent::WorkerDetail {
            dispatch: 0,
            id: "b".into(),
            detail: WorkerEvent::ToolStarted {
                call_id: name.into(),
                name: name.into(),
                category: crate::types::ToolCategory::from_tool_name(name),
                target: Some("main\x1b.rs".into()),
            },
        };
        let views = AgentView::from_history(&[
            state("b", ActivityState::Running),
            state("a", ActivityState::Running),
            tool("read"),
            state("b", ActivityState::Completed),
            state("b", ActivityState::Running),
            tool("shell"),
            state("a", ActivityState::Cancelled),
        ]);
        assert_eq!(views.len(), 2);
        assert!(
            views
                .iter()
                .all(|view| !view.active && view.current.is_empty())
        );
        assert_eq!((views[0].id, views[0].title.as_str()), (1, "检查b"));
        assert_eq!((views[0].tools, views[0].commands), (2, 1));
        assert_eq!(views[0].status, "未完成");
        assert_eq!(
            views[0].history,
            [
                "开始工作",
                "读取文件 main.rs",
                "已完成",
                "继续工作",
                "执行命令 main.rs"
            ]
        );
        assert_eq!(
            (views[1].id, views[1].tools, views[1].status),
            (2, 0, "已取消")
        );
    }

    #[test]
    fn scan_progress_is_live_only_and_resets_on_tool_completion() {
        let mut manager = Manager::default();
        let id = manager.reserve("搜索".into(), true);
        manager.apply_activity(
            id,
            Activity::Detail(WorkerEvent::ToolStarted {
                call_id: "find".into(),
                name: ToolName::GLOB.into(),
                category: Some(crate::types::ToolCategory::Search),
                target: Some("Game".into()),
            }),
        );
        manager.apply_activity(id, Activity::Tool("glob", Some("Game".into())));
        manager.transitions();
        manager.apply_activity(id, Activity::Scan(54));
        let rows = manager.list();
        assert_eq!(rows[0]["scanned_files"], 54);
        assert!(rows[0]["tool_ms"].is_number());
        assert_eq!(rows[0]["activity"], "查找文件 Game");
        assert!(manager.transitions().is_empty());
        manager.apply_activity(
            id,
            Activity::Detail(WorkerEvent::ToolFinished {
                call_id: "find".into(),
                exit_code: 0,
                summary: "完成".into(),
            }),
        );
        let rows = manager.list();
        assert_eq!(rows[0]["scanned_files"], 0);
        assert!(rows[0]["tool_ms"].is_null());
    }

    #[test]
    fn activity_is_scoped_bounded_and_survives_completion() {
        let mut manager = Manager::default();
        let a = manager.reserve("审查".into(), true);
        let b = manager.reserve("独立任务".into(), false);
        for _ in 0..MAX_HISTORY {
            manager
                .events
                .send((a, Activity::Tool("read", Some("main.rs".into()))))
                .unwrap();
        }
        manager
            .events
            .send((a, Activity::Tool("shell", Some("cargo test".into()))))
            .unwrap();
        manager.events.send((a, Activity::Thinking)).unwrap();
        manager.poll();
        let views = manager.snapshot().unwrap();
        assert_eq!(views[0].tools, MAX_HISTORY + 1);
        assert_eq!(views[0].commands, 1);
        assert_eq!(views[0].current, "等待模型响应");
        assert_eq!(views[1].tools, 0);
        assert!(manager.snapshot().is_none());
        assert!(manager.check_dynamic(b).is_err());
        manager.finish(
            a,
            SubAgentResult::stopped(SubAgentStatus::Completed, "完成"),
        );
        let view = &manager.snapshot().unwrap()[0];
        assert!(!view.active && view.current.is_empty());
        assert_eq!(view.history.len(), MAX_HISTORY);
        assert_eq!(view.history[MAX_HISTORY - 2], "执行命令 cargo test");
        assert_eq!(view.history[MAX_HISTORY - 1], "已完成");
    }
}
