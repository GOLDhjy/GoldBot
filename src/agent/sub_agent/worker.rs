//! 子代理执行宿主。共享引擎负责模型与工具，宿主处理收信、活动记录、取消和超时。

use std::{path::PathBuf, pin::pin, sync::Arc, time::Duration};

use anyhow::{Result, bail, ensure};
use tokio::sync::watch;

use super::{Activity, SubAgentResult, SubAgentStatus, WorkerRequest};
use crate::agent::{
    context,
    dispatch::{self, Scope, Tool},
    engine::{self, ModelRequest, Policy, ReactEngine, Step},
    protocol,
    provider::Message,
    react::{close_pending_calls, sync_worker_access, worker_prompt},
};
use crate::session::{Session, TurnCancel};
use crate::tools::{file_edits::FileEdits, skills::Skill};
use crate::types::{AssistMode, LlmAction, SessionSettings};

const DEFAULT_SUBAGENT_TIMEOUT_SECS: u64 = 600;
const DEFAULT_SUBAGENT_MAX_STEPS: usize = 30;

#[derive(Clone)]
pub(crate) struct WorkerConfig {
    file_edits: FileEdits,
    pub read_only: bool,
    workspace: PathBuf,
    session_settings: watch::Receiver<SessionSettings>,
    http_client: reqwest::Client,
    skills: Arc<Vec<Skill>>,
    pub preloaded_skill_contexts: Vec<String>,
    pub max_steps: usize,
    pub timeout: Duration,
}

impl WorkerConfig {
    pub fn new(
        http_client: reqwest::Client,
        session: &Session,
        skills: Arc<Vec<Skill>>,
        file_edits: FileEdits,
    ) -> Self {
        Self {
            file_edits,
            read_only: false,
            workspace: session.cwd().to_owned(),
            session_settings: session.subscribe(),
            http_client,
            skills,
            preloaded_skill_contexts: Vec::new(),
            max_steps: DEFAULT_SUBAGENT_MAX_STEPS,
            timeout: Duration::from_secs(DEFAULT_SUBAGENT_TIMEOUT_SECS),
        }
    }

    fn initial_messages(&self, request: &mut WorkerRequest) -> Result<Vec<Message>> {
        let mut messages = std::mem::take(&mut request.job.context);
        // 恢复时保留原身份和对话，避免重复注入模板或技能。
        if messages.is_empty() {
            let mode = self.session_settings.borrow().mode;
            let prompt = worker_prompt(
                &self.workspace,
                self.read_only,
                mode,
                &self.skills,
                &request.job.identity,
            )?;
            messages.push(Message::system(prompt));
            for skill in &self.preloaded_skill_contexts {
                messages.push(Message::user(format!("[Preloaded skill]\n{skill}")));
            }
        }
        messages.push(Message::user(std::mem::take(&mut request.job.prompt)));
        Ok(messages)
    }

    fn prepare<'a>(&self, action: &'a LlmAction) -> Result<Tool<'a>> {
        let scope = Scope::Worker {
            read_only: self.read_only,
        };
        dispatch::prepare(
            &self.workspace,
            &self.session_settings.borrow(),
            scope,
            action,
        )
    }

    /// 在阻塞线程中重新检查实时权限，只有实际获准执行的工具才计数。
    fn local_tool(
        &mut self,
        action: LlmAction,
        cancel: &TurnCancel,
        report: impl Fn(&'static str),
    ) -> Result<(i32, String)> {
        ensure!(!cancel.is_cancelled(), "子任务已取消");
        let tool = self.prepare(&action)?;
        report(tool.name());
        match tool {
            Tool::Local(local) => Ok(local.run(&mut self.file_edits, &self.skills)?.into_reply()),
            Tool::Scan(scan) => Ok((0, scan.run(cancel)?)),
            Tool::Shell { command, .. } => {
                let result = dispatch::shell(&self.workspace, command, false, cancel)?;
                Ok((result.exit_code, result.output))
            }
            Tool::Web(_) | Tool::MainOnly => bail!("不支持的本地工具"),
        }
    }
}

impl WorkerRequest {
    fn report(&self, activity: Activity) {
        let _ = self.events.send((self.id, activity));
    }

    fn append(&self, messages: &mut Vec<Message>, text: String) {
        messages.push(Message::user(text));
        self.report(Activity::Message);
    }

    fn check_cancelled(&self) -> Result<(), SubAgentStatus> {
        if self.cancel.is_cancelled() || self.parent_cancel.is_cancelled() {
            return Err(SubAgentStatus::Cancelled);
        }
        Ok(())
    }

