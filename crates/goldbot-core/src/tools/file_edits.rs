//! 各代理独立记录自己读取或写入的文件版本，共享单轮撤销记录。

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::{atomic_file, edit_diff};
use crate::types::TextEdit;

/// 由宿主明确选择读取来源。拒绝、取消或断开均为错误，不能转为本机读取。
pub enum BufferRead {
    Text(String),
    Editable(String),
    Missing,
    Unsupported,
}

type ReadFuture = Pin<Box<dyn Future<Output = Result<BufferRead>> + Send>>;
type WriteFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
type WriteFile = Arc<dyn Fn(PathBuf, String, Option<uuid::Uuid>) -> WriteFuture + Send + Sync>;

/// 读写能力独立协商，只在一次执行中持有宿主的请求通道。
#[derive(Default, Clone)]
pub struct FileHost {
    reader: Option<TextFileReader>,
    writer: Option<WriteFile>,
}

impl FileHost {
    pub fn new(reader: Option<TextFileReader>) -> Self {
        Self {
            reader,
            writer: None,
        }
    }

    pub fn with_writer<F>(
        mut self,
        write: impl Fn(PathBuf, String, Option<uuid::Uuid>) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        self.writer = Some(Arc::new(move |path, text, worker| {
            Box::pin(write(path, text, worker))
        }));
        self
    }
}

#[derive(Clone)]
pub struct TextFileReader {
    read: Arc<dyn Fn(PathBuf, Option<uuid::Uuid>) -> ReadFuture + Send + Sync>,
    worker: Option<uuid::Uuid>,
}

impl TextFileReader {
    pub fn new<F>(read: impl Fn(PathBuf, Option<uuid::Uuid>) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = Result<BufferRead>> + Send + 'static,
    {
        Self {
            read: Arc::new(move |path, id| Box::pin(read(path, id))),
            worker: None,
        }
    }

    pub(crate) fn read(&self, path: &Path) -> ReadFuture {
        (self.read)(path.to_owned(), self.worker)
    }
}

impl std::fmt::Debug for TextFileReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TextFileReader(..)")
    }
}

pub enum Edit<'a> {
    Write(&'a str),
    Update(&'a [TextEdit]),
}

impl Edit<'_> {
    fn render(&self, label: &str, before: Option<&str>) -> Result<Arc<str>> {
        Ok(match self {
            Self::Write(text) => (*text).into(),
            Self::Update(edits) => {
                let raw = before.context("文件不存在，无法更新")?;
                edit_diff::apply_text_edits(raw, edits, label)?.into()
            }
        })
    }
}

#[derive(Clone)]
pub struct Change {
    pub(crate) before: Option<Arc<str>>,
    pub(crate) after: Arc<str>,
}

type Changes = BTreeMap<PathBuf, Change>;

#[derive(Clone, Debug)]
pub(crate) struct FileVersion {
    raw: Arc<str>,
    origin: Origin,
}

#[derive(Clone, Debug)]
enum Origin {
    Disk,
    Buffer,
    // 可编辑的缓冲区可能包含未保存的修改，批准前后还要单独比对磁盘版本。
    Editable { disk: Option<Arc<str>> },
}

#[derive(Default, Clone)]
pub struct FileEdits {
    versions: HashMap<PathBuf, FileVersion>,
    history: Arc<Mutex<Changes>>,
    host: FileHost,
    verified: Option<PathBuf>,
    // 为未提前 read 的 update 保存审批预览时读到的基线，审批与写入按同一版本核对。
    pending_update: Option<(PathBuf, FileVersion)>,
    worker: Option<uuid::Uuid>,
    // 共享写入结果供主代理验证，各代理的读取版本和单次审批仍独立。
    editor_writes: Arc<Mutex<HashMap<PathBuf, EditorWrite>>>,
}

enum EditorWrite {
    Unknown,
    Written(Arc<str>),
    Changed,
}

/// 后台读取时保留与回执完全一致的版本，等宿主按调用顺序接收后才更新版本记录。
#[derive(Debug)]
pub(crate) enum FileRead {
    Loaded {
        path: PathBuf,
        version: FileVersion,
        text: String,
    },
    Missing {
        path: PathBuf,
        error: std::io::Error,
    },
    EmptyRange,
}

impl FileRead {
    pub(crate) fn load(path: &Path, offset: Option<usize>, limit: Option<usize>) -> Result<Self> {
        Self::from_source(path, offset, limit, BufferRead::Unsupported)
    }

