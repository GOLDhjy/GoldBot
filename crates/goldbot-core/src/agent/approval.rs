//! 需要交互审批的宿主共用同一套范围、版本和策略检查。授权不会进入历史或模型上下文。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    dispatch::{self, DispatchScope, action_denial},
    sub_agent::{WorkerPermit, WorkerReview},
};
use crate::{
    agent::state::AgentState,
    session::{HistoryEvent, SessionError},
    tools::{
        file_edits::{Change, Edit, FileEdits},
        safety::{RiskLevel, assess_command_in},
    },
    types::{AgentAction, AgentEvent, AssistMode, LlmAction, SessionSettings, ToolCategory},
};

#[derive(Default)]
pub(crate) struct Approvals {
    decisions: HashMap<ApprovalScope, bool>,
    // 主子任务共用。文件被拒后，本轮模型不得自动改走脚本。
    pub(super) file_denied_this_turn: bool,
    // 随会话设置版本失效，即使等待审批期间切回同一模式也不能复用。
    directories: HashMap<(PathBuf, bool), watch::Receiver<SessionSettings>>,
}

pub(super) enum Authorization {
    Denied(String),
    Allowed(DispatchScope),
    Command(CommandPermit),
}

/// 不可克隆。由本次审批生成并移交唯一的命令执行者，不能缓存为目录或会话权限。
pub(super) struct CommandPermit {
    command: String,
    cwd: PathBuf,
    verification: bool,
    once: bool,
    pub(super) settings: watch::Receiver<SessionSettings>,
}

impl CommandPermit {
    pub(super) fn check(&self, cwd: &Path, command: &str, verification: bool) -> Result<()> {
        let mode = if self.once {
            AssistMode::Off
        } else {
            AssistMode::Yolo
        };
        ensure!(
            !self.settings.has_changed().unwrap_or(true) && self.settings.borrow().mode == mode,
            "会话设置已改变，命令授权已失效"
        );
        ensure!(
            self.command == command && self.verification == verification,
            "授权命令或用途不匹配"
        );
        ensure!(
            self.cwd == cwd
                && cwd.is_dir()
                && cwd.canonicalize().is_ok_and(|path| path == self.cwd),
            "命令工作目录已变化，未执行命令"
        );
        let (risk, reason) = assess_command_in(cwd, command);
        ensure!(risk != RiskLevel::Block, reason);
        Ok(())
    }
}

/// 仅由主循环生成。审批与执行都绑定规范目标，并复查用户原始路径，防止联接漂移。
pub(super) struct FilePermit {
    requested: String,
    before: TargetVersion,
    pub(super) target: PathBuf,
    operation: &'static str,
    settings: watch::Receiver<SessionSettings>,
    write: bool,
}

#[derive(PartialEq, Eq)]
enum TargetVersion {
    Missing,
    Directory,
    File {
        len: u64,
        modified: std::time::SystemTime,
    },
}

impl FilePermit {
    fn metadata(path: &Path) -> Result<TargetVersion> {
        match path.metadata() {
            Ok(info) if info.is_dir() => Ok(TargetVersion::Directory),
            Ok(info) if info.is_file() => Ok(TargetVersion::File {
                len: info.len(),
                modified: info.modified().context("不能检查文件修改时间")?,
            }),
            Ok(_) => bail!("仅允许访问普通文件和目录"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TargetVersion::Missing),
            Err(e) => Err(e).context("不能检查文件属性"),
        }
    }

    pub(super) fn check(&self, cwd: &Path, target: &Path) -> Result<()> {
        ensure!(
            !self.settings.has_changed().unwrap_or(true),
            "会话设置已改变，文件授权已失效"
        );
        ensure!(
            target == self.target
                && Self::metadata(target)? == self.before
                && !(self.write && cwd.join(&self.requested).is_symlink())
                && crate::tools::resolve_unrestricted(cwd, &self.requested).as_deref()
                    == Some(target)
                && target
                    .to_str()
                    .and_then(|p| crate::tools::resolve_unrestricted(cwd, p))
                    .as_deref()
                    == Some(target),
            "授权期间目标路径已变化，已取消操作，请重新核对路径"
        );
        Ok(())
    }

