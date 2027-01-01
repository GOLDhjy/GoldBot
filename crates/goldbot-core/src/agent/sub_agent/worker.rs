//! 子代理执行宿主。共享引擎负责模型与工具，宿主处理收信、活动记录、取消和超时。

use std::{path::PathBuf, pin::pin, sync::Arc, time::Duration};

use anyhow::{Result, bail, ensure};
use tokio::sync::{oneshot, watch};

use super::{Activity, SubAgentResult, SubAgentStatus, WorkerPermit, WorkerRequest, WorkerReview};
use crate::agent::{
    batch::ToolBatch,
    context,
    dispatch::{self, DispatchScope, Tool},
    engine::{self, ModelRequest, Policy, ReactEngine, Step},
    profile::HostProfile,
    protocol,
    provider::{LlmBackend, Message, SummarySource},
    react::{close_pending_calls, session_context, sync_worker_access, worker_prompt},
};
use crate::cancel::TurnCancel;
use crate::session::{Session, WorkerEvent, WorkerFailure, WorkerMessageKind};
use crate::tools::{
    AdditionalDirectories, file_edits::FileEdits, safety::RiskLevel, skills::Skill,
    terminal::Terminal,
};
use crate::types::{AssistMode, LlmAction, SessionSettings};

const DEFAULT_SUBAGENT_TIMEOUT_SECS: u64 = 1_200;
const DEFAULT_SUBAGENT_MAX_STEPS: usize = 100;
const STEP_WARNING_THRESHOLD: usize = 10;
const SUMMARY_INSTRUCTION: &str = "\
这是本次子任务的最后一步，不能再调用工具。请直接用正文向主代理总结已有结果，\
说明已完成的工作、关键结论和依据。若任务尚未完成，请以「[未完成]」开头，\
列出未完成项和建议的下一步。不要把未验证的结果说成已完成。";

