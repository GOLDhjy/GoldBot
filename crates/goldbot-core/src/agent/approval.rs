//! 需要交互审批的宿主共用同一套范围、版本和策略检查。授权不会进入历史或模型上下文。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use super::sub_agent::{WorkerPermit, WorkerReview};
use crate::{
    agent::state::AgentState,
    session::{HistoryEvent, SessionError},
    tools::{
        file_edits::{Change, Edit, FileEdits},
        safety::{RiskLevel, assess_command_in},
    },
    types::{AgentAction, AgentEvent, AssistMode, LlmAction, ToolCategory},
};

#[derive(Default)]
pub(crate) struct Approvals(HashMap<Scope, bool>);

// 命令包括所有参数，不做前缀匹配。不同来源的同名操作不能借用授权。
#[derive(PartialEq, Eq, Hash)]
pub enum Scope {
    Write(PathBuf),
    Update(PathBuf),
    Shell(String),
    Verification(String),
    Mcp(String, Value),
    CreateMcp {
        name: String,
        command: String,
        summary: String,
    },
    Search(String),
    Memory(String),
}

pub enum Choice {
    Yolo,
    /// 由当前会话的 `ApprovalPolicy` 自动放行（不依赖 `AssistMode::Yolo`）。
    PolicyAuto,
    AllowOnce,
    RejectOnce,
    AllowSession,
    RejectSession,
    /// 无交互宿主（如 `-p` 或无人值守任务）无法弹窗审批时的统一拒绝结果。
    NonInteractive,
    /// 拒绝执行并附带补充说明交回模型重新规划。
    Revise(String),
}