    pub(super) fn resolve(&self, cwd: &Path, action: &LlmAction, path: &str) -> Result<PathBuf> {
        ensure!(self.operation == action.tool_name(), "授权操作不匹配");
        self.check(cwd, Path::new(path))?;
        Ok(self.target.clone())
    }

    fn approval_scope(&self) -> Result<ApprovalScope> {
        // 不存在的搜索目标不能把一次失败请求扩大为父目录授权。
        ensure!(
            self.before != TargetVersion::Missing
                || self.operation == crate::types::ToolName::WRITE,
            "外部目标不存在，无法读取或修改"
        );
        let directory = if self.before == TargetVersion::Directory {
            ensure!(!self.write, "不能把目录作为文件修改");
            self.target.clone()
        } else {
            self.target
                .parent()
                .context("没有有效的授权目录")?
                .to_owned()
        };
        Ok(ApprovalScope::ExternalFile {
            operation: self.operation,
            target: self.target.clone(),
            directory,
            write: self.write,
        })
    }
}

// 命令包括所有参数，不做前缀匹配。不同来源的同名操作不能借用授权。
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ApprovalScope {
    ExternalFile {
        operation: &'static str,
        target: PathBuf,
        directory: PathBuf,
        write: bool,
    },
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
    command: Option<CommandPermit>,
    file: Option<Arc<FilePermit>>,
    auto_approve: AutoApproval,
    pub change: Option<Change>,
    pub scope: Option<ApprovalScope>,
}

impl Approvals {
    fn remembered(&mut self, scope: &ApprovalScope) -> Option<Choice> {
        if let ApprovalScope::ExternalFile { target, write, .. } = scope {
            self.directories
                .retain(|_, version| !version.has_changed().unwrap_or(true));
            if self
                .directories
                .keys()
                .any(|(dir, edit)| edit == write && target.starts_with(dir))
            {
                return Some(Choice::AllowOnce);
            }
        }
        self.decisions.get(scope).map(|allowed| {
            if *allowed {
                Choice::AllowOnce
            } else {
                Choice::RejectOnce
            }
        })
    }
}

async fn preview(
    files: &mut FileEdits,
    cwd: &Path,
    target: &Path,
    action: &LlmAction,
) -> Result<Change> {
    let display = target
        .strip_prefix(cwd)
        .unwrap_or(target)
        .display()
        .to_string();
    let edit = match action {
        LlmAction::WriteFile { content, .. } => Edit::Write(content),
        LlmAction::UpdateFile { edits, .. } => Edit::Update(edits),
        _ => unreachable!(),
    };
    files.preview_edit(target, &display, edit).await
}

impl AgentState {
    /// 外部路径仅检查元数据，禁止在用户同意前通过差异预览读取正文。
    async fn review_file(
        &mut self,
        action: &mut LlmAction,
        worker: Option<&mut FileEdits>,
        settings: watch::Receiver<SessionSettings>,
        operation: &'static str,
    ) -> Result<Review> {
        let mode = settings.borrow().mode;
        let policy = self.profile.policy();
        let write = action.is_file_edit();
        let path = match action {
            LlmAction::ReadFile { path, .. }
            | LlmAction::SearchFiles { path, .. }
            | LlmAction::GlobFiles { path, .. }
            | LlmAction::WriteFile { path, .. }
            | LlmAction::UpdateFile { path, .. } => path,
            _ => unreachable!(),
        };
        ensure!(
            !write || !self.workspace.join(&*path).is_symlink(),
            "不能通过符号链接修改文件"
        );
        let target = if !policy.desktop_files && (policy.restrict_files || mode == AssistMode::Plan)
        {
            self.additional_directories
                .resolve(&self.workspace, path)
                .context("不能访问工作区外的文件，文件工具只能访问当前工作区内的有效路径")?
        } else {
            crate::tools::resolve_unrestricted(&self.workspace, path)
                .context("目标路径无效或无法访问，请检查路径和系统权限，禁止用脚本绕过")?
        };
        let file = if policy.desktop_files {
            Some(Arc::new(FilePermit {
                before: FilePermit::metadata(&target)?,
                requested: path.clone(),
                target: target.clone(),
                operation,
                settings,
                write,
            }))
        } else {
            None
        };
        *path = target.to_str().context("工作区路径无效")?.to_owned();
        let mut review = Review {
            command: None,
            file,
            scope: None,
            change: None,
            auto_approve: AutoApproval::None,
        };
        if let Some(file) = &review.file {
            file.check(&self.workspace, &target)?;
            if mode == AssistMode::Off
                && !self
                    .additional_directories
                    .contains(&self.workspace, &target)
            {
                review.scope = Some(file.approval_scope()?);
                return Ok(review);
            }
        }
        if write {
            let files = worker.unwrap_or(&mut self.file_edits);
            review.change = Some(preview(files, &self.workspace, &target, action).await?);
            review.auto_approve = if !policy.approval.file_edits {
                AutoApproval::Policy
            } else if mode == AssistMode::Yolo {
                AutoApproval::Yolo
            } else {
                AutoApproval::None
            };
            review.scope = Some(if matches!(action, LlmAction::WriteFile { .. }) {
                ApprovalScope::Write(target)
            } else {
                ApprovalScope::Update(target)
            });
        }
        Ok(review)
    }

