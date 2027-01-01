//! 统一的上下文预算报告与压缩编排。
//! 异步托管路径（`run_async`）与轮询后台路径（`PolledCompaction`）共用同一份状态守卫、
//! 摘要提交、会话落盘与事件发射逻辑，避免双路径漂移。

use std::path::PathBuf;

use tokio::{sync::oneshot, task::JoinHandle};

use super::{
    context::{self, Compaction, ContextBudget, Summary},
    events::EventSink,
    provider::{LlmBackend, Message, SummarySource},
    state::AgentState,
};
use crate::{
    session::{self, ActivityState, CompactionGuard, HistoryEvent, SessionError, TurnStatus},
    types::{AgentEvent, CompactionDetails, CompactionReason},
};

pub fn sync_context_budget(app: &AgentState, out: &mut dyn EventSink) {
    app.emit(out, AgentEvent::Usage(current_context_usage(app)));
}

pub(super) fn report_context_budget(app: &mut AgentState, out: &mut dyn EventSink) {
    let usage = current_context_usage(app);
    report_usage(app, out, usage);
}

fn report_usage(app: &mut AgentState, out: &mut dyn EventSink, usage: crate::ContextUsage) {
    if let Some(run) = &mut app.client_run
        && run.usage.replace(usage) == Some(usage)
    {
        return;
    }
    app.emit(out, AgentEvent::Usage(usage));
}

pub(super) fn current_context_budget(app: &AgentState) -> ContextBudget<'_> {
    app.engine
        .meter
        .budget_for(&app.messages, &app.backend, app.show_thinking)
}

pub(crate) fn current_context_usage(app: &AgentState) -> crate::ContextUsage {
    current_context_budget(app).usage
}

const OVER_LIMIT: &str = "当前上下文估算仍超出限制，请缩短输入、减少图片或切换到更大窗口的模型。";

fn no_gain(over_limit: bool) -> SessionError {
    let hint = if over_limit {
        OVER_LIMIT
    } else {
        "可切换模型后重试。"
    };
    SessionError::Operation(format!("未获得有效的短摘要，已保留原上下文。{hint}"))
}

/// 单次压缩生命周期共享状态：封装切分计划、独立写锁租约与活动事件收尾语义。
struct CompactionSession {
    id: String,
    plan: Compaction,
    details: CompactionDetails,
    standalone: Option<CompactionGuard>,
}

impl CompactionSession {
    fn begin(
        app: &mut AgentState,
        out: &mut dyn EventSink,
        reason: CompactionReason,
    ) -> session::Result<Option<Self>> {
        app.backend.check_image_context(&app.messages)?;
        let budget = app
            .engine
            .meter
            .budget_for(&app.messages, &app.backend, app.show_thinking);
        let Some(plan) = budget.plan(&app.messages, reason.manual()) else {
            if budget.over_limit() {
                if reason.manual() {
                    return Err(SessionError::Operation(OVER_LIMIT.into()));
                }
                app.emit(out, AgentEvent::Notice(OVER_LIMIT.into()));
            } else if reason == CompactionReason::Manual {
                app.emit(
                    out,
                    AgentEvent::Notice("可整理的历史不足，已保留当前上下文。".into()),
                );
            }
            return Ok(None);
        };
        let standalone = if app.session.is_active() {
            None
        } else {
            let guard = app.session.begin_compaction(app.http_client.is_some())?;
            app.turn_cancel = guard.cancel.clone();
            Some(guard)
        };
        let id = uuid::Uuid::new_v4().to_string();
        if let Some(run) = &mut app.client_run {
            run.compaction = Some(id.clone());
        }
        let session = Self {
            id,
            plan,
            details: CompactionDetails {
                reason,
                before: budget.usage.used,
                after: budget.usage.used,
                fallback: false,
                over_limit: budget.over_limit(),
            },
            standalone,
        };
        app.record_activity(out, session.activity(ActivityState::Running, 0));
        app.emit(out, AgentEvent::Status("🧠 compacting context...".into()));
        Ok(Some(session))
    }

    fn is_standalone(&self) -> bool {
        self.standalone.is_some()
    }

    fn activity(&self, state: ActivityState, dropped: usize) -> HistoryEvent {
        HistoryEvent::Compaction {
            id: self.id.clone(),
            state,
            dropped,
            details: Some(self.details),
        }
    }

    fn stop(self, app: &mut AgentState, out: &mut dyn EventSink, state: ActivityState) {
        if let Some(run) = &mut app.client_run {
            run.compaction = None;
        }
        let activity = self.activity(state, 0);
        if self.is_standalone() {
            // 独立压缩未提交，释放租约时丢弃暂存记录。轮内记录必须有配对终态。
            app.emit(out, AgentEvent::History(activity));
        } else {
            app.record_activity(out, activity);
        }
        app.emit(out, AgentEvent::Status(String::new()));
    }

