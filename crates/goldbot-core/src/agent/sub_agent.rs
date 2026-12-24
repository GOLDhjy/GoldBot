//! 动态子代理和 DAG 节点共用一个管理器。

mod manager;
mod worker;

use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use super::{
    dag::{DagRun, TaskGraph},
    provider::Message,
};
use crate::session::TurnCancel;
use crate::tools::{file_edits::FileEdits, terminal::Terminal};
use crate::types::{AgentAction, AgentIdentity, LlmAction};

pub(super) use manager::Manager;
pub(super) use worker::WorkerConfig;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentView {
    pub id: u64,
    pub title: String,
    pub status: &'static str,
    pub active: bool,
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
    Review(Box<WorkerReview>),
    Thinking,
    Tool(&'static str, Option<String>),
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
}

pub(super) enum SubAgentStatus {
    Completed,
    Incomplete(String),
    Failed(String),
    Timeout,
    Cancelled,
    Skipped,
}

impl SubAgentStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::Completed => "已完成",
            Self::Incomplete(_) => "未完成",
            Self::Failed(_) => "失败",
            Self::Timeout => "已超时",
            Self::Cancelled => "已取消",
            Self::Skipped => "已跳过",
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
        }
    }
}

#[derive(Default)]
pub(super) struct Job {
    pub prompt: String,
    pub identity: AgentIdentity,
    pub model: Option<String>,
    pub context: Vec<Message>,
}

/// 只有需要把结果交给当前调用的操作才挂起主模型。
enum Pending {
    Wait(Option<u64>),
    Graph(Box<DagRun>),
    Collect,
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

    pub(super) fn collect_before_finish(&mut self) {
        self.pending = Some(Pending::Collect);
    }

    pub(super) fn graph(&mut self, graph: TaskGraph) -> Result<()> {
        let run = DagRun::start(graph, &mut self.manager)?;
        self.pending = Some(Pending::Graph(Box::new(run)));
        Ok(())
    }

    pub(super) fn manage(&mut self, action: AgentAction) -> Result<Option<String>> {
        let manager = &mut self.manager;
        let id = match action {
            AgentAction::Spawn {
                description,
                prompt,
                identity,
            } => {
                let id = manager.reserve(identity.title(&description), true);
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
            AgentAction::Wait { agent_id } => {
                if let Some(id) = agent_id {
                    manager.check_dynamic(id)?;
                } else {
                    ensure!(manager.has_unclaimed(), "没有待领取的子代理结果");
                }
                self.pending = Some(Pending::Wait(agent_id));
                return Ok(None);
            }
            AgentAction::Send { agent_id, message } => {
                manager.send(agent_id, message)?;
                return Ok(Some(json!({"agent_id":agent_id,"sent":true}).to_string()));
            }
            AgentAction::Resume { agent_id, message } => {
                manager.resume(agent_id, message)?;
                agent_id
            }
            AgentAction::List => return Ok(Some(manager.list())),
            AgentAction::Cancel { agent_id } => {
                manager.cancel_one(agent_id)?;
                return Ok(Some(
                    json!({"agent_id":agent_id,"cancellation_requested":true}).to_string(),
                ));
            }
        };
        Ok(Some(json!({"agent_id":id}).to_string()))
    }

    pub(super) fn poll(&mut self) -> Option<Reply> {
        let finished = self.manager.poll();
        let manager = &mut self.manager;
        let mut automatic = false;
        let (failed, output) = match self.pending.as_mut()? {
            Pending::Graph(graph) => graph.advance(&finished, manager)?,
            Pending::Wait(id) => manager.collect((*id).or_else(|| manager.next_completed())?)?,
            Pending::Collect => {
                if manager.busy() {
                    return None;
                }
                automatic = true;
                let mut results = Vec::new();
                while let Some(id) = manager.next_completed() {
                    results.push(manager.collect(id)?.1);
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
    fn worker_titles_include_the_name_and_description_without_instructions() {
        let mut agents = SubAgents::default();
        let identity = AgentIdentity {
            name: Some("回归测试".into()),
            instructions: Some("仅执行指定目录下的测试".into()),
            template: None,
        };
        agents
            .manage(AgentAction::Spawn {
                description: "检查单元测试".into(),
                prompt: "单测".into(),
                identity,
            })
            .unwrap();
        let views = agents.manager.snapshot().unwrap();
        assert_eq!(views[0].title, "回归测试 · 检查单元测试");
    }
}
