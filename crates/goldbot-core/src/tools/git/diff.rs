//! 标准统一差异（unified diff）的未跟踪文件头生成与变更块解析。
//! 标题生成与解析跳过共用同一约定，行号取自块头，片段字节范围直接对应原文。

use std::ops::Range;

use super::{Change, Preview};

const UNTRACKED_OLD_HEADER: &str = "/dev/null";

/// 为未跟踪文件生成标准统一差异文本，与解析器的标题跳过逻辑共用同一格式约定。
pub(super) fn untracked_unified_diff(path: &str, body: &str) -> String {
    let diff = similar::TextDiff::from_lines("", body);
    format!("{}", diff.unified_diff().header(UNTRACKED_OLD_HEADER, path))
}

fn untracked_header(path: &str) -> String {
    format!("--- {UNTRACKED_OLD_HEADER}\n+++ {path}\n")
}

/// 统一差异块头中的起始行号与行数范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSpan {
    pub start: usize,
    pub count: usize,
}

impl LineSpan {
    fn parse(s: &str) -> Option<Self> {
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        if ![start, count]
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        let start = start.parse::<usize>().ok()?;
        let count = count.parse::<usize>().ok()?;
        if count > 0 && (start == 0 || start.checked_add(count - 1).is_none()) {
            return None;
        }
        Some(Self { start, count })
    }

    /// 闭区间结束行号；当 `count == 0` 时返回 `None`。
    pub fn end(&self) -> Option<usize> {
        (self.count > 0).then(|| self.start + (self.count - 1))
    }
}

/// 从标准统一差异文本中解析出的单个变更块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// 块头（`@@ ... @@`）在原始差异文本中对应的 0 基行号。
    pub line: usize,
    /// 变更块（含块头与正文行）在原始差异文本中的 UTF-8 字节范围。
    pub bytes: Range<usize>,
    /// 变更前文件行范围。
    pub old: LineSpan,
    /// 变更后文件行范围。
    pub new: LineSpan,
}

impl DiffHunk {
    fn parse(text: &str, offset: usize, line: usize) -> Option<Self> {
        let mut lines = text[offset..].split_inclusive('\n');
        let header = lines.next()?;
        let (from, rest) = header.strip_prefix("@@ -")?.split_once(" +")?;
        let (to, suffix) = rest.trim_end_matches(['\r', '\n']).split_once(" @@")?;
        if !suffix.is_empty() && !suffix.starts_with(' ') {
            return None;
        }
        let old = LineSpan::parse(from)?;
        let new = LineSpan::parse(to)?;
        let mut end = offset + header.len();
        let (mut before, mut after) = (0, 0);
        let mut changed = false;
        for row in lines {
            match row.as_bytes()[0] {
                b'+' => {
                    changed = true;
                    after += 1;
                }
                b'-' => {
                    changed = true;
                    before += 1;
                }
                b' ' | b'\n' => {
                    before += 1;
                    after += 1;
                }
                // Git 的「文件末尾没有换行」提示可能被本地化，不占行号。
                b'\\' if row.starts_with("\\ ") => {}
                _ => break,
            }
            end += row.len();
        }
        (changed && before == old.count && after == new.count).then_some(Self {
            line,
            bytes: offset..end,
            old,
            new,
        })
    }

    /// 按字节范围从原始差异文本切出本块原文。
    pub fn slice<'a>(&self, diff: &'a str) -> &'a str {
        diff.get(self.bytes.clone()).unwrap_or_default()
    }

    /// 解析指定文件变更对应的全部有效标准统一差异变更块。
    pub fn parse_all(file: &Change, text: &str) -> Vec<Self> {
        // 未跟踪文件的统一差异使用原始路径作标题，路径本身可能含换行和伪块头。
        let skip = if file.kind == '?' {
            let header = untracked_header(&file.path);
            if text.starts_with(&header) {
                header.len()
            } else {
                0
            }
        } else {
            0
        };
        let mut offset = 0;
        let mut hunks = Vec::new();
        for (line, row) in text.split_inclusive('\n').enumerate() {
            if offset >= skip
                && row.starts_with("@@ -")
                && let Some(hunk) = Self::parse(text, offset, line)
            {
                hunks.push(hunk);
            }
            offset += row.len();
        }
        hunks
    }
}

