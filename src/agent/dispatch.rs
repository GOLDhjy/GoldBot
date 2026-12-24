//! 共用的工具分派和执行。身份文本不参与权限判断，审批、展示和后台调度留给宿主。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::{sync::watch, task::JoinSet};

use crate::agent::profile::ExecutionPolicy;
use crate::session::TurnCancel;
use crate::tools::{
    AdditionalDirectories,
    file_edits::{Change, Edit, FileEdits, FileRead, TextFileReader},
    safety::{RiskLevel, assess_command},
    shell::{CommandResult, render_unified_diff, run_for_session},
    skills::{Skill, skill_tool_result},
};
use crate::types::{AssistMode, LlmAction, SessionSettings};

// 搜索和遍历本身也会使用多个线程，限制每批同时占用的阻塞任务数。
const MAX_PARALLEL_READS: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Main,
    Workspace,
    Worker(ExecutionPolicy),
}

pub(super) enum Tool<'a> {
    Local(Local<'a>),
    Scan(Scan),
    Shell { command: &'a str, risk: RiskLevel },
    Web(&'a str),
    MainOnly,
}

pub(super) enum Local<'a> {
    Read {
        target: PathBuf,
        offset: Option<usize>,
        limit: Option<usize>,
    },
    Edit {
        path: &'a str,
        target: PathBuf,
        edit: Edit<'a>,
    },
    Skill(&'a str),
}

pub(super) enum Scan {
    Search { pattern: String, target: PathBuf },
    Glob { pattern: String, target: PathBuf },
}

pub(super) fn prepare<'a>(
    workspace: &Path,
    additional_directories: &AdditionalDirectories,
    settings: &SessionSettings,
    scope: Scope,
    action: &'a LlmAction,
) -> Result<Tool<'a>> {
    let restricted = settings.mode == AssistMode::Plan
        || match scope {
            Scope::Main => false,
            Scope::Workspace => true,
            Scope::Worker(policy) => policy.restrict_files || policy.worker_read_only,
        };
    if let Scope::Worker(policy) = scope
        && policy.worker_read_only_in(settings.mode)
    {
        ensure!(
            matches!(
                action,
                LlmAction::ReadFile { .. }
                    | LlmAction::SearchFiles { .. }
                    | LlmAction::GlobFiles { .. }
                    | LlmAction::Skill { .. }
            ),
            "子代理只可读取、搜索工作区文件和加载技能"
        );
    }
    if let Some(reason) = settings.action_denial(action) {
        bail!(reason);
    }
    let resolve = |path: &str| {
        if restricted {
            additional_directories
                .resolve(workspace, path)
                .context("当前模式不能访问工作区外的路径")
        } else {
            Ok(workspace.join(path))
        }
    };
    Ok(match action {
        LlmAction::ReadFile {
            path,
            offset,
            limit,
        } => Tool::Local(Local::Read {
            target: resolve(path)?,
            offset: *offset,
            limit: *limit,
        }),
        LlmAction::WriteFile { path, content } => Tool::Local(Local::Edit {
            path,
            target: resolve(path)?,
            edit: Edit::Write(content),
        }),
        LlmAction::UpdateFile {
            path,
            line_start,
            line_end,
            new_string,
        } => Tool::Local(Local::Edit {
            path,
            target: resolve(path)?,
            edit: Edit::Update {
                first: *line_start,
                last: *line_end,
                text: new_string,
            },
        }),
        LlmAction::Skill { name } => Tool::Local(Local::Skill(name)),
        LlmAction::SearchFiles { pattern, path } => Tool::Scan(Scan::Search {
            pattern: pattern.clone(),
            target: resolve(path)?,
        }),
        LlmAction::GlobFiles { pattern, path } => Tool::Scan(Scan::Glob {
            pattern: pattern.clone(),
            target: resolve(path)?,
        }),
        LlmAction::WebSearch { query } => Tool::Web(query),
        LlmAction::Shell { command } => {
            let (risk, _) = assess_command(command);
            if matches!(scope, Scope::Worker(_)) {
                ensure!(
                    risk == RiskLevel::Safe
                        || (risk == RiskLevel::Confirm && settings.mode == AssistMode::Yolo),
                    "子任务无权执行该命令，请交由主任务处理"
                );
            }
            Tool::Shell { command, risk }
        }
        _ if !matches!(scope, Scope::Worker(_)) => Tool::MainOnly,
        _ => bail!("子代理不支持该工具"),
    })
}

impl Tool<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Local(Local::Read { .. }) => "read",
            Self::Local(Local::Edit {
                edit: Edit::Write(_),
                ..
            }) => "write",
            Self::Local(Local::Edit { .. }) => "update",
            Self::Local(Local::Skill(_)) => "skill",
            Self::Scan(Scan::Search { .. }) => "search",
            Self::Scan(Scan::Glob { .. }) => "glob",
            Self::Shell { .. } => "shell",
            Self::Web(_) => "web_search",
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

