//! 会话文件的唯一写入入口。固定锁文件覆盖整个执行轮次，原子替换保护旧内容。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use uuid::Uuid;

use super::{
    Result, SessionError,
    history::{FORMAT_VERSION, Record, SessionInfo},
    legacy,
};
use crate::tools::atomic_file;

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

/// 保留实际读到的字节，避免格式化、可选字段和旧版本导致误报写冲突。
pub(super) enum Revision {
    New,
    Imported(PathBuf, String),
    Saved(String),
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

    pub fn checkout(&self, id: &str, revision: &Revision) -> Result<Lease> {
        let path = self.path(id)?;
        let lease = self.lock(&path)?;
        if path.with_extension("deleted").exists() {
            return Err(SessionError::NotFound);
        }
        let current = match revision {
            Revision::New => !path.exists(),
            Revision::Saved(previous) => read(&path)? == *previous,
            Revision::Imported(source, previous) => !path.exists() && read(source)? == *previous,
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
        match revision {
            Revision::Saved(previous) => atomic_file::replace(&path, Some(previous), &data),
            Revision::Imported(source, previous) if read(source)? != *previous => {
                return Err(SessionError::Stale);
            }
            Revision::Imported(..) | Revision::New => atomic_file::create_private(&path, &data),
        }
        .map_err(|_| SessionError::Storage)?;
        *revision = Revision::Saved(data);
        Ok(())
    }

    pub fn load(&self, cwd: Option<&Path>, id: &str) -> Result<(Record, Revision)> {
        let path = self.path(id)?;
        if path.with_extension("deleted").exists() {
            return Err(SessionError::NotFound);
        }
        let (record, revision) = if path.exists() {
            let data = read(&path)?;
            let record: Record = serde_json::from_str(&data).map_err(|_| SessionError::Corrupt)?;
            if record.info.version != FORMAT_VERSION {
                return Err(SessionError::Corrupt);
            }
            record.context.validate()?;
            (record, Revision::Saved(data))
        } else {
            let old = self.legacy_directory().join(format!("{id}.json"));
            if old.exists() {
                let data = read(&old)?;
                let record = legacy::acp(&data)?;
                (record, Revision::Imported(old, data))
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
                (
                    legacy::markdown(info, &data),
                    Revision::Imported(file, data),
                )
            }
        };
        if record.info.id != id || cwd.is_some_and(|root| record.info.cwd != root) {
            return Err(SessionError::NotFound);
        }
        Ok((record, revision))
    }

    pub fn list(&self, cwd: Option<&Path>) -> Vec<SessionInfo> {
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        // 新格式优先，不能在新文件损坏、被删除或工作区不匹配时回退到旧副本。
        for (directory, legacy) in [(self.directory(), false), (self.legacy_directory(), true)] {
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
                // 忽略消息正文，列表查询只解析元数据。
                if let Ok(data) = read(&path)
                    && let Ok(meta) = serde_json::from_str::<SessionInfo>(&data)
                    && (legacy || meta.version == FORMAT_VERSION)
                    && meta.id == id
                    && cwd.is_none_or(|root| root == meta.cwd)
                {
                    sessions.push(meta);
                }
            }
        }
        // 旧终端文件不包含工作区绝对路径，只在明确指定项目时做匹配。
        if let Some(cwd) = cwd {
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

    /// 软删除保留归档，避免再次列出原始 Markdown 和旧 JSON。
    pub fn delete(&self, id: &str, expected: Option<&Revision>) -> Result<()> {
        let path = self.path(id)?;
        if self.deleted(id) {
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
        let archived = path.with_extension("deleted");
        if plain_file(&path) {
            fs::rename(path, archived).map_err(|_| SessionError::Storage)?;
        } else if legacy && !archived.exists() {
            atomic_file::create_private(&archived, "").map_err(|_| SessionError::Storage)?;
        }
        Ok(())
    }
}
