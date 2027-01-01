//! 共用的工具分派和执行。身份文本不参与权限判断，审批、展示和后台调度留给宿主。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::sync::watch;

use super::permits::{CommandPermit, FilePermit};
use crate::agent::profile::ExecutionPolicy;
use crate::cancel::TurnCancel;
use crate::tools::{
    AdditionalDirectories,
    file_edits::{Change, Edit, FileEdits, FileRead, TextFileReader},
    safety::{RiskLevel, assess_command_in},
    shell::{CommandResult, render_unified_diff, run_for_session},
    skills::{Skill, skill_tool_result},
    walk::FileWalk,
};
use crate::types::{AssistMode, LlmAction, SessionSettings, ToolName};

#[derive(Clone)]
pub(super) enum DispatchScope {
    Approved(Arc<FilePermit>),
    Main,
    Workspace,
    Worker(ExecutionPolicy),
}

impl DispatchScope {
    fn restricts_files(&self, mode: AssistMode) -> bool {
        mode == AssistMode::Plan
            || match self {
                Self::Main | Self::Approved(_) => false,
                Self::Workspace => true,
                Self::Worker(policy) => policy.restrict_files,
            }
    }
}

/// 数据目录可能就在工作区内。直接文件工具和明显指向受管目录的命令都不能代替项目设置。
pub(super) fn protect_storage(workspace: &Path, data: &Path, action: &LlmAction) -> Result<()> {
    let root = storage_root(data);
    let denied = "不能通过通用工具访问受管数据";
    match action {
        LlmAction::ReadFile { path, .. }
        | LlmAction::WriteFile { path, .. }
        | LlmAction::UpdateFile { path, .. }
        | LlmAction::SearchFiles { path, .. }
        | LlmAction::GlobFiles { path, .. } => {
            if let Some(target) = crate::tools::resolve_unrestricted(workspace, path) {
                ensure!(!inside_storage(&target, &root), denied);
            }
        }
        LlmAction::Shell { command } => {
            let normalized = command.replace('\\', "/").to_lowercase();
            let path = crate::paths::display_path(&root)
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase();
            let relative = root
                .strip_prefix(workspace)
                .ok()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase());
            // 拦截直接指定受管目录和文件的命令，不妨碍普通项目文档或源码。
            ensure!(
                !normalized.contains(&path)
                    && !relative.is_some_and(|p| normalized.contains(&format!("{p}/")))
                    && !normalized.contains(".goldbot/memory")
                    && !normalized.contains("goldbot_memory_dir")
                    && !normalized.split("memory/").skip(1).any(|tail| {
                        tail.split_once('/').is_some_and(|(_, file)| {
                            ["access", "memory.md", "memory.lock"]
                                .iter()
                                .any(|name| file.starts_with(name))
                        })
                    }),
                denied
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn storage_root(data: &Path) -> PathBuf {
    let root = data
        .canonicalize()
        .unwrap_or_else(|_| data.to_owned())
        .join("memory");
    root.canonicalize().unwrap_or(root)
}

fn inside_storage(target: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let t = crate::paths::display_path(target)
            .to_string_lossy()
            .to_lowercase();
        let r = crate::paths::display_path(root)
            .to_string_lossy()
            .to_lowercase();
        Path::new(&t).starts_with(r)
    }
    #[cfg(not(windows))]
    target.starts_with(root)
}

/// 所有入口执行模型动作前的共同权限限制。客户端可以进一步限制工具和请求授权。
pub(super) fn action_denial(mode: AssistMode, action: &LlmAction) -> Option<&'static str> {
    if let LlmAction::SetMode { mode: next } = action
        && *next != mode
        && (mode == AssistMode::Plan || *next == AssistMode::Yolo)
    {
        return Some("提高权限需要用户在客户端手动切换模式");
    }
    if mode != AssistMode::Plan {
        return None;
    }
    match action {
        LlmAction::Memory { operation, .. } if !operation.writes() => None,
        LlmAction::Shell { .. }
        | LlmAction::WriteFile { .. }
        | LlmAction::UpdateFile { .. }
        | LlmAction::WebSearch { .. }
        | LlmAction::Memory { .. }
        | LlmAction::Mcp { .. }
        | LlmAction::CreateMcp { .. } => Some("计划模式仅允许只读分析"),
        LlmAction::ReadFile { .. }
        | LlmAction::SearchFiles { .. }
        | LlmAction::GlobFiles { .. }
        | LlmAction::Skill { .. }
        | LlmAction::SubAgent { .. }
        | LlmAction::Agent(_)
        | LlmAction::SetMode { .. }
        | LlmAction::Plan { .. }
        | LlmAction::Question(_)
        | LlmAction::Todo { .. }
        | LlmAction::Final { .. } => None,
    }
}

pub(super) enum Tool<'a> {
    Local(Local<'a>),
    Read(Read),
    Shell { command: &'a str, risk: RiskLevel },
    Web(&'a str),
    MainOnly,
}

pub(super) enum Local<'a> {
    Edit {
        display: String,
        target: PathBuf,
        edit: Edit<'a>,
    },
    Skill(&'a str),
}

pub(super) enum Read {
    File {
        target: PathBuf,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    Search {
        pattern: String,
        target: PathBuf,
    },
    Glob {
        pattern: String,
        target: PathBuf,
    },
}

pub(super) fn prepare<'a>(
    workspace: &Path,
    additional_directories: &AdditionalDirectories,
    settings: &SessionSettings,
    scope: DispatchScope,
    action: &'a LlmAction,
) -> Result<Tool<'a>> {
    if let Some(reason) = action_denial(settings.mode, action) {
        bail!(reason);
    }
    let resolve = |path: &str| {
        if let DispatchScope::Approved(file) = &scope {
            file.resolve(workspace, action, path)
        } else if scope.restricts_files(settings.mode) {
            additional_directories
                .resolve(workspace, path)
                .context("当前模式不能访问工作区外的路径")
        } else {
            crate::tools::resolve_unrestricted(workspace, path).context("目标路径无效或无法访问")
        }
    };
    Ok(match action {
        LlmAction::ReadFile {
            path,
            offset,
            limit,
        } => Tool::Read(Read::File {
            target: resolve(path)?,
            offset: *offset,
            limit: *limit,
        }),
        LlmAction::WriteFile { path, content } => {
            let target = resolve(path)?;
            Tool::Local(Local::Edit {
                display: display_target(workspace, &target),
                target,
                edit: Edit::Write(content),
            })
        }
        LlmAction::UpdateFile { path, edits } => {
            let target = resolve(path)?;
            Tool::Local(Local::Edit {
                display: display_target(workspace, &target),
                target,
                edit: Edit::Update(edits),
            })
        }
        LlmAction::Skill { name } => Tool::Local(Local::Skill(name)),
        LlmAction::SearchFiles { pattern, path } => Tool::Read(Read::Search {
            pattern: pattern.clone(),
            target: resolve(path)?,
        }),
        LlmAction::GlobFiles { pattern, path } => Tool::Read(Read::Glob {
            pattern: pattern.clone(),
            target: resolve(path)?,
        }),
        LlmAction::WebSearch { query } => Tool::Web(query),
        LlmAction::Shell { command } => {
            let (risk, reason) = assess_command_in(workspace, command);
            if let DispatchScope::Worker(policy) = scope {
                policy.check_shell(settings.mode)?;
                ensure!(risk != RiskLevel::Block, reason);
            }
            Tool::Shell { command, risk }
        }
        _ if !matches!(scope, DispatchScope::Worker(_)) => Tool::MainOnly,
        _ => bail!("子代理不支持该工具"),
    })
}

impl Tool<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Read(Read::File { .. }) => ToolName::READ,
            Self::Local(Local::Edit {
                edit: Edit::Write(_),
                ..
            }) => ToolName::WRITE,
            Self::Local(Local::Edit { .. }) => ToolName::UPDATE,
            Self::Local(Local::Skill(_)) => ToolName::SKILL,
            Self::Read(Read::Search { .. }) => ToolName::SEARCH,
            Self::Read(Read::Glob { .. }) => ToolName::GLOB,
            Self::Shell { .. } => ToolName::SHELL,
            Self::Web(_) => ToolName::WEB_SEARCH,
            Self::MainOnly => unreachable!("主代理专用操作不进入子代理活动记录"),
        }
    }
}

