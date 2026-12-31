//! 动态子代理和 DAG 节点共用一个管理器。

mod manager;
mod worker;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde_json::json;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use super::{
    batch::ToolBatch,
    dag::{DagRun, TaskGraph},
    provider::Message,
};
use crate::cancel::TurnCancel;
use crate::session::{WorkerFailure, WorkerPhase, WorkerReport};
use crate::tools::{file_edits::FileEdits, terminal::Terminal};
use crate::types::{AgentAction, AgentIdentity, LlmAction};

pub(super) use manager::Manager;
pub(super) use worker::WorkerConfig;

pub(super) const MAX_WAIT_MS: u64 = 60_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentView {
    pub id: u64,
    /// 与 Worker 历史事件相同的稳定标识，数字 id 只在本打开句柄内用于调度。
    pub worker_id: String,
    pub report: Option<Box<WorkerReport>>,
    pub title: String,
    pub status: &'static str,
    pub active: bool,
    pub resumable: bool,
    pub current: String,
    pub context_usage: Option<(u32, u32)>,
    pub tools: usize,
    pub commands: usize,
    pub history: Vec<String>,
}

/// 发送和最终确认共用一个短临界区。没有新消息时才封口，否则继续接受后续指令。
#[derive(Clone)]
struct Mailbox(Arc<Mutex<mpsc::UnboundedSender<String>>>);

impl Mailbox {
    fn channel() -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(Arc::new(Mutex::new(tx))), rx)
    }

    fn send(&self, text: String) -> Result<(), mpsc::error::SendError<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).send(text)
    }

    fn close_if_idle(&self, inbox: &mut mpsc::UnboundedReceiver<String>) -> bool {
        let _guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !inbox.is_empty() {
            return false;
        }
        inbox.close();
        true
    }
}

pub(super) struct WorkerRequest {
    id: u64,
    job: Job,
    cancel: TurnCancel,
    parent_cancel: TurnCancel,
    mailbox: Mailbox,
    inbox: mpsc::UnboundedReceiver<String>,
    events: mpsc::UnboundedSender<(u64, Activity)>,
}

pub(super) enum Activity {
    Detail(crate::session::WorkerEvent),
    Receipt(Option<u64>),
    Retrying,
    Review(Box<WorkerReview>),
    Thinking,
    Tool(&'static str, Option<String>),
    Scan(usize),
    Message,
}

/// 审批期间借给主循环的是当前子代理自己的文件版本。命令和网络请求仍由子任务执行和回收。
pub(super) struct WorkerReview {
    pub action: LlmAction,
    pub call_id: String,
    pub cancel: TurnCancel,
    pub files: FileEdits,
    pub reply: oneshot::Sender<(FileEdits, Result<WorkerPermit>)>,
}

impl WorkerReview {
    pub fn expired(&self) -> bool {
        self.cancel.is_cancelled() || self.reply.is_closed()
    }
}

pub(super) enum WorkerPermit {
    Edited((i32, String)),
    /// 拒绝命令并补充新指令，停止上一条回复中尚未执行的操作。
    Revise(String),
    Run {
        terminal: Option<Terminal>,
        auto: bool,
    },
}

pub(super) struct SubAgentResult {
    pub status: SubAgentStatus,
    pub output: String,
    pub messages: Vec<Message>,
    pub duration: Option<Duration>,
}

pub(super) enum SubAgentStatus {
    Completed,
    Incomplete(String),
    NoSummary,
    Failed(WorkerFailure, String),
    Timeout,
    Cancelled,
    Skipped,
}

impl SubAgentStatus {
    fn phase(&self) -> WorkerPhase {
        match self {
            Self::Completed => WorkerPhase::Completed,
            Self::Incomplete(_) | Self::NoSummary => WorkerPhase::Incomplete,
            Self::Failed(..) => WorkerPhase::Failed,
            Self::Timeout => WorkerPhase::TimedOut,
            Self::Cancelled => WorkerPhase::Cancelled,
            Self::Skipped => WorkerPhase::Skipped,
        }
    }
}

impl SubAgentResult {
    pub(super) fn success(&self) -> bool {
        matches!(self.status, SubAgentStatus::Completed)
    }

