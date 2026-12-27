//! 移植自 Pi coding-agent (`edit-diff.ts`) 的精确/模糊文本替换算法。
//! 保留 UTF-8 BOM 与未改动区域的原始换行符，支持单次调用中的多处非重叠替换。

use anyhow::{Result, anyhow, bail, ensure};
use unicode_normalization::UnicodeNormalization;

use crate::types::TextEdit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextReplacement {
    pub match_index: usize,
    pub match_length: usize,
    pub new_text: String,
}

#[derive(Debug, Clone)]
struct MatchedEdit {
    edit_index: usize,
    match_index: usize,
    match_length: usize,
    new_text: String,
}

#[derive(Debug, Clone, Copy)]
struct LineSpan {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy)]
struct FuzzyMatch {
    index: usize,
    match_length: usize,
    used_fuzzy_match: bool,
}

/// 拆分可能存在的前导 UTF-8 BOM。模型传参不会包含不可见的 BOM，匹配前须先剥离。
pub(crate) fn split_bom(content: &str) -> (&str, &str) {
    if let Some(rest) = content.strip_prefix('\u{feff}') {
        ("\u{feff}", rest)
    } else {
        ("", content)
    }
}

/// 将 CRLF 与孤立 CR 统一规范为 LF，供匹配阶段使用。
pub(crate) fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 模糊匹配规范化（与 Pi `normalizeForFuzzyMatch` 保持一致）：
/// - Unicode NFKC 规范化
/// - 去除每行行尾空白
/// - 智能单/双引号归一为 ASCII 引号
/// - 各类 Unicode 连字符/破折号/减号归一为 `-`
/// - 特殊 Unicode 空格归一为普通空格
pub(crate) fn normalize_for_fuzzy_match(text: &str) -> String {
    let nfkc: String = text.nfkc().collect();
    let trimmed = nfkc
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    trimmed
        .chars()
        .map(|ch| match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            _ => ch,
        })
        .collect()
}

/// 将在 `normalize_to_lf(original_content)` 空间中匹配出的替换区间回写到 `original_content`。
/// 未被替换的区域保留原始字节与换行符；新文本内的换行采用替换起始行的换行风格。
pub(crate) fn apply_replacements_to_original(
    original_content: &str,
    replacements: &[TextReplacement],
) -> String {
    // 只有 CRLF 在规范化时会缩短 1 字节：原文本位于 p 的第 n 个 CRLF 的 LF 在规范文本中位于 p - n。
    let mut crlf_before = 0usize;
    let mut next_crlf = original_content.find("\r\n");
    let mut to_original = |offset: usize| -> usize {
        while let Some(pos) = next_crlf
            && pos - crlf_before < offset
        {
            crlf_before += 1;
            next_crlf = original_content[pos + 2..]
                .find("\r\n")
                .map(|rel| pos + 2 + rel);
        }
        offset + crlf_before
    };

    let mut out = String::with_capacity(original_content.len());
    let mut ends_with_cr = false;
    let mut push = |part: &str| {
        if part.is_empty() {
            return;
        }
        // 避免前段末尾的孤立 CR 与后段开头的 LF 合并成单个 CRLF，导致写回文件少一行。
        if ends_with_cr && part.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(part);
        ends_with_cr = part.ends_with('\r');
    };

    let mut position = 0usize;
    for replacement in replacements {
        let start = to_original(replacement.match_index);
        push(&original_content[position..start]);
        let ending = get_line_ending_at(original_content, start);
        if ending == "\n" {
            push(&replacement.new_text);
        } else {
            push(&replacement.new_text.replace('\n', ending));
        }
        position = to_original(replacement.match_index + replacement.match_length);
    }
    push(&original_content[position..]);
    out
}

fn get_line_ending_at(content: &str, offset: usize) -> &'static str {
    let line_feed = content[offset..]
        .find('\n')
        .map(|rel| offset + rel)
        .or_else(|| content[..offset].rfind('\n'));
    let Some(lf) = line_feed else {
        return if content.contains('\r') { "\r" } else { "\n" };
    };
    if lf > 0 && content.as_bytes()[lf - 1] == b'\r' {
        "\r\n"
    } else {
        "\n"
    }
}

/// 按 `\n` 切分行区间（始终包含末行，哪怕规范化后为空），保证行尾空白剥离前后行数一致。
fn get_line_spans(content: &str) -> Vec<LineSpan> {
    let mut spans = Vec::new();
    let mut start = 0usize;
    for (idx, _) in content.match_indices('\n') {
        spans.push(LineSpan {
            start,
            end: idx + 1,
        });
        start = idx + 1;
    }
    spans.push(LineSpan {
        start,
        end: content.len(),
    });
    spans
}

