//! 本地间隔调度。每次使用新的只读会话，不继承打开会话的授权、MCP 或草稿。
mod store;
mod view;

use std::{path::PathBuf, sync::Arc, time::Duration};

use chrono::Utc;
use goldbot_core::{
    CoreEngine, CoreEvent, McpPolicy, OpenSessionRequest, SessionHandle, TurnStatus,
    agent::profile::ProjectScope,
    types::{AssistMode, SessionSettings},
};
use gpui_kit::{
    component::input::{InputState, TextareaState},
    *,
};

use crate::Goldesk;
use store::{Book, Report, Rule, Store};

pub struct Automations {
    pub visible: bool,
    pub running: Option<u64>,
    pub unread: bool,
    name: Entity<InputState>,
    prompt: Entity<TextareaState>,
    minutes: i64,
    book: Book,
    store: Option<Arc<Store>>,
    busy: bool,
    pending: Option<(u64, Report)>,
    handle: Option<SessionHandle>,
    stop: bool,
    notice: Option<String>,
    remove: Option<u64>,
}

impl Automations {
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub fn has_draft(&self, cx: &App) -> bool {
        !self.name.read(cx).value().is_empty() || !self.prompt.read(cx).value().is_empty()
    }

    pub fn new(w: &mut Window, cx: &mut Context<Goldesk>) -> Self {
        Self {
            visible: false,
            running: None,
            unread: false,
            book: Book::default(),
            store: None,
            busy: false,
            pending: None,
            handle: None,
            stop: false,
            notice: None,
            remove: None,
            minutes: 1440,
            name: cx.new(|cx| InputState::new(w, cx).placeholder("任务名称")),
            prompt: cx.new(|cx| {
                TextareaState::new(w, cx)
                    .rows(3)
                    .placeholder("例如，检查最近改动并整理可能的回归风险")
            }),
        }
    }
}

fn request(cwd: PathBuf) -> OpenSessionRequest {
    let mut settings = SessionSettings::defaults();
    settings.mode = AssistMode::Plan;
    let mut req = OpenSessionRequest::desktop(cwd).with_initial_settings(settings);
    req.policy.mcp = McpPolicy::Disabled;
    req.policy.non_interactive = true;
    req.policy.project_scope = ProjectScope::WorkspaceOnly;
    req.policy.allow_worker_model_override = false;
    req
}

async fn execute(
    engine: CoreEngine,
    rule: Rule,
    started: impl FnOnce(&SessionHandle) -> bool,
) -> Report {
    let failure = |status: &str| Report {
        time: Utc::now().timestamp(),
        status: status.into(),
        session: None,
    };
    let Ok(mut opened) = engine.create_session(request(rule.cwd)).await else {
        return failure("项目无法打开");
    };
    let h = opened.handle;
    if h.submit_text(rule.prompt).await.is_err() {
        let _ = h.close().await;
        return failure("提交失败，请检查默认模型和项目配置");
    }
    if !started(&h) {
        h.cancel_turn();
    }
    let mut report = failure("中断");
    while let Some(event) = opened.events.recv().await {
        match event {
            CoreEvent::TurnFinished { status } => {
                report.status = match status {
                    TurnStatus::Completed => "已完成",
                    TurnStatus::WaitingForAnswer => "等待补充",
                    TurnStatus::Cancelled => "已取消",
                    TurnStatus::LimitReached => "达到上限",
                    TurnStatus::Failed => "执行失败",
                    TurnStatus::ContextCleared => "上下文已清空",
                }
                .into();
                if h.history().await.is_ok_and(|history| !history.is_empty()) {
                    let _ = h.set_title(format!("自动化 · {}", rule.name)).await;
                    report.session = Some(h.id().to_owned());
                }
                break;
            }
            // 非交互策略不应产生授权请求。遇到意外请求时取消，不自行代答。
            CoreEvent::ApprovalRequested(_)
            | CoreEvent::QuestionRequested(_)
            | CoreEvent::McpConsentRequested(_) => h.cancel_turn(),
            _ => {}
        }
    }
    let _ = h.close().await;
    report.time = Utc::now().timestamp();
    report
}

