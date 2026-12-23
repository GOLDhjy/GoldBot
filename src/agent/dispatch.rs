//! 共用的工具分派和执行。身份文本不参与权限判断，审批、展示和后台调度留给宿主。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::session::TurnCancel;
use crate::tools::{
    file_edits::{Edit, FileEdits},
    safety::{RiskLevel, assess_command},
    shell::{CommandResult, render_unified_diff, run_for_session},
    skills::{Skill, skill_tool_result},
    workspace_path,
};
use crate::types::{AssistMode, LlmAction, SessionSettings};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Main,
    Worker { read_only: bool },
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
        path: &'a str,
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
    settings: &SessionSettings,
    scope: Scope,
    action: &'a LlmAction,
) -> Result<Tool<'a>> {
    let restricted =
        settings.mode == AssistMode::Plan || matches!(scope, Scope::Worker { read_only: true });
    if restricted && scope != Scope::Main {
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
            workspace_path(workspace, path).context("当前模式不能访问工作区外的路径")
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
            path,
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
            if scope != Scope::Main {
                ensure!(
                    risk == RiskLevel::Safe
                        || (risk == RiskLevel::Confirm && settings.mode == AssistMode::Yolo),
                    "子任务无权执行该命令，请交由主任务处理"
                );
            }
            Tool::Shell { command, risk }
        }
        _ if scope == Scope::Main => Tool::MainOnly,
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

impl Local<'_> {
    pub fn run(self, files: &mut FileEdits, skills: &[Skill]) -> Result<Observation> {
        Ok(match self {
            Self::Read {
                target,
                offset,
                limit,
                ..
            } => Observation::Text(files.read(&target, offset, limit).context("读取失败")?),
            Self::Edit { path, target, edit } => {
                let summary = match &edit {
                    Edit::Write(_) => format!("File written: {path}"),
                    Edit::Update { first, last, text } => format!(
                        "File updated: lines {first}-{last} replaced (+{} -{})",
                        text.lines().count(),
                        last.saturating_sub(*first).saturating_add(1)
                    ),
                };
                let Some(change) = files.apply(&target, edit).context("文件修改失败")? else {
                    return Ok(Observation::Text("文件内容未变".into()));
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

pub(super) fn shell(
    root: &Path,
    cmd: &str,
    verify: bool,
    cancel: &TurnCancel,
) -> Result<CommandResult> {
    run_for_session(root, cmd, verify, cancel.flag()).context("execution failed")
}

pub(super) async fn web(client: &reqwest::Client, query: &str) -> Result<String> {
    crate::tools::web_search::search(client, query)
        .await
        .context("web search failed")
}
