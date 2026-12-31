//! 只在同一打开句柄内转交已领取的上下文。工作队列、审批和取消信号随原轮次释放。

use super::{Agent, Manager, SubAgentStatus, TurnCancel};
use crate::agent::provider::Message;
use crate::session::{self, Session};

const MAX_MEMBERS: usize = 8;
const MAX_IDLE_TURNS: u8 = 16;
const MAX_CONTEXT_BYTES: usize = 8 * 1024 * 1024;

impl Manager {
    pub(in crate::agent) fn initialize_ids(&mut self, session: &Session) -> session::Result<()> {
        self.last_id = session.worker_id_floor()?;
        Ok(())
    }

    pub(in crate::agent::sub_agent) fn transfer_to(&mut self, next: &mut Self, committed: bool) {
        next.last_id = self.last_id;
        let mut candidates: Vec<_> = std::mem::take(&mut self.agents)
            .into_values()
            .filter(|agent| {
                (committed || agent.idle_turns.is_some())
                    && agent.claimed
                    && agent.resumable()
                    && agent.idle_turns.is_none_or(|n| n < MAX_IDLE_TURNS)
                    && agent.result.as_ref().is_some_and(|r| {
                        matches!(
                            r.status,
                            SubAgentStatus::Completed
                                | SubAgentStatus::Incomplete(_)
                                | SubAgentStatus::NoSummary
                        )
                    })
            })
            .collect();
        candidates.sort_by_key(|a| std::cmp::Reverse((a.last_activity, a.view.id)));
        let mut remaining = MAX_CONTEXT_BYTES;
        for mut agent in candidates {
            if next.agents.len() >= MAX_MEMBERS {
                break;
            }
            if let Some(left) = remaining.checked_sub(agent.context_bytes()) {
                remaining = left;
                agent.park();
                next.agents.insert(agent.view.id, agent);
            }
        }
    }
}

impl Agent {
    fn context_bytes(&self) -> usize {
        let result = self.result.as_ref().expect("待续派成员已有结果");
        let identity = &self.identity;
        let metadata: usize = [&identity.name, &identity.template, &identity.instructions]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum();
        metadata
            + result
                .messages
                .iter()
                .map(|m| {
                    std::mem::size_of::<Message>()
                        + m.content.len()
                        + m.encoded_image_bytes()
                        + m.tool_call_id.as_ref().map_or(0, String::len)
                        + m.tool_calls
                            .iter()
                            .map(|call| {
                                std::mem::size_of_val(call)
                                    + call.id.len()
                                    + call.function.name.len()
                                    + call.function.arguments.len()
                            })
                            .sum::<usize>()
                })
                .sum::<usize>()
    }