impl Goldesk {
    pub fn start_scheduler(&mut self, cx: &mut Context<Self>) {
        self.read_rules(cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                if this
                    .update(cx, |desk, cx| {
                        let a = &desk.automations;
                        if !desk.restarting()
                            && a.store.is_some()
                            && !a.busy
                            && a.running.is_none()
                            && !desk.settings.as_ref().is_some_and(|s| s.saving_provider())
                            && let Some(id) = a.book.next_due(Utc::now().timestamp())
                        {
                            desk.run_rule(id, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn read_rules(&mut self, cx: &mut Context<Self>) {
        let a = &mut self.automations;
        if a.busy || a.store.is_some() {
            return;
        }
        a.busy = true;
        let dir = self.engine.data_dir().to_owned();
        let task = cx.background_spawn(async move { Store::load(dir, Utc::now().timestamp()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |desk, cx| {
                let a = &mut desk.automations;
                a.busy = false;
                match result {
                    Ok((store, book)) => {
                        a.store = Some(Arc::new(store));
                        a.book = book;
                        a.notice = None;
                    }
                    Err(e) => a.notice = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_rules(&mut self, book: Book, start: Option<Rule>, cx: &mut Context<Self>) {
        let a = &mut self.automations;
        let Some(store) = a.store.clone() else { return };
        if a.busy {
            return;
        }
        a.busy = true;
        a.notice = None;
        a.remove = None;
        let task = cx.background_spawn(async move { store.save(&book).map(|()| book) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |desk, cx| {
                let a = &mut desk.automations;
                a.busy = false;
                match result {
                    Ok(book) => {
                        a.book = book;
                        if let Some(rule) = start {
                            desk.execute_rule(rule, cx);
                        }
                    }
                    Err(e) => {
                        a.notice = Some(e);
                        a.store = None;
                    }
                }
                if let Some((id, outcome)) = desk.automations.pending.take() {
                    desk.rule_finished(id, outcome, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn updating_automation(&self) -> bool {
        self.automations.busy || self.automations.running.is_some()
    }

    fn run_rule(&mut self, id: u64, cx: &mut Context<Self>) {
        let a = &mut self.automations;
        if a.busy || a.running.is_some() {
            return;
        }
        let mut book = a.book.clone();
        if let Some(rule) = book.reschedule(id, Utc::now().timestamp()) {
            self.save_rules(book, Some(rule), cx);
        }
    }

    fn execute_rule(&mut self, rule: Rule, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        let id = rule.id;
        self.automations.running = Some(id);
        self.automations.stop = false;
        cx.spawn(async move |this, cx| {
            let outcome = execute(engine, rule, |handle| {
                this.update(cx, |desk, cx| {
                    desk.automations.handle = Some(handle.clone());
                    cx.notify();
                    !desk.automations.stop
                })
                .unwrap_or(false)
            })
            .await;
            let _ = this.update(cx, |desk, cx| desk.rule_finished(id, outcome, cx));
        })
        .detach();
        cx.notify();
    }

    fn rule_finished(&mut self, id: u64, outcome: Report, cx: &mut Context<Self>) {
        let a = &mut self.automations;
        if a.busy {
            a.pending = Some((id, outcome));
            return;
        }
        a.handle = None;
        a.running = None;
        a.unread = !a.visible;
        let mut book = a.book.clone();
        if let Some(rule) = book.rules.iter_mut().find(|r| r.id == id) {
            rule.last = Some(outcome);
            self.save_rules(book, None, cx);
        }
        self.refresh(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{execute, request, store::Book};
    use crate::ui_tests::TestModel;
    use goldbot_core::{CoreConfig, CoreEngine, McpPolicy, TurnStatus, types::AssistMode};
    use serde_json::json;

    #[test]
    fn report_opens_the_committed_plan_and_does_not_offer_writes_or_shell() {
        let model = TestModel::new(vec![json!({"role":"assistant","content":"只读检查已完成"})]);
        let dir = std::env::temp_dir().join(format!(
            "goldesk-run-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let engine = CoreEngine::start(CoreConfig::with_data_dir(dir.join("data"))).unwrap();
        model.configure(&engine);
        let mut book = Book::default();
        book.add(cwd.clone(), "只读测试".into(), "概括项目".into(), 60, 0)
            .unwrap();
        let rule = book.rules.remove(0);
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let report = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    execute(engine.clone(), rule, |h| {
                        assert_eq!(h.snapshot().settings.mode, AssistMode::Plan);
                        true
                    }),
                )
                .await
                .unwrap();
                assert_eq!(report.status, "已完成");
                let (info, history) = engine
                    .inspect_session(cwd, report.session.unwrap())
                    .await
                    .unwrap();
                assert_eq!(info.title.as_deref(), Some("自动化 · 只读测试"));
                assert_eq!(history.len(), 1);
                assert_eq!(history[0].status, TurnStatus::Completed);
                engine.shutdown().await;
            });
        let requests = model.requests();
        let tools = requests[0]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["function"]["name"] == "read"));
        for name in ["shell", "write", "update", "set_mode", "create_mcp"] {
            assert!(
                !tools.iter().any(|t| t["function"]["name"] == name),
                "不应公开 {name}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn unattended_work_is_plan_only_and_no_mcp() {
        let req = request(std::env::temp_dir());
        assert_eq!(req.initial_settings.unwrap().mode, AssistMode::Plan);
        assert!(matches!(req.policy.mcp, McpPolicy::Disabled));
        assert!(req.policy.restrict_files && req.policy.non_interactive);
        assert!(!req.policy.explicit_yes && !req.policy.allow_model_mode_change);
    }
}