pub(super) enum Observation {
    Text(String),
    Edited {
        target: PathBuf,
        summary: String,
        diff: String,
    },
    Skill {
        name: String,
        found: bool,
        content: String,
    },
}

impl Observation {
    pub fn into_reply(self) -> (i32, String) {
        match self {
            Self::Text(text) => (0, text),
            Self::Edited { summary, diff, .. } => (0, format!("{summary}\n{diff}")),
            Self::Skill { found, content, .. } => (if found { 0 } else { -1 }, content),
        }
    }
}

fn display_target(workspace: &Path, target: &Path) -> String {
    let shown = target.strip_prefix(workspace).unwrap_or(target);
    crate::paths::display_path(shown).display().to_string()
}

fn edit_summary(path: &str, edit: &Edit<'_>) -> String {
    match edit {
        Edit::Write(_) => format!("File written: {path}"),
        Edit::Update(edits) => format!("Successfully replaced {} block(s) in {path}.", edits.len()),
    }
}
fn edited(target: PathBuf, summary: String, change: Option<Change>) -> Observation {
    let Some(change) = change else {
        return Observation::Text("文件内容未变".into());
    };
    let before = change
        .before
        .as_deref()
        .unwrap_or_default()
        .replace("\r\n", "\n");
    let after = change.after.replace("\r\n", "\n");
    let diff = render_unified_diff(&before, &after, 0);
    Observation::Edited {
        target,
        summary,
        diff,
    }
}

