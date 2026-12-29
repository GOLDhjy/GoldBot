//! 只识别当前文件预览中的标准统一差异。行号取自块头，片段直接切原文。
use std::ops::Range;

use goldbot_core::git::Change;

use super::super::fenced;

const MAX_BYTES: usize = 4096;
const MAX_LINES: usize = 80;

struct Span {
    start: usize,
    count: usize,
}

impl Span {
    fn parse(s: &str) -> Option<Self> {
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        if ![start, count]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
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

    fn label(&self) -> String {
        match self.count {
            0 => format!("{}（0 行）", self.start),
            1 => self.start.to_string(),
            n => format!("{}–{}", self.start, self.start + (n - 1)),
        }
    }
}

pub(super) struct Hunk {
    pub(super) line: usize,
    bytes: Range<usize>,
    old: Span,
    new: Span,
}

impl Hunk {
    fn parse(text: &str, offset: usize, line: usize) -> Option<Self> {
        let mut lines = text[offset..].split_inclusive('\n');
        let header = lines.next()?;
        let (from, rest) = header.strip_prefix("@@ -")?.split_once(" +")?;
        let (to, suffix) = rest.trim_end_matches(['\r', '\n']).split_once(" @@")?;
        if !suffix.is_empty() && !suffix.starts_with(' ') {
            return None;
        }
        let old = Span::parse(from)?;
        let new = Span::parse(to)?;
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

    pub(super) fn quote(&self, file: &Change, text: &str) -> String {
        let source = if file.staged {
            "已暂存"
        } else {
            "工作区（未暂存）"
        };
        let path = serde_json::Value::from(file.path.as_str());
        let chunk = &text[self.bytes.clone()];
        let limit = chunk
            .split_inclusive('\n')
            .take(MAX_LINES)
            .map(str::len)
            .sum::<usize>();
        let end = chunk.floor_char_boundary(limit.min(MAX_BYTES));
        let note = if end < chunk.len() {
            "（片段已截断）\n"
        } else {
            ""
        };
        let patch = fenced("review.diff", chunk[..end].trim_end_matches('\n'));
        format!(
            "Git · {source} · {path} · 旧 {} → 新 {}\n{patch}{note}评论：",
            self.old.label(),
            self.new.label(),
        )
    }
}

pub(super) fn parse(file: &Change, text: &str) -> Vec<Hunk> {
    // 未跟踪文件的统一差异使用原始路径作标题，路径本身可能含换行和伪块头。
    let skip = if file.kind == '?' {
        "--- /dev/null\n+++ ".len() + file.path.len() + 1
    } else {
        0
    };
    let mut offset = 0;
    let mut hunks = Vec::new();
    for (line, row) in text.split_inclusive('\n').enumerate() {
        if offset >= skip
            && row.starts_with("@@ -")
            && let Some(hunk) = Hunk::parse(text, offset, line)
        {
            hunks.push(hunk);
        }
        offset += row.len();
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> Change {
        Change {
            path: "目录/说明 \"草稿\"\t.md".into(),
            staged: false,
            kind: 'M',
        }
    }

    #[test]
    fn ranges_follow_the_header_and_body_not_the_file_name() {
        let mut file = file();
        let diff = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n@@ -8,2 +9 @@\n 同一行\n-末行\n\\ No newline at end of file\n";
        let hunks = parse(&file, diff);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].line, 3);
        assert_eq!(
            hunks[0].quote(&file, diff),
            "Git · 工作区（未暂存） · \"目录/说明 \\\"草稿\\\"\\t.md\" · 旧 1 → 新 1–2\n~~~diff\n@@ -1 +1,2 @@ 方法\n-旧行\n+新行\n+@@ -2 +2 @@\n~~~\n评论："
        );
        file.staged = true;
        let quote = hunks[1].quote(&file, diff);
        assert!(quote.starts_with("Git · 已暂存"));
        assert!(quote.contains("旧 8–9 → 新 9"));
        assert!(quote.contains("-末行\n\\ No newline at end of file"));
        assert!(!quote.contains("新行"));
    }

    #[test]
    fn zero_length_ranges_and_embedded_fences() {
        let mut file = file();
        file.kind = '?';
        file.path = "新建\n@@ -1 +1 @@\n-a\n+b\n伪标题".into();
        let text = format!(
            "--- /dev/null\n+++ {}\n@@ -0,0 +1,2 @@\n+~~~\n+```\n",
            file.path
        );
        let hunks = parse(&file, &text);
        assert_eq!(hunks.len(), 1);
        let quote = hunks[0].quote(&file, &text);
        assert!(quote.contains("旧 0（0 行） → 新 1–2"));
        assert!(quote.contains("\n~~~~diff\n"));
        assert!(quote.ends_with("\n~~~~\n评论："));
        let deleted = "@@ -9 +8,0 @@\n-旧行\n";
        file.kind = 'D';
        assert!(
            parse(&file, deleted)[0]
                .quote(&file, deleted)
                .contains("旧 9 → 新 8（0 行）")
        );
    }

    #[test]
    fn malformed_binary_and_combined_diffs_have_no_actions() {
        for diff in [
            "",
            "Binary files a/x and b/x differ\n",
            "@@ -1 +1 @@\n",
            "@@ -1 +1 @@\n 仅上下文\n",
            "@@ -1,3 +1 @@\n-a\n+b\n",
            "@@ -0 +1 @@\n-a\n+b\n",
            "@@ -18446744073709551615,2 +1 @@\n-a\n-b\n+c\n",
            "@@@ -1 -1 +1 @@@\n--旧\n++新\n",
        ] {
            assert!(parse(&file(), diff).is_empty(), "{diff}");
        }
    }

    #[test]
    fn truncation_keeps_utf8_and_closes_the_fence() {
        for diff in [
            format!("@@ -0,0 +1 @@\n+{}尾部\n", "码".repeat(MAX_BYTES)),
            format!("@@ -0,0 +1,81 @@\n{}+尾部\n", "+行\n".repeat(80)),
        ] {
            let quote = parse(&file(), &diff)[0].quote(&file(), &diff);
            assert!(quote.contains("片段已截断"));
            assert!(!quote.contains("尾部"));
            assert!(quote.ends_with("\n~~~\n（片段已截断）\n评论："));
        }
    }
}
