//! 工作树的起点由原提交和当时携带的文件版本组成。只在工作树私有的 Git 目录中
//! 记下指纹，不往主项目写临时提交、分支、stash 或用户文件的副本。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempPath};

use super::{
    Worktrees, checked_directory, root, run, staged_state, status, text, valid_relative, worktrees,
};
use crate::{paths::display_path, tools::atomic_file};

#[cfg(test)]
mod tests;

const RECORD_FILE: &str = "goldbot-worktree.json";
const LEGACY_RECORD_FILE: &str = "goldesk-worktree.json";

fn private_dir(checkout: &Path) -> Result<PathBuf> {
    let paths = text(
        checkout,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
        ],
    )?;
    let mut lines = paths.lines();
    let common = Path::new(lines.next().context("无法定位 Git 仓库")?).canonicalize()?;
    let private = Path::new(lines.next().context("无法定位工作树")?).canonicalize()?;
    ensure!(
        lines.next().is_none() && private.parent() == Some(common.join("worktrees").as_path()),
        "工作树的 Git 管理目录无效"
    );
    Ok(private)
}

/// 写入始终使用中立文件名 `goldbot-worktree.json`。
pub(super) fn record_path(checkout: &Path) -> Result<PathBuf> {
    Ok(private_dir(checkout)?.join(RECORD_FILE))
}

/// 读取优先查找中立名 `goldbot-worktree.json`，不存在时回退兼容旧名 `goldesk-worktree.json`。
pub(super) fn find_record_path(checkout: &Path) -> Result<Option<PathBuf>> {
    let private = private_dir(checkout)?;
    let current = private.join(RECORD_FILE);
    if current.is_file() {
        return Ok(Some(current));
    }
    let legacy = private.join(LEGACY_RECORD_FILE);
    if legacy.is_file() {
        return Ok(Some(legacy));
    }
    Ok(None)
}

fn cleanup_records_in(dir: &Path) -> Result<()> {
    for name in [RECORD_FILE, LEGACY_RECORD_FILE] {
        match fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).with_context(|| format!("无法清理工作树记录 {name}")),
        }
    }
    Ok(())
}

/// 清理新旧两种工作树传输元数据文件，任一存在均妥善删除。
pub(super) fn cleanup_records(checkout: &Path) -> Result<()> {
    cleanup_records_in(&private_dir(checkout)?)
}

fn save_updated_record(record: &Path, saved: &str, updated: &str) -> Result<()> {
    if record.file_name().and_then(|n| n.to_str()) == Some(RECORD_FILE) {
        return atomic_file::replace_private(record, Some(saved), updated);
    }
    // 兼容存量旧名记录：复核旧文件未变且非链接后，原子写入新中立名并清理旧文件。
    let metadata = fs::symlink_metadata(record).context("无法确认旧工作树记录")?;
    ensure!(
        metadata.is_file() && !metadata.permissions().readonly(),
        "旧工作树记录不可替换"
    );
    let current = fs::read(record).context("无法复核旧工作树记录")?;
    ensure!(current == saved.as_bytes(), "工作树记录已变化，请重新确认");
    let target = record.with_file_name(RECORD_FILE);
    atomic_file::create_private(&target, updated)?;
    let _ = fs::remove_file(record);
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Version {
    digest: [u8; 32],
    executable: bool,
}

type Files = BTreeMap<String, Option<Version>>;

// 路径可能来自 Git 输出或本地保存的记录。两端都不允许穿过链接、其他仓库或管理目录。
pub(super) fn file_path(project: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        valid_relative(name)
            && !name.ends_with('/')
            && !name.contains('\\')
            && !name.contains('\0')
            && !name.contains(':'),
        "不支持的工作树文件路径"
    );
    let mut path = project.to_owned();
    for part in Path::new(name).components() {
        path.push(part);
        ensure!(
            !path.ends_with(".goldbot/worktrees"),
            "不可传输工作树管理目录"
        );
        let info = match fs::symlink_metadata(&path) {
            Ok(info) => info,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).context("无法检查工作树文件"),
        };
        ensure!(
            !info.is_symlink() && path.canonicalize()? == path,
            "请单独处理链接或重定向目录中的文件 {name}"
        );
        ensure!(
            !info.is_dir() || !path.join(".git").try_exists()?,
            "请在子仓库内处理 {name}"
        );
    }
    Ok(path)
}