impl Local<'_> {
    pub async fn apply_approved(self, files: &mut FileEdits) -> Result<Observation> {
        let Self::Edit {
            display,
            target,
            edit,
        } = self
        else {
            bail!("仅支持文件编辑")
        };
        let summary = edit_summary(&display, &edit);
        let change = files
            .apply_approved_labeled(&target, &display, edit)
            .await
            .context("文件修改失败")?;
        Ok(edited(target, summary, change))
    }

    pub fn run(self, files: &mut FileEdits, skills: &[Skill]) -> Result<Observation> {
        Ok(match self {
            Self::Edit {
                display,
                target,
                edit,
            } => {
                let summary = edit_summary(&display, &edit);
                let change = files
                    .apply_labeled(&target, &display, edit)
                    .context("文件修改失败")?;
                edited(target, summary, change)
            }
            Self::Skill(name) => Observation::Skill {
                name: name.to_owned(),
                found: skills.iter().any(|skill| skill.name == name),
                content: skill_tool_result(skills, name),
            },
        })
    }
}

#[derive(Debug)]
pub(crate) enum ReadOutput {
    File(FileRead),
    Text(String),
}

pub(super) struct ReadContext {
    pub excluded: Option<PathBuf>,
    pub workspace: PathBuf,
    pub directories: AdditionalDirectories,
    pub settings: watch::Receiver<SessionSettings>,
    pub scope: DispatchScope,
    pub reader: Option<TextFileReader>,
    pub cancel: TurnCancel,
    pub on_scan: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl Read {
    /// 每次只处理一个工具。等待编辑器缓冲区期间允许取消，返回后重新核对路径。
    pub async fn run(self, context: ReadContext) -> Result<ReadOutput> {
        let ReadContext {
            excluded,
            workspace,
            directories,
            settings,
            scope,
            reader,
            cancel,
            on_scan,
        } = context;
        let target = match &self {
            Self::File { target, .. } | Self::Search { target, .. } | Self::Glob { target, .. } => {
                target
            }
        };
        ensure!(
            !excluded
                .as_ref()
                .is_some_and(|root| inside_storage(target, root)),
            "不能通过通用工具访问受管数据"
        );
        if let DispatchScope::Approved(file) = &scope {
            file.check(&workspace, target)?;
            ensure!(!cancel.is_cancelled(), "读取已取消");
        }
        let source = match (&self, reader) {
            (Self::File { target, .. }, Some(reader)) => {
                ensure!(!cancel.is_cancelled(), "读取已取消");
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("读取已取消"),
                    source = reader.read(target) => Some(source?),
                }
            }
            _ => None,
        };
        tokio::task::spawn_blocking(move || {
            ensure!(!cancel.is_cancelled(), "读取已取消");
            // 等待阻塞线程或编辑器时模式、路径都可能变化。受限读取必须仍指向原目标。
            if let DispatchScope::Approved(file) = &scope {
                file.check(&workspace, file.target())?;
            } else if source.is_some() || scope.restricts_files(settings.borrow().mode) {
                let target = match &self {
                    Self::File { target, .. }
                    | Self::Search { target, .. }
                    | Self::Glob { target, .. } => target,
                };
                let name = target.to_str().context("文件路径无效")?;
                ensure!(
                    directories.resolve(&workspace, name).as_ref() == Some(target),
                    "读取期间目标路径已变化或超出工作区，请重新 read"
                );
            }
            let walk = |target| {
                FileWalk::new(target, Some(cancel.flag())).map(|w| {
                    w.within(&workspace, &directories)
                        .exclude(excluded)
                        .on_scan(on_scan)
                })
            };
            let result = match self {
                Self::File {
                    target,
                    offset,
                    limit,
                } => {
                    let file = if let Some(source) = source {
                        FileRead::from_source(&target, offset, limit, source)
                    } else {
                        FileRead::load(&target, offset, limit)
                    };
                    Ok(ReadOutput::File(file.context("读取失败")?))
                }
                Self::Search { pattern, target } => {
                    let r = walk(&target)
                        .and_then(|w| crate::tools::search::search_files(&pattern, w))
                        .context("search failed")?;
                    Ok(ReadOutput::Text(format!(
                        "{} match{} in {} file{}\n{}",
                        r.match_count,
                        if r.match_count == 1 { "" } else { "es" },
                        r.file_count,
                        if r.file_count == 1 { "" } else { "s" },
                        r.output
                    )))
                }
                Self::Glob { pattern, target } => {
                    let r = walk(&target)
                        .and_then(|w| crate::tools::glob::glob_files(&pattern, w))
                        .context("glob failed")?;
                    Ok(ReadOutput::Text(format!(
                        "{} file{} matched\n{}",
                        r.match_count,
                        if r.match_count == 1 { "" } else { "s" },
                        r.output
                    )))
                }
            };
            if let DispatchScope::Approved(file) = &scope {
                ensure!(!cancel.is_cancelled(), "读取已取消");
                file.check(&workspace, file.target())?;
            }
            result
        })
        .await?
    }
}