    /// 先关闭再排空，避免遗漏最终答复到达时仍在传输的指令。
    async fn close_inbox(&mut self, messages: &mut Vec<Message>) -> bool {
        self.inbox.close();
        let mut received = false;
        while let Some(text) = self.inbox.recv().await {
            self.append(messages, text);
            received = true;
        }
        received
    }
}

// 活动面板只接收文件名和常用命令类别，过滤路径、选项、查询内容和脚本正文。
fn activity_target(action: &LlmAction) -> Option<String> {
    match action {
        LlmAction::ReadFile { path, .. }
        | LlmAction::WriteFile { path, .. }
        | LlmAction::UpdateFile { path, .. }
        | LlmAction::SearchFiles { path, .. }
        | LlmAction::GlobFiles { path, .. } => {
            let name = std::path::Path::new(path).file_name()?.to_str()?;
            let short = name
                .chars()
                .filter(|c| !c.is_control())
                .take(36)
                .collect::<String>();
            (!short.is_empty()).then_some(short)
        }
        LlmAction::Shell { command } => {
            let mut parts = command.split_whitespace();
            let name = match (parts.next()?, parts.next()) {
                ("cargo", Some(sub @ ("build" | "test" | "check" | "fmt" | "clippy"))) => {
                    format!("cargo {sub}")
                }
                ("git", Some(sub @ ("status" | "diff" | "log" | "show"))) => format!("git {sub}"),
                (
                    tool
                    @ ("rg" | "ls" | "find" | "grep" | "cat" | "Get-ChildItem" | "Get-Content"),
                    _,
                ) => tool.into(),
                _ => return None,
            };
            Some(name)
        }
        _ => None,
    }
}

type Outcome = Result<String, SubAgentStatus>;

pub(super) async fn run(mut request: WorkerRequest, config: WorkerConfig) -> SubAgentResult {
    let mut messages = match config.initial_messages(&mut request) {
        Ok(messages) => messages,
        Err(error) => {
            let reason = error.to_string();
            let output = format!("[SubAgent failed: {reason}]");
            return SubAgentResult::stopped(SubAgentStatus::Failed(reason), &output);
        }
    };
    let cancel = request.cancel.clone();
    let parent = request.parent_cancel.clone();
    let timeout = config.timeout;
    let job = run_loop(&mut request, config, &mut messages);
    let outcome = supervise(&cancel, &parent, timeout, job).await;

    // 工具异常或中断也要配对所有调用 ID，避免恢复后出现悬空的工具请求。
    close_pending_calls(&mut messages, "子任务已中断");
    request.close_inbox(&mut messages).await;
    let (status, output) = match outcome {
        Ok(output) => (SubAgentStatus::Completed, output),
        Err(status) => {
            let output = match &status {
                SubAgentStatus::Failed(reason) => format!("[SubAgent failed: {reason}]"),
                status => format!("[子任务{}]", status.label()),
            };
            (status, output)
        }
    };
    SubAgentResult {
        status,
        output,
        messages,
    }
}

/// 超时覆盖整个执行过程。网络请求可直接停止，阻塞工具必须先通知退出再回收，
/// 避免返回“已取消”后，上一轮的命令或文件修改仍在进行。
async fn supervise(
    cancel: &TurnCancel,
    parent: &TurnCancel,
    timeout: Duration,
    job: impl Future<Output = Outcome>,
) -> Outcome {
    let mut job = pin!(job);
    let status = tokio::select! {
        biased;
        _ = parent.cancelled() => SubAgentStatus::Cancelled,
        _ = cancel.cancelled() => SubAgentStatus::Cancelled,
        _ = tokio::time::sleep(timeout) => SubAgentStatus::Timeout,
        result = &mut job => return result,
    };
    cancel.cancel();
    let _ = job.await;
    Err(status)
}

