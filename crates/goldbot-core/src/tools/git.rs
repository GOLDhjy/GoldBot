//! 供本地用户主动操作的 Git 工作区接口，不向模型注册新工具。
//! 每次操作使用明确的目录与字面路径。展示的版本已变化时，拒绝执行。
mod branches;
mod diff;
mod staging;
mod transfer;
pub use branches::PushTarget;
pub use diff::{DiffHunk, LineSpan};
pub use staging::review_status;
pub use transfer::Handoff;

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};

use super::{
    AdditionalDirectories,
    shell::{spawn_process_group, terminate_child_process},
};

const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const PREVIEW_BYTES: usize = 512 * 1024;

fn read_limited(mut stream: impl Read) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    stream
        .by_ref()
        .take((MAX_OUTPUT + 1) as u64)
        .read_to_end(&mut out)?;
    std::io::copy(&mut stream, &mut std::io::sink())?;
    Ok(out)
}

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run_with_input(root, args, Stdio::null())
}

fn run_with_input(root: &Path, args: &[&str], input: Stdio) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "color.ui=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    // Windows 偶尔在创建进程时返回访问拒绝或共享冲突。只重试尚未启动的命令，
    // 子进程一旦创建，超时和非零退出都必须交给用户检查，避免重复提交。
    let mut attempts = [30, 90, 180].into_iter();
    let mut child = loop {
        match spawn_process_group(&mut cmd) {
            Ok(child) => break child,
            Err(error) => {
                if cfg!(windows)
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33))
                    && let Some(delay) = attempts.next()
                {
                    thread::sleep(Duration::from_millis(delay));
                    continue;
                }
                return Err(error).context("无法启动 Git，请检查安装与 PATH");
            }
        }
    };
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || read_limited(stdout));
    let err = thread::spawn(move || read_limited(stderr));
    // 工作树要检出整份仓库，大项目会显著慢于一般的 Git 操作。
    let timeout = if matches!(args, ["worktree", "add", ..]) {
        Duration::from_secs(10 * 60)
    } else {
        Duration::from_secs(45)
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(12)),
            _ => {
                terminate_child_process(&mut child);
                bail!("Git 超时或被中断，请刷新检查操作结果");
            }
        }
    };
    let out = out
        .join()
        .map_err(|_| anyhow::anyhow!("读取 Git 输出失败"))??;
    let err = err
        .join()
        .map_err(|_| anyhow::anyhow!("读取 Git 错误失败"))??;
    if !status.success() {
        let message = String::from_utf8_lossy(&err);
        #[cfg(test)]
        eprintln!("git {}: {message}", args[0]);
        if message.contains("not a git repository") {
            bail!("当前项目不在 Git 仓库中")
        }
        bail!(
            "Git 操作失败（{}），请检查项目状态或 Git 配置",
            status.code().unwrap_or(-1)
        );
    }
    ensure!(
        out.len() <= MAX_OUTPUT,
        "Git 输出超过 4 MiB，请缩小变更范围"
    );
    Ok(out)
}

fn text(root: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(run(root, args)?).context("Git 输出不是有效的 UTF-8 文本")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub staged: bool,
    pub kind: char,
}

#[derive(Debug, Clone)]
pub struct Status {
    root: PathBuf,
    cwd: PathBuf,
    pub branch: String,
    pub changes: Vec<Change>,
    index: Vec<u8>,
    head: Option<String>,
    // 仅在打开变更列表时采集，普通状态查询无需读取工作区文件。
    versions: BTreeMap<String, Option<transfer::Version>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    root: PathBuf,
    cwd: PathBuf,
    pub file: Change,
    pub diff: String,
    fingerprint: String,
    branch: String,
    head: Option<String>,
    index: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAction {
    Stage,
    Unstage,
    Discard,
}

fn valid_relative(path: &str) -> bool {
    !path.trim().is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c,Component::Normal(dir) if !dir.eq_ignore_ascii_case(".git")))
}