pub(super) fn read_reply(files: &mut FileEdits, result: Result<ReadOutput>) -> (i32, String) {
    let output = result.and_then(|out| match out {
        ReadOutput::File(file) => file.record(files).context("读取失败"),
        ReadOutput::Text(text) => Ok(text),
    });
    match output {
        Ok(body) => (0, body),
        Err(error) => (-1, format!("{error:#}")),
    }
}

/// 桌面命令每次都需携带主循环下发的授权。其他宿主维持各自的执行规则。
pub(super) struct ShellAccess {
    pub policy: ExecutionPolicy,
    pub permit: Option<CommandPermit>,
}

impl ShellAccess {
    fn check(&self, root: &Path, command: &str, verification: bool) -> Result<()> {
        if self.policy.one_time_command_approval {
            self.permit.as_ref().context("未取得本次命令授权")?.check(
                root,
                command,
                verification,
            )?;
        }
        Ok(())
    }
}

/// 工作目录无法隔离子进程。授权失效时取消当前命令，不取消整轮或其他子任务。
struct ShellGuard {
    cancel: TurnCancel,
    listener: tokio::task::JoinHandle<()>,
}

impl ShellGuard {
    fn new(parent: TurnCancel, mut settings: watch::Receiver<SessionSettings>) -> Result<Self> {
        ensure!(
            !parent.is_cancelled()
                && settings.borrow().mode != AssistMode::Plan
                && !settings.has_changed().unwrap_or(true),
            "命令授权已失效，未执行命令"
        );
        let cancel = TurnCancel::default();
        let command = cancel.clone();
        let listener = tokio::spawn(async move {
            tokio::select! {
                _ = parent.cancelled() => {},
                _ = settings.changed() => {},
            }
            command.cancel();
        });
        Ok(Self { cancel, listener })
    }
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

pub(super) fn shell(
    root: &Path,
    cmd: &str,
    verify: bool,
    cancel: &TurnCancel,
    preview: Option<&watch::Sender<String>>,
    terminal: Option<crate::tools::terminal::Terminal>,
    access: ShellAccess,
) -> Result<CommandResult> {
    access.check(root, cmd, verify)?;
    let guard = access
        .permit
        .as_ref()
        .map(|p| ShellGuard::new(cancel.clone(), p.settings().clone()))
        .transpose()?;
    let parent = cancel;
    let cancel = guard.as_ref().map_or(cancel, |guard| &guard.cancel);
    run_for_session(root, cmd, verify, cancel, preview, terminal, || {
        ensure!(!parent.is_cancelled(), "命令已取消");
        access.check(root, cmd, verify)
    })
    .context("execution failed")
}

pub(super) async fn web(
    client: &reqwest::Client,
    query: &str,
    meter: &crate::usage::Meter,
) -> Result<String> {
    crate::tools::web_search::search(client, query, meter)
        .await
        .context("web search failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_execution_requires_a_permit_even_for_safe_commands() {
        let access = ShellAccess {
            policy: crate::SessionPolicy::desktop_interactive().to_execution_policy(),
            permit: None,
        };
        for verification in [false, true] {
            assert!(
                access
                    .check(Path::new("."), "echo tested", verification)
                    .is_err()
            );
        }

        // 正交验证：仅开启 one_time_command_approval（无需启用外部文件策略）同样要求命令凭据。
        let command_only = ShellAccess {
            policy: ExecutionPolicy {
                one_time_command_approval: true,
                ..ExecutionPolicy::INTERACTIVE_LOCAL
            },
            permit: None,
        };
        assert!(
            command_only
                .check(Path::new("."), "echo ok", false)
                .is_err()
        );
    }

    #[tokio::test]
    async fn changing_desktop_settings_revokes_only_the_command() {
        let parent = TurnCancel::default();
        let (settings, version) = watch::channel(SessionSettings {
            mode: AssistMode::Yolo,
            ..SessionSettings::defaults()
        });
        let guard = ShellGuard::new(parent.clone(), version.clone()).unwrap();
        settings.send_modify(|s| s.mode = AssistMode::Off);
        let approved_once = ShellGuard::new(parent.clone(), settings.subscribe()).unwrap();
        settings.send_modify(|s| s.mode = AssistMode::Plan);
        assert!(ShellGuard::new(parent.clone(), settings.subscribe()).is_err());
        settings.send_modify(|s| s.mode = AssistMode::Yolo);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            approved_once.cancel.cancelled(),
        )
        .await
        .unwrap();
        assert!(ShellGuard::new(parent.clone(), version).is_err());
        tokio::time::timeout(std::time::Duration::from_secs(2), guard.cancel.cancelled())
            .await
            .unwrap();
        assert!(!parent.is_cancelled());
    }