fn get_replacement_line_range(
    lines: &[LineSpan],
    replacement: &TextReplacement,
) -> Result<(usize, usize)> {
    let replacement_start = replacement.match_index;
    let replacement_end = replacement.match_index + replacement.match_length;

    let start_line = lines
        .iter()
        .position(|line| replacement_start >= line.start && replacement_start < line.end)
        .ok_or_else(|| anyhow!("Replacement range is outside the base content."))?;

    let mut end_line = start_line;
    while end_line < lines.len() && lines[end_line].end < replacement_end {
        end_line += 1;
    }
    ensure!(
        end_line < lines.len(),
        "Replacement range is outside the base content."
    );
    Ok((start_line, end_line + 1))
}

fn apply_replacements(content: &str, replacements: &[TextReplacement], offset: usize) -> String {
    let mut result = String::with_capacity(content.len());
    let mut pos = 0usize;
    for replacement in replacements {
        let start = replacement.match_index - offset;
        result.push_str(&content[pos..start]);
        result.push_str(&replacement.new_text);
        pos = start + replacement.match_length;
    }
    result.push_str(&content[pos..]);
    result
}

/// 当存在模糊匹配时，将规范空间内的替换区间扩展到其触及的整行，再映射回 `original_content`，
/// 从而仅重写受影响的行，其余未改动行保留原始字节。
fn widen_replacements_to_lines(
    original_content: &str,
    base_content: &str,
    replacements: &[TextReplacement],
) -> Result<Vec<TextReplacement>> {
    let original_lines = get_line_spans(original_content);
    let base_lines = get_line_spans(base_content);
    ensure!(
        original_lines.len() == base_lines.len(),
        "Cannot preserve unchanged lines because the base content has a different line count."
    );

    struct LineGroup {
        start_line: usize,
        end_line: usize,
        replacements: Vec<TextReplacement>,
    }

    let mut sorted = replacements.to_vec();
    sorted.sort_by_key(|r| r.match_index);

    let mut groups: Vec<LineGroup> = Vec::new();
    for replacement in sorted {
        let (start_line, end_line) = get_replacement_line_range(&base_lines, &replacement)?;
        if let Some(current) = groups.last_mut()
            && start_line < current.end_line
        {
            current.end_line = current.end_line.max(end_line);
            current.replacements.push(replacement);
            continue;
        }
        groups.push(LineGroup {
            start_line,
            end_line,
            replacements: vec![replacement],
        });
    }

    Ok(groups
        .into_iter()
        .map(|group| {
            let group_start = base_lines[group.start_line].start;
            let group_end = base_lines[group.end_line - 1].end;
            let original_start = original_lines[group.start_line].start;
            let original_end = original_lines[group.end_line - 1].end;
            TextReplacement {
                match_index: original_start,
                match_length: original_end - original_start,
                new_text: apply_replacements(
                    &base_content[group_start..group_end],
                    &group.replacements,
                    group_start,
                ),
            }
        })
        .collect())
}

fn fuzzy_find_text(content: &str, old_text: &str) -> Option<FuzzyMatch> {
    if let Some(index) = content.find(old_text) {
        return Some(FuzzyMatch {
            index,
            match_length: old_text.len(),
            used_fuzzy_match: false,
        });
    }
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if fuzzy_old_text.is_empty() {
        return None;
    }
    let index = fuzzy_content.find(&fuzzy_old_text)?;
    Some(FuzzyMatch {
        index,
        match_length: fuzzy_old_text.len(),
        used_fuzzy_match: true,
    })
}

fn count_occurrences(content: &str, old_text: &str) -> usize {
    let fuzzy_content = normalize_for_fuzzy_match(content);
    let fuzzy_old_text = normalize_for_fuzzy_match(old_text);
    if fuzzy_old_text.is_empty() {
        content.matches(old_text).count()
    } else {
        fuzzy_content.matches(&fuzzy_old_text).count()
    }
}

fn not_found_error(path: &str, edit_index: usize, total_edits: usize) -> anyhow::Error {
    if total_edits == 1 {
        anyhow!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines."
        )
    } else {
        anyhow!(
            "Could not find edits[{edit_index}] in {path}. The oldText must match exactly including all whitespace and newlines."
        )
    }
}

