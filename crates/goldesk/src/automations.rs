//! 本地间隔调度桌面胶水。数据模型、持久化锁与无人值守只读执行均由 `goldbot-core::automation` 提供。
mod view;

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use goldbot_core::{
    SessionHandle,
    automation::{AutomationStore, Book, Report, Rule, run_automation_rule},
};
use gpui_kit::{
    component::input::{InputState, TextareaState},
    *,
};

use crate::{Goldesk, style::Palette};

pub struct Automations {
    pub visible: bool,
    pub running: Option<u64>,
    pub unread: bool,
    name: Entity<InputState>,
    prompt: Entity<TextareaState>,
    minutes: i64,
    book: Book,
    store: Option<Arc<AutomationStore>>,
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

impl Goldesk {
    pub fn show_automations(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        view::show_automations(self, w, cx);
    }

    pub fn automation_page(&self, p: Palette, cx: &mut Context<Self>) -> Div {
        view::automation_page(self, p, cx)
    }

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
                            && !desk
                                .ui
                                .settings
                                .as_ref()
                                .is_some_and(|s| s.saving_provider())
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
        let task =
            cx.background_spawn(async move { AutomationStore::load(dir, Utc::now().timestamp()) });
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
            let outcome = run_automation_rule(&engine, &rule, |handle| {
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
    use crate::ui_tests::TestModel;
    use goldbot_core::{
        CoreConfig, CoreEngine, McpPolicy, OpenSessionRequest, TurnStatus,
        automation::{Book, run_automation_rule},
        types::AssistMode,
    };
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
                    run_automation_rule(&engine, &rule, |h| {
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
        let req = OpenSessionRequest::unattended_readonly(std::env::temp_dir());
        assert_eq!(req.initial_settings.unwrap().mode, AssistMode::Plan);
        assert!(matches!(req.policy.mcp, McpPolicy::Disabled));
        assert!(req.policy.restrict_files && req.policy.non_interactive);
        assert!(!req.policy.explicit_yes && !req.policy.allow_model_mode_change);
    }
}
