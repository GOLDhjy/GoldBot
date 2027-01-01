//! 文件名与内容搜索共用遍历、剪枝、取消和时间预算。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use ignore::{
    DirEntry, WalkBuilder, WalkState,
    gitignore::{Gitignore, GitignoreBuilder},
};

use super::AdditionalDirectories;

const DEFAULT_TIMEOUT_SECS: u64 = 30;

pub(crate) struct FileWalk<'a> {
    root: PathBuf,
    rules_root: Option<PathBuf>,
    excluded: Option<PathBuf>,
    cancel: Option<&'a AtomicBool>,
    started: Instant,
    timeout: Duration,
    pattern: Option<&'a str>,
    prefix: PathBuf,
    on_scan: Option<Box<dyn Fn(usize) + Send + Sync>>,
}

impl<'a> FileWalk<'a> {
    pub fn new(path: &Path, cancel: Option<&'a AtomicBool>) -> Result<Self> {
        let timeout = crate::credentials::resolve_env("GOLDBOT_SEARCH_TIMEOUT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_TIMEOUT_SECS);
        let root = std::path::absolute(path)?;
        ensure!(
            root.try_exists()?,
            "path does not exist: {}",
            root.display()
        );
        Ok(Self {
            rules_root: None,
            excluded: None,
            root,
            cancel,
            started: Instant::now(),
            timeout: Duration::from_secs(timeout),
            pattern: None,
            prefix: PathBuf::new(),
            on_scan: None,
        })
    }

    /// 仅继承已授权根内的上级忽略规则。外部路径的审批只包含本次指定的子树。
    pub fn within(mut self, cwd: &Path, directories: &AdditionalDirectories) -> Self {
        let root = self
            .root
            .ancestors()
            .take_while(|p| directories.contains(cwd, p))
            .last()
            .unwrap_or(&self.root);
        self.rules_root = Some(root.to_owned());
        self
    }

    pub fn exclude(mut self, path: Option<PathBuf>) -> Self {
        self.excluded = path;
        self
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
    fn skip_dir(&self, root: &Path, entry: &DirEntry) -> bool {
        if entry.depth() == 0 {
            return false;
        }
        if !self.prefix.as_os_str().is_empty()
            && let Ok(rel) = entry.path().strip_prefix(root)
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
            let root = self.root.canonicalize()?;
            ensure!(
                self.rules_root.is_none() || root == self.root,
                "搜索目标路径已变化，请重新选择"
            );
            let root = root.as_path();
            let rules_root = self.rules_root.as_deref().unwrap_or(root);
            let mut builder = WalkBuilder::new(root);
            let excluded = self.excluded.clone();
            // 接管忽略文件的读取，防止遍历器自动打开父目录、全局或链接到外部的规则文件。
            builder
                .standard_filters(false)
                .hidden(true)
                .follow_links(false)
                .filter_entry(move |entry| {
                    !entry.path_is_symlink()
                        && !reparse_point(entry)
                        && !excluded.as_ref().is_some_and(|root| entry.path() == root)
                });
            builder.build_parallel().run(|| {
                let mut visit = make_visit();
                let mut rules = Vec::new();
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
                    if entry.depth() > 0
                        && ignored(rules_root, &mut rules, entry.path(), kind.is_dir())
                    {
                        return WalkState::Skip;
                    }
                    if kind.is_dir() && self.skip_dir(root, &entry) {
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
                        entry.path().strip_prefix(root).unwrap_or(entry.path())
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

#[cfg(windows)]
fn reparse_point(entry: &DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;

    // 目录联接不一定被标记为符号链接。必须在排入子目录遍历队列之前剪枝。
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    !entry
        .metadata()
        .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}

#[cfg(not(windows))]
fn reparse_point(_: &DirEntry) -> bool {
    false
}

struct Rules {
    dir: PathBuf,
    ignore: Option<Gitignore>,
    git_ignore: Option<Gitignore>,
    repository: bool,
    exclude: Option<Gitignore>,
}

impl Rules {
    fn load(dir: PathBuf) -> Self {
        let read = |name: &str| {
            let path = dir.join(name);
            if !path.symlink_metadata().is_ok_and(|m| m.is_file())
                || !path.canonicalize().is_ok_and(|p| p == path)
            {
                return None;
            }
            let mut builder = GitignoreBuilder::new(&dir);
            builder.add(path);
            builder.build().ok()
        };
        let git = dir.join(".git").symlink_metadata().ok();
        let repository = git.is_some() || dir.join(".jj").symlink_metadata().is_ok();
        Self {
            ignore: read(".ignore"),
            git_ignore: read(".gitignore"),
            exclude: git
                .filter(|m| m.is_dir())
                .and_then(|_| read(".git/info/exclude")),
            repository,
            dir,
        }
    }
}

/// 每个遍历线程仅保留当前路径的规则，跨目录时复用共同祖先。最近的嵌套仓库重置 Git 规则。
fn ignored(root: &Path, stack: &mut Vec<Rules>, path: &Path, is_dir: bool) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    while stack.last().is_some_and(|r| !parent.starts_with(&r.dir)) {
        stack.pop();
    }
    if stack.is_empty() {
        stack.push(Rules::load(root.to_owned()));
    }
    let base = &stack.last().unwrap().dir;
    if base != parent {
        let Ok(relative) = parent.strip_prefix(base) else {
            return true;
        };
        let mut current = base.clone();
        for component in relative {
            current.push(component);
            stack.push(Rules::load(current.clone()));
        }
    }
    let matches = |rule: &Gitignore| {
        let result = rule.matched(path, is_dir);
        (!result.is_none()).then(|| result.is_ignore())
    };
    if let Some(found) = stack
        .iter()
        .rev()
        .filter_map(|r| r.ignore.as_ref())
        .find_map(matches)
    {
        return found;
    }
    let Some(repo) = stack.iter().rposition(|r| r.repository) else {
        return false;
    };
    stack[repo..]
        .iter()
        .rev()
        .filter_map(|r| r.git_ignore.as_ref())
        .chain(stack[repo].exclude.as_ref())
        .find_map(matches)
        .unwrap_or(false)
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
    fn ignore_rules_stay_inside_the_approved_boundary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let workspace = base.join("project");
        let child = workspace.join("src");
        fs::create_dir_all(&child)?;
        fs::create_dir(workspace.join(".git"))?;
        fs::write(base.join(".ignore"), "outside.txt\n")?;
        fs::write(workspace.join(".gitignore"), "git.txt\n")?;
        fs::write(workspace.join(".ignore"), "project.txt\n")?;
        fs::write(child.join(".ignore"), "local.txt\n")?;
        for name in ["outside", "git", "project", "local"] {
            fs::write(child.join(format!("{name}.txt")), name)?;
        }
        let glob = |cwd: &Path| {
            let walk = FileWalk::new(&child, None)?.within(cwd, &AdditionalDirectories::default());
            glob_files("*.txt", walk)
        };
        let local = glob(&workspace)?;
        assert_eq!(local.match_count, 1, "{}", local.output);
        assert!(local.output.contains("outside.txt"));
        let external = glob(&base.join("different"))?;
        assert_eq!(external.match_count, 3, "{}", external.output);
        assert!(!external.output.contains("local.txt"));
        #[cfg(unix)]
        {
            fs::remove_file(child.join(".ignore"))?;
            std::os::unix::fs::symlink(base.join(".ignore"), child.join(".ignore"))?;
            assert_eq!(glob(&workspace)?.match_count, 2);
        }
        Ok(())
    }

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