    pub(super) fn stopped(status: SubAgentStatus, output: &str) -> Self {
        Self {
            status,
            output: output.to_owned(),
            messages: Vec::new(),
            duration: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Job {
    pub prompt: String,
    pub identity: AgentIdentity,
    pub model: Option<String>,
    pub context: Vec<Message>,
    pub refresh: bool,
}

/// 只有需要把结果交给当前调用的操作才挂起主模型。
enum Pending {
    Wait(Option<u64>, Instant),
    Graph(Box<DagRun>),
    Collect(Instant),
}

#[derive(Default)]
pub struct SubAgents {
    pub(super) manager: Manager,
    pub(super) pending_command: Option<Box<WorkerReview>>,
    pending: Option<Pending>,
    pub(super) watching: bool,
    /// 轮询宿主等待后台工作退出后才能提交轮次并交付答复。
    pub(super) closing: Option<(crate::session::TurnStatus, Option<String>)>,
}

pub(super) struct Reply {
    pub output: String,
    pub failed: bool,
    pub automatic: bool,
}

impl SubAgents {
    /// 丢弃轮内执行资源。保存失败时不得带入未提交的工作。
    pub(super) fn finish_turn(&mut self, committed: bool) {
        let mut previous = std::mem::take(self);
        previous.manager.transfer_to(&mut self.manager, committed);
    }

    pub fn busy(&self) -> bool {
        self.blocking() || self.manager.busy()
    }

    pub(super) fn has_running_workers(&self) -> bool {
        self.manager.has_running_workers()
    }

    pub(super) fn has_pending_joined(&self) -> bool {
        self.manager.has_pending_joined()
    }

    pub(super) fn has_pending_review(&self) -> bool {
        self.manager.has_pending_review()
    }

    pub(crate) fn blocking(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn waiting_for_result(&self) -> bool {
        matches!(self.pending, Some(Pending::Wait(..) | Pending::Collect(_)))
    }

    /// 插话只提前结束本批等待，仍按原调用顺序补齐回执，子任务继续运行。
    pub(super) fn wake_for_input(&mut self, batch: &mut ToolBatch) {
        if let Some(Pending::Wait(_, until) | Pending::Collect(until)) = &mut self.pending {
            *until = batch.interrupt_wait();
        }
    }

    pub(super) fn collect_before_finish(&mut self) {
        self.pending = Some(Pending::Collect(
            Instant::now() + Duration::from_millis(MAX_WAIT_MS),
        ));
    }

    /// 即使子代理没有新事件，也要让主模型有机会检查、调整或取消任务。
    pub(super) async fn wait_next(&mut self) {
        match &self.pending {
            Some(Pending::Wait(_, until) | Pending::Collect(until)) => {
                let _ = tokio::time::timeout_at(*until, self.manager.wait_next()).await;
            }
            _ => self.manager.wait_next().await,
        }
    }

    pub(super) fn graph(&mut self, graph: TaskGraph) -> Result<()> {
        let run = DagRun::start(graph, &mut self.manager)?;
        self.pending = Some(Pending::Graph(Box::new(run)));
        Ok(())
    }

    pub(super) fn manage(
        &mut self,
        action: AgentAction,
        batch: &mut ToolBatch,
    ) -> Result<Option<String>> {
        let manager = &mut self.manager;
        let id = match action {
            AgentAction::Spawn {
                description,
                prompt,
                identity,
            } => {
                let id = manager.register(
                    identity.title(&description),
                    WorkerReport {
                        group_id: batch.worker_group(),
                        ..Default::default()
                    },
                );
                manager.queue(
                    id,
                    Job {
                        prompt,
                        identity,
                        ..Default::default()
                    },
                );
                id
            }
            AgentAction::Wait {
                agent_id,
                timeout_ms,
            } => {
                if let Some(id) = agent_id {
                    manager.check_wait(id)?;
                } else {
                    ensure!(manager.has_unclaimed(), "没有待领取的子代理结果");
                }
                let until = batch.wait_until(timeout_ms.unwrap_or(MAX_WAIT_MS));
                self.pending = Some(Pending::Wait(agent_id, until));
                return Ok(None);
            }
            AgentAction::Send { agent_id, message } => {
                manager.send(agent_id, message)?;
                return Ok(Some(json!({"agent_id":agent_id,"sent":true}).to_string()));
            }
            AgentAction::Resume {
                agent_id,
                message,
                description,
            } => {
                manager.resume(
                    agent_id,
                    message,
                    batch.worker_group(),
                    description.as_deref(),
                )?;
                agent_id
            }
            AgentAction::List => return Ok(Some(manager.list().to_string())),
            AgentAction::Cancel { agent_id } => {
                manager.cancel_one(agent_id)?;
                return Ok(Some(
                    json!({"agent_id":agent_id,"cancellation_requested":true}).to_string(),
                ));
            }
        };
        Ok(Some(json!({"agent_id":id}).to_string()))
    }

    pub(super) fn poll(&mut self, batch: &mut ToolBatch) -> Option<Reply> {
        let finished = self.manager.poll();
        let manager = &mut self.manager;
        let mut automatic = false;
        let (failed, output) = match self.pending.as_mut()? {
            Pending::Graph(graph) => graph.advance(&finished, manager)?,
            Pending::Wait(id, until) => {
                // 同时到达时优先领取真实结果。等待到期只结束工具调用，不改子代理终态。
                let ready = (*id).or_else(|| manager.next_completed());
                match ready.and_then(|id| manager.collect(id)) {
                    Some(result) => result,
                    None if Instant::now() >= *until => {
                        batch.interrupt_wait();
                        (false, manager.waiting())
                    }
                    None => return None,
                }
            }
            Pending::Collect(until) => {
                if manager.busy() && Instant::now() < *until {
                    return None;
                }
                automatic = true;
                let mut results = Vec::new();
                while let Some(id) = manager.next_completed() {
                    results.push(manager.collect(id)?.1);
                }
                if manager.busy() {
                    results.push(manager.waiting());
                }
                (false, results.join("\n"))
            }
        };
        self.pending = None;
        Some(Reply {
            output,
            failed,
            automatic,
        })
    }

    pub(crate) fn cancel(&mut self) {
        self.pending = None;
        self.pending_command = None;
        self.manager.cancel_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expired_batch_still_collects_ready_workers_and_resets_on_the_next_batch() {
        let mut agents = SubAgents::default();
        let slow = agents.manager.reserve("慢任务".into(), true);
        let done = agents.manager.reserve("快任务".into(), true);
        agents.manager.finish(
            done,
            SubAgentResult::stopped(SubAgentStatus::Completed, "结果"),
        );
        let mut batch = ToolBatch::default();
        batch.wait_until(0);
        let wait = |id| AgentAction::Wait {
            agent_id: id,
            timeout_ms: None,
        };
        agents.manage(wait(Some(slow)), &mut batch).unwrap();
        let reply = agents.poll(&mut batch).unwrap();
        assert!(!reply.failed && reply.output.contains("waiting"));
        agents.manage(wait(None), &mut batch).unwrap();
        let reply = agents.poll(&mut batch).unwrap();
        assert!(!reply.failed && reply.output.contains("结果"));
        assert!(agents.manager.has_unclaimed());
        let mut next = ToolBatch::default();
        agents.manage(wait(None), &mut next).unwrap();
        assert!(agents.poll(&mut next).is_none());
    }

    #[test]
    fn automatic_collection_returns_completed_results_and_pending_status_at_deadline() {
        let mut agents = SubAgents::default();
        let queued = agents.manager.reserve("排队".into(), true);
        agents.manager.queue(queued, Job::default());
        let done = agents.manager.reserve("完成".into(), true);
        agents.manager.finish(
            done,
            SubAgentResult::stopped(SubAgentStatus::Completed, "结果"),
        );
        agents.collect_before_finish();
        let mut batch = ToolBatch::default();
        assert!(agents.poll(&mut batch).is_none());
        agents.pending = Some(Pending::Collect(Instant::now()));
        let reply = agents.poll(&mut batch).unwrap();
        assert!(reply.automatic && !reply.failed);
        assert!(reply.output.contains("结果") && reply.output.contains("waiting"));
        assert!(!agents.blocking() && agents.manager.busy() && agents.manager.has_unclaimed());
        assert!(agents.manager.next_completed().is_none());
    }

    #[test]
    fn worker_titles_include_the_name_and_description_without_instructions() {
        let mut agents = SubAgents::default();
        let identity = AgentIdentity {
            name: Some("回归测试".into()),
            instructions: Some("仅执行指定目录下的测试".into()),
            template: None,
        };
        agents
            .manage(
                AgentAction::Spawn {
                    description: "检查单元测试".into(),
                    prompt: "单测".into(),
                    identity,
                },
                &mut ToolBatch::default(),
            )
            .unwrap();
        let views = agents.manager.snapshot().unwrap();
        assert_eq!(views[0].title, "回归测试 · 检查单元测试");
    }
}
