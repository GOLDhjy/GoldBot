use std::{cmp::Reverse, collections::BinaryHeap, sync::Mutex, time::SystemTime};

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSet};
use regex::Regex;

use super::walk::FileWalk;

const MAX_GLOB_RESULTS: usize = 200;
const MAX_OUTPUT_CHARS: usize = 10_000;

#[derive(Debug)]
pub struct GlobResult {
    pub output: String,
    pub match_count: usize,
}

fn matcher(pattern: &str) -> Result<impl Fn(&str) -> bool> {
    enum Compiled {
        Paths(GlobSet),
        Unicode(Regex),
    }
    #[cfg(windows)]
    let pattern = &pattern.replace('\\', "/");
    // globset 按字节解释 ? 和字符类。涉及单个字符时，沿用按 Unicode 字符匹配的语义。
    let compiled = if pattern.contains(['?', '[']) {
        Compiled::Unicode(unicode_pattern(pattern)?)
    } else {
        ensure!(
            pattern
                .split('/')
                .all(|part| part == "**" || !part.contains("**")),
            "invalid glob pattern: ** 必须独占一个路径段"
        );
        // 保留花括号的字面含义，避免把旧模式中的文件名展开成多条路径。
        let pattern = pattern.replace('{', "[{]").replace('}', "[}]");
        let glob = GlobBuilder::new(&pattern).backslash_escape(false).build()?;
        Compiled::Paths(GlobSet::builder().add(glob).build()?)
    };
    Ok(move |path: &str| match &compiled {
        Compiled::Paths(set) => set.is_match(path),
        Compiled::Unicode(re) => re.is_match(path),
    })
}