    fn resolve(
        mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        summary: Option<Summary>,
    ) -> session::Result<Option<(String, usize)>> {
        if app.turn_cancel.is_cancelled() {
            let recovery = self.details.reason == CompactionReason::Recovery;
            self.stop(app, out, ActivityState::Cancelled);
            if recovery {
                return Err(SessionError::Operation(
                    "已取消压缩，原上下文已保留。".into(),
                ));
            }
            return Ok(None);
        }
        // 请求期间可能换模。重新同步并用同一份最新标尺估算替换前后。
        app.sync_session_settings(out);
        let budget = app
            .engine
            .meter
            .budget_for(&app.messages, &app.backend, app.show_thinking);
        self.details.before = budget.usage.used;
        self.details.after = budget.usage.used;
        self.details.over_limit = budget.over_limit();
        self.details.fallback = summary
            .as_ref()
            .is_some_and(|s| s.source == SummarySource::Local);
        let Some(dropped) = self.plan.commit(
            &mut app.messages,
            summary.as_ref(),
            budget,
            &mut app.engine.meter,
        ) else {
            let error = no_gain(self.details.over_limit);
            self.stop(app, out, ActivityState::Failed);
            return Err(error);
        };
        let after = current_context_budget(app);
        self.details.after = after.usage.used;
        self.details.over_limit = after.over_limit();
        self.finish(app, out, dropped)?;
        Ok(summary.map(|s| (s.text, dropped)))
    }

    fn finish(
        mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        messages_dropped: usize,
    ) -> session::Result<()> {
        if let Some(run) = &mut app.client_run {
            run.compaction = None;
        }
        // 压缩摘要是下一次模型调用的内部上下文，界面只需知道压缩结果。
        let completed = self.activity(ActivityState::Completed, messages_dropped);
        if self.standalone.is_some() {
            let result = match app.session.record(completed.clone()) {
                Ok(()) => app.commit_context(TurnStatus::Completed),
                Err(error) => app.restore_context().and(Err(error)),
            };
            if let Err(error) = result {
                self.details.after = self.details.before;
                self.stop(app, out, ActivityState::Failed);
                return Err(error);
            }
            app.emit(out, AgentEvent::History(completed));
        } else {
            app.record_activity(out, completed);
        }
        drop(self.standalone.take());
        report_context_budget(app, out);
        if self.details.over_limit {
            app.emit(out, AgentEvent::Notice(OVER_LIMIT.into()));
        }
        if let Some(summary) = context::summary_preview(&app.messages) {
            app.emit(
                out,
                AgentEvent::ConversationCompacted {
                    summary,
                    messages_dropped,
                },
            );
        }
        app.emit(out, AgentEvent::Status("🧠 context compacted".into()));
        Ok(())
    }
}

/// 异步托管路径：轮内压缩由原轮次提交，空闲时单独持锁，只有摘要保存成功后才报告完成。
async fn run_async(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    reason: CompactionReason,
) -> session::Result<Option<(String, usize)>> {
    let Some(session) = CompactionSession::begin(app, out, reason)? else {
        return Ok(None);
    };
    if session.is_standalone() {
        tokio::task::yield_now().await;
    }
    let older = session.plan.slice(&app.messages);
    let meter = app.session.meter();
    let summary = tokio::select! {
        biased;
        _ = app.turn_cancel.cancelled() => None,
        summary = context::summarize(
            &older, app.http_client.as_ref(), &app.backend,
            Some(app.session.manager.data_dir()), &meter, reason == CompactionReason::Recovery,
        ) => summary,
    };
    drop(older);
    session.resolve(app, out, summary)
}

/// 仅在已有轮次的写锁下改动模型消息，随轮次一次提交。没有摘要时只更新预算。
fn automatic_reason(app: &mut AgentState, out: &mut dyn EventSink) -> Option<CompactionReason> {
    if app.turn_cancel.is_cancelled() || !app.session.is_active() {
        return None;
    }
    let (budget, before) =
        app.engine
            .meter
            .prepare_auto(&mut app.messages, &app.backend, app.show_thinking);
    let reason = budget.auto_reason();
    if before.is_some() {
        let usage = budget.usage;
        report_usage(app, out, usage);
    }
    reason
}

pub(super) async fn maybe_compact_before_call(app: &mut AgentState, out: &mut dyn EventSink) {
    if let Some(reason) = automatic_reason(app, out)
        && let Err(error) = run_async(app, out, reason).await
    {
        // 未获益时继续使用原上下文，不能将这次尝试报告为整个任务失败。
        app.emit(out, AgentEvent::Notice(error.to_string()));
    }
}