    fn park(&mut self) {
        if self.idle_turns.is_none() {
            let result = self.result.as_mut().expect("待续派成员已有结果");
            // 正文已在模型消息中，重复领取的输出和内部推理都不跨轮。
            result.output = String::new();
            if let SubAgentStatus::Incomplete(text) = &mut result.status {
                *text = String::new();
            }
            result.messages = result
                .messages
                .iter()
                .map(Message::session_snapshot)
                .collect();
            self.cancel = TurnCancel::default();
            self.view.history.clear();
            self.view.context_usage = None;
        }
        self.idle_turns = Some(self.idle_turns.map_or(0, |n| n + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::provider::{SummarySource, ToolCall};
    use crate::agent::sub_agent::{SubAgentResult, SubAgents};

    fn finished(m: &mut Manager, status: SubAgentStatus) -> u64 {
        let id = m.reserve("同名成员".into(), true);
        let mut result = SubAgentResult::stopped(status, "结论");
        let mut summary = Message::user("[Context compacted] 最初证据");
        summary.compaction = Some(SummarySource::Local);
        let mut call = Message::assistant("");
        call.tool_calls.push(ToolCall::new("abc", "read", "{}"));
        result.messages = vec![
            Message::system("旧权限"),
            Message::user("查看订单"),
            summary,
            call,
            Message::tool("abc", "保留证据"),
            Message::assistant("结论"),
        ];
        m.finish(id, result);
        m.collect(id).unwrap();
        id
    }

    #[test]
    fn a_checkpoint_can_only_be_claimed_once_without_replaying_the_old_tools() {
        let mut workers = SubAgents::default();
        let id = finished(&mut workers.manager, SubAgentStatus::Completed);
        let uuid = workers.manager.agents[&id].runtime_id;
        workers.finish_turn(true);
        assert!(!workers.busy());
        let m = &mut workers.manager;
        assert!(m.snapshot().is_none() && !m.has_unclaimed());
        assert!(m.collect(id).is_none() && m.check_wait(id).is_err());
        assert_eq!(m.resumable_workers(), [uuid.to_string()]);
        assert!(!m.list().to_string().contains("保留证据"));
        m.resume(id, "续查".into(), "第二批".into(), Some("核对退款"))
            .unwrap();
        assert!(m.resumable_workers().is_empty());
        assert!(m.resume(id, "重复".into(), "第三批".into(), None).is_err());
        assert_eq!(m.queue.len(), 1);
        assert_eq!(m.agents[&id].runtime_id, uuid);
        let job = &m.queue.front().unwrap().job;
        assert!(job.refresh);
        assert_eq!(job.context[2].compaction, Some(SummarySource::Local));
        assert_eq!(job.context[3].tool_calls[0].id, "abc");
        assert_eq!(job.context[4].tool_call_id.as_deref(), Some("abc"));
        assert_eq!(job.context[4].content, "保留证据");
        m.send(id, "只补一次".into()).unwrap();
        m.cancel_one(id).unwrap();
        workers.finish_turn(false);
        assert!(workers.manager.resumable_workers().is_empty());
    }

    #[test]
    fn only_successfully_committed_work_is_retained_and_never_by_name() {
        let mut workers = SubAgents::default();
        let original = finished(
            &mut workers.manager,
            SubAgentStatus::Incomplete("阶段结论".into()),
        );
        let other = finished(&mut workers.manager, SubAgentStatus::Timeout);
        workers.finish_turn(true);
        assert!(workers.manager.check_dynamic(other).is_err());
        let interrupted = finished(&mut workers.manager, SubAgentStatus::Completed);
        workers.finish_turn(false);
        let m = &mut workers.manager;
        assert_eq!(m.list()[0]["agent_id"], original);
        assert!(m.check_dynamic(interrupted).is_err());
        assert!(m.reserve("同名成员".into(), true) > interrupted);
        assert_eq!(m.snapshot().unwrap().len(), 1);
    }

    #[test]
    fn retention_is_bounded_by_recency_context_bytes_and_idle_turns() {
        let mut workers = SubAgents::default();
        for _ in 0..=MAX_MEMBERS {
            finished(&mut workers.manager, SubAgentStatus::Completed);
        }
        let large = finished(&mut workers.manager, SubAgentStatus::Completed);
        workers
            .manager
            .agents
            .get_mut(&large)
            .unwrap()
            .result
            .as_mut()
            .unwrap()
            .messages
            .push(Message::user("x".repeat(MAX_CONTEXT_BYTES)));
        workers.finish_turn(true);
        assert_eq!(workers.manager.resumable_workers().len(), MAX_MEMBERS);
        assert!(workers.manager.check_dynamic(1).is_err());
        assert!(workers.manager.check_dynamic(large).is_err());
        for _ in 0..MAX_IDLE_TURNS {
            workers.finish_turn(true);
        }
        assert_eq!(workers.manager.resumable_workers().len(), MAX_MEMBERS);
        workers.finish_turn(true);
        assert!(workers.manager.resumable_workers().is_empty());
        assert!(workers.manager.reserve("同名成员".into(), true) > large);
    }
}
