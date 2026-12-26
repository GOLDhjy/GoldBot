use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Mutex,
};

use async_channel::Sender;
use goldbot_core::paths::display_path;
use ignore::{DirEntry, WalkBuilder, WalkState};

// 审查面板列出固定数量的文件。@ 只限制匹配结果，不限制参与搜索的路径。
pub const FILE_LIMIT: usize = 20_000;
const MAX_MATCHES: usize = 50;

fn project_path(entry: &DirEntry, cwd: &Path) -> Option<String> {
    // 嵌套目录从不同根扫到同一文件时，始终优先使用相对主目录的路径。
    let path = match entry.path().strip_prefix(cwd) {
        Ok(relative) => relative.to_str()?.to_owned(),
        Err(_) => display_path(entry.path()).to_str()?.to_owned(),
    };
    (!path.is_empty() && !path.contains(char::is_control)).then_some(path)
}

pub fn project_files(cwd: &Path) -> Vec<String> {
    let mut files = WalkBuilder::new(cwd)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| project_path(&entry, cwd))
        .take(FILE_LIMIT)
        .collect::<Vec<_>>();
    files.sort();
    files
}

pub(super) enum Update {
    Query(String),
    Paths(String),
    Done,
}

// 扫描和筛选分开，连续输入只需更换查询。补全关闭时接收端释放，遍历随即退出。
pub(super) fn scan(cwd: &Path, extra: &[PathBuf], send: Sender<Update>) {
    let mut walker = WalkBuilder::new(cwd);
    for root in extra {
        walker.add(root);
    }
    let batch = Mutex::new(String::new());
    walker
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| {
            // 只剪掉从外层项目遇到的存储目录。单独打开其中的工作树时仍要扫描其文件。
            if entry.depth() > 0
                && entry.path().ends_with(".goldbot/worktrees")
                && entry.file_type().is_some_and(|kind| kind.is_dir())
            {
                return false;
            }
            ![".git", ".hg", ".svn"]
                .iter()
                .any(|dir| entry.file_name().eq_ignore_ascii_case(dir))
        })
        .threads(4)
        .build_parallel()
        .run(|| {
            Box::new(|result| {
                if send.is_closed() {
                    return WalkState::Quit;
                }
                if let Ok(entry) = result
                    && entry.depth() > 0
                    && let Some(kind) = entry.file_type()
                    && (kind.is_file() || kind.is_dir())
                    && !(kind.is_dir() && extra.iter().any(|root| root == entry.path()))
                    && let Some(path) = project_path(&entry, cwd)
                {
                    let mut paths = batch.lock().unwrap();
                    if cfg!(windows) {
                        paths.push_str(&path.replace('\\', "/"));
                    } else {
                        paths.push_str(&path);
                    }
                    if kind.is_dir() {
                        paths.push('/');
                    }
                    paths.push('\n');
                    if paths.len() >= 128 * 1024 {
                        let _ = send.try_send(Update::Paths(std::mem::take(&mut *paths)));
                    }
                }
                WalkState::Continue
            })
        });
    let _ = send.try_send(Update::Paths(batch.into_inner().unwrap()));
    let _ = send.try_send(Update::Done);
}

fn subsequence(path: &str, needle: &str) -> bool {
    let mut chars = path.chars();
    needle.chars().all(|ch| chars.any(|c| c == ch))
}

// 依次比较匹配精度、文件优先级和路径深度。模糊匹配时优先短名称。
type Rank = (u8, bool, usize);

fn rank(path: &str, needle: &str) -> Option<Rank> {
    let folder = path.ends_with('/');
    let plain = path.trim_end_matches('/');
    let name = plain.rsplit('/').next()?;
    let level = if (needle.is_empty() && !plain.contains('/'))
        || (needle.contains('/') && (path == needle || plain == needle))
    {
        0
    } else if name == needle {
        1
    } else if name.starts_with(needle) {
        2
    } else if name.contains(needle) {
        3
    } else if path.contains(needle) {
        4
    } else if subsequence(name, needle) {
        return Some((5, folder, name.len()));
    } else if subsequence(path, needle) {
        return Some((6, folder, path.len()));
    } else {
        return None;
    };
    Some((
        level,
        folder,
        plain.bytes().filter(|&ch| ch == b'/').count(),
    ))
}

#[derive(Default)]
pub(super) struct Index {
    // 每批只保存一份 UTF-8 路径，换行等控制字符已由 project_path 排除。
    batches: Vec<String>,
    best: BTreeSet<(Rank, String)>,
    pub token: String,
    pub done: bool,
}

impl Index {
    pub fn update(&mut self, updates: Vec<Update>) {
        let mut start = self.batches.len();
        for update in updates {
            match update {
                Update::Query(token) => {
                    self.token = token;
                    self.best.clear();
                    start = 0;
                }
                Update::Paths(batch) => self.batches.push(batch),
                Update::Done => self.done = true,
            }
        }
        let Some(query) = self.token.strip_prefix('@') else {
            return;
        };
        let needle = query.replace('\\', "/").to_lowercase();
        let needle = needle.strip_prefix("./").unwrap_or(&needle);
        for path in self.batches[start..].iter().flat_map(|batch| batch.lines()) {
            let Some(score) = rank(&path.to_lowercase(), needle) else {
                continue;
            };
            if self.best.len() == MAX_MATCHES
                && let Some((worst, last)) = self.best.last()
                && (score, path) >= (*worst, last.as_str())
            {
                continue;
            }
            self.best.insert((score, path.to_owned()));
            if self.best.len() > MAX_MATCHES {
                self.best.pop_last();
            }
        }
    }