fn unicode_pattern(pattern: &str) -> Result<Regex> {
    let mut re = String::from(r"(?s)\A");
    let mut chars = pattern.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '?' => re.push('.'),
            '*' if chars.next_if(|&(_, c)| c == '*').is_some() => {
                ensure!(
                    (i == 0 || pattern[..i].ends_with('/'))
                        && chars.peek().is_none_or(|&(_, c)| c == '/'),
                    "invalid glob pattern: ** 必须独占一个路径段"
                );
                if chars.next().is_some() {
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str(".*"),
            '[' => {
                re.push('[');
                if chars.next_if(|&(_, c)| c == '!').is_some() {
                    re.push('^');
                }
                // 首个 ] 可以是字符类的一部分。除范围分隔符外，转义所有正则元字符。
                loop {
                    let (_, c) = chars.next().context("invalid glob pattern: 缺少 ]")?;
                    re.push_str(&regex::escape(&c.to_string()));
                    if chars.next_if(|&(_, c)| c == '-').is_some() {
                        if let Some((_, end)) = chars.next_if(|&(_, c)| c != ']') {
                            re.push('-');
                            re.push_str(&regex::escape(&end.to_string()));
                        } else {
                            re.push_str(r"\-");
                        }
                    }
                    if chars.next_if(|&(_, c)| c == ']').is_some() {
                        break;
                    }
                }
                re.push(']');
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push_str(r"\z");
    Regex::new(&re).context("invalid glob pattern")
}

#[derive(Default)]
struct Matches {
    total: usize,
    // 堆顶为最旧的文件，时间相同时按路径排序，避免并行遍历导致输出顺序不稳定。
    newest: BinaryHeap<(Reverse<SystemTime>, String)>,
}

impl Matches {
    fn record(&mut self, path: &str, modified: SystemTime) {
        self.total += 1;
        let time = Reverse(modified);
        if self.newest.len() < MAX_GLOB_RESULTS {
            self.newest.push((time, path.to_owned()));
        } else if let Some(mut oldest) = self.newest.peek_mut()
            && (time, path) < (oldest.0, oldest.1.as_str())
        {
            *oldest = (time, path.to_owned());
        }
    }
}

pub fn glob_files(pattern: &str, walk: FileWalk<'_>) -> Result<GlobResult> {
    let walk = walk.include_pattern(pattern);
    let matches = matcher(pattern)?;
    let results = Mutex::new(Matches::default());
    walk.run(|| {
        |entry: &ignore::DirEntry, relative: &str| {
            if matches(relative) {
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                results
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .record(relative, modified);
            }
            true
        }
    })?;
    let Matches { total, newest } = results.into_inner().unwrap_or_else(|e| e.into_inner());

    let mut output = format!(
        "Found {total} file{} matching '{pattern}':\n",
        if total == 1 { "" } else { "s" }
    );
    for (_, path) in newest.into_sorted_vec() {
        output.push_str(&path);
        output.push('\n');
    }
    if total > MAX_GLOB_RESULTS {
        output.push_str(&format!("... ({} more files)\n", total - MAX_GLOB_RESULTS));
    }
    if output.len() > MAX_OUTPUT_CHARS {
        output.truncate(output.floor_char_boundary(MAX_OUTPUT_CHARS));
        output.push_str("\n... (output truncated)\n");
    }

    Ok(GlobResult {
        output,
        match_count: total,
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use super::*;

    #[test]
    fn keeps_recursive_patterns_and_unicode_wildcards() {
        for (pattern, path) in [
            ("*.rs", "src/lib.rs"),
            ("**/*.rs", "main.rs"),
            ("Source/**/角色*.h", "Source/AI/角色管理.h"),
            ("**/?.h", "Source/类.h"),
            ("[甲乙].h", "乙.h"),
            ("**/角色?[0-9].h", "角色甲2.h"),
            ("**/[!甲乙].h", "src/丙.h"),
            ("[]].txt", "].txt"),
            ("[a-].txt", "-.txt"),
            ("[[]abc].h", "[abc].h"),
            ("**/{one,two}/?.h", "src/{one,two}/类.h"),
            #[cfg(windows)]
            (r"Source\**\?.h", "Source/AI/类.h"),
            ("{a,b}.rs", "{a,b}.rs"),
        ] {
            assert!(matcher(pattern).unwrap()(path), "{pattern}: {path}");
        }
        assert!(!matcher("{a,b}.rs").unwrap()("a.rs"));
        assert!(!matcher("**/?.h").unwrap()("src/甲乙.h"));
        assert!(!matcher("**/[!甲乙].h").unwrap()("乙.h"));
        assert!(!matcher("**/[甲乙].h").unwrap()("src/丙.h"));
        assert!(matcher("a**.rs").is_err());
        assert!(matcher("a**?.rs").is_err());
        assert!(matcher("a/***/?.rs").is_err());
        assert!(matcher("[]").is_err());
        assert!(matcher("[abc").is_err());
    }

    #[test]
    fn lists_relative_paths_newest_first_and_respects_ignore() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("src"))?;
        fs::write(root.join(".ignore"), "ignored.rs\n")?;
        fs::write(root.join("ignored.rs"), "")?;
        fs::File::create(root.join("old.rs"))?
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
        fs::write(root.join("src/new.rs"), "")?;

        let result = glob_files("**/*.rs", FileWalk::new(root, None)?)?;
        assert_eq!(result.match_count, 2);
        assert_eq!(
            result.output,
            "Found 2 files matching '**/*.rs':\nsrc/new.rs\nold.rs\n"
        );
        Ok(())
    }

    #[test]
    fn bounded_heap_counts_all_matches_and_breaks_ties_by_path() {
        let mut matches = Matches::default();
        for i in (0..=MAX_GLOB_RESULTS).rev() {
            matches.record(&format!("{i:03}.h"), SystemTime::UNIX_EPOCH);
        }
        matches.record("new.h", SystemTime::UNIX_EPOCH + Duration::from_secs(1));

        assert_eq!(matches.total, MAX_GLOB_RESULTS + 2);
        let files = matches.newest.into_sorted_vec();
        assert_eq!(files.len(), MAX_GLOB_RESULTS);
        assert_eq!(files[0].1, "new.h");
        assert_eq!(files[1].1, "000.h");
        assert_eq!(
            files.last().unwrap().1,
            format!("{:03}.h", MAX_GLOB_RESULTS - 2)
        );
    }
}
