//! 先展示名称前缀匹配，未满一页再由 Nucleo 补全其他模糊结果。
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ignore::DirEntry;
use nucleo::Injector;

use super::{
    LatestReceiver, LatestSender, Original, Rows, WORKSPACE_MAX_MATCHES, format_file_mention,
    original_path, scan,
};

type Key = [char; 3];

fn key(name: &str) -> Option<Key> {
    let mut chars = name.chars().map(|ch| ch.to_ascii_lowercase());
    Some([chars.next()?, chars.next()?, chars.next()?])
}

fn basename(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

fn starts_with(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

// 快速查找只深入浅层的同前缀分支。全量扫描不受深度和名称限制。
pub(super) fn explore(entry: &DirEntry, prefix: &str) -> bool {
    if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
        return entry
            .file_name()
            .to_str()
            .is_some_and(|s| starts_with(s, prefix));
    }
    entry.depth() < 3
        || entry
            .path()
            .ancestors()
            .take(entry.depth())
            .any(|ancestor| {
                ancestor
                    .file_name()
                    .and_then(|v| v.to_str())
                    .is_some_and(|s| starts_with(s, prefix))
            })
}

#[derive(Clone)]
pub(super) struct Preview {
    key: Key,
    paths: Arc<Mutex<Vec<String>>>,
}

// 同前缀下继续输入不打断查找。新前缀使用独立的结果列表，不会混入旧结果。
pub(super) fn preview(
    cwd: &Path,
    extra: &[PathBuf],
    threads: usize,
    include_dirs: bool,
    requests: LatestReceiver<Preview>,
) {
    while let Some(request) = requests.recv_blocking() {
        let prefix: String = request.key.iter().collect();
        let deadline = Instant::now() + Duration::from_secs(1);
        scan(
            cwd,
            extra,
            threads,
            include_dirs,
            Some(&prefix),
            || requests.should_yield() || Instant::now() >= deadline,
            |path| {
                if starts_with(basename(&path), &prefix) {
                    let mut found = request
                        .paths
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if found.len() < 4096 {
                        found.push(path);
                    }
                }
            },
        );
    }
}

type Rank = (u8, usize, usize);

fn rank(path: &str, query: &str) -> Option<Rank> {
    let name = basename(path);
    if !starts_with(name, query) {
        return None;
    }
    let dir = path.ends_with('/');
    let stem = name
        .rsplit_once('.')
        .filter(|_| !dir)
        .map_or(name, |(stem, _)| stem);
    // 输入不带扩展名时，优先同名文件，避免生成文件和更长的派生名称挤到前面。
    let class = if name.eq_ignore_ascii_case(query) {
        u8::from(dir)
    } else if stem.eq_ignore_ascii_case(query) {
        2
    } else {
        3 + u8::from(dir)
    };
    Some((
        class,
        stem.len(),
        path.bytes().filter(|&c| c == b'/').count(),
    ))
}

#[derive(Default)]
pub(super) struct Prefixes {
    // 按名称前三个字符分组，仅保存匹配器中的序号。
    seen: u32,
    buckets: HashMap<Key, Vec<u32>>,
    preview: Option<Preview>,
    preview_ranked: usize,
    // 同一查询只需给新增条目排序，查询变化后仍从对应分组的全部候选中选择。
    ranked: usize,
    best: BTreeSet<(Rank, String)>,
}

impl Prefixes {
    pub fn collect(&mut self, paths: &Injector<Original>, queries: &LatestReceiver<String>) {
        // 并行写入时，已分配序号的路径可能尚未就绪，下一次从原处接着读。
        let end = paths.injected_items();
        while self.seen < end {
            if self.seen.is_multiple_of(256) && queries.should_yield() {
                return;
            }
            let Some(item) = paths.get(self.seen) else {
                break;
            };
            if let Some(key) = key(basename(original_path(&item))) {
                self.buckets.entry(key).or_default().push(self.seen);
            }
            self.seen += 1;
        }
    }

    pub fn reset(&mut self) {
        self.ranked = 0;
        self.preview_ranked = 0;
        self.best.clear();
    }

    pub fn prepare(&mut self, query: &str, requests: &LatestSender<Preview>) {
        let Some(key) = key(query).filter(|_| !query.contains('/')) else {
            return;
        };
        if self.preview.as_ref().is_some_and(|p| p.key == key) {
            return;
        }
        let preview = Preview {
            key,
            paths: Arc::default(),
        };
        let _ = requests.send(preview.clone());
        self.preview = Some(preview);
    }

    pub fn rows(
        &mut self,
        paths: &Injector<Original>,
        query: &str,
        finished: bool,
        queries: &LatestReceiver<String>,
    ) -> Rows {
        let Some(key) = key(query).filter(|_| !query.contains('/')) else {
            return Vec::new();
        };
        // 正式扫描结束后只保留实际入索引的路径。
        if finished && self.preview.take().is_some() {
            self.reset();
        }
        let mut consider = |path: &str| {
            let Some(rank) = rank(path, query) else {
                return;
            };
            if self.best.len() == WORKSPACE_MAX_MATCHES
                && let Some((worst, last)) = self.best.last()
                && (rank, path) >= (*worst, last.as_str())
            {
                return;
            }
            self.best.insert((rank, path.to_owned()));
            if self.best.len() > WORKSPACE_MAX_MATCHES {
                self.best.pop_last();
            }
        };
        if let Some(preview) = &self.preview
            && preview.key == key
        {
            let paths = preview
                .paths
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for path in &paths[self.preview_ranked..] {
                consider(path);
            }
            self.preview_ranked = paths.len();
        }
        if let Some(bucket) = self.buckets.get(&key) {
            for &i in &bucket[self.ranked..] {
                if self.ranked.is_multiple_of(256) && queries.should_yield() {
                    return Vec::new();
                }
                if let Some(item) = paths.get(i) {
                    consider(original_path(&item));
                }
                self.ranked += 1;
            }
        }
        self.best
            .iter()
            .map(|(_, path)| (path.clone(), format_file_mention(path)))
            .collect()
    }
}