    pub fn rows(&self) -> Vec<(String, String)> {
        self.best
            .iter()
            .map(|(_, name)| (name.clone(), mention(name)))
            .collect()
    }
}

pub(super) fn mention(path: &str) -> String {
    if path.contains(char::is_whitespace) || path.contains(['"', '\\']) {
        let quoted = serde_json::to_string(path).unwrap_or_else(|_| path.to_owned());
        format!("@{quoted} ")
    } else {
        format!("@{path} ")
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn scanned(cwd: &Path, extra: &[PathBuf]) -> Index {
        let (send, changes) = async_channel::unbounded();
        scan(cwd, extra, send);
        let mut index = Index::default();
        while let Ok(update) = changes.try_recv() {
            index.update(vec![update]);
        }
        index
    }

    #[test]
    fn mentions_disambiguate_overlapping_roots_and_skip_ignored_files() {
        let root = std::env::temp_dir().join(format!(
            "goldesk-mentions-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let cwd = root.join("主项目");
        let extra = root.join("外部 目录");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::create_dir_all(cwd.join("测试 目录")).unwrap();
        fs::create_dir(&extra).unwrap();
        fs::write(cwd.join("src/shared.rs"), "").unwrap();
        fs::write(cwd.join("other.rs"), "").unwrap();
        fs::write(cwd.join(".git/shared.rs"), "").unwrap();
        fs::write(cwd.join(".editorconfig"), "").unwrap();
        let tree = cwd.join(".goldbot/worktrees/branch");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("shared.rs"), "").unwrap();
        fs::write(extra.join("shared.rs"), "").unwrap();
        fs::write(extra.join(".ignore"), "ignored.rs\n").unwrap();
        fs::write(extra.join("ignored.rs"), "").unwrap();
        fs::write(extra.join(".gitignore"), "private.rs\n").unwrap();
        fs::write(extra.join("private.rs"), "").unwrap();

        let mut index = scanned(&cwd, &[extra.clone(), cwd.join("src")]);
        let review = project_files(&cwd);
        let mut nested = scanned(&tree, &[]);
        fs::remove_dir_all(&root).unwrap();

        nested.update(vec![Update::Query("@shared".into())]);
        assert_eq!(nested.rows(), [("shared.rs".into(), "@shared.rs ".into())]);
        assert_eq!(review.len(), 2);
        assert!(index.done);
        index.update(vec![Update::Query("@".into())]);
        let all = index.rows();
        assert!(all.iter().any(|(path, _)| path == ".editorconfig"));
        assert!(all.contains(&("测试 目录/".into(), "@\"测试 目录/\" ".into())));
        assert!(
            !all.iter()
                .any(|(path, _)| path == "/" || path.ends_with("外部 目录/"))
        );
        assert!(!all.iter().any(|(path, _)| path.ends_with("ignored.rs")
            || path.ends_with("private.rs")
            || path.starts_with(".goldbot/worktrees/")
            || path.starts_with(".git/")));
        index.update(vec![Update::Query("@shared".into())]);
        let rows = index.rows();
        let absolute = display_path(&extra.join("shared.rs"))
            .to_string_lossy()
            .replace('\\', "/");
        let insert = format!("@{} ", serde_json::to_string(&absolute).unwrap());
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&("src/shared.rs".into(), "@src/shared.rs ".into())));
        assert!(rows.contains(&(absolute, insert)));
    }

    #[test]
    fn folders_keep_the_trailing_slash_and_rank_after_equally_good_files() {
        let mut index = Index::default();
        index.update(vec![
            Update::Paths("Assets/\nsrc/Assets\nsrc/Assets2/\nAssets/Main.txt\n".into()),
            Update::Query("@assets".into()),
        ]);
        let rows = index.rows();
        assert_eq!(rows[0].0, "src/Assets");
        assert_eq!(rows[1], ("Assets/".into(), "@Assets/ ".into()));
        index.update(vec![Update::Query(r"@src\assets2".into())]);
        assert_eq!(
            index.rows()[0],
            ("src/Assets2/".into(), "@src/Assets2/ ".into())
        );
    }

    #[test]
    fn late_exact_matches_displace_earlier_results_and_remain_searchable() {
        let mut index = Index::default();
        let early = (0..FILE_LIMIT)
            .map(|n| format!("CoreMinimal.h.{n}\n"))
            .collect();
        index.update(vec![
            Update::Query("@COREMINIMAL.H".into()),
            Update::Paths(early),
        ]);
        assert_eq!(index.rows().len(), MAX_MATCHES);
        assert!(!index.done);

        let target = "Engine/Source/Runtime/Core/Public/CoreMinimal.h";
        index.update(vec![Update::Paths(format!("{target}\n")), Update::Done]);
        assert_eq!(index.rows()[0].0, target);
        index.update(vec![
            Update::Query("@unused".into()),
            Update::Query(r"@.\engine\source".into()),
        ]);
        assert_eq!(index.rows(), [(target.into(), format!("@{target} "))]);
        index.update(vec![Update::Query("@definitely-missing".into())]);
        assert!(index.rows().is_empty());
        assert!(index.done);
    }

    #[test]
    fn fuzzy_match_prefers_compact_filenames_to_long_paths() {
        let mut index = Index::default();
        index.update(vec![
            Update::Paths("core/minimal.h\nCodeRendererMinimal.h\nsrc/CoreMinimal.h\n".into()),
            Update::Query("@CrMnml.h".into()),
        ]);
        let rows = index.rows();
        assert_eq!(rows[0].0, "src/CoreMinimal.h");
        assert_eq!(rows[1].0, "CodeRendererMinimal.h");
        assert_eq!(rows[2].0, "core/minimal.h");
    }
}
