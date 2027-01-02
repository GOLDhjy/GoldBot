//! 索引只含导航信息。正文按需读写，先提交新文件再原子切换引用。
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::mpsc,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Page, Target};
use crate::preferences::save_json;

const INDEX: &str = "index.json";

#[derive(Default, Clone, Serialize, Deserialize)]
struct Index {
    epoch: String,
    last: Option<Target>,
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    target: Target,
    revision: String,
}

impl Index {
    fn revision(&self, key: &Target) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| &e.target == key)
            .map(|e| e.revision.as_str())
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    target: Target,
    page: Page,
}

fn filename(revision: &str) -> Option<String> {
    Some(format!("{}.json", Uuid::parse_str(revision).ok()?))
}

fn read_index(dir: &Path) -> io::Result<Index> {
    let bytes = match fs::read(dir.join(INDEX)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Index::default()),
        Err(err) => return Err(err),
    };
    // 损坏的索引不能用来构造路径。新保存从空索引开始，清除仍会回收孤立文件。
    Ok(serde_json::from_slice(&bytes).unwrap_or_default())
}

pub(super) struct Store {
    dir: PathBuf,
    seen: Index,
}

// 并行启动子进程时，Unix fork 到 exec 之间可能仍有同一打开文件的副本。
// 必须在临界区结束时主动解锁，不能仅依赖最后一份描述符关闭。
struct WriteLock(File);

impl Drop for WriteLock {
    fn drop(&mut self) {
        if let Err(err) = self.0.unlock() {
            eprintln!("Goldesk 未能释放工作现场写锁: {err}");
        }
    }
}

impl Store {
    fn open(dir: PathBuf) -> Self {
        let seen = read_index(&dir).unwrap_or_default();
        Self { dir, seen }
    }

    pub fn start(&self) -> (Option<Target>, Vec<Target>) {
        let drafts = self
            .seen
            .entries
            .iter()
            .filter(|e| e.target.fresh && filename(&e.revision).is_some())
            .map(|e| e.target.clone())
            .collect();
        (self.seen.last.clone(), drafts)
    }

    pub fn read(&self, key: &Target) -> Option<Page> {
        let file = filename(self.seen.revision(key)?)?;
        let record: Record = serde_json::from_slice(&fs::read(self.dir.join(file)).ok()?).ok()?;
        (record.target == *key).then_some(record.page)
    }

