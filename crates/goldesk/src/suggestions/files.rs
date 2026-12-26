mod prefixes;

use std::{
    cmp::Reverse,
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};

use async_channel::{Receiver, Sender};
use goldbot_core::paths::display_path;
use ignore::{DirEntry, WalkBuilder, WalkState};
use nucleo::{
    Config, Injector, Matcher, Nucleo, Utf32Str, Utf32String,
    pattern::{Atom, AtomKind, CaseMatching, Normalization},
};

use prefixes::Prefixes;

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

// ASCII 路径直接复用匹配列。Nucleo 会按字素切分 Unicode，插入时需要保留原文。
type Original = Option<Box<str>>;

fn original_path<'a>(item: &nucleo::Item<'a, Original>) -> &'a str {
    match &item.matcher_columns[0] {
        Utf32String::Ascii(path) => path,
        Utf32String::Unicode(_) => item.data.as_deref().expect("Unicode 路径保留原文"),
    }
}

fn insert(input: &Injector<Original>, path: String) {
    let original = (!path.is_ascii()).then(|| Box::from(path.as_str()));
    input.push(original, |_, columns| columns[0] = path.into());
}

fn scan(
    cwd: &Path,
    extra: &[PathBuf],
    threads: usize,
    preview: Option<&str>,
    cancelled: impl Fn() -> bool + Sync,
    visit: impl Fn(String) + Sync,
) {
    let mut walker = WalkBuilder::new(cwd);
    for root in extra {
        walker.add(root);
    }
    let prefix = preview.map(str::to_owned);
    walker
        .hidden(false)
        // 非 Git 工作区也可能随源码带有 .gitignore。仅在 Git 仓库内启用 Git 规则。
        .require_git(true)
        .filter_entry(move |entry| {
            if [".git", ".hg", ".svn"]
                .iter()
                .any(|dir| entry.file_name().eq_ignore_ascii_case(dir))
            {
                return false;
            }
            let dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            if dir && entry.depth() > 0 && entry.path().ends_with(".goldbot/worktrees") {
                return false;
            }
            prefix
                .as_deref()
                .is_none_or(|prefix| prefixes::explore(entry, prefix))
        })
        .threads(threads)
        .build_parallel()
        .run(|| {
            Box::new(|result| {
                if cancelled() {
                    return WalkState::Quit;
                }
                let Ok(entry) = result else {
                    return WalkState::Continue;
                };
                if entry.depth() == 0 {
                    return WalkState::Continue;
                }
                let dir = entry.file_type().is_some_and(|kind| kind.is_dir());
                // 嵌套的源目录由自己的遍历负责，避免重复入索引。
                if dir && (entry.path() == cwd || extra.iter().any(|root| root == entry.path())) {
                    return WalkState::Skip;
                }
                if (dir || entry.file_type().is_some_and(|kind| kind.is_file()))
                    && let Some(mut path) = project_path(&entry, cwd)
                {
                    if cfg!(windows) {
                        path = path.replace('\\', "/");
                    }
                    if dir {
                        path.push('/');
                    }
                    visit(path);
                }
                WalkState::Continue
            })
        });
}

// 文件名中的特殊字符按字面量处理，避免把 !、^ 等解释成搜索操作符。
fn pattern(query: &str) -> String {
    let mut escaped = String::with_capacity(query.len());
    for (i, word) in query.split(' ').enumerate() {
        if i > 0 {
            escaped.push(' ');
        }
        if word.starts_with(['!', '^', '\'']) {
            escaped.push('\\');
        }
        if let Some(prefix) = word.strip_suffix('$') {
            escaped.push_str(prefix);
            escaped.push_str("\\$");
        } else {
            escaped.push_str(word);
        }
    }
    escaped
}

pub(super) struct Results {
    pub token: String,
    pub rows: Rows,
    pub done: bool,
}

type Rows = Vec<(String, String)>;

#[derive(Default)]
struct Browse {
    seen: u32,
    best: BTreeSet<(bool, bool, String)>,
}