    pub(crate) fn from_source(
        path: &Path,
        offset: Option<usize>,
        limit: Option<usize>,
        source: BufferRead,
    ) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let mut origin = Origin::Disk;
        let content = match source {
            BufferRead::Text(text) => {
                origin = Origin::Buffer;
                Ok(text)
            }
            BufferRead::Editable(text) => {
                // 快照仅用于冲突检查。不可写的磁盘文件仍可通过编辑器读取。
                origin = match disk_version(&path) {
                    Ok(disk) => Origin::Editable { disk },
                    Err(_) => Origin::Buffer,
                };
                Ok(text)
            }
            BufferRead::Missing => Err(std::io::Error::from(ErrorKind::NotFound)),
            BufferRead::Unsupported => fs::read_to_string(&path),
        };
        let raw: Arc<str> = match content {
            Ok(text) => match &origin {
                Origin::Editable { disk: Some(disk) } if disk.as_ref() == text => disk.clone(),
                _ => text.into(),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self::Missing { path, error });
            }
            Err(error) => return Err(error).context("无法读取 UTF-8 文件"),
        };
        let body = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let total = body.lines().count();
        let start = offset.unwrap_or(1).saturating_sub(1).min(total);
        let end = start.saturating_add(limit.unwrap_or(total)).min(total);
        let width = total.to_string().len();
        let mut result = String::new();
        for (i, line) in body.lines().enumerate().take(end).skip(start) {
            result.push_str(&format!("{:>width$}: {line}\n", i + 1));
        }
        if total == 0 {
            result.push_str("(empty file)\n");
        } else if start == end {
            return Ok(Self::EmptyRange);
        }
        if end < total {
            result.push_str(&format!(
                "... ({} more lines, use offset and limit to read further)\n",
                total - end
            ));
        }
        Ok(Self::Loaded {
            path,
            version: FileVersion { raw, origin },
            text: result,
        })
    }

    pub(crate) fn record(self, files: &mut FileEdits) -> Result<String> {
        match self {
            Self::Loaded {
                path,
                version,
                text,
            } => {
                files.observe_editor_version(&path, Some(&version.raw));
                files.versions.insert(path, version);
                Ok(text)
            }
            Self::Missing { path, error } => {
                // 只有显式读取确认文件不存在后，才允许再次新建。
                files.observe_editor_version(&path, None);
                files.versions.remove(&path);
                Err(error).context("无法读取 UTF-8 文件")
            }
            Self::EmptyRange => Ok("(empty range)\n".to_owned()),
        }
    }
}