// porcelain v2 在一次调用中返回分支、提交与文件，避免分多次查询时混入切换后的分支。
fn parse_status(data: &str) -> Result<(String, Option<String>, Vec<Change>)> {
    let mut changes = vec![];
    let mut branch = None;
    let mut oid = None;
    for line in data.split('\0').filter(|s| !s.is_empty()) {
        if let Some(header) = line.strip_prefix("# ") {
            if let Some(value) = header.strip_prefix("branch.head ") {
                branch = Some(value);
            } else if let Some(value) = header.strip_prefix("branch.oid ") {
                oid = Some(value);
            }
            continue;
        }
        // --no-renames 保证每行只包含一个路径。按固定字段数切分，保留文件名中的空白。
        let (name, kinds) = if let Some(name) = line.strip_prefix("? ") {
            (name, *b".?")
        } else if line.starts_with("u ") {
            (
                line.splitn(11, ' ').nth(10).context("Git 冲突记录无效")?,
                *b".U",
            )
        } else {
            ensure!(
                line.starts_with("1 ") && line.as_bytes().get(4) == Some(&b' '),
                "Git 状态格式无效"
            );
            let name = line.splitn(9, ' ').nth(8).context("Git 文件记录无效")?;
            (name, [line.as_bytes()[2], line.as_bytes()[3]])
        };
        ensure!(valid_relative(name), "Git 路径超出范围");
        for (staged, kind) in [(true, kinds[0]), (false, kinds[1])] {
            if kind != b'.' {
                changes.push(Change {
                    path: name.into(),
                    staged,
                    kind: kind as char,
                });
            }
        }
    }
    let oid = oid.context("Git 未返回提交状态")?;
    let head = (oid != "(initial)").then(|| oid.to_owned());
    let branch = match branch.context("Git 未返回分支状态")? {
        "(detached)" => format!("HEAD @ {}", oid.chars().take(8).collect::<String>()),
        branch => branch.to_owned(),
    };
    Ok((branch, head, changes))
}

fn root(cwd: &Path) -> Result<PathBuf> {
    let dir = text(cwd, &["rev-parse", "--show-toplevel"])?;
    let path = Path::new(dir.trim_end_matches(['\n', '\r'])).canonicalize()?;
    ensure!(cwd.starts_with(&path), "仓库与工作区不匹配");
    // 嵌套工作树被注销后，Git 会沿空目录向上找到主仓库，不能对它执行原工作树的操作。
    ensure!(
        !cwd.ancestors()
            .take_while(|p| *p != path)
            .any(|p| p.ends_with(".goldbot/worktrees")),
        "工作树已移除或不可用，请返回主项目"
    );
    Ok(path)
}

fn staged_state(root: &Path) -> Result<Vec<u8>> {
    run(
        root,
        &[
            "diff",
            "--cached",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
        ],
    )
}

pub fn status(cwd: &Path) -> Result<Status> {
    let cwd = cwd.canonicalize()?;
    let root = root(&cwd)?;
    let raw = text(
        &cwd,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "--no-renames",
            "-uall",
            "-z",
            "--",
            ".",
        ],
    )?;
    let (branch, head, changes) = parse_status(&raw)?;
    let index = staged_state(&root)?;
    Ok(Status {
        root,
        cwd,
        branch,
        changes,
        index,
        head,
        versions: BTreeMap::new(),
    })
}

fn file_text(path: &Path) -> Result<String> {
    let file = fs::File::open(path).context("文件不可读")?;
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.len() <= PREVIEW_BYTES as u64,
        "仅预览 512 KiB 以内的普通文件"
    );
    let mut data = Vec::new();
    file.take((PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() <= PREVIEW_BYTES && !data.contains(&0),
        "无法预览大型或二进制文件"
    );
    String::from_utf8(data).context("只能预览 UTF-8 文件")
}

pub fn preview_file(cwd: &Path, relative: &str) -> Result<String> {
    ensure!(valid_relative(relative), "文件路径无效");
    let root = cwd.canonicalize()?;
    let path = AdditionalDirectories::default()
        .resolve(&root, relative)
        .context("文件超出工作区")?;
    ensure!(path.is_file(), "只能预览常规文件");
    file_text(&path)
}