impl Browse {
    // Ctrl+U 未输入名称时只看新增路径。即使扫描顺序变化，也优先展示主目录的内容。
    fn rows(&mut self, paths: &Injector<Original>, queries: &Receiver<String>) -> Option<Rows> {
        while let Some(item) = paths.get(self.seen) {
            if self.seen.is_multiple_of(256) && (queries.is_closed() || !queries.is_empty()) {
                return None;
            }
            self.seen += 1;
            let path = original_path(&item);
            let nested = path.trim_end_matches('/').contains('/');
            let dir = path.ends_with('/');
            if self.best.len() == MAX_MATCHES
                && let Some((deep, folder, last)) = self.best.last()
                && (nested, dir, path) >= (*deep, *folder, last.as_str())
            {
                continue;
            }
            self.best.insert((nested, dir, path.to_owned()));
            if self.best.len() > MAX_MATCHES {
                self.best.pop_last();
            }
        }
        Some(
            self.best
                .iter()
                .map(|(_, _, path)| (path.clone(), mention(path)))
                .collect(),
        )
    }
}

struct Index {
    paths: Nucleo<Original>,
    matcher: Matcher,
    query: String,
}

impl Index {
    fn new(threads: usize) -> Self {
        let config = Config::DEFAULT.match_paths();
        Self {
            paths: Nucleo::new(config.clone(), Arc::new(|| {}), Some(threads), 1),
            matcher: Matcher::new(config),
            query: String::new(),
        }
    }

    fn search(&mut self, token: &str) {
        let path = token.strip_prefix('@').unwrap_or(token).replace('\\', "/");
        let query = path.strip_prefix("./").unwrap_or(&path);
        self.paths.pattern.reparse(
            0,
            &pattern(query),
            CaseMatching::Ignore,
            Normalization::Smart,
            query.starts_with(&self.query),
        );
        self.query = query.to_owned();
    }

    fn update(
        &mut self,
        queries: &Receiver<String>,
        mut names: Rows,
        finished: bool,
        first: bool,
    ) -> (bool, Option<Rows>) {
        // 连续前缀已占满列表时，无需对所有父路径做模糊排序。
        if names.len() == MAX_MATCHES {
            return (finished, Some(names));
        }
        let status = self.paths.tick(10);
        let idle = finished && !status.running;
        if !status.changed && !idle {
            return (false, (first && !names.is_empty()).then_some(names));
        }
        let Some(rows) = self.rows(queries) else {
            return (false, None);
        };
        for row in rows {
            if !names.contains(&row) {
                names.push(row);
                if names.len() == MAX_MATCHES {
                    break;
                }
            }
        }
        (idle, Some(names))
    }

    // 名称命中优先于父目录命中。遍历全部候选，深层的同名文件也有机会排到首位。
    fn rows(&mut self, queries: &Receiver<String>) -> Option<Rows> {
        let snapshot = self.paths.snapshot();
        let pattern = snapshot.pattern().column_pattern(0);
        if pattern.atoms != self.paths.pattern.column_pattern(0).atoms {
            return None;
        }
        let name_query = !self.query.contains('/');
        // 引号中的空格属于路径。分词初筛后还要按完整字符串核对顺序和空格。
        let literal = self.query.contains(' ').then(|| {
            Atom::new(
                &self.query,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            )
        });
        let mut best = BTreeSet::new();
        let mut scratch = Vec::new();
        for (i, item) in snapshot.matched_items(..).enumerate() {
            if i.is_multiple_of(256) && (queries.is_closed() || !queries.is_empty()) {
                return None;
            }
            if let Some(atom) = &literal
                && atom
                    .score(item.matcher_columns[0].slice(..), &mut self.matcher)
                    .is_none()
            {
                continue;
            }
            let path = original_path(&item);
            let plain = path.trim_end_matches('/');
            let dir = path != plain;
            let mut rank = (4, Reverse(0), i);
            if name_query {
                let name = plain.rsplit('/').next().unwrap_or(plain);
                if let Some(score) =
                    pattern.score(Utf32Str::new(name, &mut scratch), &mut self.matcher)
                {
                    let exact = name.eq_ignore_ascii_case(&self.query);
                    rank = (
                        2 * u8::from(!exact) + u8::from(dir),
                        Reverse(score),
                        plain.bytes().filter(|&ch| ch == b'/').count(),
                    );
                }
            }
            let candidate = (rank, path);
            if best.len() < MAX_MATCHES || best.last().is_some_and(|last| candidate < *last) {
                best.insert(candidate);
                if best.len() > MAX_MATCHES {
                    best.pop_last();
                }
            }
            if !name_query && best.len() == MAX_MATCHES {
                break;
            }
        }
        Some(
            best.into_iter()
                .map(|(_, path)| (path.to_owned(), mention(path)))
                .collect(),
        )
    }
}