    fn lock(&self) -> io::Result<WriteLock> {
        fs::create_dir_all(&self.dir)?;
        let lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join("write.lock"))?;
        lock.lock()?;
        Ok(WriteLock(lock))
    }

    // 只更新本窗口确实读过的版本，不能把别的窗口较新的记录当成本窗口的基线。
    fn current(&self) -> io::Result<Index> {
        let index = read_index(&self.dir)?;
        if index.epoch != self.seen.epoch {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(index)
    }

    pub fn select(&mut self, target: Option<Target>) -> io::Result<()> {
        let _guard = self.lock()?;
        let mut index = self.current()?;
        if index.last != target {
            index.last = target;
            save_json(&self.dir, INDEX, &index)?;
        }
        Ok(())
    }

    pub fn save(&mut self, old: Target, target: Target, page: Page) -> io::Result<()> {
        let _guard = self.lock()?;
        let mut index = self.current()?;
        if [&old, &target]
            .iter()
            .any(|key| index.revision(key) != self.seen.revision(key))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let previous = index.revision(&old).and_then(filename);
        if old != target && index.last.as_ref() == Some(&old) {
            index.last = Some(target.clone());
        }
        index
            .entries
            .retain(|e| e.target != old && e.target != target);
        let entry = if page.text.is_empty() && page.anchor.is_none() {
            None
        } else {
            let revision = Uuid::new_v4().to_string();
            let file = format!("{revision}.json");
            save_json(
                &self.dir,
                &file,
                &Record {
                    target: target.clone(),
                    page,
                },
            )?;
            Some(Entry {
                target: target.clone(),
                revision,
            })
        };
        index.entries.extend(entry.clone());
        save_json(&self.dir, INDEX, &index)?;
        self.seen
            .entries
            .retain(|e| e.target != old && e.target != target);
        self.seen.entries.extend(entry);
        if let Some(file) = previous {
            let _ = fs::remove_file(self.dir.join(file));
        }
        Ok(())
    }

    pub fn remove(&mut self, matches: impl Fn(&Target) -> bool) -> io::Result<()> {
        let _guard = self.lock()?;
        let mut index = self.current()?;
        let mut files = Vec::new();
        index.entries.retain(|e| {
            if matches(&e.target) {
                files.extend(filename(&e.revision));
                false
            } else {
                true
            }
        });
        if index.last.as_ref().is_some_and(&matches) {
            index.last = None;
        }
        save_json(&self.dir, INDEX, &index)?;
        self.seen.entries.retain(|e| !matches(&e.target));
        for file in files {
            let _ = fs::remove_file(self.dir.join(file));
        }
        Ok(())
    }

    pub fn clear(&mut self) -> io::Result<()> {
        let _guard = self.lock()?;
        let empty = Index {
            epoch: Uuid::new_v4().to_string(),
            ..Index::default()
        };
        save_json(&self.dir, INDEX, &empty)?;
        self.seen = empty;
        for file in fs::read_dir(&self.dir)? {
            let path = file?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(filename)
                    .is_some()
            {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

type Job = Box<dyn FnOnce(&mut Store) + Send>;

#[derive(Clone)]
pub(super) struct Writer(mpsc::Sender<Job>);

impl Writer {
    pub fn new(dir: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::spawn(move || {
            let mut store = Store::open(dir);
            for job in rx {
                job(&mut store);
            }
        });
        Self(tx)
    }

    pub fn request<T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Store) -> T + Send + 'static,
    ) -> async_channel::Receiver<T> {
        let (sender, receiver) = async_channel::bounded(1);
        let _ = self.0.send(Box::new(move |store| {
            let _ = sender.try_send(job(store));
        }));
        receiver
    }

    pub fn write(&self, job: impl FnOnce(&mut Store) -> io::Result<()> + Send + 'static) {
        self.request(move |store| {
            if job(store).is_err() {
                eprintln!("Goldesk 工作现场未保存，可能存在更新的记录或目录不可写。");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_records_reject_stale_writes_and_survive_damage() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let a = Target {
            cwd: dir.join("a"),
            id: "same".into(),
            fresh: true,
        };
        let b = Target {
            cwd: dir.join("b"),
            ..a.clone()
        };
        let page = |s: &str| Page {
            text: s.into(),
            anchor: None,
        };
        let mut store = Store::open(dir.clone());
        store.select(Some(a.clone())).unwrap();
        store.save(a.clone(), a.clone(), page("private-a")).unwrap();
        store.save(b.clone(), b.clone(), page("private-b")).unwrap();
        let mut stale = Store::open(dir.clone());
        assert_eq!(stale.start().0.as_ref(), Some(&a));
        assert_eq!(stale.start().1.len(), 2);
        assert!(
            !fs::read_to_string(dir.join(INDEX))
                .unwrap()
                .contains("private-")
        );
        assert_eq!(stale.read(&a).unwrap().text, "private-a");
        let file = dir.join(filename(store.seen.revision(&a).unwrap()).unwrap());
        fs::write(&file, b"broken").unwrap();
        assert!(stale.read(&a).is_none());
        assert_eq!(stale.read(&b).unwrap().text, "private-b");
        let committed = Target {
            fresh: false,
            id: "new".into(),
            ..a.clone()
        };
        store.save(a.clone(), committed.clone(), page("")).unwrap();
        assert!(!file.exists());
        assert!(stale.save(a.clone(), a.clone(), page("old")).is_err());
        assert_eq!(Store::open(dir.clone()).start().0, Some(committed));
        fs::write(dir.join(INDEX), b"corrupt").unwrap();
        assert!(Store::open(dir.clone()).start().0.is_none());
        store.clear().unwrap();
        assert!(stale.save(b.clone(), b, page("late")).is_err());
        assert!(stale.select(Some(a)).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn duplicated_descriptor_does_not_hold_restore_lock() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let store = Store::open(dir.clone());
        let guard = store.lock().unwrap();
        let inherited = guard.0.try_clone().unwrap();
        let probe = File::options()
            .read(true)
            .write(true)
            .open(dir.join("write.lock"))
            .unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        // Drop 显式解锁后，即使仍存在复制句柄，写锁也应立即释放。
        probe.try_lock().unwrap();
        probe.unlock().unwrap();
        drop(inherited);
        fs::remove_dir_all(dir).unwrap();
    }
}