enum ConfirmOutcome {
    Allowed { auto: bool },
    Revised(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoApproval {
    None,
    Policy,
    Yolo,
}

struct Review {
    auto_approve: AutoApproval,
    pub change: Option<Change>,
    pub scope: Option<Scope>,
}

impl Approvals {
    fn remembered(&self, scope: &Scope) -> Option<Choice> {
        self.0.get(scope).map(|allowed| {
            if *allowed {
                Choice::AllowOnce
            } else {
                Choice::RejectOnce
            }
        })
    }
}

impl AgentState {
    fn resolve_tool_path(&self, path: &mut String, mode: AssistMode) -> Result<PathBuf> {
        let resolved = if self.profile.policy().restrict_files || mode == AssistMode::Plan {
            self.additional_directories
                .resolve(&self.workspace, path)
                .context("不能访问工作区外的文件，文件工具只能访问当前工作区内的有效路径")?
        } else {
            crate::tools::resolve_unrestricted(&self.workspace, path)
                .context("目标路径无效或无法访问")?
        };
        *path = resolved.to_str().context("工作区路径无效")?.to_owned();
        Ok(resolved)
    }

    /// 直接规范化待执行的动作，确保展示、授权和实际调用指向同一个目标。
    async fn review(
        &mut self,
        action: &mut LlmAction,
        worker: Option<&mut FileEdits>,
    ) -> Result<Review> {
        let settings = self.session.settings();
        if let Some(reason) = settings.action_denial(action) {
            bail!(reason);
        }
        let approval = self.profile.policy().approval;
        let mut auto_approve = if settings.mode == AssistMode::Yolo {
            AutoApproval::Yolo
        } else {
            AutoApproval::None
        };
        let mut change = None;
        let scope = match action {
            LlmAction::ReadFile { path, .. }
            | LlmAction::SearchFiles { path, .. }
            | LlmAction::GlobFiles { path, .. } => {
                self.resolve_tool_path(path, settings.mode)?;
                None
            }
            LlmAction::WriteFile { path, .. } | LlmAction::UpdateFile { path, .. } => {
                ensure!(
                    !self.workspace.join(&*path).is_symlink(),
                    "不能通过符号链接修改文件"
                );
                let target = self.resolve_tool_path(path, settings.mode)?;
                let display = target
                    .strip_prefix(&self.workspace)
                    .unwrap_or(&target)
                    .display()
                    .to_string();
                let edit = match &*action {
                    LlmAction::WriteFile { content, .. } => Edit::Write(content),
                    LlmAction::UpdateFile { edits, .. } => Edit::Update(edits),
                    _ => unreachable!(),
                };
                let files = worker.unwrap_or(&mut self.file_edits);
                change = Some(files.preview_edit(&target, &display, edit).await?);
                if !approval.file_edits {
                    auto_approve = AutoApproval::Policy;
                }
                Some(if matches!(action, LlmAction::WriteFile { .. }) {
                    Scope::Write(target)
                } else {
                    Scope::Update(target)
                })
            }
            LlmAction::Shell { command } => {
                let (risk, reason) = assess_command_in(&self.workspace, command);
                ensure!(risk != RiskLevel::Block, reason);
                Some(if worker.is_none() && self.verification.is_running() {
                    if self.verification.requires_confirmation(risk) {
                        auto_approve = AutoApproval::None;
                    }
                    Scope::Verification(command.clone())
                } else {
                    let requires_confirm = match risk {
                        RiskLevel::Safe => approval.safe_shell,
                        RiskLevel::Confirm => approval.confirm_shell,
                        RiskLevel::Block => true,
                    };
                    if !requires_confirm {
                        auto_approve = AutoApproval::Policy;
                    }
                    Scope::Shell(command.clone())
                })
            }
            LlmAction::WebSearch { query } => {
                if !approval.web_search {
                    auto_approve = AutoApproval::Policy;
                }
                Some(Scope::Search(query.clone()))
            }
            LlmAction::Memory { note } => {
                if !approval.memory {
                    auto_approve = AutoApproval::Policy;
                }
                Some(Scope::Memory(note.clone()))
            }
            LlmAction::Mcp { tool, arguments } => {
                let (spec, normalized) = self
                    .mcp_registry
                    .prepare_call(tool, arguments)
                    .context("未知的 MCP 工具")?;
                *arguments = normalized;
                if !approval.mcp {
                    auto_approve = AutoApproval::Policy;
                }
                Some(Scope::Mcp(spec.action_name.clone(), arguments.clone()))
            }
            LlmAction::CreateMcp { config } => {
                ensure!(
                    self.profile.policy().allows_mcp_setup(),
                    "当前模式不允许配置 MCP 服务"
                );
                if !(self.explicit_yes && settings.mode == AssistMode::Yolo) {
                    auto_approve = AutoApproval::None;
                }
                let name = config
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let command = config
                    .get("command")
                    .map(ToString::to_string)
                    .unwrap_or_default();
                let summary = format_mcp_setup_summary(config);
                Some(Scope::CreateMcp {
                    name,
                    command,
                    summary,
                })
            }
            LlmAction::Skill { .. } | LlmAction::SubAgent { .. } | LlmAction::Agent(_) => None,
            _ => bail!("此操作在当前会话中不可用"),
        };
        Ok(Review {
            auto_approve,
            change,
            scope,
        })
    }

    fn check_approval(&self, action: &LlmAction, scope: &Scope, choice: &Choice) -> Result<()> {
        ensure!(!self.turn_cancel.is_cancelled(), "操作已取消");
        let settings = self.session.settings();
        ensure!(
            settings.action_denial(action).is_none(),
            "会话已切换到计划模式，操作已取消"
        );
        ensure!(
            !matches!(choice, Choice::Yolo) || settings.mode == AssistMode::Yolo,
            "已退出 Yolo 模式，自动批准已取消"
        );
        if let Scope::Write(path) | Scope::Update(path) = scope {
            ensure!(!path.is_symlink(), "不能通过符号链接修改文件");
            let current = path.to_str().and_then(|p| {
                if self.profile.policy().restrict_files {
                    self.additional_directories.resolve(&self.workspace, p)
                } else {
                    crate::tools::resolve_unrestricted(&self.workspace, p)
                }
            });
            ensure!(
                current.as_ref() == Some(path),
                "审批期间目标路径已变化，请重新读取文件"
            );
        }
        Ok(())
    }

    /// 自动批准、用户审批和命中记忆走相同的复核路径。等待编辑器期间也可能发生模式变更。
    async fn confirm<R: Reviewer>(
        &mut self,
        ui: &mut R,
        action: &LlmAction,
        review: Review,
        event: HistoryEvent,
        worker: Option<(uuid::Uuid, &mut FileEdits)>,
    ) -> Result<ConfirmOutcome> {
        let Some(scope) = review.scope else {
            return Ok(ConfirmOutcome::Allowed { auto: false });
        };
        let choice = match self.approvals.remembered(&scope) {
            Some(choice) => choice,
            None => match review.auto_approve {
                AutoApproval::Yolo => Choice::Yolo,
                AutoApproval::Policy => Choice::PolicyAuto,
                AutoApproval::None => {
                    ui.choose(event, &scope, worker.as_ref().map(|(id, _)| *id))
                        .await
                }
            },
        };
        self.check_approval(action, &scope, &choice)?;
        if let Choice::Revise(note) = choice {
            return Ok(ConfirmOutcome::Revised(note));
        }
        if matches!(choice, Choice::NonInteractive) {
            match scope {
                Scope::CreateMcp { .. } => {
                    bail!("未保存 MCP 配置。启动命令需要用户在交互模式中审核。");
                }
                Scope::Shell(_) | Scope::Verification(_) => {
                    bail!("命令需要确认，未执行。请在交互模式中审核后重试。");
                }
                _ => bail!("未获得用户授权，请勿绕过或重复执行"),
            }
        }
        let allowed = matches!(
            choice,
            Choice::Yolo | Choice::PolicyAuto | Choice::AllowOnce | Choice::AllowSession
        );
        if allowed && let Scope::Write(path) | Scope::Update(path) = &scope {
            let files = worker
                .map(|(_, files)| files)
                .unwrap_or(&mut self.file_edits);
            files.verify_buffer(path).await?;
            self.check_approval(action, &scope, &choice)?;
        }
        if matches!(choice, Choice::AllowSession | Choice::RejectSession) {
            self.approvals.0.insert(scope, allowed);
        }
        ensure!(allowed, "未获得用户授权，请勿绕过或重复执行");
        Ok(ConfirmOutcome::Allowed {
            auto: matches!(choice, Choice::Yolo),
        })
    }

    // 即使无需弹窗，也要为每次调用发出独立的状态事件和当前版本的预览。
    pub(super) async fn authorize<R: Reviewer>(
        &mut self,
        ui: &mut R,
        action: &mut LlmAction,
    ) -> Result<Option<String>, R::Error> {
        let review = self.review(action, None).await;
        let event = describe(self, action, review.as_ref().ok());
        self.session.record(event.clone())?;
        ui.present_event(AgentEvent::History(event.clone()))?;
        let review = match review {
            Ok(review) => review,
            Err(error) => return Ok(Some(error.to_string())),
        };
        match self.confirm(ui, action, review, event, None).await {
            Ok(ConfirmOutcome::Allowed { .. }) => {}
            Ok(ConfirmOutcome::Revised(note)) => {
                return Ok(Some(format!(
                    "User declined to run this command and added a note: {note}"
                )));
            }
            Err(error) => return Ok(Some(error.to_string())),
        }
        ui.present_event(AgentEvent::History(self.session.start_tool()?))?;
        if matches!(action, LlmAction::Shell { .. })
            && let Some(run) = &mut self.client_run
        {
            let id = self.session.active_shell().ok_or(SessionError::Corrupt)?;
            run.terminal = ui.terminal(&id, None);
        }
        Ok(None)
    }

    /// 主、子代理在同一驱动中串行完成预览、授权、复核和写入，避免同时通过旧缓冲区检查。
    /// 子任务沿用自己的调用 ID 和回执，不占用主代理的工具记录。
    pub(super) async fn review_worker<R: Reviewer>(
        &mut self,
        ui: &mut R,
        id: uuid::Uuid,
        request: WorkerReview,
    ) {
        let WorkerReview {
            mut action,
            call_id,
            cancel,
            mut files,
            mut reply,
        } = request;
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = reply.closed() => return,
            result = self.authorize_worker(ui, id, &call_id, &mut action, &mut files) => result,
        };
        let _ = reply.send((files, result));
    }

    async fn authorize_worker<R: Reviewer>(
        &mut self,
        ui: &mut R,
        id: uuid::Uuid,
        call_id: &str,
        action: &mut LlmAction,
        files: &mut FileEdits,
    ) -> Result<WorkerPermit> {
        ensure!(
            action.is_file_edit()
                || matches!(
                    action,
                    LlmAction::Shell { .. } | LlmAction::WebSearch { .. }
                ),
            "子代理不支持该工具"
        );
        let review = self.review(action, Some(files)).await?;
        let mut event = describe(self, action, Some(&review));
        if let HistoryEvent::Tool { id, title, .. } = &mut event {
            *id = call_id.to_owned();
            title.insert_str(0, "子任务 · ");
        }
        let auto = match self
            .confirm(ui, action, review, event, Some((id, files)))
            .await?
        {
            ConfirmOutcome::Allowed { auto } => auto,
            ConfirmOutcome::Revised(note) => return Ok(WorkerPermit::Revise(note)),
        };
        match self.prepare_tool(action)? {
            super::dispatch::Tool::Local(edit) => {
                let observed = edit.apply_approved(files).await?;
                self.record_edit(&observed);
                Ok(WorkerPermit::Edited(observed.into_reply()))
            }
            super::dispatch::Tool::Shell { .. } => Ok(WorkerPermit::Run {
                terminal: ui.terminal(call_id, Some(id)),
                auto,
            }),
            super::dispatch::Tool::Web(_) => Ok(WorkerPermit::Run {
                terminal: None,
                auto,
            }),
            _ => bail!("子代理不支持该工具"),
        }
    }
}

/// 宿主只需提供展示和选择，权限范围、策略与记忆生命周期由执行器管理。
#[allow(async_fn_in_trait)]
pub trait Reviewer {
    type Error: From<SessionError>;
    async fn choose(
        &mut self,
        event: HistoryEvent,
        scope: &Scope,
        worker: Option<uuid::Uuid>,
    ) -> Choice;
    fn present_event(&mut self, event: AgentEvent) -> Result<(), Self::Error>;
    fn terminal(
        &self,
        _id: &str,
        _worker: Option<uuid::Uuid>,
    ) -> Option<crate::tools::terminal::Terminal> {
        None
    }
}

/// 生成一次展示信息，宿主审批、实时工具状态和会话回放沿用同一个调用标识和预览。
fn describe(app: &AgentState, action: &LlmAction, review: Option<&Review>) -> HistoryEvent {
    let call = |kind, title: String| HistoryEvent::pending_tool(action.tool_name(), kind, title);
    match action {
        LlmAction::Shell { command } => {
            call(ToolCategory::Execute, command.clone()).with_input(json!({"command":command}))
        }
        LlmAction::ReadFile { path, .. }
        | LlmAction::SearchFiles { path, .. }
        | LlmAction::GlobFiles { path, .. }
        | LlmAction::WriteFile { path, .. }
        | LlmAction::UpdateFile { path, .. } => {
            let path = Path::new(path);
            let display = path.strip_prefix(&app.workspace).unwrap_or(path).display();
            let tool = match action {
                LlmAction::SearchFiles { pattern, .. } => {
                    call(ToolCategory::Search, format!("搜索 {pattern}"))
                }
                LlmAction::GlobFiles { pattern, .. } => {
                    call(ToolCategory::Search, format!("查找 {pattern}"))
                }
                LlmAction::WriteFile { .. } => call(ToolCategory::Edit, format!("写入 {display}")),
                LlmAction::UpdateFile { edits, .. } => call(
                    ToolCategory::Edit,
                    if edits.len() == 1 {
                        format!("修改 {display}")
                    } else {
                        format!("修改 {display}（{} 处）", edits.len())
                    },
                ),
                _ => call(ToolCategory::Read, format!("读取 {display}")),
            };
            let Some(review) = review else { return tool };
            tool.with_target(path, review.change.as_ref())
        }
        LlmAction::WebSearch { query } => call(ToolCategory::Fetch, format!("联网搜索 {query}")),
        LlmAction::Skill { name } => call(ToolCategory::Read, format!("加载技能 {name}")),
        LlmAction::Mcp { tool, arguments } => {
            let Some(spec) = app.mcp_registry.resolve_tool_spec(tool) else {
                return call(ToolCategory::Other, tool.clone())
                    .with_origin(crate::types::ToolOrigin::Mcp);
            };
            // 冲突时优先展示破坏性操作。注解只影响分类，不放宽审批或计划模式。
            let kind = if spec.destructive_hint == Some(true) {
                ToolCategory::Edit
            } else if spec.read_only_hint {
                ToolCategory::Read
            } else {
                ToolCategory::Execute
            };
            call(
                kind,
                format!("MCP {} / {}", spec.server_name, spec.tool_name),
            )
            .with_origin(crate::types::ToolOrigin::Mcp)
            .with_input(arguments.clone())
        }
        LlmAction::CreateMcp { config } => {
            // 仅暴露不含密钥值的配置摘要，不将敏感环境变量写入历史。
            let summary = format_mcp_setup_summary(config);
            call(ToolCategory::Other, "CreateMCP".into()).with_input(json!({ "summary": summary }))
        }
        LlmAction::Memory { note } => call(ToolCategory::Other, format!("保存项目记忆：{note}")),
        LlmAction::SubAgent { graph } => call(
            ToolCategory::Other,
            format!("并行执行（{} 个子任务）", graph.nodes.len()),
        ),
        LlmAction::Agent(action) => {
            let title = match action {
                AgentAction::Spawn {
                    description,
                    identity,
                    ..
                } => format!("启动子任务 · {}", identity.title(description)),
                AgentAction::Send { agent_id, .. } => format!("向子任务 #{agent_id} 发送消息"),
                AgentAction::Resume { agent_id, .. } => format!("继续子任务 #{agent_id}"),
                AgentAction::List => "查看子任务状态".into(),
                AgentAction::Wait {
                    agent_id: Some(id), ..
                } => format!("等待子任务 #{id}"),
                AgentAction::Wait { agent_id: None, .. } => "等待任一子任务".into(),
                AgentAction::Cancel { agent_id } => format!("取消子任务 #{agent_id}"),
            };
            call(ToolCategory::Other, title)
        }
        _ => call(ToolCategory::Other, "不支持的操作".into()),
    }
}

fn format_mcp_setup_summary(config: &Value) -> String {
    let mut command = format!("服务 {}\n启动命令 {}", config["name"], config["command"]);
    if let Some(cwd) = config.get("cwd") {
        command.push_str(&format!("\n工作目录 {cwd}"));
    }
    if let Some(env) = config.get("env").and_then(Value::as_object) {
        let keys = env.keys().collect::<Vec<_>>();
        command.push_str(&format!("\n环境变量名 {keys:?}"));
    }
    command
}