impl Status {
    pub fn can_commit(&self) -> bool {
        self.root == self.cwd
            && !self.is_detached()
            && !self.index.is_empty()
            && self.changes.iter().any(|c| c.staged)
            && !self.changes.iter().any(|c| c.kind == 'U')
    }
    pub fn preview(&self, file: &Change) -> Result<Preview> {
        ensure!(
            self.changes.contains(file) && valid_relative(&file.path),
            "变更已失效"
        );
        let path = self.root.join(&file.path);
        let rel = path
            .strip_prefix(&self.cwd)?
            .to_str()
            .context("文件名不是 UTF-8")?;
        let resolved = AdditionalDirectories::default()
            .resolve(&self.cwd, rel)
            .context("文件超出工作区")?;
        ensure!(
            resolved == path && !path.is_symlink(),
            "请在外部 Git 客户端审查链接"
        );
        ensure!(
            !resolved.exists() || resolved.is_file(),
            "请在子模块内审查此变更"
        );
        let version = || -> Result<String> {
            if !resolved.exists() {
                return Ok("deleted".into());
            }
            text(
                &self.root,
                &["hash-object", "--no-filters", "--", &file.path],
            )
        };
        let fingerprint = version()?;
        let diff = if file.kind == '?' {
            let body = file_text(&resolved)?;
            diff::untracked_unified_diff(&file.path, &body)
        } else {
            let mut args = vec![
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--no-color",
                "--unified=3",
            ];
            if file.staged {
                args.push("--cached");
            }
            args.extend(["--", &file.path]);
            String::from_utf8_lossy(&run(&self.root, &args)?).into_owned()
        };
        ensure!(
            diff.len() <= PREVIEW_BYTES,
            "差异超过 512 KiB，请用外部编辑器查看"
        );
        ensure!(
            version()? == fingerprint && staged_state(&self.root)? == self.index,
            "内容已更新，请刷新"
        );
        Ok(Preview {
            root: self.root.clone(),
            cwd: self.cwd.clone(),
            file: file.clone(),
            diff,
            fingerprint,
            branch: self.branch.clone(),
            head: self.head.clone(),
            index: self.index.clone(),
        })
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        ensure!(!self.is_detached(), "请先在摘要中创建分支再提交");
        ensure!(
            !message.trim().is_empty() && message.len() <= 4096,
            "请输入有效的提交说明"
        );
        ensure!(self.can_commit(), "请在仓库根目录选择并暂存要提交的文件");
        let now = status(&self.cwd)?;
        ensure!(
            now.root == self.root
                && now.index == self.index
                && now.head == self.head
                && now.branch == self.branch
                && now.can_commit(),
            "暂存区或分支已变化，请刷新确认"
        );
        run(&self.root, &["commit", "-m", message.trim()])?;
        Ok(())
    }
}

impl Preview {
    pub fn apply(&self, action: FileAction) -> Result<()> {
        let fresh = status(&self.cwd)?.preview(&self.file)?;
        ensure!(fresh == *self, "文件已变化，操作取消，请刷新后重新审查");
        let file = &self.file;
        ensure!(file.kind != 'U', "请先在外部编辑器处理冲突");
        let args = match action {
            FileAction::Stage if !file.staged => vec!["add", "--", &file.path],
            FileAction::Unstage if file.staged => vec!["reset", "--quiet", "--", &file.path],
            FileAction::Discard if !file.staged && matches!(file.kind, 'M' | 'D') => {
                vec!["restore", "--worktree", "--", &file.path]
            }
            _ => bail!("当前文件不支持该操作"),
        };
        run(&self.root, &args)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Worktrees {
    root: PathBuf,
    relative: PathBuf,
    head: Option<String>,
    branches: BTreeMap<String, String>,
    roots: Vec<PathBuf>,
    handoff: Option<PathBuf>,
    pub current: String,
    pub paths: Vec<PathBuf>,
}

/// 只计算项目内的专用位置，查看菜单时不创建任何目录。
pub fn default_worktree_dir(project: &Path) -> PathBuf {
    project.join(".goldbot").join("worktrees")
}

pub fn worktrees(cwd: &Path) -> Result<Worktrees> {
    let cwd = cwd.canonicalize()?;
    let root = root(&cwd)?;
    let relative = cwd.strip_prefix(&root)?.to_owned();
    let entries = text(&root, &["worktree", "list", "--porcelain", "-z"])?;
    let mut roots = vec![];
    let mut paths = vec![];
    let mut current = None;
    let mut head = None;
    // 同一条工作树记录包含分支与提交。尚未首次提交时，Git 返回全零对象 ID。
    for record in entries.split("\0\0") {
        if record
            .split('\0')
            .any(|field| field == "prunable" || field.starts_with("prunable "))
        {
            continue;
        }
        let mut fields = record.split('\0');
        let Some(path) = fields.next().and_then(|s| s.strip_prefix("worktree ")) else {
            continue;
        };
        let Ok(dir) = Path::new(path).canonicalize() else {
            continue;
        };
        if dir == root {
            let oid = fields
                .find_map(|s| s.strip_prefix("HEAD "))
                .context("Git 未返回当前工作树提交")?;
            head = (!oid.bytes().all(|b| b == b'0')).then(|| oid.to_owned());
            current = Some(
                fields
                    .find_map(|s| s.strip_prefix("branch refs/heads/"))
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!("HEAD @ {}", oid.chars().take(8).collect::<String>())
                    }),
            );
        }
        if let Ok(sub) = dir.join(&relative).canonicalize()
            && sub.is_dir()
            && sub.starts_with(&dir)
        {
            paths.push(sub);
        }
        // 其他分支可能没有项目子目录，仍要防止在其仓库内嵌套创建工作树。
        roots.push(dir);
    }
    let refs = text(
        &root,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname:lstrip=2)",
            "refs/heads/",
        ],
    )?;
    let mut branches = BTreeMap::new();
    for line in refs.lines() {
        let (oid, name) = line.split_once(' ').context("Git 分支记录无效")?;
        branches.insert(name.to_owned(), oid.to_owned());
    }
    let handoff = if roots.first().is_some_and(|main| main != &root) {
        transfer::find_record_path(&root).ok().flatten()
    } else {
        None
    };
    Ok(Worktrees {
        root,
        relative,
        head,
        branches,
        roots,
        handoff,
        current: current.context("Git 未返回当前工作树")?,
        paths,
    })
}