impl FileEdits {
    pub(crate) fn fork(&self) -> Self {
        Self {
            history: Arc::clone(&self.history),
            host: self.host.clone(),
            editor_writes: self.editor_writes.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn set_host(&mut self, host: FileHost) {
        self.verified = None;
        self.pending_update = None;
        self.host = host;
    }

    pub(crate) fn scope_worker(&mut self, id: uuid::Uuid) {
        self.worker = Some(id);
        if let Some(reader) = &mut self.host.reader {
            reader.worker = Some(id);
        }
    }

    pub(crate) fn reader(&self) -> Option<TextFileReader> {
        self.host.reader.clone()
    }

    pub(crate) fn editor_wrote(&self, path: &Path) -> bool {
        self.editor_writes().contains_key(path)
    }

    fn editor_writes(&self) -> MutexGuard<'_, HashMap<PathBuf, EditorWrite>> {
        self.editor_writes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn observe_editor_version(&self, path: &Path, current: Option<&Arc<str>>) {
        if let Some(state) = self.editor_writes().get_mut(path)
            && !matches!(state, EditorWrite::Written(expected) if Some(&*expected) == current)
        {
            // 重新读取后可再次编辑，但不能把外部版本当成已确认的写入。
            *state = EditorWrite::Changed;
        }
    }

    /// 只有编辑器收到的最后版本确实落盘，磁盘上的检查结果才代表本次改动。
    pub(crate) fn has_unverified_editor_writes(&self, root: &Path) -> bool {
        // 请求失败也可能已经产生效果，不能仅检查获得成功回执的文件。
        self.editor_writes().iter().any(|(path, state)| {
            path.starts_with(root)
                && match state {
                    EditorWrite::Written(expected) => {
                        !matches!(disk_version(path), Ok(Some(current)) if current == *expected)
                    }
                    EditorWrite::Unknown | EditorWrite::Changed => true,
                }
        })
    }

    /// 审批期间用户仍可编辑。核对完整缓冲区，不能用最新内容覆盖已展示的版本。
    pub(crate) async fn verify_buffer(&mut self, path: &Path) -> Result<()> {
        self.verified = None;
        let path = std::path::absolute(path)?;
        let Some(reader) = &self.host.reader else {
            self.verified = Some(path);
            return Ok(());
        };
        let before = self
            .pending_update
            .as_ref()
            .filter(|(p, _)| p == &path)
            .map(|(_, v)| v)
            .or_else(|| self.versions.get(&path));
        let unchanged = match reader.read(&path).await? {
            BufferRead::Text(content) | BufferRead::Editable(content) => {
                before.is_some_and(|v| v.raw.as_ref() == content)
            }
            BufferRead::Missing => before.is_none() && !path.try_exists()?,
            BufferRead::Unsupported => {
                self.host.writer.is_none()
                    && before.is_none_or(|v| matches!(v.origin, Origin::Disk))
            }
        };
        if !unchanged {
            self.pending_update = None;
            bail!("编辑器内容已变化或无法核对，已保留磁盘内容，请先保存文件并重新 read");
        }
        self.verified = Some(path);
        Ok(())
    }

    fn changes(&self) -> Result<MutexGuard<'_, Changes>> {
        self.history
            .lock()
            .map_err(|_| anyhow!("本轮文件修改记录不可用"))
    }

    #[cfg(test)]
    pub(crate) fn read(
        &mut self,
        path: &Path,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String> {
        FileRead::load(path, offset, limit)?.record(self)
    }

    #[cfg(test)]
    pub(crate) fn preview(&self, path: &Path, edit: Edit<'_>) -> Result<Change> {
        let abs = std::path::absolute(path)?;
        let label = crate::paths::display_path(path).display().to_string();
        let (change, _) = self.prepare_change(&abs, &label, edit, None)?;
        Ok(change)
    }

    /// 审批预览使用与实际写入相同的版本和文本替换规则，不推进已读版本。
    /// `update` 无需提前调用 `read`：未读取时按需读取当前编辑器缓冲区或磁盘内容作为本次审批基线。
    pub(crate) async fn preview_edit(
        &mut self,
        path: &Path,
        label: &str,
        edit: Edit<'_>,
    ) -> Result<Change> {
        self.pending_update = None;
        let abs = std::path::absolute(path)?;
        match edit {
            Edit::Write(_) => {
                let (change, _) = self.prepare_change(&abs, label, edit, None)?;
                Ok(change)
            }
            Edit::Update(_) => {
                ensure!(
                    !matches!(self.editor_writes().get(&abs), Some(EditorWrite::Unknown)),
                    "上次编辑器写入状态未知，请重新 read"
                );
                let baseline = self.load_update_baseline(&abs).await?;
                let (change, _) = self.prepare_change(&abs, label, edit, Some(&baseline))?;
                self.pending_update = Some((abs, baseline));
                Ok(change)
            }
        }
    }

    async fn load_update_baseline(&self, abs: &Path) -> Result<FileVersion> {
        if let Some(reader) = &self.host.reader {
            if let Some(known) = self.versions.get(abs) {
                return Ok(known.clone());
            }
            return match reader.read(abs).await? {
                BufferRead::Text(text) => Ok(FileVersion {
                    raw: text.into(),
                    origin: Origin::Buffer,
                }),
                BufferRead::Editable(text) => {
                    let origin = match disk_version(abs) {
                        Ok(disk) => Origin::Editable { disk },
                        Err(_) => Origin::Buffer,
                    };
                    let raw: Arc<str> = match &origin {
                        Origin::Editable { disk: Some(disk) } if disk.as_ref() == text => {
                            disk.clone()
                        }
                        _ => text.into(),
                    };
                    Ok(FileVersion { raw, origin })
                }
                BufferRead::Missing => bail!("文件不存在，无法更新"),
                BufferRead::Unsupported => Ok(FileVersion {
                    raw: read_writable_disk(abs)?,
                    origin: Origin::Disk,
                }),
            };
        }
        Ok(FileVersion {
            raw: read_writable_disk(abs)?,
            origin: Origin::Disk,
        })
    }

    fn prepare_change(
        &self,
        path: &Path,
        label: &str,
        edit: Edit<'_>,
        baseline: Option<&FileVersion>,
    ) -> Result<(Change, Option<Arc<str>>)> {
        ensure!(
            !matches!(self.editor_writes().get(path), Some(EditorWrite::Unknown)),
            "上次编辑器写入状态未知，请重新 read"
        );
        let before = baseline.or_else(|| self.versions.get(path));
        let disk = if let Some(version) = before {
            if let Origin::Editable { disk } = &version.origin
                && self.host.writer.is_some()
            {
                // 两次请求之间编辑器可能自动保存了已核对的缓冲区。
                let current = disk_version(path)?;
                ensure!(
                    current == *disk || current.as_ref() == Some(&version.raw),
                    "磁盘内容已变化，请重新 read"
                );
                current
            } else {
                if matches!(version.origin, Origin::Disk) {
                    check_current(path, &version.raw)?;
                } else {
                    check_current(path, &version.raw).context(
                        "编辑器内容与磁盘版本不一致或文件不可写，请先保存文件并重新 read",
                    )?;
                }
                Some(version.raw.clone())
            }
        } else {
            // 失效的符号链接也占用目标名称，不能按新建处理。
            ensure!(
                fs::symlink_metadata(path).is_err_and(|error| error.kind() == ErrorKind::NotFound),
                "覆盖已有文件前请先用 read 读取当前版本"
            );
            None
        };
        let before = before.map(|v| v.raw.clone());
        let after = edit.render(label, before.as_deref())?;
        Ok((Change { before, after }, disk))
    }

    #[cfg(test)]
    pub(crate) async fn apply_approved(
        &mut self,
        path: &Path,
        edit: Edit<'_>,
    ) -> Result<Option<Change>> {
        let label = crate::paths::display_path(path).display().to_string();
        self.apply_approved_labeled(path, &label, edit).await
    }

    /// 在审批和工作区复核通过后调用。发送写请求后，任何错误都不能触发本地重写。
    pub(crate) async fn apply_approved_labeled(
        &mut self,
        path: &Path,
        label: &str,
        edit: Edit<'_>,
    ) -> Result<Option<Change>> {
        // 分派时会重新解析目标。即使宿主没有写接口，也只能使用刚刚核准的路径一次。
        let verified = self.verified.take();
        let pending = self.pending_update.take();
        let path = std::path::absolute(path)?;
        ensure!(verified.as_ref() == Some(&path), "尚未核对此文件的写入版本");
        let baseline = pending.filter(|(p, _)| p == &path).map(|(_, v)| v);
        let Some(write) = self.host.writer.clone() else {
            return self.apply_with_baseline(&path, label, edit, baseline);
        };
        let (change, disk) = self.prepare_change(&path, label, edit, baseline.as_ref())?;
        if change.before.as_ref() == Some(&change.after) {
            return Ok(None);
        }
        // 编辑器自行维护撤销栈。旧的本地撤销也不能越过本次请求覆盖编辑器内容。
        self.changes()?.remove(&path);
        self.versions.remove(&path);
        self.editor_writes()
            .insert(path.clone(), EditorWrite::Unknown);
        write(path.clone(), change.after.to_string(), self.worker).await?;

        // 编辑器可能只更新了缓冲区，也可能已经保存。仅有写能力时必须能从磁盘确认写入。
        let current = disk_version(&path).context("无法确认编辑器写入状态，请重新 read")?;
        let saved = current.as_ref() == Some(&change.after);
        let origin = if self.host.reader.is_some() {
            ensure!(
                saved || current == disk,
                "编辑器写入期间磁盘内容已变化，请重新 read"
            );
            Origin::Editable {
                disk: if saved {
                    Some(change.after.clone())
                } else {
                    disk
                },
            }
        } else {
            ensure!(saved, "无法从磁盘确认编辑器写入结果，请先保存并重新 read");
            Origin::Disk
        };
        self.editor_writes()
            .insert(path.clone(), EditorWrite::Written(change.after.clone()));
        self.versions.insert(
            path,
            FileVersion {
                raw: change.after.clone(),
                origin,
            },
        );
        Ok(Some(change))
    }

    #[cfg(test)]
    pub fn apply(&mut self, path: &Path, edit: Edit<'_>) -> Result<Option<Change>> {
        let label = crate::paths::display_path(path).display().to_string();
        self.apply_labeled(path, &label, edit)
    }

    pub(crate) fn apply_labeled(
        &mut self,
        path: &Path,
        label: &str,
        edit: Edit<'_>,
    ) -> Result<Option<Change>> {
        self.apply_with_baseline(path, label, edit, None)
    }

    fn apply_with_baseline(
        &mut self,
        path: &Path,
        label: &str,
        edit: Edit<'_>,
        baseline: Option<FileVersion>,
    ) -> Result<Option<Change>> {
        ensure!(self.host.writer.is_none(), "文件修改必须由编辑器执行");
        let path = std::path::absolute(path)?;
        ensure!(
            !matches!(self.editor_writes().get(&path), Some(EditorWrite::Unknown)),
            "上次编辑器写入状态未知，请重新 read"
        );
        // 同一任务的发布和撤销串行化；最终写入前仍要核对外部进程的修改。
        let mut changes = self.changes()?;
        let (before, from_buffer) = match (&edit, baseline) {
            (_, Some(version)) => {
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        ensure!(meta.is_file(), "仅允许修改普通文件，不能替换符号链接或目录");
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        bail!("文件已被删除，请重新 read 确认");
                    }
                    Err(e) => return Err(e.into()),
                }
                let from_buffer = !matches!(version.origin, Origin::Disk);
                (Some(version.raw), from_buffer)
            }
            (Edit::Update(_), None) => {
                if let Some(version) = self.versions.get(&path)
                    && !matches!(version.origin, Origin::Disk)
                {
                    check_current(&path, &version.raw).context(
                        "编辑器内容与磁盘版本不一致或文件不可写，请先保存文件并重新 read",
                    )?;
                    (Some(version.raw.clone()), true)
                } else {
                    (Some(read_writable_disk(&path)?), false)
                }
            }
            (Edit::Write(_), None) => {
                let version = self.versions.get(&path);
                let from_buffer = version.is_some_and(|v| !matches!(v.origin, Origin::Disk));
                let before = version.map(|v| v.raw.clone());
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        ensure!(meta.is_file(), "仅允许修改普通文件，不能替换符号链接或目录");
                        ensure!(before.is_some(), "覆盖已有文件前请先用 read 读取当前版本");
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        ensure!(before.is_none(), "文件已被删除，请重新 read 确认");
                    }
                    Err(e) => return Err(e.into()),
                }
                (before, from_buffer)
            }
        };
        let after = edit.render(label, before.as_deref())?;
        if before.as_ref() == Some(&after) {
            check_current(&path, &after)?;
            return Ok(None);
        }

        atomic_file::replace_checked(&path, before.as_deref(), &after)?;
        let change = Change { before, after };
        // 若用户在两次写入之间自行编辑，撤销只能回到用户最后编辑的版本。
        let key = path.clone();
        let mut cumulative = change.clone();
        if let Some(previous) = changes.get(&key)
            && change.before.as_ref() == Some(&previous.after)
        {
            cumulative.before = previous.before.clone();
        }
        if cumulative.before.as_ref() == Some(&cumulative.after) {
            changes.remove(&key);
        } else {
            changes.insert(key, cumulative);
        }
        drop(changes);
        // 只记住本代理成功写入的内容，避免把并发修改误认成自己的版本。
        self.versions.insert(
            path,
            FileVersion {
                raw: Arc::clone(&change.after),
                origin: if from_buffer {
                    Origin::Buffer
                } else {
                    Origin::Disk
                },
            },
        );
        Ok(Some(change))
    }

    pub(crate) fn undo_preview(&self) -> Result<Vec<(PathBuf, bool)>> {
        Ok(self
            .changes()?
            .iter()
            .map(|(path, change)| (path.clone(), change.before.is_none()))
            .collect())
    }

    pub(crate) fn undo(&mut self) -> Result<usize> {
        self.versions.clear();
        self.pending_update = None;
        let mut changes = self.changes()?;
        // 即使另一目录含有同名同内容文件，也不能经替换过的目录链接撤销到那里。
        let verify = |path: &Path, expected: &str| {
            ensure!(path.canonicalize()? == path, "撤销目标路径已变化");
            check_current(path, expected)
        };
        // 先检查整批，避免已知冲突造成部分撤销。发布时再次检查。
        for (path, change) in changes.iter() {
            verify(path, &change.after)?;
        }
        let mut count = 0;
        while let Some(entry) = changes.first_entry() {
            let path = entry.key();
            let change = entry.get();
            let restored = if let Some(before) = &change.before {
                atomic_file::replace_checked(path, Some(&change.after), before)
            } else {
                verify(path, &change.after).and_then(|_| Ok(fs::remove_file(path)?))
            };
            restored
                .with_context(|| format!("已撤销 {count} 个文件，无法撤销 {}", path.display()))?;
            entry.remove();
            count += 1;
        }
        Ok(count)
    }
}