pub(super) fn version(path: &Path) -> Result<Option<Version>> {
    let info = match fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(info.is_file(), "仅支持传输普通文件");
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 32768];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        hash.update(&buffer[..len]);
    }
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        info.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    Ok(Some(Version {
        digest: hash.finalize().into(),
        executable,
    }))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Snapshot {
    base: String,
    relative: PathBuf,
    files: Files,
    #[serde(skip)]
    staged: Vec<u8>,
}

impl Snapshot {
    pub(super) fn capture(source: &Worktrees, commit: &str, carry: bool) -> Result<Self> {
        let mut snapshot = Self {
            base: commit.to_owned(),
            relative: source.relative.clone(),
            files: Files::new(),
            staged: vec![],
        };
        if !carry {
            return Ok(snapshot);
        }
        let cwd = source.root.join(&source.relative);
        let state = status(&cwd)?;
        ensure!(
            state.root == source.root
                && state.head.as_deref() == Some(commit)
                && state.branch == source.current,
            "分支或提交已变化，请重新选择工作树分支"
        );
        for change in state.changes {
            ensure!(change.kind != 'U', "请先解决合并冲突再携带更改");
            let name = Path::new(&change.path)
                .strip_prefix(&source.relative)?
                .to_str()
                .context("文件名不是有效的 UTF-8")?;
            if !snapshot.files.contains_key(name) {
                let path = file_path(&cwd, name)?;
                snapshot.files.insert(name.into(), version(&path)?);
            }
            if change.staged && snapshot.staged.is_empty() {
                snapshot.staged = state.index.clone();
            }
        }
        Ok(snapshot)
    }

    pub(super) fn initialize(&self, source: &Worktrees, dest: &Path) -> Result<PathBuf> {
        let project = checked_directory(&dest.join(&self.relative))?;
        ensure!(
            project.starts_with(dest) && root(&project)? == dest,
            "新工作树路径已改变"
        );
        let record = record_path(dest)?;
        let from = source.root.join(&self.relative);
        // 同一个文件可能先暂存再编辑。独立复制暂存区和工作区，保留两个版本。
        let patch = if !self.staged.is_empty() {
            let patch = NamedTempFile::new_in(record.parent().unwrap())?;
            let file = display_path(patch.path());
            let file = file.to_str().context("无法解析暂存区临时路径")?;
            run(
                &from,
                &[
                    "diff",
                    "--cached",
                    "--binary",
                    "--full-index",
                    "--no-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-relative",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &format!("--output={file}"),
                    &self.base,
                    "--",
                    ".",
                ],
            )?;
            ensure!(
                staged_state(&source.root)? == self.staged,
                "暂存区已变化，请重新创建工作树"
            );
            Some(patch)
        } else {
            None
        };
        let mut edits = Vec::new();
        for (name, after) in &self.files {
            let before = version(&file_path(&project, name)?)?;
            if &before != after {
                edits.push(Edit::prepare(&from, &project, name, &before, after)?);
            }
        }
        let data = serde_json::to_string(self)?;
        apply_edits(edits, || {
            atomic_file::create_private(&record, &data)?;
            if let Some(patch) = patch {
                let path = display_path(patch.path());
                let file = path.to_str().context("无法解析暂存区临时路径")?;
                if let Err(err) = run(
                    dest,
                    &["apply", "--cached", "--whitespace=nowarn", "--", file],
                ) {
                    let _ = cleanup_records_in(record.parent().unwrap());
                    return Err(err).context("无法复制原项目的暂存区");
                }
            }
            Ok(())
        })?;
        Ok(project)
    }
}

// 先把每个文件及回滚副本写在目标所在的卷上，全部准备好才替换。不会直接截断原文件。
struct Edit {
    target: PathBuf,
    before: Option<Version>,
    after: Option<Version>,
    replacement: Option<TempPath>,
    backup: Option<TempPath>,
}

fn staged_copy(path: &Path, dir: &Path, expected: &Option<Version>) -> Result<Option<TempPath>> {
    if expected.is_none() {
        ensure!(!path.try_exists()?, "原文件已变化，请重试");
        return Ok(None);
    }
    let mut input = File::open(path)?;
    let mut staged = NamedTempFile::new_in(dir)?;
    io::copy(&mut input, staged.as_file_mut())?;
    staged
        .as_file()
        .set_permissions(input.metadata()?.permissions())?;
    staged.as_file().sync_all()?;
    ensure!(
        &version(staged.path())? == expected,
        "文件在复制时发生变化，请刷新重试"
    );
    // 不为每个文件长期占用两个句柄，大项目可能有数千个改动。
    Ok(Some(staged.into_temp_path()))
}