async fn run_loop(
    request: &mut WorkerRequest,
    mut config: WorkerConfig,
    messages: &mut Vec<Message>,
) -> Outcome {
    let mut engine = ReactEngine::default();
    while engine.steps < config.max_steps {
        request.check_cancelled()?;
        while let Ok(text) = request.inbox.try_recv() {
            request.append(messages, text);
        }
        // 每轮继承当前会话的模型、推理级别和模式，编辑器不允许覆盖模型。
        let settings = config.session_settings.borrow_and_update().clone();
        let mut backend = settings.backend;
        if !config.read_only
            && let Some(model) = &request.job.model
        {
            backend = backend.with_model(model);
        }
        let read_only = config.read_only || settings.mode == AssistMode::Plan;
        sync_worker_access(&mut messages[0].content, read_only);
        let tools = protocol::tools(read_only, true);
        request.report(Activity::Thinking);
        let llm_result = tokio::select! {
            biased;
            _ = request.cancel.cancelled() => return Err(SubAgentStatus::Cancelled),
            // 指令到达时丢弃未完成的模型请求。正在执行的工具则要等结果入栈才收信。
            Some(text) = request.inbox.recv() => {
                request.append(messages, text);
                continue;
            }
            result = async {
                let compacted = context::compact_worker(messages, &backend, &config.http_client, &tools, &mut engine.meter).await;
                // 压缩也会请求模型。期间若切换了模式或模型，按新配置重新准备本步。
                if compacted && config.session_settings.has_changed().unwrap_or(false) {
                    return None;
                }
                let call = ModelRequest {
                    backend: &backend, client: &config.http_client, messages, tools: &tools,
                    retry: engine.retry.as_ref(),
                };
                Some(call.send(false, |_| {}, |_| {}).await)
            } => match result {
                Some(result) => result,
                None => continue,
            },
        };
        request.check_cancelled()?;
        let policy = Policy::Worker {
            accept_final: &mut || request.mailbox.close_if_idle(&mut request.inbox),
        };
        let action = match engine.advance(messages, llm_result, policy) {
            Ok(Step::Actions(mut actions)) => actions.pop().expect("子代理每步恰有一个动作"),
            Ok(Step::Retry | Step::Defer) => continue,
            Ok(Step::Failed(reason)) => return Err(SubAgentStatus::Failed(reason)),
            Err(_) => {
                return Err(SubAgentStatus::Failed(
                    "子代理模型请求失败，请检查模型配置和网络连接".into(),
                ));
            }
        };
        if let LlmAction::Final { summary } = action {
            return Ok(summary);
        }

        let result = match action {
            action @ LlmAction::WebSearch { .. } => match config.prepare(&action) {
                Ok(Tool::Web(query)) => {
                    request.report(Activity::Tool("web_search", None));
                    tokio::select! {
                        _ = request.cancel.cancelled() => return Err(SubAgentStatus::Cancelled),
                        result = dispatch::web(&config.http_client, query) => result.map(|body| (0, body)),
                    }
                }
                Err(error) => Err(error),
                _ => unreachable!("网络搜索应由异步工具执行"),
            },
            action => {
                let id = request.id;
                let events = request.events.clone();
                let cancel = request.cancel.clone();
                // 同一子代理串行使用文件读版本，将所有权随工具交回，无需全局锁。
                let (next, result) = tokio::task::spawn_blocking(move || {
                    let target = activity_target(&action);
                    let result = config.local_tool(action, &cancel, |name| {
                        let _ = events.send((id, Activity::Tool(name, target.clone())));
                    });
                    (config, result)
                })
                .await
                .map_err(|_| SubAgentStatus::Failed("子代理工具异常退出".into()))?;
                config = next;
                result
            }
        };
        let (code, output) = result.unwrap_or_else(|e| (-1, format!("{e:#}")));
        engine::observe(
            messages,
            &format!("Tool result (exit={code}):"),
            &output,
            None,
        );
    }
    Err(SubAgentStatus::Failed(
        "达到步数上限，未收到完整的最终答复".into(),
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use tokio::sync::mpsc;

    use super::*;
    use crate::agent::provider::LlmBackend;
    use crate::agent::sub_agent::Mailbox;
    use crate::session::SessionManager;

    fn config(mode: AssistMode) -> WorkerConfig {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        let settings = SessionSettings {
            mode,
            backend: LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap(),
        };
        let session = SessionManager::new(std::env::temp_dir())
            .draft(root, settings)
            .unwrap();
        WorkerConfig::new(
            reqwest::Client::new(),
            &session,
            Arc::default(),
            FileEdits::default(),
        )
    }

    fn request() -> (WorkerRequest, Mailbox) {
        let (tx, inbox) = Mailbox::channel();
        let request = WorkerRequest {
            id: 10,
            job: super::super::Job {
                prompt: "调查调用者".into(),
                ..Default::default()
            },
            cancel: TurnCancel::default(),
            parent_cancel: TurnCancel::default(),
            mailbox: tx.clone(),
            inbox,
            events: mpsc::unbounded_channel().0,
        };
        (request, tx)
    }

    #[tokio::test]
    async fn pending_message_keeps_the_mailbox_open_for_followups() {
        let (mut request, tx) = request();
        tx.send("先检查取消".into()).unwrap();
        assert!(!request.mailbox.close_if_idle(&mut request.inbox));
        assert_eq!(request.inbox.recv().await.unwrap(), "先检查取消");
        tx.send("再检查超时".into()).unwrap();
        assert_eq!(request.inbox.recv().await.unwrap(), "再检查超时");
        assert!(request.mailbox.close_if_idle(&mut request.inbox));
        assert!(tx.send("已结束".into()).is_err());
    }

    #[tokio::test]
    async fn closing_inbox_preserves_every_accepted_message() {
        let (mut request, tx) = request();
        let (events, mut rx) = mpsc::unbounded_channel();
        request.events = events;
        let mut messages = Vec::new();
        tx.send("补充一".into()).unwrap();
        tx.send("补充二".into()).unwrap();
        assert!(request.close_inbox(&mut messages).await);
        assert!(tx.send("补充三".into()).is_err());
        assert!(!request.close_inbox(&mut messages).await);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "补充一");
        assert_eq!(messages[1].content, "补充二");
        assert!(matches!(rx.try_recv(), Ok((10, Activity::Message))));
        assert!(matches!(rx.try_recv(), Ok((10, Activity::Message))));
    }

    #[tokio::test]
    async fn parent_cancellation_is_local_and_history_can_resume() {
        let mut config = config(AssistMode::Off);
        config.preloaded_skill_contexts.push("技能内容".into());
        let (first, tx) = request();
        first.parent_cancel.cancel();
        tx.send("留待下次处理".into()).unwrap();
        let result = run(first, config.clone()).await;
        assert!(matches!(result.status, SubAgentStatus::Cancelled));
        let (mut next, _) = request();
        next.job.context = result.messages;
        next.job.prompt = "继续".into();
        let messages = config.initial_messages(&mut next).unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[1].content, "[Preloaded skill]\n技能内容");
        assert_eq!(messages[2].content, "调查调用者");
        assert_eq!(messages[3].content, "留待下次处理");
        assert_eq!(messages[4].content, "继续");
    }

    #[tokio::test]
    async fn timeout_signals_worker_and_waits_for_cleanup() {
        let parent = TurnCancel::default();
        let worker = TurnCancel::default();
        let mut cleaned = false;
        let job = async {
            worker.cancelled().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            cleaned = true;
            Err(SubAgentStatus::Cancelled)
        };
        let outcome = supervise(&worker, &parent, Duration::from_millis(1), job).await;
        assert!(matches!(outcome, Err(SubAgentStatus::Timeout)));
        assert!(cleaned);
        assert!(!parent.is_cancelled());
    }

    #[test]
    fn activity_does_not_show_shell_arguments_or_full_paths() {
        let shell = |command: &str| {
            activity_target(&LlmAction::Shell {
                command: command.into(),
            })
        };
        assert_eq!(
            shell("cargo test --token secret").as_deref(),
            Some("cargo test")
        );
        assert!(shell("FOO=private custom-program").is_none());
        let file = LlmAction::ReadFile {
            path: "private/project/src/main.rs".into(),
            offset: None,
            limit: None,
        };
        assert_eq!(activity_target(&file).as_deref(), Some("main.rs"));
    }

    #[test]
    fn worker_never_inherits_delegation_or_approval_authority() {
        for mode in [AssistMode::Off, AssistMode::Yolo] {
            let worker = config(mode);
            for action in [
                LlmAction::Agent(crate::types::AgentAction::Spawn {
                    description: "调用下级".into(),
                    prompt: "继续委派".into(),
                    identity: Default::default(),
                }),
                LlmAction::Agent(crate::types::AgentAction::Wait { agent_id: None }),
                LlmAction::Agent(crate::types::AgentAction::List),
                LlmAction::SetMode {
                    mode: AssistMode::Yolo,
                },
                LlmAction::Shell {
                    command: "diskpart".into(),
                },
            ] {
                assert!(worker.prepare(&action).is_err());
            }
            let confirm = LlmAction::Shell {
                command: "echo test > report.txt".into(),
            };
            assert_eq!(worker.prepare(&confirm).is_ok(), mode == AssistMode::Yolo);
        }
    }

    #[test]
    fn restricted_workers_report_only_permitted_tools() {
        for mode in [AssistMode::Off, AssistMode::Plan] {
            let mut config = config(mode);
            config.read_only = mode == AssistMode::Off;
            let signal = TurnCancel::default();
            let activity = Cell::new("");
            let report = |name| activity.set(name);
            let shell = LlmAction::Shell {
                command: "echo example".into(),
            };
            assert!(config.local_tool(shell, &signal, report).is_err());
            assert_eq!(activity.get(), "");
            let read = LlmAction::ReadFile {
                path: "Cargo.toml".into(),
                offset: None,
                limit: Some(1),
            };
            assert!(config.local_tool(read, &signal, report).is_ok());
            assert_eq!(activity.get(), "read");
        }
    }
}