fn duplicate_error(
    path: &str,
    edit_index: usize,
    total_edits: usize,
    occurrences: usize,
) -> anyhow::Error {
    if total_edits == 1 {
        anyhow!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
        )
    } else {
        anyhow!(
            "Found {occurrences} occurrences of edits[{edit_index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
        )
    }
}

fn empty_old_text_error(path: &str, edit_index: usize, total_edits: usize) -> anyhow::Error {
    if total_edits == 1 {
        anyhow!("oldText must not be empty in {path}.")
    } else {
        anyhow!("edits[{edit_index}].oldText must not be empty in {path}.")
    }
}

fn no_change_error(path: &str, total_edits: usize) -> anyhow::Error {
    if total_edits == 1 {
        anyhow!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        )
    } else {
        anyhow!("No changes made to {path}. The replacements produced identical content.")
    }
}

/// 在已规范化为 LF 的文本上执行一批基于原文件的非重叠替换。
pub(crate) fn apply_edits_to_normalized_content(
    normalized_content: &str,
    edits: &[TextEdit],
    path: &str,
) -> Result<(String, Vec<TextReplacement>)> {
    ensure!(
        !edits.is_empty(),
        "Edit tool input is invalid. edits must contain at least one replacement."
    );
    let normalized_edits: Vec<(String, String)> = edits
        .iter()
        .map(|edit| {
            (
                normalize_to_lf(&edit.old_text),
                normalize_to_lf(&edit.new_text),
            )
        })
        .collect();
    let total = normalized_edits.len();

    for (i, (old_text, _)) in normalized_edits.iter().enumerate() {
        if old_text.is_empty() {
            return Err(empty_old_text_error(path, i, total));
        }
    }

    let used_fuzzy_match = normalized_edits.iter().any(|(old_text, _)| {
        fuzzy_find_text(normalized_content, old_text).is_some_and(|m| m.used_fuzzy_match)
    });
    let fuzzy_base;
    let replacement_base: &str = if used_fuzzy_match {
        fuzzy_base = normalize_for_fuzzy_match(normalized_content);
        &fuzzy_base
    } else {
        normalized_content
    };

    let mut matched: Vec<MatchedEdit> = Vec::with_capacity(total);
    for (i, (old_text, new_text)) in normalized_edits.iter().enumerate() {
        let Some(found) = fuzzy_find_text(replacement_base, old_text) else {
            return Err(not_found_error(path, i, total));
        };
        let occurrences = count_occurrences(replacement_base, old_text);
        if occurrences > 1 {
            return Err(duplicate_error(path, i, total, occurrences));
        }
        matched.push(MatchedEdit {
            edit_index: i,
            match_index: found.index,
            match_length: found.match_length,
            new_text: new_text.clone(),
        });
    }

    matched.sort_by_key(|m| m.match_index);
    for pair in matched.windows(2) {
        let prev = &pair[0];
        let curr = &pair[1];
        if prev.match_index + prev.match_length > curr.match_index {
            bail!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                prev.edit_index,
                curr.edit_index
            );
        }
    }

    let raw_replacements: Vec<TextReplacement> = matched
        .into_iter()
        .map(|m| TextReplacement {
            match_index: m.match_index,
            match_length: m.match_length,
            new_text: m.new_text,
        })
        .collect();
    let replacements = if used_fuzzy_match {
        widen_replacements_to_lines(normalized_content, replacement_base, &raw_replacements)?
    } else {
        raw_replacements
    };
    let new_content = apply_replacements(normalized_content, &replacements, 0);
    if normalized_content == new_content {
        return Err(no_change_error(path, total));
    }
    Ok((new_content, replacements))
}