#[derive(Clone)]
pub(crate) struct WorkerConfig {
    pub(super) file_edits: FileEdits,
    profile: HostProfile,
    workspace: PathBuf,
    pub additional_directories: AdditionalDirectories,
    pub system_prompt_append: String,
    session_settings: watch::Receiver<SessionSettings>,
    retry_log: engine::RetryLog,
    meter: crate::usage::Meter,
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
        profile: HostProfile,
    ) -> Self {
        Self {
            file_edits,
            profile,
            workspace: session.cwd().to_owned(),
            additional_directories: AdditionalDirectories::default(),
            system_prompt_append: String::new(),
            session_settings: session.subscribe(),
            retry_log: engine::RetryLog::new(session),
            meter: session.meter(),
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
        if messages.is_empty() || request.job.refresh {
            let mode = self.session_settings.borrow().mode;
            let prompt = worker_prompt(
                &self.workspace,
                self.profile.policy(),
                mode,
                &self.skills,
                &request.job.identity,
                &session_context(&self.additional_directories, &self.system_prompt_append),
            )?;
            if let Some(system) = messages.first_mut() {
                // 跨轮更新工作区指令和权限。保留原任务、已加载技能及成对的工具回执。
                *system = Message::system(prompt);
            } else {
                messages.push(Message::system(prompt));
                for skill in &self.preloaded_skill_contexts {
                    messages.push(Message::user(format!("[Preloaded skill]\n{skill}")));
                }
            }
        }
        messages.push(Message::user(std::mem::take(&mut request.job.prompt)));
        Ok(messages)
    }

    /// 编辑器的副作用都需要经过主循环。终端只在命令需要确认时借用交互菜单。
    async fn permit(
        &mut self,
        request: &WorkerRequest,
        action: &LlmAction,
        call: &str,
    ) -> Result<WorkerPermit> {
        // 桌面文件读取也可能需要用户授予外部目录；子代理不得自行放行。
        let (name, needs_review, confirm) =
            if self.profile.policy().uses_mode_managed_external_files()
                && let Some(op) = action.file_operation()
            {
                (op.tool_name(), true, false)
            } else {
                let tool = self.prepare(action, false)?;
                let confirm = matches!(
                    tool,
                    Tool::Shell {
                        risk: RiskLevel::Confirm,
                        ..
                    }
                );
                let review = if self.profile.is_hosted() {
                    action.is_file_edit() || matches!(tool, Tool::Shell { .. } | Tool::Web(_))
                } else {
                    confirm && self.session_settings.borrow().mode != AssistMode::Yolo
                };
                (tool.name(), review, confirm)
            };
        let permit = if needs_review {
            ensure!(
                !self.profile.is_headless(),
                "命令需要确认，未执行。请在交互模式中审核后重试。"
            );
            let (reply, rx) = oneshot::channel();
            request.report(Activity::Review(Box::new(WorkerReview {
                action: action.clone(),
                call_id: call.to_owned(),
                cancel: request.cancel.clone(),
                files: std::mem::take(&mut self.file_edits),
                reply,
            })));
            // 取消时主循环正在回收任务，不能继续等它发回审批。
            let (files, result) = tokio::select! {
                biased;
                _ = request.cancel.cancelled() => bail!("子任务已取消"),
                result = rx => result.map_err(|_| anyhow::anyhow!("审批已中止"))?,
            };
            self.file_edits = files;
            result?
        } else {
            WorkerPermit::Run {
                permit: None,
                terminal: None,
                auto: confirm,
            }
        };
        if !matches!(permit, WorkerPermit::Revise(_)) {
            request.report(Activity::Tool(name, activity_target(action)));
        }
        Ok(permit)
    }

    /// 审批期间和等待阻塞线程时用户都能切换模式，执行前再次核对。
    fn prepare<'a>(&self, action: &'a LlmAction, auto: bool) -> Result<Tool<'a>> {
        let settings = self.session_settings.borrow();
        ensure!(
            !auto || settings.mode == AssistMode::Yolo,
            "已退出 Yolo 模式，自动批准已取消"
        );
        dispatch::protect_storage(&self.workspace, self.retry_log.data_dir(), action)?;
        dispatch::prepare(
            &self.workspace,
            &self.additional_directories,
            &settings,
            DispatchScope::Worker(self.profile.policy()),
            action,
        )
    }

    async fn read(
        &mut self,
        request: &WorkerRequest,
        read: dispatch::Read,
        scope: DispatchScope,
    ) -> Result<(i32, String)> {
        let context = dispatch::ReadContext {
            excluded: Some(dispatch::storage_root(self.retry_log.data_dir())),
            workspace: self.workspace.clone(),
            directories: self.additional_directories.clone(),
            settings: self.session_settings.clone(),
            scope,
            reader: self.file_edits.reader(),
            cancel: request.cancel.clone(),
            on_scan: if matches!(read, dispatch::Read::File { .. }) {
                None
            } else {
                let events = request.events.clone();
                let id = request.id;
                Some(Box::new(move |count| {
                    let _ = events.send((id, Activity::Scan(count)));
                }))
            },
        };
        let result = read.run(context).await;
        Ok(dispatch::read_reply(&mut self.file_edits, result))
    }

    fn local_tool(
        &mut self,
        action: &LlmAction,
        cancel: &TurnCancel,
        terminal: Option<Terminal>,
        permit: Option<crate::agent::permits::CommandPermit>,
        auto: bool,
    ) -> Result<(i32, String)> {
        ensure!(!cancel.is_cancelled(), "子任务已取消");
        match self.prepare(action, auto)? {
            Tool::Local(local) => {
                ensure!(
                    !self.profile.is_hosted() || !action.is_file_edit(),
                    "文件修改必须由宿主审批"
                );
                Ok(local.run(&mut self.file_edits, &self.skills)?.into_reply())
            }
            Tool::Shell { command, .. } => {
                let access = dispatch::ShellAccess {
                    policy: self.profile.policy(),
                    permit,
                };
                let result = dispatch::shell(
                    &self.workspace,
                    command,
                    false,
                    cancel,
                    None,
                    terminal,
                    access,
                )?;
                Ok((result.exit_code, result.output))
            }
            _ => bail!("不支持的子代理工具"),
        }
    }
}

impl WorkerRequest {
    fn tool_started(&self, action: &LlmAction) -> String {
        let call_id = uuid::Uuid::new_v4().to_string();
        self.report(Activity::Detail(WorkerEvent::ToolStarted {
            call_id: call_id.clone(),
            name: action.tool_name().into(),
            category: Some(action.tool_category()),
            target: activity_target(action),
        }));
        call_id
    }