    /// 直接规范化待执行的动作，确保展示、授权和实际调用指向同一个目标。
    async fn review(
        &mut self,
        action: &mut LlmAction,
        worker: Option<&mut FileEdits>,
    ) -> Result<Review> {
        let settings = self.session.subscribe();
        let mode = settings.borrow().mode;
        if let Some(reason) = action_denial(mode, action) {
            bail!(reason);
        }
        if let Some(operation) = action.file_operation() {
            return self.review_file(action, worker, settings, operation).await;
        }
        let approval = self.profile.policy().approval;
        let mut auto_approve = if mode == AssistMode::Yolo {
            AutoApproval::Yolo
        } else {
            AutoApproval::None
        };
        let mut command_permit = None;
        let scope = match action {
            LlmAction::Shell { command } => {
                let (risk, reason) = assess_command_in(&self.workspace, command);
                ensure!(risk != RiskLevel::Block, reason);
                self.profile.policy().check_shell(mode)?;
                let verification = worker.is_none() && self.verification.is_running();
                if self.profile.policy().desktop_files {
                    ensure!(
                        verification
                            || mode != AssistMode::Off
                            || !self.approvals.file_denied_this_turn,
                        "本轮文件访问已被拒绝，不得改用 Shell 或脚本绕过。请向用户说明并停止。"
                    );
                    let permit = CommandPermit {
                        command: command.clone(),
                        cwd: self.workspace.clone(),
                        verification,
                        once: mode == AssistMode::Off,
                        settings,
                    };
                    permit.check(&self.workspace, command, verification)?;
                    command_permit = Some(permit);
                }
                Some(if verification {
                    // 项目提供的命令始终使用独立审批范围，即使同名 Shell 命令已获准。
                    auto_approve = AutoApproval::None;
                    ApprovalScope::Verification(command.clone())
                } else {
                    let requires_confirm = match risk {
                        RiskLevel::Safe => approval.safe_shell,
                        RiskLevel::Confirm => approval.confirm_shell,
                        RiskLevel::Block => true,
                    };
                    if !requires_confirm && !self.profile.policy().desktop_files {
                        auto_approve = AutoApproval::Policy;
                    }
                    ApprovalScope::Shell(command.clone())
                })
            }
            LlmAction::WebSearch { query } => {
                if !approval.web_search {
                    auto_approve = AutoApproval::Policy;
                }
                Some(ApprovalScope::Search(query.clone()))
            }
            LlmAction::Memory { note } => {
                if !approval.memory {
                    auto_approve = AutoApproval::Policy;
                }
                Some(ApprovalScope::Memory(note.clone()))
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
                Some(ApprovalScope::Mcp(
                    spec.action_name.clone(),
                    arguments.clone(),
                ))
            }
            LlmAction::CreateMcp { config } => {
                ensure!(
                    self.profile.policy().allows_mcp_setup(),
                    "当前模式不允许配置 MCP 服务"
                );
                if !(self.explicit_yes && mode == AssistMode::Yolo) {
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
                Some(ApprovalScope::CreateMcp {
                    name,
                    command,
                    summary,
                })
            }
            LlmAction::Skill { .. } | LlmAction::SubAgent { .. } | LlmAction::Agent(_) => None,
            _ => bail!("此操作在当前会话中不可用"),
        };
        Ok(Review {
            command: command_permit,
            auto_approve,
            change: None,
            file: None,
            scope,
        })
    }

    fn check_approval(
        &self,
        action: &LlmAction,
        scope: &ApprovalScope,
        choice: &Choice,
        file: Option<&FilePermit>,
    ) -> Result<()> {
        ensure!(!self.turn_cancel.is_cancelled(), "操作已取消");
        let settings = self.session.settings();
        ensure!(
            action_denial(settings.mode, action).is_none(),
            "会话已切换到计划模式，操作已取消"
        );
        ensure!(
            !matches!(choice, Choice::Yolo) || settings.mode == AssistMode::Yolo,
            "已退出 Yolo 模式，自动批准已取消"
        );
        if matches!(action, LlmAction::Shell { .. }) {
            self.profile.policy().check_shell(settings.mode)?;
        }
        if let Some(file) = file {
            return file.check(&self.workspace, &file.target);
        }
        if let ApprovalScope::Write(path) | ApprovalScope::Update(path) = scope {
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
        review: &mut Review,
        event: HistoryEvent,
        worker: Option<(uuid::Uuid, &mut FileEdits)>,
    ) -> Result<ConfirmOutcome> {
        let file = review.file.as_deref();
        let Some(scope) = review.scope.as_ref() else {
            if let Some(file) = file {
                file.check(&self.workspace, &file.target)?;
            }
            return Ok(ConfirmOutcome::Allowed { auto: false });
        };
        let command = review.command.as_ref();
        let once = command.is_some_and(|p| p.once);
        // 完全访问下可能记住过验证命令。进入需要审批后只沿用拒绝，许可必须重新取得。
        let remembered = self
            .approvals
            .remembered(scope)
            .filter(|choice| !once || matches!(choice, Choice::RejectOnce));
        let choice = match remembered {
            Some(choice) => choice,
            None => match review.auto_approve {
                AutoApproval::Yolo => Choice::Yolo,
                AutoApproval::Policy => Choice::PolicyAuto,
                AutoApproval::None => {
                    let choose = ui.choose(event, scope, worker.as_ref().map(|(id, _)| *id));
                    if let Some(settings) = file
                        .map(|p| &p.settings)
                        .or_else(|| command.map(|p| &p.settings))
                    {
                        let mut version = settings.clone();
                        tokio::select! {
                            biased;
                            _ = version.changed() => bail!("会话设置已改变，审批已取消"),
                            choice = choose => choice,
                        }
                    } else {
                        choose.await
                    }
                }
            },
        };
        self.check_approval(action, scope, &choice, file)?;
        let allowed = matches!(
            choice,
            Choice::Yolo | Choice::PolicyAuto | Choice::AllowOnce | Choice::AllowSession
        );
        if let Some(permit) = command {
            let LlmAction::Shell { command } = action else {
                bail!("命令授权不匹配");
            };
            permit.check(
                &self.workspace,
                command,
                matches!(scope, ApprovalScope::Verification(_)),
            )?;
            ensure!(
                !once || !allowed || matches!(choice, Choice::AllowOnce),
                "命令只能批准本次调用，未执行"
            );
        }
        if file.is_some()
            && matches!(
                choice,
                Choice::RejectOnce | Choice::RejectSession | Choice::Revise(_)
            )
        {
            self.approvals.file_denied_this_turn = true;
        }
        if let Choice::Revise(note) = choice {
            return Ok(ConfirmOutcome::Revised(note));
        }
        if matches!(choice, Choice::NonInteractive) {
            match scope {
                ApprovalScope::CreateMcp { .. } => {
                    bail!("未保存 MCP 配置。启动命令需要用户在交互模式中审核。");
                }
                ApprovalScope::Shell(_) | ApprovalScope::Verification(_) => {
                    bail!("命令需要确认，未执行。请在交互模式中审核后重试。");
                }
                _ => bail!("未获得用户授权，请勿绕过或重复执行"),
            }
        }
        if allowed && action.is_file_edit() {
            let files = worker
                .map(|(_, files)| files)
                .unwrap_or(&mut self.file_edits);
            let path = match scope {
                ApprovalScope::Write(path) | ApprovalScope::Update(path) => path,
                ApprovalScope::ExternalFile { target, .. } => {
                    // 外部编辑的首次内容读取严格晚于授权，随后复用原生版本和发布检查。
                    review.change = Some(preview(files, &self.workspace, target, action).await?);
                    target
                }
                _ => bail!("文件审批范围不匹配"),
            };
            files.verify_buffer(path).await?;
            self.check_approval(action, scope, &choice, file)?;
        }
        if let ApprovalScope::ExternalFile {
            directory, write, ..
        } = scope
        {
            if matches!(choice, Choice::AllowSession) {
                let file = file.context("缺少外部文件授权")?;
                self.approvals
                    .directories
                    .insert((directory.clone(), *write), file.settings.clone());
            }
        } else if matches!(choice, Choice::AllowSession | Choice::RejectSession) {
            self.approvals.decisions.insert(scope.clone(), allowed);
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
    ) -> Result<Authorization, R::Error> {
        let review = self.review(action, None).await;
        let event = describe(self, action, review.as_ref().ok());
        self.session.record(event.clone())?;
        ui.present_event(AgentEvent::History(event.clone()))?;
        let mut review = match review {
            Ok(review) => review,
            Err(error) => return Ok(Authorization::Denied(error.to_string())),
        };
        match self.confirm(ui, action, &mut review, event, None).await {
            Ok(ConfirmOutcome::Allowed { .. }) => {}
            Ok(ConfirmOutcome::Revised(note)) => {
                return Ok(Authorization::Denied(format!(
                    "User declined to run this command and added a note: {note}"
                )));
            }
            Err(error) => return Ok(Authorization::Denied(error.to_string())),
        }
        let delayed_diff = match (&review.scope, &review.change) {
            (Some(ApprovalScope::ExternalFile { target, .. }), Some(change)) => {
                Some((target.as_path(), change))
            }
            _ => None,
        };
        ui.present_event(AgentEvent::History(self.session.start_tool(delayed_diff)?))?;
        if matches!(action, LlmAction::Shell { .. })
            && let Some(run) = &mut self.client_run
        {
            let id = self.session.active_shell().ok_or(SessionError::Corrupt)?;
            run.terminal = ui.terminal(&id, None);
        }
        if let Some(permit) = review.command {
            return Ok(Authorization::Command(permit));
        }
        Ok(Authorization::Allowed(
            review
                .file
                .map(DispatchScope::Approved)
                .unwrap_or_else(|| self.file_scope()),
        ))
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
            (self.profile.policy().desktop_files && action.file_operation().is_some())
                || action.is_file_edit()
                || matches!(
                    action,
                    LlmAction::Shell { .. } | LlmAction::WebSearch { .. }
                ),
            "子代理不支持该工具"
        );
        let mut review = self.review(action, Some(files)).await?;
        let mut event = describe(self, action, Some(&review));
        if let HistoryEvent::Tool { id, title, .. } = &mut event {
            *id = call_id.to_owned();
            title.insert_str(0, "子任务 · ");
        }
        let auto = match self
            .confirm(ui, action, &mut review, event, Some((id, files)))
            .await?
        {
            ConfirmOutcome::Allowed { auto } => auto,
            ConfirmOutcome::Revised(note) => return Ok(WorkerPermit::Revise(note)),
        };
        let scope = review
            .file
            .map(DispatchScope::Approved)
            .unwrap_or_else(|| self.file_scope());
        match self.prepare_in_scope(action, scope.clone())? {
            dispatch::Tool::Read(read) => Ok(WorkerPermit::Read(read, scope)),
            super::dispatch::Tool::Local(edit) => {
                let observed = edit.apply_approved(files).await?;
                self.record_edit(&observed);
                Ok(WorkerPermit::Edited(observed.into_reply()))
            }
            super::dispatch::Tool::Shell { .. } => Ok(WorkerPermit::Run {
                terminal: ui.terminal(call_id, Some(id)),
                permit: review.command,
                auto,
            }),
            super::dispatch::Tool::Web(_) => Ok(WorkerPermit::Run {
                terminal: None,
                permit: None,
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
        scope: &ApprovalScope,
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
    let call = |title: String| {
        HistoryEvent::pending_tool(action.tool_name(), action.tool_category(), title)
    };
    match action {
        LlmAction::Shell { command } => {
            let mut input = json!({"command":command});
            if let Some(permit) = review.and_then(|r| r.command.as_ref()) {
                input["cwd"] = json!(crate::paths::display_path(&permit.cwd));
                input["requiresOneTimeApproval"] = json!(permit.once);
            }
            call(command.clone()).with_input(input)
        }
        LlmAction::ReadFile { path, .. }
        | LlmAction::SearchFiles { path, .. }
        | LlmAction::GlobFiles { path, .. }
        | LlmAction::WriteFile { path, .. }
        | LlmAction::UpdateFile { path, .. } => {
            let path = Path::new(path);
            let display = path.strip_prefix(&app.workspace).unwrap_or(path).display();
            let tool = match action {
                LlmAction::SearchFiles { pattern, .. } => call(format!("搜索 {pattern}")),
                LlmAction::GlobFiles { pattern, .. } => call(format!("查找 {pattern}")),
                LlmAction::WriteFile { .. } => call(format!("写入 {display}")),
                LlmAction::UpdateFile { edits, .. } => call(if edits.len() == 1 {
                    format!("修改 {display}")
                } else {
                    format!("修改 {display}（{} 处）", edits.len())
                }),
                _ => call(format!("读取 {display}")),
            };
            let Some(review) = review else { return tool };
            tool.with_target(path, review.change.as_ref())
        }
        LlmAction::WebSearch { query } => call(format!("联网搜索 {query}")),
        LlmAction::Skill { name } => call(format!("加载技能 {name}")),
        LlmAction::Mcp { tool, arguments } => {
            let Some(spec) = app.mcp_registry.resolve_tool_spec(tool) else {
                return call(tool.clone()).with_origin(crate::types::ToolOrigin::Mcp);
            };
            // 冲突时优先展示破坏性操作。注解只影响分类，不放宽审批或计划模式。
            let kind = if spec.destructive_hint == Some(true) {
                ToolCategory::Edit
            } else if spec.read_only_hint {
                ToolCategory::Read
            } else {
                ToolCategory::Execute
            };
            HistoryEvent::pending_tool(
                action.tool_name(),
                kind,
                format!("MCP {} / {}", spec.server_name, spec.tool_name),
            )
            .with_origin(crate::types::ToolOrigin::Mcp)
            .with_input(arguments.clone())
        }
        LlmAction::CreateMcp { config } => {
            // 仅暴露不含密钥值的配置摘要，不将敏感环境变量写入历史。
            let summary = format_mcp_setup_summary(config);
            call("CreateMCP".into()).with_input(json!({ "summary": summary }))
        }
        LlmAction::Memory { note } => call(format!("保存项目记忆：{note}")),
        LlmAction::SubAgent { graph } => {
            call(format!("并行执行（{} 个子任务）", graph.nodes.len()))
        }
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
            call(title)
        }
        _ => call("不支持的操作".into()),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_command_permit_cannot_change_command_purpose_directory_or_mode() -> Result<()> {
        let root = tempfile::tempdir()?;
        let base = root.path().canonicalize()?;
        let cwd = base.join("项目");
        std::fs::create_dir(&cwd)?;
        let (settings, version) = watch::channel(SessionSettings {
            mode: AssistMode::Off,
            ..SessionSettings::defaults()
        });
        let command = "echo tested";
        let permit = CommandPermit {
            command: command.into(),
            cwd: cwd.clone(),
            verification: false,
            once: true,
            settings: version,
        };
        permit.check(&cwd, command, false)?;
        assert!(permit.check(&cwd, "echo changed", false).is_err());
        assert!(permit.check(&cwd, command, true).is_err());
        assert!(permit.check(&base, command, false).is_err());
        let moved = base.join("已移动");
        std::fs::rename(&cwd, &moved)?;
        assert!(permit.check(&cwd, command, false).is_err());
        std::fs::rename(&moved, &cwd)?;
        settings.send_modify(|s| s.mode = AssistMode::Yolo);
        settings.send_modify(|s| s.mode = AssistMode::Off);
        assert!(permit.check(&cwd, command, false).is_err());
        Ok(())
    }
}
