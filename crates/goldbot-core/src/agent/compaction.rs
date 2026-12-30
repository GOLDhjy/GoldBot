//! 统一的上下文预算报告与压缩编排。
//! 异步托管路径（`run_async`）与轮询后台路径（`PolledCompaction`）共用同一份状态守卫、
//! 摘要提交、会话落盘与事件发射逻辑，避免双路径漂移。

use std::path::PathBuf;

use tokio::{sync::oneshot, task::JoinHandle};

use super::{
    context::{Compaction, ContextBudget, MIN_RECENT_MESSAGES_AFTER_COMPACTION},
    events::EventSink,
    provider::{LlmBackend, Message},
    state::AgentState,
};
use crate::{
    session::{self, ActivityState, CompactionGuard, HistoryEvent, SessionError, TurnStatus},
    types::AgentEvent,
};

pub fn sync_context_budget(app: &AgentState, out: &mut dyn EventSink) {
    emit_budget(app, out, current_context_budget(app));
}

fn emit_budget(app: &AgentState, out: &mut dyn EventSink, budget: ContextBudget) {
    app.emit(
        out,
        AgentEvent::Usage {
            used: budget.used_prompt_tokens,
            size: app.backend.context_window_tokens(),
            left: budget.hard_left_tokens,
            compact: budget.should_compact,
        },
    );
}

pub(super) fn report_context_budget(app: &mut AgentState, out: &mut dyn EventSink) {
    let budget = current_context_budget(app);
    let usage = (
        budget.used_prompt_tokens,
        app.backend.context_window_tokens(),
    );
    if let Some(run) = &mut app.client_run
        && run.usage.replace(usage) == Some(usage)
    {
        return;
    }
    emit_budget(app, out, budget);
}

pub(super) fn current_context_budget(app: &AgentState) -> ContextBudget {
    app.engine.meter.budget_for(&app.messages, &app.backend)
}

/// 供核心门面构造实时上下文占用快照，避免向 `agent` 外部暴露内部预算类型。
pub(crate) fn current_context_usage(app: &AgentState) -> (u32, u32, u32, bool) {
    let budget = current_context_budget(app);
    (
        budget.used_prompt_tokens,
        app.backend.context_window_tokens(),
        budget.hard_left_tokens,
        budget.should_compact,
    )
}

pub(super) fn should_auto_compact(app: &AgentState) -> bool {
    current_context_budget(app).should_compact
}