/// 编辑器请求返回时原目录可能已被替换。只检查最初解析的绝对路径，拒绝链接和设备。
fn disk_version(path: &Path) -> Result<Option<Arc<str>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        meta.is_file() && !meta.permissions().readonly() && path.canonicalize()? == path,
        "文件不可写或目标路径已变化，请重新 read"
    );
    Ok(Some(fs::read_to_string(path)?.into()))
}

fn read_writable_disk(path: &Path) -> Result<Arc<str>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => bail!("文件不存在，无法更新"),
        Err(error) => {
            return Err(error).with_context(|| format!("无法检查文件 {}", path.display()));
        }
    };
    ensure!(meta.is_file(), "仅允许修改普通文件，不能替换符号链接或目录");
    ensure!(
        !meta.permissions().readonly(),
        "{} 只读，无法更新",
        path.display()
    );
    Ok(fs::read_to_string(path)
        .context("无法读取 UTF-8 文件")?
        .into())
}

fn check_current(path: &Path, expected: &str) -> Result<()> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("无法检查文件 {}", path.display()))?;
    ensure!(
        meta.is_file() && !meta.permissions().readonly() && fs::read_to_string(path)? == expected,
        "{} 已变化或不可写，已保留磁盘内容，请重新 read",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> PathBuf {
        let root = std::env::temp_dir().join(format!("goldbot-edits-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        root.canonicalize().unwrap()
    }

    fn text_edit(old: &str, new: &str) -> TextEdit {
        TextEdit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    #[test]
    fn update_works_without_prior_read_and_supports_undo_and_external_edits() {
        let root = workspace();
        let path = root.join("file.txt");
        fs::write(&path, "\u{feff}甲\r\n乙\r\n丙\n").unwrap();
        let mut edits = FileEdits::default();
        // 未提前调用 read 也可以直接 update，并保留 BOM 与 CRLF。
        let batch = [text_edit("乙", "B"), text_edit("丙", "C")];
        edits.apply(&path, Edit::Update(&batch)).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}甲\r\nB\r\nC\n");

        // 外部进程修改了其他行后，依然无需重新 read 即可按匹配文本 update，撤销仅回到外部修改版。
        fs::write(&path, "\u{feff}外部修改\r\nB\r\nC\n").unwrap();
        let second = [text_edit("C", "D")];
        edits.apply(&path, Edit::Update(&second)).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}外部修改\r\nB\r\nD\n"
        );
        assert_eq!(edits.undo().unwrap(), 1);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}外部修改\r\nB\r\nC\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn consecutive_updates_use_the_last_written_version_and_undo_together() {
        let root = workspace();
        let path = root.join("file.txt");
        fs::write(&path, "a\nb\n").unwrap();
        let mut edits = FileEdits::default();
        for (old, new) in [("b", "B"), ("a", "A")] {
            let change = [text_edit(old, new)];
            edits.apply(&path, Edit::Update(&change)).unwrap().unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "A\nB\n");
        assert_eq!(edits.undo().unwrap(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\n");
        assert!(edits.apply(&path, Edit::Write("unread")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_files_keep_their_version_across_no_op_edits() {
        let root = workspace();
        let path = root.join("new.txt");
        let mut edits = FileEdits::default();
        edits.apply(&path, Edit::Write("a")).unwrap();
        assert!(edits.apply(&path, Edit::Write("a")).unwrap().is_none());
        let preview = edits.preview(&path, Edit::Write("b")).unwrap();
        assert_eq!(preview.before.as_deref(), Some("a"));
        fs::write(&path, "external").unwrap();
        assert!(edits.apply(&path, Edit::Write("b")).is_err());
        assert!(edits.preview(&path, Edit::Write("b")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recording_a_delayed_read_does_not_accept_a_newer_disk_version() {
        let root = workspace();
        let path = root.join("sample.txt");
        let mut files = FileEdits::default();
        fs::write(&path, "first").unwrap();
        let pending = FileRead::load(&path, None, None).unwrap();
        fs::write(&path, "external").unwrap();
        assert_eq!(pending.record(&mut files).unwrap(), "1: first\n");
        assert!(files.apply(&path, Edit::Write("stale")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_ranges_neither_grant_nor_discard_a_known_version() {
        let root = workspace();
        let path = root.join("file.txt");
        fs::write(&path, "a").unwrap();
        let mut edits = FileEdits::default();
        edits.read(&path, Some(2), None).unwrap();
        assert!(edits.apply(&path, Edit::Write("unread")).is_err());
        edits.read(&path, None, None).unwrap();
        edits.read(&path, Some(2), None).unwrap();
        edits.apply(&path, Edit::Write("b")).unwrap();
        fs::write(&path, "external").unwrap();
        edits.read(&path, Some(2), None).unwrap();
        assert!(edits.apply(&path, Edit::Write("stale")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_read_never_overwrites_or_recreates_a_user_file() {
        let root = workspace();
        let path = root.join("original.txt");
        let mut edits = FileEdits::default();
        fs::write(&path, "a\nb").unwrap();
        assert!(edits.apply(&path, Edit::Write("")).is_err());
        edits.read(&path, Some(2), Some(1)).unwrap();
        fs::write(&path, "a\nc").unwrap();
        let batch = [text_edit("b", "")];
        assert!(edits.apply(&path, Edit::Update(&batch)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nc");
        edits.read(&path, None, None).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(edits.apply(&path, Edit::Write("x")).is_err());
        assert!(edits.apply(&path, Edit::Write("retry")).is_err());
        assert!(!path.exists());
        assert_eq!(edits.undo().unwrap(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agents_keep_independent_reads_and_share_a_single_undo() {
        let root = workspace();
        let path = root.join("file.txt");
        let new = root.join("new.txt");
        let mut main = FileEdits::default();
        fs::write(&path, "用户的未提交内容").unwrap();
        main.read(&path, None, None).unwrap();
        let mut child = main.fork();
        assert!(child.apply(&path, Edit::Write("unread")).is_err());
        child.read(&path, None, None).unwrap();
        child.apply(&path, Edit::Write("first")).unwrap();
        assert!(main.apply(&path, Edit::Write("stale")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        main.read(&path, None, None).unwrap();
        main.apply(&path, Edit::Write("second")).unwrap();
        child.apply(&new, Edit::Write("created")).unwrap();
        assert_eq!(main.undo_preview().unwrap().len(), 2);
        assert_eq!(main.undo().unwrap(), 2);
        assert!(!new.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "用户的未提交内容");
        assert!(child.undo_preview().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn undo_checks_every_file_before_changing_anything() {
        let root = workspace();
        let a = root.join("a");
        let b = root.join("b");
        let mut edits = FileEdits::default();
        edits.apply(&a, Edit::Write("keep")).unwrap();
        edits.apply(&b, Edit::Write("created")).unwrap();
        fs::write(&b, "external").unwrap();
        assert!(edits.undo().is_err());
        assert_eq!(fs::read_to_string(&a).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&b).unwrap(), "external");
        edits.read(&b, None, None).unwrap();
        edits.apply(&b, Edit::Write("latest")).unwrap();
        assert_eq!(edits.undo().unwrap(), 2);
        assert_eq!(fs::read_to_string(&b).unwrap(), "external");
        assert!(!a.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reverting_to_the_read_version_leaves_nothing_to_undo() {
        let root = workspace();
        let path = root.join("a");
        fs::write(&path, "original").unwrap();
        let mut edits = FileEdits::default();
        for text in ["edited", "original"] {
            edits.read(&path, None, None).unwrap();
            edits.apply(&path, Edit::Write(text)).unwrap();
        }
        assert!(edits.undo_preview().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn disk_write_requires_a_fresh_check_of_the_approved_target() {
        let root = workspace().canonicalize().unwrap();
        let approved = root.join("approved.txt");
        let other = root.join("other.txt");
        let mut files = FileEdits::default();
        files.verify_buffer(&approved).await.unwrap();
        for target in [&other, &approved] {
            assert!(
                files
                    .apply_approved(target, Edit::Write("wrong"))
                    .await
                    .is_err()
            );
            assert!(!target.exists());
        }
        files.verify_buffer(&approved).await.unwrap();
        files
            .apply_approved(&approved, Edit::Write("saved"))
            .await
            .unwrap();
        assert!(
            files
                .apply_approved(&approved, Edit::Write("retry"))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&approved).unwrap(), "saved");
        assert_eq!(files.undo().unwrap(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn editor_owns_undo_even_when_it_saves_the_file() {
        let root = workspace().canonicalize().unwrap();
        let path = root.join("saved.txt");
        let local = root.join("local.txt");
        let mut files = FileEdits::default();
        files.apply(&path, Edit::Write("first")).unwrap();
        files.apply(&local, Edit::Write("local")).unwrap();
        files.set_host(FileHost::new(None).with_writer(|path, text, _| async move {
            fs::write(path, text)?;
            Ok(())
        }));
        // 子代理继承宿主写接口，不能跳过审批直接落盘。
        let mut child = files.fork();
        assert!(
            child
                .apply(&root.join("new.txt"), Edit::Write("bypass"))
                .is_err()
        );
        assert!(files.apply(&path, Edit::Write("bypass")).is_err());
        assert!(
            files
                .apply_approved(&path, Edit::Write("bypass"))
                .await
                .is_err()
        );
        files.verify_buffer(&path).await.unwrap();
        assert!(
            files
                .apply_approved(&local, Edit::Write("wrong"))
                .await
                .is_err()
        );
        for content in ["second", "third"] {
            files.verify_buffer(&path).await.unwrap();
            files
                .apply_approved(&path, Edit::Write(content))
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            assert!(!files.has_unverified_editor_writes(&root));
        }
        files.set_host(Default::default());
        assert_eq!(files.undo_preview().unwrap(), vec![(local.clone(), true)]);
        assert_eq!(files.undo().unwrap(), 1);
        assert!(!local.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "third");
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn dropping_an_inflight_create_invalidates_the_absent_version_until_read() {
        let root = workspace().canonicalize().unwrap();
        let path = root.join("new.txt");
        let mut files = FileEdits::default();
        files.set_host(FileHost::new(None).with_writer(|_, _, _| std::future::pending()));
        files.verify_buffer(&path).await.unwrap();
        let mut write = Box::pin(files.apply_approved(&path, Edit::Write("pending")));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(write.as_mut().poll(&mut cx).is_pending());
        drop(write);
        assert!(files.has_unverified_editor_writes(&root));
        assert!(!files.has_unverified_editor_writes(&root.join("other")));
        assert!(files.preview(&path, Edit::Write("retry")).is_err());
        files.set_host(Default::default());
        assert!(files.apply(&path, Edit::Write("retry")).is_err());
        assert!(!path.exists());
        // 迟到的编辑器保存只能作为用户重新读取的版本，不能加入本地撤销。
        fs::write(&path, "late").unwrap();
        files.read(&path, None, None).unwrap();
        assert!(files.preview(&path, Edit::Write("new")).is_ok());
        assert!(files.has_unverified_editor_writes(&root));
        assert_eq!(files.undo().unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), "late");
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn editor_cannot_replace_a_readonly_file_or_a_directory() {
        let root = workspace().canonicalize().unwrap();
        let file = root.join("readonly.txt");
        fs::write(&file, "original").unwrap();
        let initial = file.metadata().unwrap().permissions();
        let mut protected = initial.clone();
        protected.set_readonly(true);
        fs::set_permissions(&file, protected).unwrap();
        let mut files = FileEdits::default();
        files.set_host(
            FileHost::new(None).with_writer(|_, _, _| async { panic!("不能发送写请求") }),
        );
        for path in [&file, &root] {
            FileRead::from_source(path, None, None, BufferRead::Editable("original".into()))
                .unwrap()
                .record(&mut files)
                .unwrap();
            files.verify_buffer(path).await.unwrap();
            assert!(
                files
                    .apply_approved(path, Edit::Write("overwrite"))
                    .await
                    .is_err()
            );
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "original");
        fs::set_permissions(&file, initial).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unread_update_preview_and_approval_detect_race_and_do_not_grant_write() {
        let root = workspace().canonicalize().unwrap();
        let path = root.join("sample.txt");
        fs::write(&path, "alpha\nbeta\n").unwrap();
        let mut files = FileEdits::default();
        let change = [text_edit("beta", "BETA")];
        // 未提前 read 即可预览 update 差异；预览本身不得授予 write 覆盖权限。
        let preview = files
            .preview_edit(&path, "sample.txt", Edit::Update(&change))
            .await
            .unwrap();
        assert_eq!(preview.before.as_deref(), Some("alpha\nbeta\n"));
        assert_eq!(preview.after.as_ref(), "alpha\nBETA\n");
        assert!(files.preview(&path, Edit::Write("overwrite")).is_err());

        // 审批等待期间文件被外部修改，即使目标词仍存在也必须拒绝落地，保护审批快照一致性。
        files
            .preview_edit(&path, "sample.txt", Edit::Update(&change))
            .await
            .unwrap();
        fs::write(&path, "changed\nbeta\n").unwrap();
        files.verify_buffer(&path).await.unwrap();
        assert!(
            files
                .apply_approved(&path, Edit::Update(&change))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed\nbeta\n");

        // 重新预览后审批通过即可落地并支持撤销。
        files
            .preview_edit(&path, "sample.txt", Edit::Update(&change))
            .await
            .unwrap();
        files.verify_buffer(&path).await.unwrap();
        files
            .apply_approved(&path, Edit::Update(&change))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed\nBETA\n");
        assert_eq!(files.undo().unwrap(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "changed\nbeta\n");
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unread_update_uses_editor_buffer_on_demand_in_hosted_mode() {
        let root = workspace().canonicalize().unwrap();
        let path = root.join("draft.txt");
        fs::write(&path, "disk-line\n").unwrap();
        let buffer = Arc::new(Mutex::new("draft-1\ndraft-2\n".to_owned()));
        let reader_buf = Arc::clone(&buffer);
        let writer_buf = Arc::clone(&buffer);
        let mut files = FileEdits::default();
        files.set_host(
            FileHost::new(Some(TextFileReader::new(move |_, _| {
                let text = reader_buf.lock().unwrap().clone();
                async move { Ok(BufferRead::Editable(text)) }
            })))
            .with_writer(move |_, text, _| {
                let target = Arc::clone(&writer_buf);
                async move {
                    *target.lock().unwrap() = text;
                    Ok(())
                }
            }),
        );
        let batch = [text_edit("draft-2", "edited-2")];
        let preview = files
            .preview_edit(&path, "draft.txt", Edit::Update(&batch))
            .await
            .unwrap();
        assert_eq!(preview.before.as_deref(), Some("draft-1\ndraft-2\n"));
        assert_eq!(preview.after.as_ref(), "draft-1\nedited-2\n");
        files.verify_buffer(&path).await.unwrap();
        files
            .apply_approved(&path, Edit::Update(&batch))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*buffer.lock().unwrap(), "draft-1\nedited-2\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "disk-line\n");
        fs::remove_dir_all(root).unwrap();
    }
}