fn edit_summary(path: &str, edit: &Edit<'_>) -> String {
    match edit {
        Edit::Write(_) => format!("File written: {path}"),
        Edit::Update { first, last, text } => format!(
            "File updated: lines {first}-{last} replaced (+{} -{})",
            text.lines().count(),
            last.saturating_sub(*first).saturating_add(1)
        ),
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
        let Self::Edit { path, target, edit } = self else {
            bail!("仅支持文件编辑")
        };
        let summary = edit_summary(path, &edit);
        let change = files
            .apply_approved(&target, edit)
            .await
            .context("文件修改失败")?;
        Ok(edited(target, summary, change))
    }

    pub fn run(self, files: &mut FileEdits, skills: &[Skill]) -> Result<Observation> {
        Ok(match self {
            Self::Read {
                target,
                offset,
                limit,
                ..
            } => Observation::Text(files.read(&target, offset, limit).context("读取失败")?),
            Self::Edit { path, target, edit } => {
                let summary = edit_summary(path, &edit);
                let change = files.apply(&target, edit).context("文件修改失败")?;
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

impl Scan {
    pub fn run(self, cancel: &TurnCancel) -> Result<String> {
        let flag = Some(cancel.flag());
        match self {
            Self::Search { pattern, target } => {
                let r =
                    crate::tools::search::search_files(&pattern, &target.to_string_lossy(), flag)
                        .context("search failed")?;
                Ok(format!(
                    "{} match{} in {} file{}\n{}",
                    r.match_count,
                    if r.match_count == 1 { "" } else { "es" },
                    r.file_count,
                    if r.file_count == 1 { "" } else { "s" },
                    r.output
                ))
            }
            Self::Glob { pattern, target } => {
                let r = crate::tools::glob::glob_files(&pattern, &target.to_string_lossy(), flag)
                    .context("glob failed")?;
                Ok(format!(
                    "{} file{} matched\n{}",
                    r.match_count,
                    if r.match_count == 1 { "" } else { "s" },
                    r.output
                ))
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct ReadBatch {
    pub workspace: PathBuf,
    pub additional_directories: AdditionalDirectories,
    pub settings: watch::Receiver<SessionSettings>,
    pub scope: Scope,
    pub cancel: TurnCancel,
}

#[derive(Debug)]
pub(crate) enum ReadOutput {
    File(FileRead),
    Text(String),
}

impl ReadBatch {
    fn prepare_read<'a>(&self, action: &'a LlmAction) -> Result<Tool<'a>> {
        ensure!(!self.cancel.is_cancelled(), "读取已取消");
        // 排队期间可能切换模式，进入阻塞线程后用当前权限解析路径。
        ensure!(action.is_parallel_read(), "只读批次包含不支持的工具");
        prepare(
            &self.workspace,
            &self.additional_directories,
            &self.settings.borrow(),
            self.scope,
            action,
        )
    }

    fn run_one(&self, action: &LlmAction, report: impl FnOnce(&'static str)) -> Result<ReadOutput> {
        let tool = self.prepare_read(action)?;
        report(tool.name());
        match tool {
            Tool::Local(Local::Read {
                target,
                offset,
                limit,
                ..
            }) => {
                let file = FileRead::load(&target, offset, limit).context("读取失败")?;
                Ok(ReadOutput::File(file))
            }
            Tool::Scan(scan) => Ok(ReadOutput::Text(scan.run(&self.cancel)?)),
            _ => bail!("只读批次包含不支持的工具"),
        }
    }

    async fn read_buffer(
        self,
        action: LlmAction,
        reader: TextFileReader,
        report: impl Fn(&LlmAction, &'static str) + Send + 'static,
    ) -> Result<ReadOutput> {
        let batch = self.clone();
        let (path, offset, limit) = tokio::task::spawn_blocking(move || {
            let Tool::Local(Local::Read {
                target,
                offset,
                limit,
            }) = batch.prepare_read(&action)?
            else {
                bail!("缓冲区只支持读取文件")
            };
            report(&action, "read");
            Ok((target, offset, limit))
        })
        .await??;
        let source = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("读取已取消"),
            source = reader.read(&path) => source?,
        };
        // 等待编辑器期间目录可能被替换成链接。包括回退磁盘的情况，都不能跟随新目标。
        tokio::task::spawn_blocking(move || {
            ensure!(!self.cancel.is_cancelled(), "读取已取消");
            let name = path.to_str().context("文件路径无效")?;
            ensure!(
                self.additional_directories
                    .resolve(&self.workspace, name)
                    .as_deref()
                    == Some(&path),
                "读取期间目标路径已变化，请重新 read"
            );
            let file = FileRead::from_source(&path, offset, limit, source).context("读取失败")?;
            Ok(ReadOutput::File(file))
        })
        .await?
    }

    /// 拒绝、失败和异常退出的调用也保留原来的位置。取消后等待已启动的任务退出。
    pub async fn run_with_reader(
        self,
        reads: Vec<Result<LlmAction, String>>,
        report: impl Fn(&LlmAction, &'static str) + Clone + Send + 'static,
        reader: Option<TextFileReader>,
    ) -> Vec<Result<ReadOutput>> {
        let mut results: Vec<_> = (0..reads.len()).map(|_| None).collect();
        let mut pending = reads.into_iter().enumerate();
        let mut running = JoinSet::new();
        loop {
            while running.len() < MAX_PARALLEL_READS
                && !self.cancel.is_cancelled()
                && let Some((index, read)) = pending.next()
            {
                let action = match read {
                    Ok(action) => action,
                    Err(reason) => {
                        results[index] = Some(Err(anyhow!(reason)));
                        continue;
                    }
                };
                let batch = self.clone();
                let report = report.clone();
                if let Some(reader) = reader.clone()
                    && matches!(action, LlmAction::ReadFile { .. })
                {
                    running.spawn(async move {
                        let result = batch.read_buffer(action, reader, report).await;
                        (index, result)
                    });
                } else {
                    running.spawn_blocking(move || {
                        let result = batch.run_one(&action, |name| report(&action, name));
                        (index, result)
                    });
                }
            }
            let Some(joined) = running.join_next().await else {
                break;
            };
            if let Ok((index, result)) = joined {
                results[index] = Some(result);
            }
        }
        let reason = if self.cancel.is_cancelled() {
            "读取已取消"
        } else {
            "只读工具异常退出"
        };
        results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(anyhow!(reason))))
            .collect()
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

pub(super) fn shell(
    root: &Path,
    cmd: &str,
    verify: bool,
    cancel: &TurnCancel,
    preview: Option<&watch::Sender<String>>,
    terminal: Option<crate::tools::terminal::Terminal>,
) -> Result<CommandResult> {
    run_for_session(root, cmd, verify, cancel, preview, terminal).context("execution failed")
}

pub(super) async fn web(client: &reqwest::Client, query: &str) -> Result<String> {
    crate::tools::web_search::search(client, query)
        .await
        .context("web search failed")
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::mpsc, time::Duration};

    use super::*;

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
        let writable_worker = Scope::Worker(ExecutionPolicy {
            restrict_files: true,
            ..ExecutionPolicy::LOCAL
        });
        for scope in [Scope::Workspace, writable_worker] {
            assert!(allowed(scope, write("inside.txt")));
            assert!(!allowed(scope, write("../outside.txt")));
        }
        assert!(!allowed(
            Scope::Worker(ExecutionPolicy::HOSTED),
            write("inside.txt")
        ));
        let plan = || LlmAction::Plan {
            content: "步骤".into(),
        };
        assert!(allowed(Scope::Workspace, plan()));
        assert!(!allowed(writable_worker, plan()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reads_overlap_but_keep_order_and_stop_scheduling_on_cancel() {
        let cancel = TurnCancel::default();
        let batch = ReadBatch {
            workspace: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .canonicalize()
                .unwrap(),
            additional_directories: AdditionalDirectories::default(),
            settings: watch::channel(SessionSettings::defaults()).1,
            scope: Scope::Worker(ExecutionPolicy::HOSTED),
            cancel: cancel.clone(),
        };
        let reads = (1..=MAX_PARALLEL_READS + 2)
            .map(|line| {
                Ok(LlmAction::ReadFile {
                    path: "Cargo.toml".into(),
                    offset: Some(line),
                    limit: Some(1),
                })
            })
            .collect();
        // 每个任务进入读取前先停下，不依靠文件大小或耗时判断是否真正并发。
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(batch.run_with_reader(
            reads,
            move |action, _| {
                let LlmAction::ReadFile {
                    offset: Some(line), ..
                } = action
                else {
                    unreachable!()
                };
                let (release, gate) = mpsc::channel::<()>();
                if tx.send((*line, release)).is_ok() {
                    let _ = gate.recv();
                }
            },
            None,
        ));
        let mut waiting = BTreeMap::new();
        let timeout = Duration::from_secs(5);
        for _ in 0..MAX_PARALLEL_READS {
            let (line, release) = tokio::time::timeout(timeout, rx.recv())
                .await
                .unwrap()
                .unwrap();
            waiting.insert(line, release);
        }
        assert_eq!(
            waiting.keys().copied().collect::<Vec<_>>(),
            (1..=MAX_PARALLEL_READS).collect::<Vec<_>>()
        );
        // 第二项先完成，空出的名额立即用于下一项。取消后最后一项不能启动。
        waiting.remove(&2).unwrap().send(()).unwrap();
        let (line, release) = tokio::time::timeout(timeout, rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line, MAX_PARALLEL_READS + 1);
        cancel.cancel();
        drop((waiting, release));
        let mut results = tokio::time::timeout(timeout, task).await.unwrap().unwrap();
        assert!(rx.try_recv().is_err());
        assert!(
            results
                .pop()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("取消")
        );
        let mut files = FileEdits::default();
        for (i, result) in results.into_iter().enumerate() {
            let (code, body) = read_reply(&mut files, result);
            assert_eq!(code, 0);
            assert!(body.trim_start().starts_with(&format!("{}:", i + 1)));
        }
    }
}
