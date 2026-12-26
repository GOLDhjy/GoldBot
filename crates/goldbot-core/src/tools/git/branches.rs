//! 用户确认后才切换或推送，不自动暂存、合并或覆盖文件。
use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use reqwest::Url;

use super::{MAX_OUTPUT, PREVIEW_BYTES, Status, Worktrees, file_text, run, text, worktrees};
use crate::paths::{display_path, sha256};

impl Status {
    pub fn is_detached(&self) -> bool {
        self.branch.starts_with("HEAD @ ")
    }

    /// 直接比较提交与工作区，同一行先暂存再编辑只计一次。二进制差异没有行数。
    pub fn line_changes(&self) -> Result<(usize, usize)> {
        let mut added = 0;
        let mut removed = 0;
        if self.changes.iter().any(|change| change.kind != '?') {
            // 初始提交之前用本仓库对象格式的空树作基准，不写入对象库。
            let empty;
            let base = match &self.head {
                Some(oid) => oid.as_str(),
                None => {
                    empty = text(&self.cwd, &["hash-object", "-t", "tree", "--stdin"])?;
                    empty.trim()
                }
            };
            let diff = text(
                &self.cwd,
                &[
                    "diff",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    base,
                    "--",
                    ".",
                ],
            )?;
            for record in diff.split_terminator('\0') {
                let mut fields = record.splitn(3, '\t');
                let a = fields.next().context("无效的 Git 行数")?;
                let d = fields.next().context("无效的 Git 行数")?;
                if (a, d) != ("-", "-") {
                    added += a.parse::<usize>()?;
                    removed += d.parse::<usize>()?;
                }
            }
        }
        // 限制自动统计的磁盘读取量，跳过链接、目录、设备、大文件和非 UTF-8 文本。
        let mut budget = MAX_OUTPUT;
        for change in self.changes.iter().filter(|c| c.kind == '?').take(256) {
            let path = self.root.join(&change.path);
            if path.starts_with(&self.cwd)
                && let Ok(info) = fs::symlink_metadata(&path)
                && info.is_file()
                && info.len() <= budget.min(PREVIEW_BYTES) as u64
                && path.canonicalize().is_ok_and(|real| real == path)
            {
                budget -= info.len() as usize;
                if let Ok(body) = file_text(&path) {
                    added += body.lines().count();
                }
            }
        }
        Ok((added, removed))
    }
}

impl Worktrees {
    pub fn is_detached(&self) -> bool {
        self.current.starts_with("HEAD @ ")
    }

    /// 在当前检出上创建本地分支，不切换提交，也不要求清空暂存区或工作区。
    pub fn create_branch(&self, name: &str) -> Result<()> {
        ensure!(self.is_detached(), "当前工作树已关联分支，请刷新后重试");
        ensure!(
            !name.is_empty() && !name.starts_with('-') && !matches!(name, "@" | "HEAD"),
            "无效的本地分支名"
        );
        // 校验完整引用，避免 --branch 将 @{-1} 等简写展开成另一个名称。
        run(
            &self.root,
            &["check-ref-format", &format!("refs/heads/{name}")],
        )
        .context("无效的本地分支名")?;
        let fresh = worktrees(&self.root.join(&self.relative))?;
        ensure!(
            fresh.root == self.root
                && fresh.relative == self.relative
                && fresh.current == self.current
                && fresh.head == self.head,
            "工作树或提交已变化，请刷新后重试"
        );
        ensure!(
            !fresh.branches.contains_key(name),
            "本地分支已存在，请换一个名称"
        );
        // -c 只创建新分支。省略起点以保留当前 HEAD，不用强制切换或重置。
        run(
            &self.root,
            &[
                "switch",
                "--no-track",
                "--no-overwrite-ignore",
                "--no-recurse-submodules",
                "-c",
                name,
            ],
        )
        .context("无法创建分支，请刷新并检查分支名和当前 Git 状态")?;
        Ok(())
    }

    pub fn switch_branch(&self, name: &str) -> Result<()> {
        ensure!(
            self.relative.as_os_str().is_empty(),
            "请从仓库根目录切换分支"
        );
        ensure!(
            !name.starts_with('-') && !matches!(name, "@" | "HEAD"),
            "无效的本地分支"
        );
        let (fresh, _) = self.checked_base(Some(name))?;
        ensure!(
            fresh.current == self.current && fresh.head == self.head,
            "当前分支或提交已变化，请刷新后重试"
        );
        let changes = run(
            &self.root,
            &[
                "status",
                "--porcelain",
                "-z",
                "--ignore-submodules=none",
                "-unormal",
            ],
        )?;
        ensure!(
            changes.is_empty(),
            "工作区有未提交的更改，请先处理再切换分支"
        );
        run(
            &self.root,
            &[
                "switch",
                "--no-guess",
                "--no-overwrite-ignore",
                "--no-recurse-submodules",
                "--",
                name,
            ],
        )
        .context("无法切换分支，请检查文件冲突或分支是否已在其他工作树使用")?;
        Ok(())
    }