/// 对原始文本（含 BOM 与混合/CRLF/CR 换行符）执行一组精确/模糊替换并返回最终文本。
pub(crate) fn apply_text_edits(
    raw_content: &str,
    edits: &[TextEdit],
    path: &str,
) -> Result<String> {
    let (bom, content) = split_bom(raw_content);
    let normalized_content = normalize_to_lf(content);
    let (new_content, replacements) =
        apply_edits_to_normalized_content(&normalized_content, edits, path)?;
    let body = if content == normalized_content {
        new_content
    } else {
        apply_replacements_to_original(content, &replacements)
    };
    if bom.is_empty() {
        Ok(body)
    } else {
        Ok(format!("{bom}{body}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> TextEdit {
        TextEdit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    #[test]
    fn exact_and_batch_replacements_match_original_content_and_preserve_bom_and_crlf() {
        let raw = "\u{feff}甲\r\n乙\r\n丙\n丁";
        let updated = apply_text_edits(raw, &[edit("甲\n乙", "a\nb")], "sample.txt").unwrap();
        assert_eq!(updated, "\u{feff}a\r\nb\r\n丙\n丁");

        // 批量非重叠替换均基于原文件（而非增量顺序），且乱序传入也可正确应用。
        let multi =
            apply_text_edits(raw, &[edit("丁", "D"), edit("甲", "A\nA2")], "sample.txt").unwrap();
        assert_eq!(multi, "\u{feff}A\r\nA2\r\n乙\r\n丙\nD");

        // 空 newText 用于显式删除。
        let deleted = apply_text_edits(raw, &[edit("乙\n", "")], "sample.txt").unwrap();
        assert_eq!(deleted, "\u{feff}甲\r\n丙\n丁");
    }

    #[test]
    fn preserves_classic_mac_cr_and_guards_cr_lf_seams() {
        let mac = "first\rsecond\rthird";
        assert_eq!(
            apply_text_edits(mac, &[edit("second", "2a\n2b")], "mac.txt").unwrap(),
            "first\r2a\r2b\rthird"
        );
        // 孤立 CR 后紧接以 LF 开头的新文本，必须补一个 LF 防止合成单个 CRLF。
        let mixed = "a\rb\nc";
        let result = apply_text_edits(mixed, &[edit("b", "\nB")], "mixed.txt").unwrap();
        assert_eq!(result, "a\r\n\nB\nc");
        assert_eq!(normalize_to_lf(&result), "a\n\nB\nc");
    }

    #[test]
    fn fuzzy_match_handles_smart_quotes_dashes_spaces_trailing_ws_and_nfkc() {
        // 第 1 行与第 3 行有智能引号、破折号、特殊空格、行尾空白；仅修改第 2 行或第 1 行时未触及行保持原字节。
        let raw = "“hello”\u{00A0}—\u{00A0}world   \nkeep “smart” — trailing  \nﬁle\n";
        let updated =
            apply_text_edits(raw, &[edit("\"hello\" - world", "replaced")], "fuzzy.txt").unwrap();
        assert_eq!(updated, "replaced\nkeep “smart” — trailing  \nﬁle\n");

        // NFKC 匹配连字 ﬁ -> fi，同时保留其他未触及行的智能引号与尾部空白。
        let nfkc = apply_text_edits(raw, &[edit("file", "FILE")], "fuzzy.txt").unwrap();
        assert_eq!(
            nfkc,
            "“hello”\u{00A0}—\u{00A0}world   \nkeep “smart” — trailing  \nFILE\n"
        );

        // 末尾含纯空白行时，模糊匹配其他行不因行数差报错，且保留末尾空白行。
        let trailing_blank = "alpha  \nbeta\n   ";
        let out = apply_text_edits(
            trailing_blank,
            &[edit("alpha\nbeta", "ALPHA\nbeta")],
            "ws.txt",
        )
        .unwrap();
        assert_eq!(out, "ALPHA\nbeta\n   ");
    }

    #[test]
    fn rejects_empty_missing_duplicate_overlapping_and_noop_edits() {
        let content = "alpha\nbeta\nalpha\n";
        assert!(
            apply_text_edits(content, &[], "a.txt")
                .unwrap_err()
                .to_string()
                .contains("at least one")
        );
        assert!(
            apply_text_edits(content, &[edit("", "x")], "a.txt")
                .unwrap_err()
                .to_string()
                .contains("oldText must not be empty")
        );
        assert!(
            apply_text_edits(content, &[edit("missing", "x")], "a.txt")
                .unwrap_err()
                .to_string()
                .contains("Could not find the exact text")
        );
        assert!(
            apply_text_edits(content, &[edit("alpha", "x")], "a.txt")
                .unwrap_err()
                .to_string()
                .contains("Found 2 occurrences")
        );
        assert!(
            apply_text_edits(content, &[edit("beta", "beta")], "a.txt")
                .unwrap_err()
                .to_string()
                .contains("No changes made")
        );
        let overlap = apply_text_edits("abcdef", &[edit("abcd", "1"), edit("cdef", "2")], "a.txt")
            .unwrap_err()
            .to_string();
        assert!(overlap.contains("edits[0] and edits[1] overlap"));
        // 纯空白 oldText 在不精确命中时不得退化为空串匹配。
        assert!(apply_text_edits("abc\n", &[edit("   ", "x")], "a.txt").is_err());
    }
}
