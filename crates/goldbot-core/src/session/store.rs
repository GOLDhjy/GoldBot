//! 会话文件的唯一写入入口。固定锁文件覆盖整个执行轮次，原子替换保护旧内容。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::broadcast;
use uuid::Uuid;

use super::{
    Result, SessionError,
    history::{FORMAT_VERSION, Record, SessionInfo},
    legacy,
};
use crate::{
    paths::sha256,
    tools::atomic_file::{self, ReplaceError},
};

#[derive(Clone)]
pub(super) struct SessionStore {
    base: PathBuf,
    // 旧 Markdown 没有绝对路径。只记住已列出的工作区，供仅带 ID 的改名请求导入。
    markdown_roots: Arc<Mutex<HashMap<String, PathBuf>>>,
}

pub(super) struct Lease {
    _file: fs::File,
    _legacy: Option<fs::File>,
}

/// 仅保留读到内容的 32 字节 SHA-256 指纹，避免在内存中长期复制含 Base64 原图的整份会话 JSON。
pub(super) enum Revision {
    New,
    Imported(PathBuf, [u8; 32]),
    Saved([u8; 32]),
}

fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    if !plain_file(path) {
        return Err(SessionError::NotFound);
    }
    fs::read(path).map_err(|_| SessionError::Storage)
}

fn file_hash(path: &Path) -> Result<[u8; 32]> {
    Ok(sha256(&read_bytes(path)?))
}

fn plain_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

fn read(path: &Path) -> Result<String> {
    if !plain_file(path) {
        return Err(SessionError::NotFound);
    }
    fs::read_to_string(path).map_err(|_| SessionError::Storage)
}

fn valid_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

/// 只提供变更提示，宿主仍须通过会话句柄确认版本。释放接收器时一并注销系统监听。
pub struct ConversationWatcher {
    _watcher: RecommendedWatcher,
    events: broadcast::Receiver<Option<String>>,
    runtime: tokio::runtime::Handle,
}

impl ConversationWatcher {
    /// 合并一次原子替换产生的多条通知。空集合表示系统丢失了事件，需要整体核对。
    pub async fn recv(&mut self) -> Option<HashSet<String>> {
        let first = match self.events.recv().await {
            Ok(id) => id,
            Err(broadcast::error::RecvError::Lagged(_)) => None,
            Err(broadcast::error::RecvError::Closed) => return None,
        };
        // GPUI 等宿主不必运行在 Tokio 上。仅收到变更后启动一次延时。
        let delay = {
            let _guard = self.runtime.enter();
            tokio::time::sleep(Duration::from_millis(120))
        };
        delay.await;
        let mut ids = HashSet::from_iter(first);
        loop {
            match self.events.try_recv() {
                Ok(Some(id)) if !ids.is_empty() => {
                    ids.insert(id);
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(broadcast::error::TryRecvError::Lagged(_)) => ids.clear(),
                Err(_) => return Some(ids),
            }
        }
    }
}

fn acquire(file: fs::File) -> Result<fs::File> {
    file.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => SessionError::Busy,
        fs::TryLockError::Error(_) => SessionError::Storage,
    })?;
    Ok(file)
}

impl SessionStore {
    pub fn new(base: PathBuf) -> Self {
        // 终端进入项目目录前固定存储位置，避免相对路径随 chdir 指向另一个项目。
        let base = std::path::absolute(&base).unwrap_or(base);
        Self {
            base,
            markdown_roots: Arc::default(),
        }
    }

    fn directory(&self) -> PathBuf {
        self.base.join("sessions")
    }