fn replace(path: &Path, before: &Option<Version>, file: &mut Option<TempPath>) -> Result<()> {
    ensure!(
        &version(path)? == before,
        "目标文件在确认后发生变化，操作已停止"
    );
    if let Some(staged) = file.take() {
        let result = if before.is_some() {
            staged.persist(path)
        } else {
            staged.persist_noclobber(path)
        };
        if let Err(error) = result {
            *file = Some(error.path);
            return Err(error.error).context("无法替换文件，请检查权限或占用情况");
        }
    } else {
        fs::remove_file(path).context("无法移除文件，请检查权限或占用情况")?;
    }
    Ok(())
}

impl Edit {
    fn prepare(
        from: &Path,
        to: &Path,
        name: &str,
        before: &Option<Version>,
        after: &Option<Version>,
    ) -> Result<Self> {
        let source = file_path(from, name)?;
        let target = file_path(to, name)?;
        let parent = target.parent().context("无效的目标文件")?;
        fs::create_dir_all(parent)?;
        checked_directory(parent)?;
        let replacement = staged_copy(&source, parent, after)?;
        let backup = staged_copy(&target, parent, before)?;
        Ok(Self {
            target,
            before: before.clone(),
            after: after.clone(),
            replacement,
            backup,
        })
    }
}

fn apply_edits(mut edits: Vec<Edit>, finish: impl FnOnce() -> Result<()>) -> Result<()> {
    let mut done = 0;
    let result = (|| {
        for item in &mut edits {
            checked_directory(item.target.parent().unwrap())?;
            replace(&item.target, &item.before, &mut item.replacement)?;
            done += 1;
        }
        finish()
    })();
    if let Err(error) = result {
        let mut failed = vec![];
        for item in edits[..done].iter_mut().rev() {
            if checked_directory(item.target.parent().unwrap()).is_err()
                || replace(&item.target, &item.after, &mut item.backup).is_err()
            {
                let target = display_path(&item.target);
                failed.push(match item.backup.take().and_then(|file| file.keep().ok()) {
                    Some(path) => format!(
                        "{}（原文件备份 {}）",
                        target.display(),
                        display_path(&path).display()
                    ),
                    None => target.display().to_string(),
                });
            }
        }
        ensure!(
            failed.is_empty(),
            "无法完整还原，请检查 {}",
            failed.join("、")
        );
        return Err(error);
    }
    Ok(())
}

// 从最初的提交比较到工作目录，包含工作树后来提交的文件。新增文件在起点必须不存在，
// 即使主项目恰好忽略了同名文件，也不能直接覆盖。
fn changes(project: &Path, base: &str) -> Result<BTreeMap<String, bool>> {
    ensure!(
        run(project, &["ls-files", "--unmerged", "-z", "--", "."])?.is_empty(),
        "请先解决合并冲突再带回更改"
    );
    let tracked = text(
        project,
        &[
            "diff",
            "--name-status",
            "-z",
            "--relative",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            base,
            "--",
            ".",
        ],
    )?;
    let mut paths = BTreeMap::new();
    let mut fields = tracked.split_terminator('\0');
    while let Some(kind) = fields.next() {
        let name = fields.next().context("Git 变更记录无效")?;
        ensure!(matches!(kind, "A" | "D" | "M"), "请单独处理特殊文件 {name}");
        paths.insert(name.to_owned(), kind == "A");
    }
    let untracked = text(
        project,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ],
    )?;
    for name in untracked.split_terminator('\0') {
        paths.entry(name.into()).or_insert(true);
    }
    Ok(paths)
}

// Git diff 会跳过 assume-unchanged 等路径。仅验证准备传输的现有文件，避免大仓库全量列举。
fn verify_visible(project: &Path, files: &Files) -> Result<()> {
    let names: Vec<_> = files
        .iter()
        .filter(|(_, version)| version.is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    let mut rest = names.as_slice();
    while !rest.is_empty() {
        let mut args = vec![
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-v",
            "-z",
            "--",
        ];
        let mut length = 0;
        let count = rest
            .iter()
            .take_while(|name| {
                length += name.len() + 3;
                length < 24000
            })
            .count()
            .max(1);
        let (batch, tail) = rest.split_at(count);
        args.extend_from_slice(batch);
        let output = text(project, &args)?;
        let visible: BTreeSet<_> = output
            .split_terminator('\0')
            .filter_map(|line| line.strip_prefix("H ").or_else(|| line.strip_prefix("? ")))
            .collect();
        for &name in batch {
            ensure!(
                visible.contains(name),
                "{name} 被忽略或未正常检出，未写入任何文件。"
            );
        }
        rest = tail;
    }
    Ok(())
}

/// 预览持有双端版本，确认时任何待传输文件、分支或暂存区变动都要求重新预览。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Handoff {
    source: PathBuf,
    destination: PathBuf,
    record: PathBuf,
    saved: String,
    source_branch: String,
    source_head: Option<String>,
    target_branch: String,
    target_head: Option<String>,
    source_index: Vec<u8>,
    target_index: Vec<u8>,
    paths: Vec<String>,
    before: Files,
    after: Files,
}