/// 手动触发压缩前的统一前置校验（同步会话配置、图片上下文校验、最小保留消息阈值）。
/// 返回 `Ok(false)` 表示当前消息过少无需压缩。
fn validate_manual(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> session::Result<bool> {
    app.sync_session_settings(out);
    app.backend.check_image_context(&app.messages)?;
    if app.messages.len() <= 1 + MIN_RECENT_MESSAGES_AFTER_COMPACTION {
        if !require_model_summary {
            app.emit(out, AgentEvent::Notice("当前消息较少，无需压缩。".into()));
        }
        return Ok(false);
    }
    Ok(true)
}

/// 单次压缩生命周期共享状态：封装切分计划、独立写锁租约与活动事件收尾语义。
struct CompactionSession {
    id: String,
    plan: Compaction,
    standalone: Option<CompactionGuard>,
}

impl CompactionSession {
    fn begin(app: &mut AgentState, out: &mut dyn EventSink) -> session::Result<Option<Self>> {
        let Some(plan) = current_context_budget(app).plan(&app.messages, 1) else {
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
        }
    }

    fn try_commit(
        &mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        summary: &str,
    ) -> Option<usize> {
        app.sync_session_settings(out);
        let budget = current_context_budget(app);
        self.plan.commit(&mut app.messages, summary, budget)
    }

    fn cancel(self, app: &mut AgentState, out: &mut dyn EventSink) {
        if let Some(run) = &mut app.client_run {
            run.compaction = None;
        }
        let cancelled = self.activity(ActivityState::Cancelled, 0);
        if self.standalone.is_some() {
            app.emit(out, AgentEvent::History(cancelled));
        } else {
            app.record_activity(out, cancelled);
        }
        app.emit(out, AgentEvent::Status(String::new()));
        drop(self.standalone);
    }

    fn fail(self, app: &mut AgentState, out: &mut dyn EventSink) {
        if let Some(run) = &mut app.client_run {
            run.compaction = None;
        }
        // 独立压缩未提交，释放租约时丢弃暂存的活动记录。界面只收到失败终态。
        app.emit(
            out,
            AgentEvent::History(self.activity(ActivityState::Failed, 0)),
        );
        app.emit(out, AgentEvent::Status(String::new()));
        drop(self.standalone);
    }

    fn finish(
        mut self,
        app: &mut AgentState,
        out: &mut dyn EventSink,
        summary: String,
        messages_dropped: usize,
    ) -> session::Result<()> {
        if let Some(run) = &mut app.client_run {
            run.compaction = None;
        }
        // 压缩摘要是下一次模型调用的内部上下文，界面只需知道压缩结果。
        let completed = self.activity(ActivityState::Completed, messages_dropped);
        if self.standalone.is_some() {
            if let Err(error) = app
                .session
                .record(completed.clone())
                .and_then(|()| app.commit_context(TurnStatus::Completed))
            {
                app.emit(
                    out,
                    AgentEvent::History(self.activity(ActivityState::Failed, 0)),
                );
                app.emit(out, AgentEvent::Status(String::new()));
                return Err(error);
            }
            app.emit(out, AgentEvent::History(completed));
        } else {
            app.record_activity(out, completed);
        }
        drop(self.standalone.take());
        report_context_budget(app, out);
        app.task_event(
            out,
            AgentEvent::ConversationCompacted {
                summary,
                messages_dropped,
            },
        );
        app.emit(out, AgentEvent::Status("🧠 context compacted".into()));
        Ok(())
    }
}

/// 异步托管路径：轮内压缩由原轮次提交，空闲时单独持锁，只有摘要保存成功后才报告完成。
async fn run_async(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> session::Result<Option<(String, usize)>> {
    let Some(mut session) = CompactionSession::begin(app, out)? else {
        return Ok(None);
    };
    if session.is_standalone() {
        // 本地摘要也给宿主一次在提交前取消的机会。
        tokio::task::yield_now().await;
    }
    let debug_log_dir = app.session.manager.data_dir().to_path_buf();
    let meter = app.session.meter();
    let (summary, messages_dropped) = loop {
        let summary = tokio::select! {
            biased;
            _ = app.turn_cancel.cancelled() => {
                session.cancel(app, out);
                if require_model_summary {
                    return Err(SessionError::Operation(
                        "已取消压缩，原上下文已保留。".into(),
                    ));
                }
                return Ok(None);
            }
            summary = async {
                let client = app.http_client.as_ref();
                if require_model_summary {
                    session
                        .plan
                        .recovery_summary(&app.messages, client, &app.backend, Some(&debug_log_dir), &meter)
                        .await
                } else {
                    Some(
                        session
                            .plan
                            .summarize(&app.messages, client, &app.backend, Some(&debug_log_dir), &meter)
                            .await,
                    )
                }
            } => summary,
        };
        let Some(summary) = summary else {
            session.fail(app, out);
            return Err(SessionError::Operation(
                "压缩失败，未获得有效的短摘要。原上下文已保留，可切换模型后重试。".into(),
            ));
        };
        if let Some(dropped) = session.try_commit(app, out, &summary) {
            break (summary, dropped);
        }
    };
    session.finish(app, out, summary.clone(), messages_dropped)?;
    Ok(Some((summary, messages_dropped)))
}

pub(super) async fn maybe_compact_before_call(app: &mut AgentState, out: &mut dyn EventSink) {
    if !should_auto_compact(app) {
        return;
    }
    if let Err(error) = run_async(app, out, false).await {
        app.report_session_error(out, &error);
    }
}

/// 用户手动触发 compact（`/compact` 命令或恢复动作）。
pub(super) async fn perform_manual_compact(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> session::Result<Option<(String, usize)>> {
    if !validate_manual(app, out, require_model_summary)? {
        return Ok(None);
    }
    run_async(app, out, require_model_summary).await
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
) -> (oneshot::Receiver<String>, AbortOnDrop) {
    let (tx, rx) = oneshot::channel();
    let worker = tokio::spawn(async move {
        let summary =
            Compaction::summarize_slice(older, client, backend, Some(&debug_log_dir), &meter).await;
        let _ = tx.send(summary);
    });
    (rx, AbortOnDrop(worker))
}

/// 轮询宿主使用的后台非阻塞压缩任务，复用 `CompactionSession` 的全部校验、落盘与事件规则。
pub(super) struct PolledCompaction {
    session: CompactionSession,
    auto_then_llm: bool,
    rx: oneshot::Receiver<String>,
    worker: AbortOnDrop,
}

impl PolledCompaction {
    pub(super) fn start(
        app: &mut AgentState,
        out: &mut dyn EventSink,
        manual: bool,
    ) -> Option<Self> {
        if manual {
            app.pending_manual_compact = false;
            match validate_manual(app, out, false) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(error) => {
                    app.report_session_error(out, &error);
                    return None;
                }
            }
        } else {
            app.sync_session_settings(out);
        }
        let session = match CompactionSession::begin(app, out) {
            Ok(Some(session)) => session,
            Ok(None) => return None,
            Err(error) => {
                app.report_session_error(out, &error);
                return None;
            }
        };
        app.compacting = true;
        let older = session.plan.slice(&app.messages);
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
            Err(oneshot::error::TryRecvError::Closed) => {
                let pending = slot.take().unwrap();
                app.compacting = false;
                app.emit(out, AgentEvent::Status(String::new()));
                drop(pending);
                return;
            }
        };
        let mut pending = slot.take().unwrap();
        let Some(messages_dropped) = pending.session.try_commit(app, out, &summary) else {
            // 窗口变小需要扩大摘要范围时，继续以非阻塞方式再摘要一次。
            let older = pending.session.plan.slice(&app.messages);
            let (rx, worker) = spawn_summary_worker(
                older,
                app.http_client.clone(),
                app.backend.clone(),
                app.session.manager.data_dir().to_path_buf(),
                app.session.meter(),
            );
            pending.rx = rx;
            pending.worker = worker;
            *slot = Some(pending);
            return;
        };
        app.compacting = false;
        let auto_then_llm = pending.auto_then_llm;
        if let Err(error) = pending.session.finish(app, out, summary, messages_dropped) {
            app.report_session_error(out, &error);
            return;
        }
        if auto_then_llm && !app.turn_cancel.is_cancelled() {
            app.needs_agent_executor = true;
        }
    }

    pub(super) fn interrupt(self, app: &mut AgentState, out: &mut dyn EventSink) {
        drop(self.worker);
        app.compacting = false;
        self.session.cancel(app, out);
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