impl Preview {
    /// 解析当前差异预览中的全部有效标准统一差异变更块。
    pub fn hunks(&self) -> Vec<DiffHunk> {
        DiffHunk::parse_all(&self.file, &self.diff)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::tools::git::{self, FileAction, tests::Repo};

    fn change(path: &str, kind: char) -> Change {
        Change {
            path: path.into(),
            staged: false,
            kind,
        }
    }

    #[test]
    fn multi_hunk_diff_tracks_lines_spans_and_no_newline_markers() {
        let file = change("目录/说明 \"草稿\"\t.md", 'M');
        let diff = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n@@ -8,2 +9 @@\n 同一行\n-末行\n\\ No newline at end of file\n";
        let hunks = DiffHunk::parse_all(&file, diff);
        assert_eq!(hunks.len(), 2);

        assert_eq!(hunks[0].line, 3);
        assert_eq!(hunks[0].old, LineSpan { start: 1, count: 1 });
        assert_eq!(hunks[0].old.end(), Some(1));
        assert_eq!(hunks[0].new, LineSpan { start: 1, count: 2 });
        assert_eq!(hunks[0].new.end(), Some(2));
        assert_eq!(
            hunks[0].slice(diff),
            "@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n"
        );

        assert_eq!(hunks[1].line, 7);
        assert_eq!(hunks[1].old, LineSpan { start: 8, count: 2 });
        assert_eq!(hunks[1].old.end(), Some(9));
        assert_eq!(hunks[1].new, LineSpan { start: 9, count: 1 });
        assert_eq!(hunks[1].new.end(), Some(9));
        assert!(
            hunks[1]
                .slice(diff)
                .contains("\\ No newline at end of file")
        );
        assert!(!hunks[1].slice(diff).contains("新行"));
    }

    #[test]
    fn localized_no_newline_marker_is_preserved_without_affecting_line_counts() {
        let file = change("src/lib.rs", 'M');
        let diff = "@@ -1,2 +1,2 @@\n-旧一\n-旧二\n\\ 文件尾没有换行符\n+新一\n+新二\n\\ 文件尾没有换行符\n";
        let hunks = DiffHunk::parse_all(&file, diff);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].line, 0);
        assert_eq!(hunks[0].slice(diff), diff);
    }

    #[test]
    fn untracked_header_skip_ignores_fake_hunks_embedded_in_path() {
        let path = "新建\n@@ -1 +1 @@\n-a\n+b\n伪标题";
        let file = change(path, '?');
        let text = untracked_unified_diff(path, "~~~\n```\n");
        let hunks = DiffHunk::parse_all(&file, &text);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old, LineSpan { start: 0, count: 0 });
        assert_eq!(hunks[0].old.end(), None);
        assert_eq!(hunks[0].new, LineSpan { start: 1, count: 2 });
        assert_eq!(hunks[0].new.end(), Some(2));
        assert_eq!(hunks[0].slice(&text), "@@ -0,0 +1,2 @@\n+~~~\n+```\n");

        // 空未跟踪文件无任何变更块。
        let empty = untracked_unified_diff(path, "");
        assert!(empty.is_empty());
        assert!(DiffHunk::parse_all(&file, &empty).is_empty());
    }

    #[test]
    fn deleted_and_zero_length_ranges_parse_cleanly() {
        let file = change("removed.txt", 'D');
        let deleted = "@@ -9 +8,0 @@\n-旧行\n";
        let hunks = DiffHunk::parse_all(&file, deleted);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old, LineSpan { start: 9, count: 1 });
        assert_eq!(hunks[0].new, LineSpan { start: 8, count: 0 });
        assert_eq!(hunks[0].new.end(), None);
    }

    #[test]
    fn malformed_binary_overflow_and_combined_diffs_return_empty() {
        let file = change("a.txt", 'M');
        for diff in [
            "",
            "Binary files a/x and b/x differ\n",
            "@@ -1 +1 @@\n",
            "@@ -1 +1 @@\n 仅上下文\n",
            "@@ -1,3 +1 @@\n-a\n+b\n",
            "@@ -0 +1 @@\n-a\n+b\n",
            "@@ -1,2 +1,2 @@invalid\n-a\n-b\n+c\n+d\n",
            "@@ -18446744073709551615,2 +1 @@\n-a\n-b\n+c\n",
            "@@@ -1 -1 +1 @@@\n--旧\n++新\n",
        ] {
            assert!(DiffHunk::parse_all(&file, diff).is_empty(), "{diff}");
        }
    }

    #[test]
    fn preview_hunks_handles_real_repo_untracked_multi_hunk_and_no_newline() {
        let repo = Repo::new();
        let root = &repo.0;
        let special = "示例 [1] #.txt";
        let file = root.join(special);

        // 未跟踪文件（无尾随换行）
        fs::write(&file, "第一行\n2\n3\n4\n5\n6\n7\n8\n9\n10\n末行").unwrap();
        let st = git::status(root).unwrap();
        let untracked = st.preview(&st.changes[0]).unwrap();
        let hunks = untracked.hunks();
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old, LineSpan { start: 0, count: 0 });
        assert_eq!(
            hunks[0].new,
            LineSpan {
                start: 1,
                count: 11
            }
        );
        assert!(hunks[0].slice(&untracked.diff).contains("+第一行"));

        // 提交后制造首尾两处独立变更并保留无尾随换行
        untracked.apply(FileAction::Stage).unwrap();
        git::status(root).unwrap().commit("init").unwrap();
        fs::write(&file, "改首行\n2\n3\n4\n5\n6\n7\n8\n9\n10\n改末行").unwrap();
        let st = git::status(root).unwrap();
        let modified = st.preview(&st.changes[0]).unwrap();
        let hunks = modified.hunks();
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].old.start, 1);
        assert!(hunks[0].slice(&modified.diff).contains("+改首行"));
        assert!(hunks[1].slice(&modified.diff).contains("+改末行"));
        assert!(hunks[1].slice(&modified.diff).contains("\\ No newline"));

        // 空未跟踪文件返回空变更块列表
        fs::write(root.join("empty.txt"), "").unwrap();
        let st = git::status(root).unwrap();
        let empty = st.changes.iter().find(|c| c.path == "empty.txt").unwrap();
        assert!(st.preview(empty).unwrap().hunks().is_empty());
    }
}