pub(super) async fn perform_manual_compact(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> session::Result<Option<(String, usize)>> {
    app.sync_session_settings(out);
    let reason = if require_model_summary {
        CompactionReason::Recovery
    } else {
        CompactionReason::Manual
    };
    run_async(app, out, reason).await
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn spawn_summary_worker(
    older: Vec<Message>,
    client: Option<reqwest::Client>,
    backend: LlmBackend,
    debug_log_dir: PathBuf,
    meter: crate::usage::Meter,
) -> (oneshot::Receiver<Option<Summary>>, AbortOnDrop) {
    let (tx, rx) = oneshot::channel();
    let worker = tokio::spawn(async move {
        let summary = context::summarize(
            &older,
            client.as_ref(),
            &backend,
            Some(&debug_log_dir),
            &meter,
            false,
        )
        .await;
        let _ = tx.send(summary);
    });
    (rx, AbortOnDrop(worker))
}

/// 轮询宿主使用的后台非阻塞压缩任务，复用 `CompactionSession` 的全部校验、落盘与事件规则。
pub(super) struct PolledCompaction {
    session: CompactionSession,
    auto_then_llm: bool,
    rx: oneshot::Receiver<Option<Summary>>,
    worker: AbortOnDrop,
}

impl PolledCompaction {
    pub(super) fn start(
        app: &mut AgentState,
        out: &mut dyn EventSink,
        manual: bool,
    ) -> Option<Self> {
        app.sync_session_settings(out);
        let reason = if manual {
            app.pending_manual_compact = false;
            CompactionReason::Manual
        } else {
            automatic_reason(app, out)?
        };
        let session = match CompactionSession::begin(app, out, reason) {
            Ok(Some(session)) => session,
            Ok(None) => return None,
            Err(error) => {
                app.report_session_error(out, &error);
                return None;
            }
        };
        app.compacting = true;
        let older = session.plan.slice(&app.messages).into_owned();
        let (rx, worker) = spawn_summary_worker(
            older,
            app.http_client.clone(),
            app.backend.clone(),
            app.session.manager.data_dir().to_path_buf(),
            app.session.meter(),
        );
        Some(Self {
            session,
            auto_then_llm: !manual,
            rx,
            worker,
        })
    }

    pub(super) fn poll(slot: &mut Option<Self>, app: &mut AgentState, out: &mut dyn EventSink) {
        let Some(pending) = slot.as_mut() else {
            return;
        };
        let summary = match pending.rx.try_recv() {
            Ok(summary) => summary,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => None,
        };
        let pending = slot.take().unwrap();
        app.compacting = false;
        if let Err(error) = pending.session.resolve(app, out, summary) {
            app.emit(out, AgentEvent::Notice(error.to_string()));
        }
        if pending.auto_then_llm && !app.turn_cancel.is_cancelled() {
            app.needs_agent_executor = true;
        }
    }

    pub(super) fn interrupt(self, app: &mut AgentState, out: &mut dyn EventSink) {
        drop(self.worker);
        app.compacting = false;
        self.session.stop(app, out, ActivityState::Cancelled);
    }

    pub(super) fn abort(self, app: &mut AgentState) {
        drop(self.worker);
        app.compacting = false;
        drop(self.session);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::{
        agent::{llm_worker::can_update_context, profile::HostProfile},
        session::SessionManager,
        types::{LlmAction, SessionSettings},
    };

    fn compactable_session(profile: HostProfile) -> AgentState {
        let root = std::env::temp_dir().join(format!("goldbot-compact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let session = SessionManager::new(root.clone())
            .create(root, SessionSettings::defaults())
            .unwrap();
        let mut app = AgentState::for_session(session, Default::default(), profile).unwrap();
        app.session
            .begin_edit(vec![HistoryEvent::user("任务")])
            .unwrap();
        app.messages
            .extend((0..32).map(|i| Message::user(format!("消息 {i}"))));
        app.finish_turn(&mut VecDeque::new(), TurnStatus::Completed)
            .unwrap();
        app
    }

    #[tokio::test]
    async fn hosted_manual_compaction_commits_only_its_own_turn() {
        let mut app = compactable_session(HostProfile::hosted("", ""));
        let mut events = VecDeque::new();
        assert!(app.request_compaction());
        assert!(!app.request_compaction());
        let (_, dropped) = app.compact(&mut events).await.unwrap().unwrap();
        assert!(!app.pending_manual_compact);
        assert!(dropped > 0);
        app.session.check_idle().unwrap();
        let saved = app
            .session
            .manager
            .inspect(&app.workspace, app.session.id())
            .unwrap();
        assert_eq!(saved.history().unwrap().len(), 1);
        assert_eq!(saved.context().unwrap().messages.len(), 33 - dropped);

        app.turn_cancel = app.session.begin_edit(vec![]).unwrap();
        app.running = true;
        app.client_run = Some(Default::default());
        app.interrupt_llm_loop_requested = true;
        assert!(!can_update_context(&app));
        app.interrupt_llm_loop_requested = false;
        app.client_run.as_mut().unwrap().pending = Some(LlmAction::Shell {
            command: "echo test".into(),
        });
        assert!(matches!(
            app.compact(&mut events).await,
            Err(SessionError::Busy)
        ));
        app.client_run.as_mut().unwrap().pending = None;
        // 刚生成的摘要与近期保留区不能再压，增加实质历史后才允许处理新片段。
        assert!(app.compact(&mut events).await.unwrap().is_none());
        app.messages
            .extend((0..20).map(|i| Message::user(format!("新任务 {i}"))));
        assert!(app.compact(&mut events).await.unwrap().is_some());
        assert!(app.session.is_active() && !app.turn_cancel.is_cancelled());
        app.finish_turn(&mut events, TurnStatus::Completed).unwrap();
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }

    #[tokio::test]
    async fn aborted_manual_compaction_keeps_the_snapshot_and_releases_the_lease() {
        struct CancelOnStart;
        impl EventSink for CancelOnStart {
            fn on_event(&mut self, app: &AgentState, event: AgentEvent) {
                if matches!(
                    event,
                    AgentEvent::History(HistoryEvent::Compaction {
                        state: ActivityState::Running,
                        ..
                    })
                ) {
                    app.turn_cancel.cancel();
                }
            }
        }

        let mut app = compactable_session(HostProfile::hosted("", ""));
        let mut events = VecDeque::new();
        let other = app
            .session
            .manager
            .inspect(&app.workspace, app.session.id())
            .unwrap();
        // 丢弃等待中的请求也必须释放跨进程锁，不能依赖调用方再次驱动。
        {
            let mut operation = Box::pin(app.compact(&mut events));
            tokio::select! {
                biased;
                _ = &mut operation => panic!("摘要提交前应允许取消"),
                _ = std::future::ready(()) => {}
            }
            assert!(matches!(other.check_idle(), Err(SessionError::Busy)));
        }
        other.check_idle().unwrap();
        assert!(app.compact(&mut CancelOnStart).await.unwrap().is_none());
        assert_eq!(app.messages.len(), 33);
        other.check_idle().unwrap();

        // 未配对的工具回执会令快照提交失败，原有上下文应当恢复。
        app.messages.push(Message::tool("unknown", "无效回执"));
        assert!(matches!(
            app.compact(&mut events).await,
            Err(SessionError::Corrupt)
        ));
        assert_eq!(app.messages.len(), 33);
        assert_eq!(app.messages[1].content, "消息 0");
        assert_eq!(app.session.history().unwrap()[0].events.len(), 1);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ConversationCompacted { .. }))
        );
        app.session.check_idle().unwrap();
        other.check_idle().unwrap();
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }

    #[tokio::test]
    async fn polled_compaction_shares_commit_and_interrupt_semantics() {
        let mut app = compactable_session(HostProfile::default());
        let mut events = VecDeque::new();
        let mut slot = PolledCompaction::start(&mut app, &mut events, true);
        assert!(slot.is_some() && app.compacting);
        while slot.is_some() {
            tokio::task::yield_now().await;
            PolledCompaction::poll(&mut slot, &mut app, &mut events);
        }
        assert!(!app.compacting);
        assert!(app.messages.len() < 33);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::History(HistoryEvent::Compaction {
                state: ActivityState::Completed,
                dropped,
                ..
            }) if *dropped > 0
        )));
        app.session.check_idle().unwrap();

        // 再补充足够消息后测试中断释放租约并保留上下文。
        app.session.begin_edit(vec![]).unwrap();
        app.messages
            .extend((0..32).map(|i| Message::user(format!("后续消息 {i}"))));
        app.finish_turn(&mut events, TurnStatus::Completed).unwrap();
        let before = app.messages.len();
        events.clear();
        let pending = PolledCompaction::start(&mut app, &mut events, true).unwrap();
        pending.interrupt(&mut app, &mut events);
        assert!(!app.compacting);
        assert_eq!(app.messages.len(), before);
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::History(HistoryEvent::Compaction {
                state: ActivityState::Cancelled,
                ..
            })
        )));
        app.session.check_idle().unwrap();
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }
}
