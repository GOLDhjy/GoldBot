use std::{borrow::Cow, fs::File, io::Read, sync::Mutex};

use anyhow::Result;
use grep_regex::{ErrorKind, RegexMatcher};
use grep_searcher::{Searcher, sinks::UTF8};
use ignore::DirEntry;

use super::walk::FileWalk;

const MAX_MATCHES: usize = 300;
const MAX_LINE_CHARS: usize = 200;
const MAX_OUTPUT_BYTES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 512 * 1024;
const TRUNCATED: &str = "... (results truncated)\n";

#[derive(Debug, Default)]
pub struct SearchResult {
    pub output: String,
    pub match_count: usize,
    pub file_count: usize,
    truncated: bool,
}

impl SearchResult {
    // 各线程共用同一份配额，命中上限时立即停止，避免单个大文件撑爆输出。
    fn record(&mut self, path: &str, number: u64, line: &str, first: bool) -> bool {
        if self.truncated {
            return false;
        }
        let line = line.strip_suffix('\n').unwrap_or(line);
        let (text, suffix) = match line.char_indices().nth(MAX_LINE_CHARS) {
            Some((end, _)) => (&line[..end], "…"),
            None => (line, ""),
        };
        let row = format!("{path}:{number}: {text}{suffix}\n");
        if self.output.len() + row.len() + TRUNCATED.len() <= MAX_OUTPUT_BYTES {
            self.output.push_str(&row);
            self.match_count += 1;
            self.file_count += usize::from(first);
            if self.match_count < MAX_MATCHES {
                return true;
            }
        }
        self.truncated = true;
        self.output.push_str(TRUNCATED);
        false
    }
}

/// 对文件或目录逐行搜索，单个文件只计命中行数，同一行重复命中只输出一次。
pub fn search_files(pattern: &str, walk: FileWalk<'_>) -> Result<SearchResult> {
    let matcher = match RegexMatcher::new_line_matcher(pattern) {
        // 含换行字面量的表达式无法使用快速匹配，仍按原来的逐行语义搜索。
        Err(e) if matches!(e.kind(), ErrorKind::NotAllowed(_)) => RegexMatcher::new(pattern)?,
        other => other?,
    };
    let results = Mutex::new(Ok(SearchResult::default()));
    walk.run(|| {
        let walk = &walk;
        let results = &results;
        let matcher = matcher.clone();
        let mut searcher = Searcher::new();
        let mut buffer = Vec::new();
        move |entry: &DirEntry, relative: &str| {
            let Some(text) = read_text(entry, &mut buffer) else {
                return true;
            };
            let mut first = true;
            let mut keep_going = true;
            let sink = UTF8(|number, line: &str| {
                keep_going = !walk.stopped()
                    && results
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .is_ok_and(|hits| hits.record(relative, number, line, first));
                first = false;
                Ok(keep_going)
            });
            if let Err(error) = searcher.search_slice(&matcher, text.as_bytes(), sink) {
                *results.lock().unwrap_or_else(|e| e.into_inner()) = Err(error);
                return false;
            }
            keep_going
        }
    })?;
    let mut result = results.into_inner().unwrap_or_else(|e| e.into_inner())?;
    if result.output.is_empty() {
        result.output = "(no matches found)".to_owned();
    }
    Ok(result)
}

/// 每个线程复用有界缓冲区。先检查完整内容，避免二进制文件前半段的伪命中进入结果。
fn read_text<'a>(entry: &DirEntry, buffer: &'a mut Vec<u8>) -> Option<Cow<'a, str>> {
    // 显式指定的大文件仍查前 512 KiB，递归扫描则跳过大文件。
    if entry.depth() > 0 && entry.metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
        return None;
    }
    buffer.clear();
    File::open(entry.path())
        .ok()?
        .take(MAX_FILE_BYTES)
        .read_to_end(buffer)
        .ok()?;
    if buffer.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(buffer)
        .ok()?
        .trim_start_matches('\u{FEFF}');
    Some(if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::atomic::AtomicBool};

    use super::*;

    #[test]
    fn counts_matching_lines_and_files_with_normalized_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("src"))?;
        let file = root.join("src/角色.h");
        fs::write(&file, "\u{feff}目标1\r\n跳过\r\n目标2 目标3")?;
        fs::write(root.join("test.txt"), "目标4\n")?;
        let pattern = r"^目标\d.*$";
        let hits = search_files(pattern, FileWalk::new(root, None)?)?;
        assert_eq!((hits.match_count, hits.file_count), (3, 2));
        assert!(hits.output.contains("src/角色.h:1: 目标1\n"));
        assert!(hits.output.contains("src/角色.h:3: 目标2 目标3\n"));
        assert!(hits.output.contains("test.txt:1: 目标4\n"));
        let hits = search_files(pattern, FileWalk::new(&file, None)?)?;
        assert_eq!((hits.match_count, hits.file_count), (2, 1));
        assert_eq!(hits.output, "角色.h:1: 目标1\n角色.h:3: 目标2 目标3\n");
        let hits = search_files(r"目标1\n跳过|目标3", FileWalk::new(&file, None)?)?;
        assert_eq!(hits.output, "角色.h:3: 目标2 目标3\n");
        Ok(())
    }

    #[test]
    fn skips_binary_invalid_and_oversize_files_in_tree() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("binary"), b"needle\n\x00")?;
        fs::write(root.join("invalid"), b"needle\n\xff")?;
        let large = root.join("big");
        fs::write(
            &large,
            format!("needle\n{}", "a".repeat(MAX_FILE_BYTES as usize)),
        )?;
        let hits = search_files("needle", FileWalk::new(root, None)?)?;
        assert_eq!((hits.match_count, hits.file_count), (0, 0));
        assert_eq!(hits.output, "(no matches found)");
        let hits = search_files("needle", FileWalk::new(&large, None)?)?;
        assert_eq!(hits.output, "big:1: needle\n");
        Ok(())
    }

    #[test]
    fn parallel_results_obey_global_limits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for i in 0..8 {
            fs::write(root.join(i.to_string()), "x\n".repeat(MAX_MATCHES + 1))?;
        }
        let hits = search_files("x", FileWalk::new(root, None)?)?;
        assert_eq!(hits.match_count, MAX_MATCHES);
        assert_eq!(hits.output.lines().count(), MAX_MATCHES + 1);
        assert!(hits.output.ends_with(TRUNCATED));
        let file = root.join("long");
        fs::write(&file, format!("{}\n", "字".repeat(250)).repeat(100))?;
        let hits = search_files("字", FileWalk::new(&file, None)?)?;
        assert!(
            hits.output
                .starts_with(&format!("long:1: {}…\n", "字".repeat(MAX_LINE_CHARS)))
        );
        assert!(hits.output.len() <= MAX_OUTPUT_BYTES);
        assert!(hits.output.ends_with(TRUNCATED));
        Ok(())
    }

    #[test]
    fn invalid_pattern_and_cancellation_are_not_empty_results() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("test");
        fs::write(&file, "needle")?;
        assert!(search_files("(", FileWalk::new(&file, None)?).is_err());
        let cancel = AtomicBool::new(true);
        let result = FileWalk::new(&file, Some(&cancel)).and_then(|w| search_files("needle", w));
        assert!(result.is_err());
        Ok(())
    }
}