    pub fn push_target(&self) -> Result<PushTarget> {
        let head = self.head.as_ref().context("请先创建提交")?;
        ensure!(
            self.branches.get(&self.current) == Some(head),
            "请先切换到本地分支"
        );
        // Git 会向所有 pushurl 推送，确认界面只允许一个实际目的地。
        let response = text(
            &self.root,
            &["remote", "get-url", "--push", "--all", "origin"],
        )
        .context("请先配置 origin 远程仓库")?;
        let address = response.trim_end_matches('\n');
        ensure!(
            !address.is_empty()
                && !address.chars().any(char::is_control)
                && response.lines().count() == 1,
            "请为 origin 配置唯一有效的推送地址"
        );
        let (repository, github) = describe_remote(&self.root, address)?;
        let compare = github.then(|| {
            // 优先使用本机已有的远端默认分支，不为构造链接连接网络。
            let base = text(
                &self.root,
                &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
            );
            base.as_deref()
                .ok()
                .and_then(|s| s.trim_end().strip_prefix("refs/remotes/origin/"))
                .filter(|base| *base != self.current)
                .map(|base| format!("{base}...{}", self.current))
                .unwrap_or_else(|| self.current.clone())
        });
        Ok(PushTarget {
            root: self.root.clone(),
            branch: self.current.clone(),
            head: head.clone(),
            address: sha256(address.as_bytes()),
            repository,
            compare,
        })
    }
}

/// 只保存地址摘要和脱敏后的展示名称，避免错误、调试信息和网页链接携带凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTarget {
    root: std::path::PathBuf,
    branch: String,
    head: String,
    address: [u8; 32],
    repository: String,
    compare: Option<String>,
}

impl PushTarget {
    pub fn label(&self) -> String {
        format!("origin · {} · {}", self.repository, self.branch)
    }

    pub fn push(&self) -> Result<()> {
        let helper = text(
            &self.root,
            &["config", "--default", "", "--get", "remote.origin.vcs"],
        )?;
        ensure!(helper.trim().is_empty(), "不支持自定义 Git 远程助手");
        ensure!(
            worktrees(&self.root)?.push_target()? == *self,
            "分支、提交或推送地址已变化，请重新确认"
        );
        // 指定提交与完整目标引用，禁用镜像、隐式标签、子模块推送和自定义接收命令。
        let spec = format!("{}:refs/heads/{}", self.head, self.branch);
        run(
            &self.root,
            &[
                "-c",
                "remote.origin.mirror=false",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "push.pushOption=",
                "push",
                "--no-force",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--receive-pack=git-receive-pack",
                "--",
                "origin",
                &spec,
            ],
        )
        .context("推送未确认成功，请检查远端状态、权限与网络")?;
        Ok(())
    }

    pub fn pull_request_url(&self) -> Option<String> {
        let compare = self.compare.as_ref()?;
        let mut url = Url::parse(&format!("https://{}/compare/", self.repository)).ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().push(compare);
        url.set_query(Some("quick_pull=1"));
        Some(url.to_string())
    }
}