impl Worktrees {
    pub fn can_handoff(&self) -> bool {
        self.handoff.is_some() && self.paths.contains(&self.main_project())
    }

    pub fn prepare_handoff(&self) -> Result<Handoff> {
        let source = self.root.join(&self.relative);
        let destination = self.main_project();
        let current = worktrees(&source)?;
        ensure!(
            current.can_handoff()
                && current.handoff == self.handoff
                && current.main_project() == destination
                && current.root == self.root
                && current.head == self.head
                && current.current == self.current,
            "工作树或分支已变化，请刷新摘要后重试"
        );
        let record = current.handoff.context("此工作树没有可用的起始记录")?;
        ensure!(
            record.canonicalize()? == record && !record.is_symlink(),
            "工作树记录路径已改变"
        );
        let saved = fs::read_to_string(&record)?;
        let start: Snapshot = serde_json::from_str(&saved)?;
        ensure!(
            start.relative == self.relative
                && matches!(start.base.len(), 40 | 64)
                && start.base.bytes().all(|ch| ch.is_ascii_hexdigit()),
            "工作树起点与当前项目不匹配"
        );
        run(
            &source,
            &["merge-base", "--is-ancestor", &start.base, "HEAD"],
        )
        .context("当前工作树已切换到其他提交历史，请先检查分支")?;
        let main = worktrees(&destination)?;
        ensure!(
            main.root == self.main_root()
                && main.relative == self.relative
                && main.root != self.root,
            "主项目路径已改变，请刷新后重试"
        );
        let local = changes(&destination, &start.base)?;
        let incoming = changes(&source, &start.base)?;
        let mut before = Files::new();
        let mut after = Files::new();
        let names: BTreeSet<_> = incoming.keys().chain(start.files.keys()).collect();
        for name in names {
            let new = version(&file_path(&source, name)?)?;
            let previous = start.files.get(name);
            if previous == Some(&new) {
                continue;
            }
            let old = version(&file_path(&destination, name)?)?;
            if new == old {
                continue;
            }
            let safe = match previous {
                Some(previous) => previous == &old,
                None => {
                    !local.contains_key(name)
                        && incoming
                            .get(name)
                            .is_some_and(|added| *added == old.is_none())
                }
            };
            ensure!(
                safe,
                "主项目中的 {name} 也有更改，未写入任何文件。请先手动合并该文件。"
            );
            before.insert(name.clone(), old);
            after.insert(name.clone(), new);
        }
        ensure!(!before.is_empty(), "没有需要带回主项目的更改");
        verify_visible(&source, &after)?;
        verify_visible(&destination, &before)?;
        Ok(Handoff {
            source,
            destination,
            record,
            saved,
            source_branch: current.current,
            source_head: current.head,
            target_branch: main.current,
            target_head: main.head,
            source_index: staged_state(&self.root)?,
            target_index: staged_state(&main.root)?,
            paths: before.keys().cloned().collect(),
            before,
            after,
        })
    }
}

impl Handoff {
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    pub fn destination(&self) -> &Path {
        &self.destination
    }

    pub fn is_deletion(&self, path: &str) -> bool {
        matches!(self.after.get(path), Some(None))
    }

    pub fn is_addition(&self, path: &str) -> bool {
        matches!(self.before.get(path), Some(None))
    }

    pub fn apply(&self) -> Result<()> {
        let fresh = worktrees(&self.source)?.prepare_handoff()?;
        ensure!(&fresh == self, "文件、分支或暂存区已变化，请重新确认");
        let mut edits = Vec::new();
        for name in &self.paths {
            edits.push(Edit::prepare(
                &self.source,
                &self.destination,
                name,
                &self.before[name],
                &self.after[name],
            )?);
        }
        let mut snapshot: Snapshot = serde_json::from_str(&self.saved)?;
        snapshot.files.extend(self.after.clone());
        let updated = serde_json::to_string(&snapshot)?;
        apply_edits(edits, || {
            save_updated_record(&self.record, &self.saved, &updated)
        })
    }
}
