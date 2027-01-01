//! 只把已验证的块正文映射成显示行，原始差异继续供复制和评论使用。
use goldbot_core::git::DiffHunk;

#[derive(Debug, PartialEq)]
pub(super) enum PatchRow<'a> {
    Divider(usize),
    Code {
        old: Option<usize>,
        new: Option<usize>,
        text: &'a str,
    },
}

pub(super) fn rows<'a>(
    hunks: &'a [DiffHunk],
    patch: &'a str,
) -> impl Iterator<Item = PatchRow<'a>> {
    hunks.iter().enumerate().flat_map(move |(index, h)| {
        let mut old = h.old.start;
        let mut new = h.new.start;
        let lines = h.slice(patch).lines().skip(1).map(move |text| {
            let marker = text.as_bytes().first();
            let before = !matches!(marker, Some(b'+' | b'\\'));
            let after = !matches!(marker, Some(b'-' | b'\\'));
            let line = PatchRow::Code {
                old: before.then_some(old),
                new: after.then_some(new),
                text,
            };
            old = old.saturating_add(usize::from(before));
            new = new.saturating_add(usize::from(after));
            line
        });
        std::iter::once(PatchRow::Divider(index)).chain(lines)
    })
}

pub(super) fn empty_message(kind: char, patch: &str) -> &'static str {
    if kind == 'U' {
        return "文件存在冲突，请在外部编辑器中处理";
    }
    for line in patch.lines() {
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            return "二进制文件，无法显示文本差异";
        }
        if line.starts_with("rename from ") {
            return "文件已重命名，暂无文本差异";
        }
        if line.starts_with("old mode ") {
            return "文件权限或类型已变化，暂无文本差异";
        }
    }
    "没有可显示的文本差异"
}

#[cfg(test)]
mod tests {
    use goldbot_core::git::Change;

    use super::{DiffHunk, PatchRow::*, empty_message, rows};

    #[test]
    fn compact_rows_keep_code_looking_like_headers_and_reset_line_numbers() {
        let patch = "diff --git a/x b/x\nindex 123..456\n--- a/x\n+++ b/x\n@@ -2,2 +3,2 @@ f\n shared\n--- old\n\\ No newline at end of file\n+++ new\n@@ -10,0 +12 @@\n+@@ -1 +1 @@\n@@ -20 +22,0 @@\n-gone\n";
        let file = Change {
            path: "x".into(),
            kind: 'M',
            staged: false,
        };
        let hunks = DiffHunk::parse_all(&file, patch);
        let code = |old, new, text| Code { old, new, text };
        assert_eq!(
            rows(&hunks, patch).collect::<Vec<_>>(),
            [
                Divider(0),
                code(Some(2), Some(3), " shared"),
                code(Some(3), None, "--- old"),
                code(None, None, "\\ No newline at end of file"),
                code(None, Some(4), "+++ new"),
                Divider(1),
                code(None, Some(12), "+@@ -1 +1 @@"),
                Divider(2),
                code(Some(20), None, "-gone"),
            ]
        );
        assert_eq!(hunks[1].slice(patch), "@@ -10,0 +12 @@\n+@@ -1 +1 @@\n");
    }

    #[test]
    fn metadata_has_no_fake_hunks() {
        for (kind, patch, label) in [
            (
                'R',
                "similarity index 100%\nrename from a\nrename to b",
                "重命名",
            ),
            ('M', "old mode 100644\nnew mode 100755", "权限"),
            ('M', "Binary files a/x and b/x differ", "二进制"),
            ('?', "", "没有可显示"),
            ('U', "@@@ -1 -1 +1 @@@\n++new", "冲突"),
        ] {
            assert!(rows(&[], patch).next().is_none());
            assert!(empty_message(kind, patch).contains(label));
        }
    }
}