fn describe_remote(root: &Path, address: &str) -> Result<(String, bool)> {
    // 只接受普通仓库地址。禁止 ext::、自定义远程助手及选项形式的参数。
    ensure!(!address.starts_with('-'), "无效的推送地址");
    let value = if address.contains("://") {
        address.to_owned()
    } else if !Path::new(address).is_absolute()
        && let Some((host, path)) = address.split_once(':')
        && !host.contains('/')
    {
        ensure!(
            !host.is_empty() && !path.starts_with(':'),
            "不支持的 Git 推送协议"
        );
        format!("ssh://{host}/{path}")
    } else {
        let dir = root
            .join(address)
            .canonicalize()
            .context("本地推送路径不存在")?;
        return Ok((display_path(&dir).display().to_string(), false));
    };
    let url = Url::parse(&value).map_err(|_| anyhow::anyhow!("无效的推送地址"))?;
    if url.scheme() == "file" {
        let dir = url.to_file_path().ok().context("无效的本地推送地址")?;
        return Ok((display_path(&dir).display().to_string(), false));
    }
    ensure!(
        matches!(url.scheme(), "http" | "https" | "ssh" | "git"),
        "不支持的 Git 推送协议"
    );
    let host = url.host_str().context("推送地址缺少主机名")?;
    let path = url.path().trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let safe = path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    });
    let github = safe
        && host.eq_ignore_ascii_case("github.com")
        && url.port().is_none()
        && path.split('/').count() == 2;
    let port = url.port().map(|n| format!(":{n}")).unwrap_or_default();
    let name = if safe { path } else { "…" };
    Ok((format!("{host}{port}/{name}"), github))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::git::{status, tests::Repo};

    #[test]
    fn create_branch_keeps_detached_worktree_edits_and_index_from_a_subdirectory() {
        let repo = Repo::new();
        let root = &repo.0;
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/note"), "original\n").unwrap();
        run(root, &["add", "."]).unwrap();
        run(root, &["commit", "-m", "initial"]).unwrap();
        let original = worktrees(root).unwrap();
        assert!(!original.is_detached());
        let parent = tempfile::tempdir().unwrap();
        let tree = original.create(parent.path()).unwrap();
        let sub = tree.join("src");
        let checkout = worktrees(&sub).unwrap();
        assert!(checkout.is_detached());
        fs::write(sub.join("note"), "staged\n").unwrap();
        run(&tree, &["add", "src/note"]).unwrap();
        fs::write(sub.join("note"), "unstaged\n").unwrap();
        fs::write(tree.join("scratch"), "untracked\n").unwrap();
        let before = status(&tree).unwrap();
        assert!(before.is_detached());
        assert!(!before.can_commit());
        assert!(before.commit("detached").is_err());
        checkout.create_branch("feature/新分支").unwrap();
        let after = status(&tree).unwrap();
        assert_eq!(after.branch, "feature/新分支");
        assert!(after.can_commit());
        assert!(!after.is_detached());
        assert_eq!(after.head, before.head);
        assert_eq!(after.index, before.index);
        assert_eq!(after.changes, before.changes);
        assert_eq!(fs::read_to_string(sub.join("note")).unwrap(), "unstaged\n");
        assert_eq!(
            fs::read_to_string(tree.join("scratch")).unwrap(),
            "untracked\n"
        );
        assert_eq!(worktrees(root).unwrap().current, original.current);
        assert_eq!(
            fs::read_to_string(root.join("src/note")).unwrap(),
            "original\n"
        );
        assert!(checkout.create_branch("stale").is_err());
        let current = worktrees(&tree).unwrap();
        assert!(!current.is_detached());
        assert!(!current.branches.contains_key("stale"));
    }

    #[test]
    fn create_branch_rejects_invalid_existing_or_stale_targets() {
        let repo = Repo::new();
        let root = &repo.0;
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        run(root, &["switch", "--detach", "HEAD"]).unwrap();
        let detached = worktrees(root).unwrap();
        for name in [
            "",
            "bad name",
            "bad..ref",
            "-f",
            "@",
            "HEAD",
            "@{-1}",
            "feature.lock",
        ] {
            assert!(detached.create_branch(name).is_err(), "{name}");
        }
        run(root, &["branch", "existing"]).unwrap();
        assert!(detached.create_branch("existing").is_err());
        run(root, &["commit", "--allow-empty", "-m", "new head"]).unwrap();
        assert!(detached.create_branch("stale").is_err());
        let current = worktrees(root).unwrap();
        assert!(current.is_detached());
        assert!(!current.branches.contains_key("stale"));
        assert_eq!(current.branches.get("existing"), detached.head.as_ref());
    }

    #[test]
    fn counts_net_changes_once_and_limits_untracked_text_to_the_project() {
        let repo = Repo::new();
        let root = &repo.0;
        let sub = root.join("src");
        fs::create_dir(&sub).unwrap();
        let note = sub.join("note");
        fs::write(&note, "first\nlast\n").unwrap();
        run(root, &["add", "."]).unwrap();
        assert_eq!(status(root).unwrap().line_changes().unwrap(), (2, 0));
        run(root, &["commit", "-m", "initial"]).unwrap();
        fs::write(&note, "staged\nlast\n").unwrap();
        run(root, &["add", "."]).unwrap();
        fs::write(&note, "final\nlast\n").unwrap();
        fs::write(sub.join("新文件"), "one\ntwo").unwrap();
        fs::write(sub.join("binary"), b"data\0").unwrap();
        fs::write(sub.join("large"), vec![b'x'; PREVIEW_BYTES + 1]).unwrap();
        fs::write(root.join("outside"), "outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("outside"), sub.join("link")).unwrap();
        assert_eq!(status(&sub).unwrap().line_changes().unwrap(), (3, 1));
        assert_eq!(status(root).unwrap().line_changes().unwrap(), (4, 1));
    }

    #[test]
    fn branch_switch_refuses_dirty_stale_nested_and_ignored_overwrites() {
        let repo = Repo::new();
        let root = &repo.0;
        let nested = root.join("src");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("note"), "first").unwrap();
        fs::write(root.join(".gitignore"), "cached\n").unwrap();
        run(root, &["add", "."]).unwrap();
        run(root, &["commit", "-m", "initial"]).unwrap();
        let first = worktrees(root).unwrap().current;
        run(root, &["switch", "-c", "feature/demo"]).unwrap();
        fs::write(root.join("cached"), "tracked").unwrap();
        run(root, &["add", "-f", "cached"]).unwrap();
        run(root, &["commit", "-m", "feature"]).unwrap();
        let from = worktrees(root).unwrap();
        assert!(worktrees(&nested).unwrap().switch_branch(&first).is_err());
        fs::write(root.join("new"), "unsaved").unwrap();
        assert!(from.switch_branch(&first).is_err());
        fs::remove_file(root.join("new")).unwrap();
        from.switch_branch(&first).unwrap();
        assert!(from.switch_branch(&first).is_err());
        let to = worktrees(root).unwrap();
        assert_eq!(to.current, first);
        fs::write(root.join("cached"), "ignored").unwrap();
        assert!(to.switch_branch("feature/demo").is_err());
        assert_eq!(fs::read_to_string(root.join("cached")).unwrap(), "ignored");
        fs::remove_file(root.join("cached")).unwrap();
        run(root, &["branch", "-f", "feature/demo", "HEAD"]).unwrap();
        assert!(to.switch_branch("feature/demo").is_err());
    }

    #[test]
    fn single_ref_push_rechecks_commit_branch_and_destination() {
        let repo = Repo::new();
        let root = &repo.0;
        let bare = tempfile::tempdir().unwrap();
        run(bare.path(), &["init", "--bare"]).unwrap();
        assert!(worktrees(root).unwrap().push_target().is_err());
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        assert!(worktrees(root).unwrap().push_target().is_err());
        let address = bare.path().to_str().unwrap();
        run(root, &["remote", "add", "origin", address]).unwrap();
        run(root, &["config", "remote.origin.mirror", "true"]).unwrap();
        run(root, &["config", "push.followTags", "true"]).unwrap();
        run(
            root,
            &["config", "remote.origin.receivepack", "invalid-receiver"],
        )
        .unwrap();
        run(root, &["tag", "-a", "-m", "tag", "v1"]).unwrap();
        let stale = worktrees(root).unwrap().push_target().unwrap();
        run(root, &["switch", "-c", "feature/demo"]).unwrap();
        assert!(stale.push().is_err());
        let stale = worktrees(root).unwrap().push_target().unwrap();
        run(root, &["commit", "--allow-empty", "-m", "next"]).unwrap();
        assert!(stale.push().is_err());
        let target = worktrees(root).unwrap().push_target().unwrap();
        assert!(target.pull_request_url().is_none());
        target.push().unwrap();
        let refs = text(bare.path(), &["show-ref"]).unwrap();
        assert_eq!(
            refs.trim(),
            format!("{} refs/heads/feature/demo", target.head)
        );
        run(root, &["update-ref", "HEAD", "HEAD~1"]).unwrap();
        let older = worktrees(root).unwrap().push_target().unwrap();
        assert!(older.push().is_err());
        assert_eq!(text(bare.path(), &["show-ref"]).unwrap(), refs);
        run(
            root,
            &["config", "remote.origin.pushurl", root.to_str().unwrap()],
        )
        .unwrap();
        assert!(older.push().is_err());
        run(root, &["config", "--add", "remote.origin.pushurl", address]).unwrap();
        assert!(worktrees(root).unwrap().push_target().is_err());
        run(root, &["switch", "--detach", "HEAD"]).unwrap();
        assert!(worktrees(root).unwrap().push_target().is_err());
    }

    #[test]
    fn links_use_only_github_names_and_an_encoded_branch_without_credentials() {
        let repo = Repo::new();
        let root = &repo.0;
        run(root, &["switch", "--orphan", "fix/编号#1"]).unwrap();
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        let url = "https://user:secret@github.com/example/project.git?token=secret";
        run(root, &["remote", "add", "origin", url]).unwrap();
        let trees = worktrees(root).unwrap();
        let target = trees.push_target().unwrap();
        assert_eq!(
            target.label(),
            "origin · github.com/example/project · fix/编号#1"
        );
        assert!(!format!("{target:?}").contains("secret"));
        assert_eq!(
            target.pull_request_url().as_deref(),
            Some(
                "https://github.com/example/project/compare/fix%2F%E7%BC%96%E5%8F%B7%231?quick_pull=1"
            )
        );
        run(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        )
        .unwrap();
        let link = trees.push_target().unwrap().pull_request_url().unwrap();
        assert!(link.contains("/compare/main...fix%2F"));
        assert!(
            describe_remote(root, "git@github.com:org/repo.git")
                .unwrap()
                .1
        );
        assert!(
            !describe_remote(root, "https://github.com.other/org/repo")
                .unwrap()
                .1
        );
        assert!(describe_remote(root, "ext::invalid").is_err());
        assert!(describe_remote(root, "helper::invalid").is_err());
    }
}