    pub fn watch(&self, runtime: tokio::runtime::Handle) -> Result<ConversationWatcher> {
        let directory = self.directory();
        fs::create_dir_all(&directory).map_err(|_| SessionError::Storage)?;
        let (tx, events) = broadcast::channel(256);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else {
                    let _ = tx.send(None);
                    return;
                };
                if event.need_rescan() {
                    let _ = tx.send(None);
                    return;
                }
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                // 原子替换可能同时报告源和目标。忽略锁、临时文件和 .meta.json 侧车。
                for path in event.paths {
                    if matches!(
                        path.extension().and_then(|s| s.to_str()),
                        Some("json" | "deleted")
                    ) && let Some(id) = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|id| valid_id(id))
                    {
                        let _ = tx.send(Some(id.to_owned()));
                    }
                }
            })
            .map_err(|_| SessionError::Storage)?;
        watcher
            .watch(&directory, RecursiveMode::NonRecursive)
            .map_err(|_| SessionError::Storage)?;
        Ok(ConversationWatcher {
            _watcher: watcher,
            events,
            runtime,
        })
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    fn legacy_directory(&self) -> PathBuf {
        self.base.join("acp").join("sessions")
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        if !valid_id(id) {
            return Err(SessionError::NotFound);
        }
        Ok(self.directory().join(format!("{id}.json")))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.directory().join(format!("{id}.meta.json"))
    }

    fn write_meta(&self, info: &SessionInfo) {
        if let Ok(data) = serde_json::to_string(info) {
            let _ = atomic_file::write_overwrite(&self.meta_path(&info.id), &data, true);
        }
    }

    fn read_fresh_meta(&self, id: &str, json_path: &Path) -> Option<SessionInfo> {
        let meta_path = self.meta_path(id);
        let json_mtime = fs::metadata(json_path).ok()?.modified().ok()?;
        let meta_mtime = fs::metadata(&meta_path).ok()?.modified().ok()?;
        // 时间戳相同也可能是主文件在同一时钟刻度内又被改写，需回读主文件。
        if meta_mtime <= json_mtime {
            return None;
        }
        let data = read(&meta_path).ok()?;
        let meta = serde_json::from_str::<SessionInfo>(&data).ok()?;
        (meta.version == FORMAT_VERSION && meta.id == id).then_some(meta)
    }

    fn lock(&self, path: &Path) -> Result<Lease> {
        fs::create_dir_all(self.directory()).map_err(|_| SessionError::Storage)?;
        let lock_path = path.with_extension("lock");
        if lock_path
            .symlink_metadata()
            .is_ok_and(|meta| !meta.is_file())
        {
            return Err(SessionError::Storage);
        }
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .map_err(|_| SessionError::Storage)?;
        let lock = acquire(lock)?;
        // 旧 ACP 进程可能仍在执行最后一轮。首次接管时尊重已有的旧锁，不创建旧文件。
        let old = self
            .legacy_directory()
            .join(path.file_name().ok_or(SessionError::Storage)?);
        let legacy =
            if !path.exists() && plain_file(&old) && plain_file(&old.with_extension("lock")) {
                let file = fs::File::open(old.with_extension("lock"))
                    .map_err(|_| SessionError::Storage)?;
                Some(acquire(file)?)
            } else {
                None
            };
        Ok(Lease {
            _file: lock,
            _legacy: legacy,
        })
    }

    pub fn has_external_changes(&self, id: &str, revision: &Revision) -> Result<bool> {
        match revision {
            Revision::Saved(previous) => Ok(file_hash(&self.path(id)?)? != *previous),
            Revision::New | Revision::Imported(..) => Ok(false),
        }
    }

    pub fn checkout(&self, id: &str, revision: &Revision) -> Result<Lease> {
        let path = self.path(id)?;
        let lease = self.lock(&path)?;
        if path.with_extension("deleted").exists() {
            return Err(SessionError::NotFound);
        }
        let current = match revision {
            Revision::New => !path.exists(),
            Revision::Saved(previous) => file_hash(&path)? == *previous,
            Revision::Imported(source, previous) => {
                !path.exists() && file_hash(source)? == *previous
            }
        };
        if !current {
            return Err(SessionError::Stale);
        }
        Ok(lease)
    }

    pub fn save(&self, _lease: &Lease, revision: &mut Revision, record: &Record) -> Result<()> {
        record.context.validate()?;
        let path = self.path(&record.info.id)?;
        let data = serde_json::to_string(record).map_err(|_| SessionError::Storage)?;
        let digest = sha256(data.as_bytes());
        match revision {
            Revision::Saved(previous) => {
                atomic_file::replace_by_hash(&path, *previous, &data, true).map_err(
                    |err| match err {
                        ReplaceError::Changed => SessionError::Stale,
                        ReplaceError::Other => SessionError::Storage,
                    },
                )?;
            }
            Revision::Imported(source, previous) if file_hash(source)? != *previous => {
                return Err(SessionError::Stale);
            }
            Revision::Imported(..) | Revision::New => {
                atomic_file::create_private(&path, &data).map_err(|_| SessionError::Storage)?;
            }
        }
        *revision = Revision::Saved(digest);
        self.write_meta(&record.info);
        Ok(())
    }

    pub fn load(&self, cwd: Option<&Path>, id: &str) -> Result<(Record, Revision)> {
        self.load_matching(cwd, id, false)
    }

    pub fn load_matching(
        &self,
        cwd: Option<&Path>,
        id: &str,
        archived: bool,
    ) -> Result<(Record, Revision)> {
        let path = self.path(id)?;
        if path.with_extension("deleted").exists() {
            return Err(SessionError::NotFound);
        }
        let (record, revision) = if path.exists() {
            let data = read(&path)?;
            let digest = sha256(data.as_bytes());
            let record: Record = serde_json::from_str(&data).map_err(|_| SessionError::Corrupt)?;
            if record.info.version != FORMAT_VERSION {
                return Err(SessionError::Corrupt);
            }
            record.context.validate()?;
            (record, Revision::Saved(digest))
        } else if archived {
            // 旧会话在归档时已导入共享目录。恢复不能回退到旧副本。
            return Err(SessionError::NotFound);
        } else {
            let old = self.legacy_directory().join(format!("{id}.json"));
            if old.exists() {
                let data = read(&old)?;
                let digest = sha256(data.as_bytes());
                let record = legacy::acp(&data)?;
                (record, Revision::Imported(old, digest))
            } else {
                let root = match cwd {
                    Some(cwd) => cwd.to_owned(),
                    None => self
                        .markdown_roots
                        .lock()
                        .map_err(|_| SessionError::Storage)?
                        .get(id)
                        .cloned()
                        .ok_or(SessionError::NotFound)?,
                };
                let (info, file) = legacy::markdown_files(&self.base, &root)
                    .into_iter()
                    .find(|(info, _)| info.id == id)
                    .ok_or(SessionError::NotFound)?;
                let data = read(&file)?;
                let digest = sha256(data.as_bytes());
                (
                    legacy::markdown(info, &data),
                    Revision::Imported(file, digest),
                )
            }
        };
        if record.info.id != id
            || record.info.archived != archived
            || cwd.is_some_and(|root| record.info.cwd != root)
        {
            return Err(SessionError::NotFound);
        }
        Ok((record, revision))
    }

    pub fn list(&self, cwd: Option<&Path>, archived: bool) -> Vec<SessionInfo> {
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        // 新格式优先，不能在新文件损坏、被删除或工作区不匹配时回退到旧副本。
        for (directory, legacy) in [(self.directory(), false), (self.legacy_directory(), true)] {
            if archived && legacy {
                continue;
            }
            let Ok(files) = fs::read_dir(directory) else {
                continue;
            };
            for entry in files.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                if !valid_id(id) || !seen.insert(id.to_owned()) || self.deleted(id) {
                    continue;
                }
                // 优先读取轻量元数据侧车，避免在列表查询时整文件载入含原图的大 JSON。
                let meta = (!legacy)
                    .then(|| self.read_fresh_meta(id, &path))
                    .flatten()
                    .or_else(|| {
                        let data = read(&path).ok()?;
                        let meta = serde_json::from_str::<SessionInfo>(&data).ok()?;
                        ((legacy || meta.version == FORMAT_VERSION) && meta.id == id)
                            .then_some(meta)
                    });
                if let Some(meta) = meta
                    && meta.archived == archived
                    && cwd.is_none_or(|root| root == meta.cwd)
                {
                    sessions.push(meta);
                }
            }
        }
        // 旧终端文件不包含工作区绝对路径，只在明确指定项目时做匹配。
        if !archived && let Some(cwd) = cwd {
            for (info, _) in legacy::markdown_files(&self.base, cwd) {
                if seen.insert(info.id.clone()) && !self.deleted(&info.id) {
                    if let Ok(mut roots) = self.markdown_roots.lock() {
                        roots.insert(info.id.clone(), info.cwd.clone());
                    }
                    sessions.push(info);
                }
            }
        }
        sessions.sort_by_cached_key(|s| {
            let time = chrono::DateTime::parse_from_rfc3339(&s.updated_at).ok();
            (std::cmp::Reverse(time), s.id.clone())
        });
        sessions
    }

    fn deleted(&self, id: &str) -> bool {
        self.directory().join(format!("{id}.deleted")).exists()
    }

    /// 软删除保留原件，避免再次列出原始 Markdown 和旧 JSON。
    pub fn delete(&self, id: &str, expected: Option<&Revision>) -> Result<()> {
        let path = self.path(id)?;
        if self.deleted(id) {
            let _ = super::modes::forget(&self.base, id);
            return Ok(());
        }
        let legacy = !path.exists()
            && (plain_file(&self.legacy_directory().join(format!("{id}.json")))
                || (Uuid::parse_str(id).is_ok_and(|uuid| uuid.get_version_num() == 5)
                    && legacy::has_markdown(&self.base, id)));
        // 未知 ID 的删除是无副作用的空操作。首轮尚未提交的草稿可能已持锁。
        if expected.is_none() && !legacy && !path.exists() && !path.with_extension("lock").exists()
        {
            return Ok(());
        }
        let _lease = match expected {
            Some(revision) => self.checkout(id, revision)?,
            None => self.lock(&path)?,
        };
        let deleted = path.with_extension("deleted");
        if plain_file(&path) {
            // 仅凭 ID 删除时也要在锁内核对原件，避免旧列表误删已归档的会话。
            if expected.is_none()
                && serde_json::from_slice::<SessionInfo>(&read_bytes(&path)?)
                    .is_ok_and(|info| info.archived)
            {
                return Ok(());
            }
            fs::rename(path, deleted).map_err(|_| SessionError::Storage)?;
        } else if legacy && !deleted.exists() {
            atomic_file::create_private(&deleted, "").map_err(|_| SessionError::Storage)?;
        }
        let _ = fs::remove_file(self.meta_path(id));
        let _ = super::modes::forget(&self.base, id);
        Ok(())
    }
}
