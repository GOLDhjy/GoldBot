//! 文件名与内容搜索共用遍历、剪枝、取消和时间预算。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use ignore::{DirEntry, WalkBuilder, WalkState};

const DEFAULT_TIMEOUT_SECS: u64 = 30;

pub(crate) struct FileWalk<'a> {
    root: PathBuf,
    cancel: Option<&'a AtomicBool>,
    started: Instant,
    timeout: Duration,
    pattern: Option<&'a str>,
    prefix: PathBuf,
    on_scan: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl<'a> FileWalk<'a> {
    pub fn new(path: &Path, cancel: Option<&'a AtomicBool>) -> Result<Self> {
        let timeout = crate::agent::credentials::resolve_env("GOLDBOT_SEARCH_TIMEOUT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        let root = std::path::absolute(path)?;
        ensure!(
            root.try_exists()?,
            "path does not exist: {}",
            root.display()
        );
        Ok(Self {
            root,
            cancel,
            started: Instant::now(),
            timeout: Duration::from_secs(timeout),
            pattern: None,
            prefix: PathBuf::new(),
            on_scan: None,
        })
    }

    pub fn include_pattern(mut self, pattern: &'a str) -> Self {
        // 只用第一个通配符之前的完整目录段剪枝，匹配时仍相对于原始根目录。
        if let Some(parent) = Path::new(pattern).parent() {
            self.prefix = parent
                .iter()
                .take_while(|part| !part.to_string_lossy().contains(['*', '?', '[']))
                .collect();
        }
        self.pattern = Some(pattern);
        self
    }

    pub fn on_scan(mut self, report: Option<Box<dyn Fn(usize) + Send + Sync>>) -> Self {
        self.on_scan = report;
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn stopped(&self) -> bool {
        self.cancelled() || self.started.elapsed() >= self.timeout
    }

    // 显式指定 path 或模式中的目录名可查生成物。普通项目的 Content 目录照常遍历。
    fn skip_dir(&self, entry: &DirEntry) -> bool {
        if entry.depth() == 0 {
            return false;
        }
        if !self.prefix.as_os_str().is_empty()
            && let Ok(rel) = entry.path().strip_prefix(&self.root)
            && !rel.starts_with(&self.prefix)
            && !self.prefix.starts_with(rel)
        {
            return true;
        }
        let Some(name) = entry.file_name().to_str() else {
            return false;
        };
        let Some(parent) = entry.path().parent() else {
            return false;
        };
        let generated = match name {
            "node_modules" => true,
            "target" => entry.depth() == 1 || parent.join("Cargo.toml").is_file(),
            "Binaries" | "Saved" | "Intermediate" | "DerivedDataCache" => {
                entry.depth() == 1 || unreal_root(parent)
            }
            "Content" => {
                !self
                    .pattern
                    .is_some_and(|p| p.ends_with(".uasset") || p.ends_with(".umap"))
                    && unreal_root(parent)
            }
            _ => false,
        };
        generated
            && !self
                .pattern
                .is_some_and(|p| p.split(std::path::is_separator).any(|part| part == name))
    }

    /// 每个线程独立创建匹配器或缓冲区。回调返回 false 表示结果已足够。
    pub fn run<F>(&self, mut make_visit: impl FnMut() -> F) -> Result<()>
    where
        F: FnMut(&DirEntry, &str) -> bool + Send,
    {
        let scanned = AtomicUsize::new(0);
        let last_report = AtomicUsize::new(0);
        if !self.stopped() {
            WalkBuilder::new(&self.root).build_parallel().run(|| {
                let mut visit = make_visit();
                let scanned = &scanned;
                let last_report = &last_report;
                Box::new(move |result| {
                    if self.stopped() {
                        return WalkState::Quit;
                    }
                    let Ok(entry) = result else {
                        return WalkState::Continue;
                    };
                    let Some(kind) = entry.file_type() else {
                        return WalkState::Continue;
                    };
                    if kind.is_dir() && self.skip_dir(&entry) {
                        return WalkState::Skip;
                    }
                    if !kind.is_file() {
                        return WalkState::Continue;
                    }
                    let count = scanned.fetch_add(1, Ordering::Relaxed) + 1;
                    if let Some(report) = &self.on_scan {
                        // 多线程合并进度，每秒最多一次，仅报告数量，不传路径和文件内容。
                        let second = self.started.elapsed().as_secs() as usize;
                        if last_report.fetch_max(second, Ordering::Relaxed) < second {
                            report(count);
                        }
                    }
                    let rel = if entry.depth() == 0 {
                        Path::new(entry.file_name())
                    } else {
                        entry
                            .path()
                            .strip_prefix(&self.root)
                            .unwrap_or(entry.path())
                    };
                    let path = rel
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/");
                    if visit(&entry, &path) {
                        WalkState::Continue
                    } else {
                        WalkState::Quit
                    }
                })
            });
        }
        ensure!(!self.cancelled(), "文件搜索已取消");
        ensure!(
            self.started.elapsed() < self.timeout,
            "文件搜索超时（{} 秒，已遍历 {} 个文件），请缩小 path 范围后重试",
            self.timeout.as_secs(),
            scanned.into_inner()
        );
        Ok(())
    }
}

fn unreal_root(path: &Path) -> bool {
    if path.ends_with("Engine") && path.join("Source/Runtime").is_dir() {
        return true;
    }
    path.read_dir().is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|e| {
                matches!(
                    e.path().extension().and_then(|ext| ext.to_str()),
                    Some("uproject" | "uplugin")
                )
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::tools::glob::glob_files;

    #[test]
    fn progress_is_throttled_and_cancellation_stops_a_live_walk() -> Result<()> {
        use std::sync::Arc;
        let dir = tempfile::tempdir()?;
        for i in 0..64 {
            fs::write(dir.path().join(format!("{i}.rs")), "")?;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let reports = Arc::new(AtomicUsize::new(0));
        let mut walk = FileWalk::new(dir.path(), Some(&cancelled))?;
        walk.started -= Duration::from_secs(1);
        let stop = cancelled.clone();
        let calls = reports.clone();
        let walk = walk.on_scan(Some(Box::new(move |count| {
            assert!(count > 0);
            calls.fetch_add(1, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
        })));
        assert!(
            glob_files("*.rs", walk)
                .unwrap_err()
                .to_string()
                .contains("取消")
        );
        assert_eq!(reports.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn prunes_nested_generated_and_unreal_directories_unless_requested() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for name in [
            "Game/Example.uproject",
            "Game/Content/Actors/Level.uasset",
            "Game/Intermediate/Build/Auto.h",
            "Game/Plugins/Test/Test.uplugin",
            "Game/Plugins/Test/Content/Demo.uasset",
            "Game/Source/Foo.h",
            "Web/Content/main.html",
            "Web/node_modules/foo/index.js",
            "src/Intermediate/parser.rs",
            "src/target/cpu.rs",
        ] {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, "")?;
        }
        let result = glob_files("**/*", FileWalk::new(root, None)?)?;
        assert_eq!(result.match_count, 6, "{}", result.output);
        assert!(result.output.contains("src/target/cpu.rs"));
        assert!(result.output.contains("src/Intermediate/parser.rs"));
        assert!(result.output.contains("Web/Content/main.html"));
        assert!(result.output.contains("Game/Source/Foo.h"));
        for (pattern, count) in [
            ("**/*.uasset", 2),
            ("Game/Content/**/*", 1),
            ("**/Intermediate/**/*.h", 1),
            #[cfg(windows)]
            (r"Game\Intermediate\**\*.h", 1),
            #[cfg(windows)]
            (r"Game\Content\**\*", 1),
        ] {
            assert_eq!(
                glob_files(pattern, FileWalk::new(root, None)?)?.match_count,
                count
            );
        }
        let walk = FileWalk::new(&root.join("Game/Intermediate"), None)?;
        assert_eq!(glob_files("**/*.h", walk)?.match_count, 1);
        let walk = FileWalk::new(root, None)?.include_pattern("Game/Source/**/*.h");
        walk.run(|| {
            |_, path| {
                assert!(path.starts_with("Game/") || !path.contains('/'));
                true
            }
        })?;
        Ok(())
    }

    #[test]
    fn deadline_and_cancellation_are_not_empty_successes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut walk = FileWalk::new(dir.path(), None)?;
        walk.timeout = Duration::ZERO;
        assert!(
            glob_files("*", walk)
                .unwrap_err()
                .to_string()
                .contains("超时")
        );
        let cancelled = AtomicBool::new(true);
        let walk = FileWalk::new(dir.path(), Some(&cancelled))?;
        assert!(
            glob_files("*", walk)
                .unwrap_err()
                .to_string()
                .contains("取消")
        );
        Ok(())
    }
}