// 查询和结果各保留最新一条。关闭补全时发送端被释放，后台遍历和匹配一起退出。
pub(super) fn start(cwd: PathBuf, extra: Vec<PathBuf>) -> (Sender<String>, Receiver<Results>) {
    let (send, queries) = async_channel::bounded(1);
    let (output, results) = async_channel::bounded(1);
    thread::spawn(move || {
        let threads = thread::available_parallelism().map_or(1, |n| n.get().min(12));
        let preview_threads = threads.div_ceil(6);
        let walk_threads = threads.saturating_sub(preview_threads).max(1);
        let mut index = Index::new(threads);
        let input = index.paths.injector();
        thread::scope(|scope| {
            let walk = scope.spawn(|| {
                scan(
                    &cwd,
                    &extra,
                    walk_threads,
                    None,
                    || queries.is_closed(),
                    |path| insert(&input, path),
                )
            });
            let (prioritize, requests) = async_channel::bounded(1);
            let roots = (&cwd, &extra);
            scope.spawn(move || prefixes::preview(roots.0, roots.1, preview_threads, requests));
            let mut token = String::new();
            let mut idle = true;
            let mut browse = Browse::default();
            let mut prefixes = Prefixes::default();
            let mut previous = Vec::new();
            while !queries.is_closed() {
                let next = if idle {
                    queries.recv_blocking().ok()
                } else {
                    queries.try_recv().ok()
                };
                if let Some(word) = next {
                    token = word;
                    index.search(&token);
                    previous.clear();
                    prefixes.reset();
                    if !walk.is_finished() {
                        prefixes.prepare(&index.query, &prioritize);
                    }
                } else if idle {
                    break;
                }
                // 在 tick 之前检查遍历结束，避免漏掉最后一批路径。
                let finished = walk.is_finished();
                if finished {
                    prioritize.close();
                }
                prefixes.collect(&input, &queries);
                if !queries.is_empty() {
                    idle = false;
                    continue;
                }
                let rows;
                (idle, rows) = if index.query.is_empty() {
                    (finished, browse.rows(&input, &queries))
                } else {
                    let names = prefixes.rows(&input, &index.query, finished, &queries);
                    index.update(&queries, names, finished, previous.is_empty())
                };
                if let Some(rows) = rows
                    && (idle || rows != previous)
                {
                    previous.clone_from(&rows);
                    let update = Results {
                        token: token.clone(),
                        rows,
                        done: idle,
                    };
                    if output.force_send(update).is_err() {
                        break;
                    }
                }
                if !idle && queries.is_empty() {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            prioritize.close();
            queries.close();
        });
    });
    (send, results)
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

    fn query(search: &(Sender<String>, Receiver<Results>), token: &str) -> Vec<(String, String)> {
        search.0.force_send(token.into()).unwrap();
        let start = std::time::Instant::now();
        loop {
            if let Ok(update) = search.1.try_recv()
                && update.token == token
                && update.done
            {
                return update.rows;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "搜索超时 {token}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn matches(index: &mut Index, token: &str) -> Vec<(String, String)> {
        index.search(token);
        while index.paths.tick(10).running {}
        let (_send, queries) = async_channel::bounded(1);
        index.rows(&queries).unwrap()
    }

    fn indexed(paths: &[&str]) -> Index {
        let index = Index::new(2);
        let input = index.paths.injector();
        for path in paths {
            insert(&input, path.to_string());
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
        fs::write(cwd.join(".gitignore"), "private.rs\n").unwrap();
        fs::write(cwd.join("private.rs"), "").unwrap();
        fs::write(extra.join(".gitignore"), "private.rs\n").unwrap();
        fs::write(extra.join("private.rs"), "").unwrap();

        let search = start(cwd.clone(), vec![extra.clone(), cwd.join("src")]);
        let review = project_files(&cwd);
        let nested = start(tree, vec![]);
        let all = query(&search, "@");
        let shared = query(&nested, "@shared");
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(shared, [("shared.rs".into(), "@shared.rs ".into())]);
        assert_eq!(review.len(), 2);
        // 主目录是 Git 仓库，附加目录不是。相同的 .gitignore 规则只在主目录生效。
        assert!(
            all.iter()
                .any(|(path, _)| path.ends_with("外部 目录/private.rs"))
        );
        assert!(all.iter().any(|(path, _)| path == ".editorconfig"));
        assert!(all.contains(&("测试 目录/".into(), "@\"测试 目录/\" ".into())));
        assert!(
            !all.iter()
                .any(|(path, _)| path == "/" || path.ends_with("外部 目录/"))
        );
        assert!(!all.iter().any(|(path, _)| path.ends_with("ignored.rs")
            || path == "private.rs"
            || path.starts_with(".goldbot/worktrees/")
            || path.starts_with(".git/")));
        let rows = query(&search, "@shared");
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
        let mut index = indexed(&["Assets/", "src/Assets", "src/Assets2/", "Assets/Main.txt"]);
        let rows = matches(&mut index, "@assets");
        assert_eq!(rows[0].0, "src/Assets");
        assert_eq!(rows[1], ("Assets/".into(), "@Assets/ ".into()));
        assert_eq!(
            matches(&mut index, r"@src\assets2")[0],
            ("src/Assets2/".into(), "@src/Assets2/ ".into())
        );
    }

    #[test]
    fn late_exact_matches_displace_earlier_results_and_remain_searchable() {
        let mut index = Index::new(2);
        let input = index.paths.injector();
        for n in 0..FILE_LIMIT {
            insert(&input, format!("CoreMinimal.h.{n}"));
        }
        assert_eq!(matches(&mut index, "@COREMINIMAL.H").len(), MAX_MATCHES);
        let target = "Engine/Source/Runtime/Core/Public/CoreMinimal.h";
        insert(&input, target.into());
        assert_eq!(matches(&mut index, "@COREMINIMAL.H")[0].0, target);
        assert!(matches(&mut index, "@unused").is_empty());
        assert_eq!(
            matches(&mut index, r"@.\engine\source"),
            [(target.into(), format!("@{target} "))]
        );
        assert!(matches(&mut index, "@definitely-missing").is_empty());
    }

    #[test]
    fn fuzzy_match_prefers_compact_filenames_to_long_paths() {
        let mut index = indexed(&[
            "core/minimal.h",
            "CodeRendererMinimal.h",
            "src/CoreMinimal.h",
        ]);
        let rows = matches(&mut index, "@CrMnml.h");
        assert_eq!(rows[0].0, "src/CoreMinimal.h");
        assert_eq!(rows[1].0, "CodeRendererMinimal.h");
        assert_eq!(rows[2].0, "core/minimal.h");
    }

    #[test]
    fn literal_filename_and_unicode_survive_refinement_and_backspace() {
        let name = "a/!任务 👨‍💻$.rs";
        let mut index = indexed(&[name, "b/任务.rs", "c/任务.rs"]);
        assert_eq!(matches(&mut index, "@任务").len(), 3);
        assert_eq!(matches(&mut index, "@!任务 👨‍💻$")[0].0, name);
        assert_eq!(
            matches(&mut index, "@!任务 👨‍💻$.rs"),
            [(name.into(), mention(name))]
        );
        assert_eq!(matches(&mut index, "@任务").len(), 3);
    }

    #[test]
    fn quoted_spaces_match_in_order_and_browsing_includes_late_root_entries() {
        let mut index = indexed(&["a/foo bar.rs", "b/bar/foo.rs", "a/foobar.rs"]);
        let rows = matches(&mut index, "@foo bar");
        assert_eq!(rows, [("a/foo bar.rs".into(), "@\"a/foo bar.rs\" ".into())]);
        let paths = index.paths.injector();
        for n in 0..MAX_MATCHES {
            insert(&paths, format!("src/sub/{n}.rs"));
        }
        let mut browse = Browse::default();
        let (_send, queries) = async_channel::bounded(1);
        assert_eq!(browse.rows(&paths, &queries).unwrap().len(), MAX_MATCHES);
        insert(&paths, "root.txt".into());
        assert_eq!(browse.rows(&paths, &queries).unwrap()[0].0, "root.txt");
    }

    #[test]
    fn prefix_preview_respects_ignores_and_yields_to_the_complete_index() {
        let root = std::env::temp_dir().join(format!(
            "goldesk-prefix-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let target = "lib/packages/NetKit/src/NetClient.cpp";
        fs::create_dir_all(root.join("lib/packages/NetKit/src")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "NetPrivate.cpp\n").unwrap();
        fs::write(root.join(".ignore"), "NetInternal.cpp\n").unwrap();
        fs::write(root.join(target), "").unwrap();
        fs::write(root.join("NetPrivate.cpp"), "").unwrap();
        fs::write(root.join("NetInternal.cpp"), "").unwrap();

        let (_tx, queries) = async_channel::bounded(1);
        let index = Index::new(2);
        let input = index.paths.injector();
        let mut prefixes = Prefixes::default();
        let (send, requests) = async_channel::bounded(1);
        prefixes.prepare("NET", &send);
        thread::scope(|scope| {
            let worker = scope.spawn(|| prefixes::preview(&root, &[], 2, requests));
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                if prefixes
                    .rows(&input, "NET", false, &queries)
                    .iter()
                    .any(|row| row.0 == target)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            send.close();
            worker.join().unwrap();
        });
        fs::remove_dir_all(root).unwrap();
        let early = prefixes.rows(&input, "NET", false, &queries);
        assert_eq!(early[0].0, target);
        assert!(early.iter().all(|(path, _)| path.starts_with("lib/")));
        insert(&input, target.into());
        prefixes.collect(&input, &queries);
        assert_eq!(prefixes.rows(&input, "NET", false, &queries), early);
        assert_eq!(prefixes.rows(&input, "NET", true, &queries).len(), 1);
    }

    #[test]
    fn refining_a_full_prefix_list_finds_late_matches_and_prefers_the_file_stem() {
        let index = Index::new(2);
        let input = index.paths.injector();
        for n in 0..MAX_MATCHES {
            insert(&input, format!("PRT{n}.h"));
        }
        let (_tx, queries) = async_channel::bounded(1);
        let mut prefixes = Prefixes::default();
        prefixes.collect(&input, &queries);
        assert_eq!(
            prefixes.rows(&input, "prt", false, &queries).len(),
            MAX_MATCHES
        );
        for path in [
            "PRTSector.gen.cpp",
            "PRTSectorBake.cpp",
            "src/PRTSector.cpp",
            "src/PRTSector.h",
        ] {
            insert(&input, path.into());
        }
        prefixes.collect(&input, &queries);
        prefixes.reset();
        let rows = prefixes.rows(&input, "PRTSECTOR", true, &queries);
        assert_eq!(rows[0].0, "src/PRTSector.cpp");
        assert_eq!(rows[1].0, "src/PRTSector.h");
    }
}