impl Worktrees {
    pub fn branches(&self) -> impl ExactSizeIterator<Item = &str> {
        self.branches.keys().map(String::as_str)
    }

    pub fn has_commit(&self) -> bool {
        self.head.is_some()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn main_root(&self) -> &Path {
        self.roots.first().unwrap_or(&self.root)
    }

    /// 对应主工作树中的项目目录，保留用户打开的仓库子目录。
    pub fn main_project(&self) -> PathBuf {
        self.main_root().join(&self.relative)
    }

    pub fn default_dir(&self) -> PathBuf {
        default_worktree_dir(&self.main_project())
    }

    /// 首条消息发送时才创建目录。自定义目录是工作树的直接父目录。
    pub fn create_managed(&self, directory: Option<&Path>, base: Option<&str>) -> Result<PathBuf> {
        self.create_managed_with_changes(directory, base, true)
    }

    pub fn create_managed_with_changes(
        &self,
        directory: Option<&Path>,
        base: Option<&str>,
        carry: bool,
    ) -> Result<PathBuf> {
        let (fresh, commit) = self.checked_base(base)?;
        let parent = match directory {
            Some(dir) => fresh.custom_directory(dir)?,
            None => fresh.project_directory()?,
        };
        fresh.add(
            &parent,
            commit,
            carry && base.is_none_or(|name| name == self.current),
        )
    }

    fn custom_directory(&self, parent: &Path) -> Result<PathBuf> {
        ensure!(
            parent.is_absolute() && !parent.components().any(|c| c == Component::ParentDir),
            "工作树存储路径无效，请在「设置 → 通用」重新选择目录"
        );
        // 先复核已有的上级目录，避免在仓库内或已改指向的链接下创建目录。
        let existing = parent
            .ancestors()
            .find(|p| p.exists())
            .context("无法访问工作树存储位置，请在「设置 → 通用」重新选择目录")?;
        self.check_parent(&checked_directory(existing)?)?;
        fs::create_dir_all(parent)
            .context("无法创建工作树目录，请在「设置 → 通用」选择可写目录")?;
        let parent = checked_directory(parent)?;
        self.check_parent(&parent)?;
        Ok(parent)
    }

    // 只允许这一处受管目录嵌入主工作树。从工作树再次创建时仍使用同一父目录。
    fn project_directory(&self) -> Result<PathBuf> {
        let project = checked_directory(&self.main_project())?;
        ensure!(
            self.roots.first() == Some(&root(&project)?)
                && run(&project, &["ls-files", "--", ".goldbot/worktrees"])?.is_empty(),
            "项目内的工作树目录已受版本控制或项目已变化，请在设置中选择其他位置"
        );
        let parent = default_worktree_dir(&project);
        for dir in [project.join(".goldbot"), parent.clone()] {
            fs::create_dir_all(&dir).context("无法创建工作树目录，请在设置中选择可写目录")?;
            checked_directory(&dir)?;
        }
        ensure!(
            !parent.join(".git").try_exists()? && root(&project.join(".goldbot"))? == self.roots[0],
            "工作树存储目录属于其他仓库，请在设置中选择其他位置"
        );
        // 规则只在专用目录内生效，不修改项目已有的忽略文件，也不覆盖用户文件。
        if fs::read_dir(&parent)?.next().is_none() {
            fs::File::create_new(parent.join(".gitignore"))
                .and_then(|mut file| file.write_all(b"/.gitignore\n/*-????????/\n"))
                .context("无法在工作树目录内创建本地忽略规则")?;
        }
        Ok(parent)
    }

    /// 停止发送后可能隔很久才重试。目录已被替换或另作他用时，不能静默打开。
    pub fn verify_managed(&self, path: &Path, base: Option<&str>) -> Result<()> {
        let tree = worktrees(path).context("已创建的工作树不可用，请重新选择工作树")?;
        let commit = match base {
            Some(branch) => self.branches.get(branch),
            None => self.head.as_ref(),
        };
        ensure!(
            tree.root != self.root
                && tree.roots.contains(&self.root)
                && tree.root.join(&self.relative) == path
                && tree.is_detached()
                && tree.can_handoff()
                && tree.head.is_some()
                && tree.head.as_ref() == commit,
            "已创建的工作树发生变化，请重新选择工作树"
        );
        Ok(())
    }

    pub fn create(&self, parent: &Path) -> Result<PathBuf> {
        let (fresh, commit) = self.checked_base(None)?;
        let parent = parent.canonicalize().context("请选择已存在的父目录")?;
        fresh.check_parent(&parent)?;
        fresh.add(&parent, commit, true)
    }

    /// 供目录选择器预检已规范化的路径，创建时还要用最新的工作树列表复核。
    pub fn check_parent(&self, parent: &Path) -> Result<()> {
        ensure!(
            !self.roots.iter().any(|p| parent.starts_with(p)),
            "工作树存放目录必须位于已有工作树之外"
        );
        Ok(())
    }

    fn checked_base(&self, base: Option<&str>) -> Result<(Self, &str)> {
        let commit = match base {
            Some(name) => self.branches.get(name).context("请选择已有的本地分支")?,
            None => self.head.as_ref().context("请先为仓库创建首次提交")?,
        };
        let fresh = worktrees(&self.root.join(&self.relative))?;
        ensure!(
            fresh.root == self.root && fresh.relative == self.relative,
            "项目路径已变化，请重新打开项目"
        );
        ensure!(
            match base {
                Some(name) => fresh.branches.get(name) == Some(commit),
                None => fresh.current == self.current && fresh.head == self.head,
            },
            "分支或提交已变化，请重新选择工作树分支"
        );
        if !self.relative.as_os_str().is_empty() {
            let relative = self
                .relative
                .to_str()
                .context("无法解析项目路径")?
                .replace('\\', "/");
            let object = format!("{commit}:{relative}");
            ensure!(
                text(&self.root, &["cat-file", "-t", &object])
                    .context("所选提交中不存在该项目子目录")?
                    .trim()
                    == "tree",
                "所选提交中不存在该项目子目录"
            );
        }
        Ok((fresh, commit))
    }

    /// 先在独立目录检出原提交，复制改动只写入新的工作树。
    fn add(&self, parent: &Path, commit: &str, carry: bool) -> Result<PathBuf> {
        ensure!(parent.is_dir(), "工作树存放路径必须是目录");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let name = self
            .roots
            .first()
            .unwrap_or(&self.root)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project");
        let leaf = format!("{name}-{}", &id[..8]);
        let dest = parent.join(&leaf);
        ensure!(!dest.try_exists()?, "工作树目录已存在");
        if parent == self.default_dir() {
            // check-ignore 不支持 Git 的 literal pathspec；此处只传应用生成的单个目录名。
            run(
                parent,
                &[
                    "--no-literal-pathspecs",
                    "check-ignore",
                    "-q",
                    "--",
                    &format!("./{leaf}/"),
                ],
            )
            .context("项目内目录已有其他内容或规则，无法忽略新工作树，请在设置中选择其他位置")?;
        }
        let target = crate::paths::display_path(&dest);
        let target = target.to_str().context("无法解析工作树目录")?;
        let snapshot = transfer::Snapshot::capture(self, commit, carry)?;
        run(
            &self.root,
            &["worktree", "add", "--detach", "--", target, commit],
        )
        .map_err(|err| anyhow::anyhow!("无法创建工作树，{err}"))?;
        match snapshot.initialize(self, &dest) {
            Ok(project) => Ok(project),
            Err(error) => {
                // 仅尝试注销干净的检出，绝不强制清除可能已经被外部编辑的目录。
                let _ = transfer::cleanup_records(&dest);
                if run(&self.root, &["worktree", "remove", "--", target]).is_err() {
                    bail!("初始化失败，已保留工作树 {target}，请检查后再重试。{error}");
                }
                Err(error)
            }
        }
    }
}

fn checked_directory(path: &Path) -> Result<PathBuf> {
    let real = path.canonicalize().context("无法访问工作树存储目录")?;
    ensure!(
        real.is_dir() && crate::paths::display_path(&real) == crate::paths::display_path(path),
        "工作树存储目录指向已改变，请在「设置 → 通用」重新选择目录"
    );
    Ok(real)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct Repo(pub(super) PathBuf);
    impl Repo {
        pub(super) fn new() -> Self {
            let root = std::env::temp_dir().join(format!("goldbot-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&root).unwrap();
            let repo = Self(root);
            for args in [
                &["init", "--quiet"][..],
                &["config", "user.name", "GoldBot Test"],
                &["config", "user.email", "test@example.invalid"],
                &["config", "commit.gpgsign", "false"],
                &["config", "core.autocrlf", "false"],
            ] {
                run(&repo.0, args).unwrap();
            }
            repo
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn review_scope_drift_staging_and_discard() {
        let repo = Repo::new();
        let root = &repo.0;
        let path = root.join("a [1].txt");
        fs::write(&path, "first\n").unwrap();
        let s = status(root).unwrap();
        let new = s.preview(&s.changes[0]).unwrap();
        assert!(new.diff.contains("+first"));
        assert!(new.apply(FileAction::Discard).is_err());
        new.apply(FileAction::Stage).unwrap();
        let s = status(root).unwrap();
        assert!(s.can_commit());
        s.commit("initial").unwrap();
        fs::write(&path, "second\n").unwrap();
        let s = status(root).unwrap();
        let old = s.preview(&s.changes[0]).unwrap();
        fs::write(&path, "third\n").unwrap();
        assert!(old.apply(FileAction::Discard).is_err());
        let s = status(root).unwrap();
        s.preview(&s.changes[0])
            .unwrap()
            .apply(FileAction::Stage)
            .unwrap();
        let selected = status(root).unwrap();
        fs::write(&path, "fourth\n").unwrap();
        let s = status(root).unwrap();
        assert_eq!(s.changes.len(), 2);
        let unstaged = s.changes.iter().find(|f| !f.staged).unwrap();
        s.preview(unstaged)
            .unwrap()
            .apply(FileAction::Discard)
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "third\n");
        let s = status(root).unwrap();
        s.preview(&s.changes[0])
            .unwrap()
            .apply(FileAction::Unstage)
            .unwrap();
        assert!(selected.commit("stale").is_err());
        assert!(!status(root).unwrap().can_commit());
    }
    #[test]
    fn worktree_copies_uncommitted_edits_without_changing_the_original_checkout() {
        let repo = Repo::new();
        let path = repo.0.join("note");
        fs::write(&path, "committed").unwrap();
        run(&repo.0, &["add", "note"]).unwrap();
        run(&repo.0, &["commit", "-m", "initial"]).unwrap();
        fs::write(&path, "local").unwrap();
        let trees = worktrees(&repo.0).unwrap();
        assert!(trees.create(&repo.0).is_err());
        let parent = repo.0.with_extension("trees");
        fs::create_dir_all(&parent).unwrap();
        let checkout = trees.create(&parent).unwrap();
        assert_eq!(fs::read_to_string(checkout.join("note")).unwrap(), "local");
        fs::write(checkout.join("note"), "independent").unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "local");
        assert_eq!(worktrees(&checkout).unwrap().paths.len(), 2);
        assert!(worktrees(&checkout).unwrap().is_detached());
        assert_eq!(worktrees(&checkout).unwrap().branches, trees.branches);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn managed_worktree_stays_in_project_and_never_falls_back_to_parent_git() {
        let repo = Repo::new();
        let main = repo.0.canonicalize().unwrap();
        let project = main.join("子项目");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("note"), "initial").unwrap();
        run(&main, &["add", "."]).unwrap();
        run(&main, &["commit", "-m", "first"]).unwrap();
        let source = worktrees(&project).unwrap();
        let store = project.join(".goldbot").join("worktrees");
        assert_eq!(source.default_dir(), store);
        assert!(!store.exists());
        let path = source.create_managed(None, None).unwrap();
        let child = worktrees(&path).unwrap();
        assert_eq!(child.main_project(), project);
        assert_eq!(child.root().parent(), Some(store.as_path()));
        let second = child.create_managed(None, None).unwrap();
        assert_eq!(
            worktrees(&second).unwrap().root().parent(),
            Some(store.as_path())
        );
        assert!(status(&main).unwrap().changes.is_empty());
        let target = crate::paths::display_path(child.root());
        run(
            &main,
            &["worktree", "remove", "--", target.to_str().unwrap()],
        )
        .unwrap();
        fs::create_dir_all(&path).unwrap();
        assert!(worktrees(&path).is_err());
        assert!(status(&path).is_err());
        assert!(status(&main).unwrap().changes.is_empty());
    }

    #[test]
    fn managed_worktree_rejects_unsafe_parents_before_creating_directories() {
        let repo = Repo::new();
        run(&repo.0, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        let trees = worktrees(&repo.0).unwrap();
        let inside = trees.root.join("nested").join("trees");
        for parent in [Path::new("relative"), inside.as_path(), &trees.root] {
            assert!(trees.create_managed(Some(parent), None).is_err());
        }
        assert!(!trees.root.join("nested").exists());
        assert_eq!(worktrees(&repo.0).unwrap().paths.len(), 1);
    }

    #[test]
    fn managed_worktree_uses_selected_local_branch_and_project_subdirectory() {
        let repo = Repo::new();
        let root = &repo.0;
        let sub = root.join("子目录");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("note"), "selected").unwrap();
        run(root, &["add", "."]).unwrap();
        run(root, &["commit", "-m", "first"]).unwrap();
        let branch = "topic/分支";
        run(root, &["branch", branch]).unwrap();
        fs::write(sub.join("note"), "current").unwrap();
        run(root, &["commit", "-am", "second"]).unwrap();
        run(
            root,
            &["update-ref", &format!("refs/tags/{branch}"), "HEAD"],
        )
        .unwrap();
        run(root, &["update-ref", "refs/remotes/origin/other", "HEAD"]).unwrap();

        let data = tempfile::tempdir().unwrap();
        let trees = worktrees(&sub).unwrap();
        assert!(trees.has_commit());
        assert_eq!(trees.branches().len(), 2);
        assert!(trees.branches().any(|name| name == branch));
        assert!(trees.branches().any(|name| name == trees.current));
        let parent = data.path().canonicalize().unwrap().join("自定义 目录");
        assert_eq!(
            trees.default_dir(),
            default_worktree_dir(&sub.canonicalize().unwrap())
        );
        let checkout = trees.create_managed(Some(&parent), Some(branch)).unwrap();
        trees.verify_managed(&checkout, Some(branch)).unwrap();
        assert!(trees.verify_managed(&checkout, None).is_err());
        assert!(trees.verify_managed(&sub, None).is_err());
        let dest = checkout.parent().unwrap();
        assert_eq!(checkout, dest.join("子目录"));
        assert_eq!(dest.parent().unwrap(), parent);
        assert_eq!(
            worktrees(&checkout).unwrap().default_dir(),
            trees.default_dir()
        );
        assert_eq!(
            fs::read_to_string(checkout.join("note")).unwrap(),
            "selected"
        );
        assert_eq!(fs::read_to_string(sub.join("note")).unwrap(), "current");
        assert!(worktrees(&checkout).unwrap().is_detached());
        assert_eq!(worktrees(&sub).unwrap().current, trees.current);
        assert!(
            trees
                .create_managed(Some(&dest.join("worktrees")), Some(branch))
                .is_err()
        );
        assert!(!dest.join("worktrees").exists());
    }

    #[test]
    fn managed_worktree_checks_base_and_subdirectory_before_creating_anything() {
        let repo = Repo::new();
        let root = &repo.0;
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let initial = worktrees(root).unwrap();
        assert!(!initial.has_commit());
        assert!(initial.create_managed(Some(&data), None).is_err());
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        run(root, &["branch", "empty"]).unwrap();
        let sub = root.join("part");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("note"), "new").unwrap();
        run(root, &["add", "."]).unwrap();
        run(root, &["commit", "-m", "part"]).unwrap();
        let nested = worktrees(&sub).unwrap();
        assert!(nested.create_managed(Some(&data), Some("empty")).is_err());
        assert!(nested.create_managed(Some(&data), Some("HEAD~1")).is_err());
        let trees = worktrees(root).unwrap();
        run(root, &["branch", "-f", "empty", "HEAD"]).unwrap();
        assert!(trees.create_managed(Some(&data), Some("empty")).is_err());
        run(root, &["checkout", "-qb", "same-commit"]).unwrap();
        assert!(trees.create_managed(Some(&data), None).is_err());
        assert!(!data.exists());
        assert_eq!(worktrees(root).unwrap().paths.len(), 1);
    }

    #[test]
    fn managed_worktree_supports_detached_head_and_another_branch_on_unborn_head() {
        let repo = Repo::new();
        let root = &repo.0;
        let data = tempfile::tempdir().unwrap();
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        let branch = worktrees(root).unwrap().current;
        run(root, &["checkout", "--detach", "HEAD"]).unwrap();
        let detached = worktrees(root).unwrap();
        assert!(detached.current.starts_with("HEAD @ "));
        let dir = data.path().canonicalize().unwrap();
        let first = detached.create_managed(Some(&dir), None).unwrap();
        assert_eq!(worktrees(&first).unwrap().head, detached.head);
        run(root, &["checkout", "--orphan", "blank"]).unwrap();
        let blank = worktrees(root).unwrap();
        assert!(!blank.has_commit());
        assert_eq!(blank.current, "blank");
        let second = blank.create_managed(Some(&dir), Some(&branch)).unwrap();
        assert_ne!(first, second);
        assert_eq!(worktrees(&second).unwrap().head, detached.head);
    }

    #[test]
    fn review_stops_when_the_branch_changes_even_with_identical_contents() {
        let repo = Repo::new();
        let root = &repo.0;
        run(root, &["commit", "--allow-empty", "-m", "initial"]).unwrap();
        let nested = root.join("part");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("测试 文件"), "one\n").unwrap();
        fs::write(root.join("outside"), "not shown\n").unwrap();
        let before = status(&nested).unwrap();
        assert_eq!(before.changes.len(), 1);
        assert_eq!(before.changes[0].path, "part/测试 文件");
        let preview = before.preview(&before.changes[0]).unwrap();
        run(root, &["checkout", "-qb", "another"]).unwrap();
        assert!(preview.apply(FileAction::Stage).is_err());
        let fresh = status(&nested).unwrap();
        fresh
            .preview(&fresh.changes[0])
            .unwrap()
            .apply(FileAction::Stage)
            .unwrap();
        assert!(!status(&nested).unwrap().can_commit());
        assert!(status(root).unwrap().can_commit());
    }

    #[test]
    fn paths_and_conflict_rows() {
        let header = "# branch.oid (initial)\0# branch.head main\0# extra ignored\0";
        let records =
            "u UU N... 1 2 3 4 a b c conflict.txt\x001 MM N... 1 2 3 a b space a\0? new.txt\0";
        let (branch, head, parsed) = parse_status(&format!("{header}{records}")).unwrap();
        assert_eq!(branch, "main");
        assert!(head.is_none());
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].kind, 'U');
        assert_eq!(parsed[1].path, "space a");
        for invalid in [
            "? ../private",
            "? .git/config",
            "1 MM missing",
            "u AA missing",
        ] {
            assert!(parse_status(&format!("{header}{invalid}\0")).is_err());
        }
        let (branch, head, _) =
            parse_status("# branch.oid b8aabc1301\0# branch.head (detached)\0").unwrap();
        assert_eq!(branch, "HEAD @ b8aabc13");
        assert_eq!(head.as_deref(), Some("b8aabc1301"));
    }
}