    fn tool_finished(&self, call_id: String, exit_code: i32, output: &str) {
        // 结果原文只回灌给实际调用者。跨端时间线避免再复制文件、命令输出和技能正文。
        let summary = if self.cancel.is_cancelled() {
            "子任务已取消".into()
        } else if exit_code == 0 {
            format!("工具执行成功，返回 {} 字节", output.len())
        } else {
            format!("工具执行失败，退出码 {exit_code}")
        };
        self.report(Activity::Detail(WorkerEvent::ToolFinished {
            call_id,
            exit_code,
            summary,
        }));
    }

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
    // 主循环可能正在等待审批，结束到回收之间的延迟不属于子任务。
    let started = tokio::time::Instant::now();
    let mut messages = match config.initial_messages(&mut request) {
        Ok(messages) => messages,
        Err(error) => {
            let reason = error.to_string();
            let output = format!("[SubAgent failed: {reason}]");
            let mut result = SubAgentResult::stopped(
                SubAgentStatus::Failed(WorkerFailure::Initialization, reason),
                &output,
            );
            result.duration = Some(started.elapsed());
            return result;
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
                SubAgentStatus::Incomplete(summary) => summary.clone(),
                SubAgentStatus::NoSummary => "[未完成] 最后一步未返回有效总结".into(),
                SubAgentStatus::Failed(_, reason) => format!("[SubAgent failed: {reason}]"),
                status => format!("[子任务{}]", status.phase().label()),
            };
            (status, output)
        }
    };
    SubAgentResult {
        status,
        output,
        messages,
        duration: Some(started.elapsed()),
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

fn report_budget(
    events: &tokio::sync::mpsc::UnboundedSender<(u64, Activity)>,
    id: u64,
    engine: &ReactEngine,
    messages: &[Message],
    backend: &LlmBackend,
    last: &mut Option<(u32, u32)>,
) {
    let size = backend.context_window_tokens();
    let used = engine.meter.budget_for(messages, backend, false).usage.used;
    if last.replace((used, size)) != Some((used, size)) {
        let _ = events.send((id, Activity::Detail(WorkerEvent::Usage { used, size })));
    }
}

/// 与主代理共用切片和验收。只发送计数与状态，摘要正文留在子任务上下文。
async fn compact_worker(
    config: &WorkerConfig,
    messages: &mut Vec<Message>,
    backend: &LlmBackend,
    engine: &mut ReactEngine,
) -> Option<String> {
    let (budget, before) = engine.meter.prepare_auto(messages, backend, false);
    let Some(reason) = budget.auto_reason() else {
        return before.map(|used| {
            format!(
                "已精简重复读取 · 估算 {used} → {} tokens",
                budget.usage.used
            )
        });
    };
    let mut text = if let Some(plan) = budget.plan(messages, false) {
        let summary = context::summarize(
            &plan.slice(messages),
            Some(&config.http_client),
            backend,
            Some(config.retry_log.data_dir()),
            &config.meter,
            false,
        )
        .await;
        if plan
            .commit(messages, summary.as_ref(), budget, &mut engine.meter)
            .is_some()
        {
            let fallback = summary.is_some_and(|s| s.source == SummarySource::Local);
            let source = if fallback {
                "本地摘录"
            } else {
                "模型摘要"
            };
            let after = engine.meter.budget_for(messages, backend, false);
            format!(
                "{}，已压缩（{source}）· 估算 {} → {} tokens",
                reason.label(),
                before.unwrap_or(budget.usage.used),
                after.usage.used
            )
        } else {
            "未获得有效的短摘要，已保留原上下文".into()
        }
    } else if budget.over_limit() {
        "没有可压缩的历史".into()
    } else {
        return None;
    };
    if engine
        .meter
        .budget_for(messages, backend, false)
        .over_limit()
    {
        text.push_str("，估算仍超限，请缩短输入或切换模型");
    }
    Some(text)
}

async fn run_loop(
    request: &mut WorkerRequest,
    mut config: WorkerConfig,
    messages: &mut Vec<Message>,
) -> Outcome {
    // 任务独占本次配置，主请求、摘要、搜索和每次重试都使用同一个归属。
    let events = request.events.clone();
    let id = request.id;
    config.meter.observe(move |tokens| {
        let _ = events.send((id, Activity::Receipt(tokens)));
    });
    let mut engine = ReactEngine::default();
    let mut last_usage = None;
    let mut previous_backend = None;
    while engine.steps < config.max_steps {
        request.check_cancelled()?;
        while let Ok(text) = request.inbox.try_recv() {
            request.append(messages, text);
        }
        // 每轮继承当前会话的模型、推理级别和模式，节点模型覆盖由宿主策略独立控制。
        let settings = config.session_settings.borrow_and_update().clone();
        let mut backend = settings.backend;
        if config.profile.policy().allow_worker_model_override
            && let Some(model) = &request.job.model
        {
            backend = backend.with_model(model);
        }
        if previous_backend.as_ref() != Some(&backend) {
            engine.meter.reset_model();
            previous_backend = Some(backend.clone());
        }
        let read_only = settings.mode == AssistMode::Plan;
        sync_worker_access(
            &mut messages[0].content,
            config.profile.policy(),
            settings.mode,
        );
        // 剩余步数包含当前请求。最后一步留给汇报，即使上一步刚用完工具。
        let remaining = config.max_steps - engine.steps;
        let summary_only = remaining == 1;
        let step_instruction = match remaining {
            1 => Some(Message::user(SUMMARY_INSTRUCTION)),
            STEP_WARNING_THRESHOLD => Some(Message::user(format!(
                "本次子任务剩余 {remaining} 步（含本步），最后一步仅用于总结。请在权限内完成必要工作，准备汇报已有结果。"
            ))),
            _ => None,
        };
        let tools = if summary_only {
            Vec::new()
        } else {
            let mut tools = protocol::worker_tools(read_only);
            protocol::apply_file_rules(&mut tools, config.profile.policy(), settings.mode);
            tools
        };
        request.report(if engine.retry.is_some() {
            Activity::Retrying
        } else {
            Activity::Thinking
        });
        let llm_result = tokio::select! {
            biased;
            _ = request.cancel.cancelled() => return Err(SubAgentStatus::Cancelled),
            // 指令到达时丢弃未完成的模型请求。正在执行的工具则要等结果入栈才收信。
            Some(text) = request.inbox.recv() => {
                request.append(messages, text);
                continue;
            }
            result = async {
                engine.set_tools(&tools);
                if let Some(text) = compact_worker(&config, messages, &backend, &mut engine).await {
                    let _ = request.events.send((request.id, Activity::Detail(WorkerEvent::Message { kind: WorkerMessageKind::Compaction, text })));
                }
                // 压缩也会请求模型。换模或切换模式后按新设置重新准备本步。
                if config.session_settings.has_changed().unwrap_or(false) {
                    return None;
                }
                report_budget(&request.events,request.id,&engine,messages,&backend,&mut last_usage);
                let call = ModelRequest {
                    memory: None,
                    manual_recovery: false,
                    resuming: false,
                    backend: &backend, client: &config.http_client, messages, tools: &tools,
                    retry: engine.retry.as_ref(), retry_log: &config.retry_log, worker_id: Some(request.id),
                    meter: &config.meter, token_meter: engine.meter,
                    step_instruction: step_instruction.as_ref(),
                };
                Some(call.send(false, |_| {}, |_| {}, || {
                    let _ = request.events.send((request.id, Activity::Retrying));
                }).await)
            } => match result {
                Some(result) => result,
                None => continue,
            },
        };
        request.check_cancelled()?;
        let mut accept_final = || request.mailbox.close_if_idle(&mut request.inbox);
        let policy = if summary_only {
            // 指令与总结同时到达时，先收信再重新请求，不能因丢弃草稿耗尽最后一步。
            if !accept_final() {
                continue;
            }
            Policy::Summary
        } else {
            Policy::Worker {
                accept_final: &mut accept_final,
            }
        };
        let outcome = engine.advance(messages, llm_result, policy);
        let failure = if outcome.is_err() {
            WorkerFailure::ModelRequest
        } else {
            WorkerFailure::InvalidResponse
        };
        let step = outcome.unwrap_or_else(|_| {
            Step::Failed("子代理模型请求失败，请检查模型配置和网络连接".into())
        });
        report_budget(
            &request.events,
            request.id,
            &engine,
            messages,
            &backend,
            &mut last_usage,
        );
        let actions = match step {
            Step::Actions { actions, .. } => actions,
            Step::Retry { .. } | Step::Defer => continue,
            // 没有下一步可供纠错，保留历史供恢复，并由管理器附上最近的活动。
            Step::Failed(_) if summary_only => {
                return Err(SubAgentStatus::NoSummary);
            }
            Step::Failed(reason) => return Err(SubAgentStatus::Failed(failure, reason)),
        };
        let mut batch = ToolBatch::new(actions);
        while let Some(action) = batch.next(messages) {
            request.check_cancelled()?;
            if let LlmAction::Final { summary } = action {
                if summary_only && summary.trim_start().starts_with("[未完成]") {
                    return Err(SubAgentStatus::Incomplete(summary));
                }
                return Ok(summary);
            }
            let call = request.tool_started(&action);
            let edit = action.is_file_edit();
            let result = match config.permit(request, &action, &call).await {
                Err(error) => Err(error),
                Ok(WorkerPermit::Edited(result)) => Ok(result),
                Ok(WorkerPermit::Read(read, scope)) => config.read(request, read, scope).await,
                Ok(WorkerPermit::Revise(note)) => {
                    let reason = "用户拒绝执行命令，并补充了新指令";
                    request.tool_finished(call, -1, reason);
                    close_pending_calls(messages, reason);
                    messages.push(Message::user(note));
                    break;
                }
                Ok(WorkerPermit::Run {
                    terminal,
                    auto,
                    permit,
                }) => match config.prepare(&action, auto) {
                    Err(error) => Err(error),
                    Ok(Tool::Read(read)) => {
                        config
                            .read(
                                request,
                                read,
                                DispatchScope::Worker(config.profile.policy()),
                            )
                            .await
                    }
                    Ok(Tool::Web(query)) => tokio::select! {
                        biased;
                        _ = request.cancel.cancelled() => return Err(SubAgentStatus::Cancelled),
                        result = dispatch::web(&config.http_client, query, &config.meter) => result.map(|body| (0, body)),
                    },
                    Ok(_) => {
                        let cancel = request.cancel.clone();
                        let (next, result) = tokio::task::spawn_blocking(move || {
                            let result =
                                config.local_tool(&action, &cancel, terminal, permit, auto);
                            (config, result)
                        })
                        .await
                        .map_err(|_| {
                            SubAgentStatus::Failed(
                                WorkerFailure::ToolExit,
                                "子代理工具异常退出".into(),
                            )
                        })?;
                        config = next;
                        result
                    }
                },
            };
            let (code, output) = result.unwrap_or_else(|e| (-1, format!("{e:#}")));
            request.tool_finished(call, code, &output);
            engine::observe(messages, &format!("Tool result (exit={code}):"), &output);
            if edit && code != 0 {
                batch.fail_edit();
            }
        }
    }
    Err(SubAgentStatus::Failed(
        WorkerFailure::StepLimit,
        "达到步数上限，未收到完整的最终答复".into(),
    ))
}

#[cfg(test)]
mod tests {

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
            HostProfile::default(),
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
    async fn automatic_pruning_is_worker_local_and_survives_redispatch() {
        let config = config(AssistMode::Plan);
        let (mut first, _) = request();
        let mut messages = config.initial_messages(&mut first).unwrap();
        for i in 0..4 {
            let mut request = Message::assistant("");
            let id = format!("read-{i}");
            request
                .tool_calls
                .push(crate::agent::provider::ToolCall::new(
                    &id,
                    "read",
                    r#"{"path":"note"}"#,
                ));
            messages.push(request);
            messages.push(Message::tool(
                id,
                format!("Tool result (exit=0):\n1: {}\n", "a".repeat(1024)),
            ));
        }
        let parent = messages.clone();
        let backend = config.session_settings.borrow().backend.clone();
        let mut engine = ReactEngine::default();
        let base = engine.meter.budget_for(&messages, &backend, false).usage;
        // 工具定义只用于构造可重复的临界压力。精简后必须直接返回，不能发出摘要请求。
        engine.meter.tool_tokens = base.available;
        let before = engine.meter.budget_for(&messages, &backend, false).usage;
        assert!(before.should_compact);
        let status = compact_worker(&config, &mut messages, &backend, &mut engine)
            .await
            .unwrap();
        assert!(status.contains("已精简") && !status.contains("模型摘要"));
        assert!(
            !engine
                .meter
                .budget_for(&messages, &backend, false)
                .usage
                .should_compact
        );
        assert!(messages[3].content.contains("已精简旧读取"));
        assert!(!parent[3].content.contains("已精简旧读取"));
        let (mut next, _) = request();
        next.job.context = messages.iter().map(Message::session_snapshot).collect();
        next.job.prompt = "继续".into();
        next.job.refresh = true;
        let resumed = config.initial_messages(&mut next).unwrap();
        assert_eq!(resumed[3].content, messages[3].content);
        for batch in resumed[2..10].as_chunks::<2>().0 {
            assert_eq!(
                batch[1].tool_call_id.as_ref(),
                Some(&batch[0].tool_calls[0].id)
            );
        }
        assert_eq!(resumed[9].content, parent[9].content);
        assert_eq!(resumed[10].content, "继续");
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

    #[test]
    fn resumed_worker_refreshes_project_access_without_repeating_instructions() {
        let (mut task, _) = request();
        task.job.identity.name = Some("订单核对".into());
        let previous = config(AssistMode::Yolo);
        let mut messages = previous.initial_messages(&mut task).unwrap();
        assert!(messages[0].content.contains("After making code changes"));
        messages.push(Message::assistant("首次结论"));
        let mut current = config(AssistMode::Plan);
        let project = tempfile::tempdir().unwrap();
        current.workspace = project.path().to_owned();
        std::fs::write(project.path().join("AGENTS.md"), "当前项目规则").unwrap();
        task.job.context = messages;
        task.job.prompt = "沿用结论".into();
        task.job.refresh = true;
        let resumed = current.initial_messages(&mut task).unwrap();
        assert_eq!(resumed.len(), 4);
        assert!(resumed[0].content.contains("当前项目规则"));
        assert!(resumed[0].content.contains("订单核对"));
        assert!(resumed[0].content.contains("Read-only subagent"));
        assert!(!resumed[0].content.contains("After making code changes"));
        assert_eq!(resumed[2].content, "首次结论");
        assert_eq!(resumed[3].content, "沿用结论");
        let shell = LlmAction::Shell {
            command: "echo test".into(),
        };
        assert!(current.prepare(&shell, true).is_err());
        assert!(current.prepare(&shell, false).is_err());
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
                LlmAction::Agent(crate::types::AgentAction::Wait {
                    agent_id: None,
                    timeout_ms: None,
                }),
                LlmAction::Agent(crate::types::AgentAction::List),
                LlmAction::SetMode {
                    mode: AssistMode::Yolo,
                },
                LlmAction::Shell {
                    command: "diskpart".into(),
                },
            ] {
                assert!(worker.prepare(&action, false).is_err());
            }
            let confirm = LlmAction::Shell {
                command: "echo test > report.txt".into(),
            };
            assert!(matches!(
                worker.prepare(&confirm, false),
                Ok(Tool::Shell {
                    risk: RiskLevel::Confirm,
                    ..
                })
            ));
        }
    }

    #[tokio::test]
    async fn plan_and_headless_workers_cannot_bypass_approval() {
        let (request, _) = request();
        for mode in [AssistMode::Off, AssistMode::Plan] {
            let mut config = config(mode);
            config.profile = HostProfile::headless("");
            let shell = LlmAction::Shell {
                command: "echo test > report.txt".into(),
            };
            assert!(config.permit(&request, &shell, "test").await.is_err());
        }
    }

    #[test]
    fn tool_started_populates_structured_category_from_action() {
        use crate::types::{ToolCategory, ToolName};

        let (mut request, _) = request();
        let (events, mut rx) = mpsc::unbounded_channel();
        request.events = events;

        let actions = [
            (
                LlmAction::ReadFile {
                    path: "src/main.rs".into(),
                    offset: None,
                    limit: None,
                },
                ToolName::READ,
                ToolCategory::Read,
            ),
            (
                LlmAction::WriteFile {
                    path: "src/main.rs".into(),
                    content: "fn main() {}".into(),
                },
                ToolName::WRITE,
                ToolCategory::Edit,
            ),
            (
                LlmAction::SearchFiles {
                    pattern: "main".into(),
                    path: "src".into(),
                },
                ToolName::SEARCH,
                ToolCategory::Search,
            ),
            (
                LlmAction::Shell {
                    command: "cargo check".into(),
                },
                ToolName::SHELL,
                ToolCategory::Execute,
            ),
            (
                LlmAction::WebSearch {
                    query: "rust".into(),
                },
                ToolName::WEB_SEARCH,
                ToolCategory::Fetch,
            ),
            (
                LlmAction::Skill {
                    name: "review".into(),
                },
                ToolName::SKILL,
                ToolCategory::Read,
            ),
        ];

        for (action, expected_name, expected_category) in actions {
            let call_id = request.tool_started(&action);
            let (
                _,
                Activity::Detail(WorkerEvent::ToolStarted {
                    call_id: got_id,
                    name,
                    category,
                    ..
                }),
            ) = rx.try_recv().unwrap()
            else {
                panic!("应发出 WorkerEvent::ToolStarted");
            };
            assert_eq!(got_id, call_id);
            assert_eq!(name, expected_name);
            assert_eq!(category, Some(expected_category));
        }
    }
}