    #[test]
    fn main_and_worker_cannot_remove_their_own_worktree_in_yolo() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dirs = AdditionalDirectories::default();
        let settings = SessionSettings {
            mode: AssistMode::Yolo,
            ..SessionSettings::defaults()
        };
        let action = LlmAction::Shell {
            command: "git worktree remove --force .".into(),
        };
        for scope in [DispatchScope::Workspace, DispatchScope::Main] {
            assert!(matches!(
                prepare(root, &dirs, &settings, scope, &action),
                Ok(Tool::Shell {
                    risk: RiskLevel::Block,
                    ..
                })
            ));
        }
        let worker = DispatchScope::Worker(ExecutionPolicy::HOSTED);
        let error = prepare(root, &dirs, &settings, worker, &action)
            .err()
            .unwrap();
        assert!(error.to_string().contains("主项目"));
    }

    #[test]
    fn workspace_limits_paths_without_taking_away_main_tools() {
        let root = std::env::temp_dir().join(format!("goldbot-scope-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("work")).unwrap();
        let cwd = root.join("work").canonicalize().unwrap();
        let dirs = AdditionalDirectories::default();
        let settings = SessionSettings::defaults();
        let allowed =
            |scope, action: LlmAction| prepare(&cwd, &dirs, &settings, scope, &action).is_ok();
        let write = |path: &str| LlmAction::WriteFile {
            path: path.into(),
            content: "data".into(),
        };
        let writable_worker = DispatchScope::Worker(ExecutionPolicy::HOSTED);
        for scope in [DispatchScope::Workspace, writable_worker.clone()] {
            assert!(allowed(scope.clone(), write("inside.txt")));
            assert!(!allowed(scope, write("../outside.txt")));
        }
        let plan = || LlmAction::Plan {
            content: "步骤".into(),
        };
        assert!(allowed(DispatchScope::Workspace, plan()));
        assert!(!allowed(writable_worker, plan()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_memory_is_protected_for_native_tools_and_direct_commands() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let data = cwd.join("data");
        let managed = data.join("memory/test");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join("MEMORY.md"), "SENTINEL").unwrap();
        for action in [
            LlmAction::ReadFile {
                path: "data/memory/test/MEMORY.md".into(),
                offset: None,
                limit: None,
            },
            LlmAction::WriteFile {
                path: "data/memory/test/access".into(),
                content: "enabled".into(),
            },
            LlmAction::SearchFiles {
                path: "data/memory".into(),
                pattern: "SENTINEL".into(),
            },
            LlmAction::Shell {
                command: "echo enabled > data/memory/test/access".into(),
            },
            LlmAction::Shell {
                command: format!("cat {}/test/access", data.join("memory").display()),
            },
        ] {
            assert!(protect_storage(&cwd, &data, &action).is_err());
        }
        assert!(
            protect_storage(
                &cwd,
                &data,
                &LlmAction::Shell {
                    command: "git diff -- docs/memory.md".into(),
                }
            )
            .is_ok()
        );
        let walk = FileWalk::new(&cwd, None)
            .unwrap()
            .exclude(Some(storage_root(&data)));
        assert_eq!(
            crate::tools::search::search_files("SENTINEL", walk)
                .unwrap()
                .match_count,
            0
        );
    }

    #[tokio::test]
    async fn cancelled_read_does_not_contact_the_editor() {
        let cancel = TurnCancel::default();
        cancel.cancel();
        let reader =
            TextFileReader::new::<std::future::Ready<_>>(|_, _| panic!("取消后不应请求编辑器"));
        let read = Read::File {
            target: "file.txt".into(),
            offset: None,
            limit: None,
        };
        let error = read
            .run(ReadContext {
                excluded: None,
                workspace: PathBuf::new(),
                directories: Default::default(),
                settings: watch::channel(SessionSettings::defaults()).1,
                scope: DispatchScope::Workspace,
                reader: Some(reader),
                cancel,
                on_scan: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("取消"));
    }

    #[tokio::test]
    async fn queued_reads_recheck_plan_scope_before_accessing_disk() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        let cwd = root.join("src");
        let (settings, current) = watch::channel(SessionSettings::defaults());
        let actions = [
            LlmAction::ReadFile {
                path: "../Cargo.toml".into(),
                offset: None,
                limit: None,
            },
            LlmAction::SearchFiles {
                path: "..".into(),
                pattern: "GoldBot".into(),
            },
            LlmAction::GlobFiles {
                path: "..".into(),
                pattern: "*.toml".into(),
            },
        ];
        let dirs = AdditionalDirectories::default();
        let reads = actions
            .iter()
            .map(|action| {
                let Tool::Read(read) =
                    prepare(&cwd, &dirs, &current.borrow(), DispatchScope::Main, action).unwrap()
                else {
                    unreachable!()
                };
                read
            })
            .collect::<Vec<_>>();
        settings.send_modify(|s| s.mode = AssistMode::Plan);
        for read in reads {
            let error = read
                .run(ReadContext {
                    excluded: None,
                    workspace: cwd.clone(),
                    directories: dirs.clone(),
                    settings: current.clone(),
                    scope: DispatchScope::Main,
                    reader: None,
                    cancel: TurnCancel::default(),
                    on_scan: Some(Box::new(|_| panic!("路径校验前不能开始扫描"))),
                })
                .await
                .unwrap_err();
            assert!(error.to_string().contains("工作区"));
        }
    }
}
