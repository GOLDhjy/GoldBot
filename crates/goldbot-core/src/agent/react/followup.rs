//! 剥离模型最终答复末尾顺带生成的追问建议（`<goldbot_followup>...</goldbot_followup>`）。
//! 流式增量过滤与最终解析共用同一状态机，保证已流出的前缀始终是清洗后正文的前缀。

pub(crate) const FOLLOWUP_OPEN: &str = "<goldbot_followup>";
pub(crate) const FOLLOWUP_CLOSE: &str = "</goldbot_followup>";
/// 单个追问建议标签内允许的最大字节数（覆盖约 160 个中文字符与常见标点）。
const MAX_FOLLOWUP_BYTES: usize = 640;
/// 归一化后的追问建议最大字符数，避免模型误将整段正文写入标签。
const MAX_FOLLOWUP_CHARS: usize = 160;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    /// 正常流式输出：`pending` 中仅保留尾随空白。
    #[default]
    Normal,
    /// 已看到 `<`，正在匹配 `<goldbot_followup>` 的前缀。
    Opening { tag_start: usize },
    /// 已匹配 `<goldbot_followup>`，等待单行内容与 `</goldbot_followup>`。
    Inside { body_start: usize },
    /// 已匹配 `</goldbot_followup>`，后续仅允许空白直至消息结束。
    AfterClose { body_start: usize, body_end: usize },
}

/// 增量剥离尾随 `<goldbot_followup>...</goldbot_followup>` 的字符级状态机。
#[derive(Debug, Default, Clone)]
pub(crate) struct FollowUpFilter {
    has_body: bool,
    pending: String,
    state: State,
}

impl FollowUpFilter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 喂入一段增量文本，返回当前可安全展示的正文片段。
    pub(crate) fn push(&mut self, chunk: &str) -> String {
        let mut out = String::new();
        for ch in chunk.chars() {
            self.push_char(ch, &mut out);
        }
        out
    }

    /// 结束当前回复，返回剩余未流出的正文尾部与提取到的追问建议。
    pub(crate) fn finish(self) -> (String, Option<String>) {
        if let State::AfterClose {
            body_start,
            body_end,
        } = self.state
            && self.has_body
        {
            return (
                String::new(),
                normalize_followup(&self.pending[body_start..body_end]),
            );
        }
        (self.pending, None)
    }

    fn push_normal(&mut self, ch: char, out: &mut String) {
        if ch.is_whitespace() {
            self.pending.push(ch);
        } else if ch == '<' {
            let tag_start = self.pending.len();
            self.pending.push('<');
            self.state = State::Opening { tag_start };
        } else {
            out.push_str(&self.pending);
            self.pending.clear();
            out.push(ch);
            self.has_body = true;
        }
    }

    fn push_char(&mut self, ch: char, out: &mut String) {
        match self.state {
            State::Normal => self.push_normal(ch, out),
            State::Opening { tag_start } => {
                self.pending.push(ch);
                let candidate = &self.pending[tag_start..];
                if candidate == FOLLOWUP_OPEN {
                    self.state = State::Inside {
                        body_start: self.pending.len(),
                    };
                } else if !FOLLOWUP_OPEN.starts_with(candidate) {
                    self.pending.pop();
                    out.push_str(&self.pending);
                    self.has_body = true;
                    self.pending.clear();
                    self.state = State::Normal;
                    self.push_normal(ch, out);
                }
            }
            State::Inside { body_start } => {
                if matches!(ch, '\n' | '\r') {
                    out.push_str(&self.pending);
                    self.has_body = true;
                    self.pending.clear();
                    self.state = State::Normal;
                    self.push_normal(ch, out);
                    return;
                }
                self.pending.push(ch);
                let inner = &self.pending[body_start..];
                if inner.ends_with(FOLLOWUP_CLOSE) {
                    let body_end = self.pending.len() - FOLLOWUP_CLOSE.len();
                    self.state = State::AfterClose {
                        body_start,
                        body_end,
                    };
                } else if let Some(prefix) = inner.strip_suffix(FOLLOWUP_OPEN) {
                    let new_open_at = body_start + prefix.len();
                    let ws_start = self.pending[..new_open_at]
                        .trim_end_matches(char::is_whitespace)
                        .len();
                    out.push_str(&self.pending[..ws_start]);
                    self.has_body = true;
                    self.pending.drain(..ws_start);
                    self.state = State::Inside {
                        body_start: self.pending.len(),
                    };
                } else if inner.len() > MAX_FOLLOWUP_BYTES + FOLLOWUP_CLOSE.len() {
                    out.push_str(&self.pending);
                    self.has_body = true;
                    self.pending.clear();
                    self.state = State::Normal;
                }
            }
            State::AfterClose { .. } => {
                if ch.is_whitespace() {
                    self.pending.push(ch);
                } else {
                    let ws_start = self.pending.trim_end_matches(char::is_whitespace).len();
                    out.push_str(&self.pending[..ws_start]);
                    self.has_body = true;
                    self.pending.drain(..ws_start);
                    self.state = State::Normal;
                    self.push_normal(ch, out);
                }
            }
        }
    }
}

/// 一次性清洗完整回复并提取末尾追问建议，结果与任意分块流式过滤严格一致。
pub(crate) fn strip_followup(text: &str) -> (String, Option<String>) {
    let mut filter = FollowUpFilter::new();
    let mut clean = filter.push(text);
    let (tail, followup) = filter.finish();
    clean.push_str(&tail);
    (clean, followup)
}

fn normalize_followup(raw: &str) -> Option<String> {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty()
        || normalized.chars().count() > MAX_FOLLOWUP_CHARS
        || normalized.chars().any(char::is_control)
    {
        return None;
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream_by_chars(text: &str, chunk_chars: usize) -> (String, String, Option<String>) {
        let mut filter = FollowUpFilter::new();
        let mut streamed = String::new();
        let chars: Vec<char> = text.chars().collect();
        for part in chars.chunks(chunk_chars.max(1)) {
            let s: String = part.iter().collect();
            streamed.push_str(&filter.push(&s));
        }
        let (tail, suggestion) = filter.finish();
        let mut full = streamed.clone();
        full.push_str(&tail);
        (streamed, full, suggestion)
    }

    #[test]
    fn extracts_trailing_followup_and_preserves_prefix_invariant_across_chunk_sizes() {
        let sample = "修改已完成，测试全部通过。\n\n<goldbot_followup>帮我运行 clippy 并提交改动</goldbot_followup>\n";
        let (clean, suggestion) = strip_followup(sample);
        assert_eq!(clean, "修改已完成，测试全部通过。");
        assert_eq!(suggestion.as_deref(), Some("帮我运行 clippy 并提交改动"));

        for step in [1, 2, 3, 5, 7, 13, 31] {
            let (streamed, full, got) = stream_by_chars(sample, step);
            assert_eq!(full, clean);
            assert_eq!(got, suggestion);
            assert!(clean.starts_with(&streamed));
            assert!(!streamed.contains("<goldbot_followup>"));
        }
    }

    #[test]
    fn keeps_non_trailing_and_code_block_mentions_intact() {
        let sample = concat!(
            "这里说明标签用法：\n```rust\n",
            "const OPEN: &str = \"<goldbot_followup>\";\n",
            "const DEMO: &str = \"<goldbot_followup>示例</goldbot_followup>\";\n",
            "```\n行内 `<goldbot_followup>内联</goldbot_followup>` 也会保留。\n\n",
            "<goldbot_followup>帮我补充边界测试</goldbot_followup>"
        );
        let expected_body = concat!(
            "这里说明标签用法：\n```rust\n",
            "const OPEN: &str = \"<goldbot_followup>\";\n",
            "const DEMO: &str = \"<goldbot_followup>示例</goldbot_followup>\";\n",
            "```\n行内 `<goldbot_followup>内联</goldbot_followup>` 也会保留。"
        );
        let (clean, suggestion) = strip_followup(sample);
        assert_eq!(clean, expected_body);
        assert_eq!(suggestion.as_deref(), Some("帮我补充边界测试"));

        for step in [1, 4, 11] {
            let (streamed, full, got) = stream_by_chars(sample, step);
            assert_eq!(full, expected_body);
            assert_eq!(got.as_deref(), Some("帮我补充边界测试"));
            assert!(full.starts_with(&streamed));
        }
    }

    #[test]
    fn handles_angle_brackets_empty_tags_and_tag_only_replies() {
        let generics = "检查 Vec<String> 和 a < b <<goldbot_followup>继续检查</goldbot_followup>";
        let (clean, suggestion) = strip_followup(generics);
        assert_eq!(clean, "检查 Vec<String> 和 a < b <");
        assert_eq!(suggestion.as_deref(), Some("继续检查"));

        let empty_tag = "已完成。\n<goldbot_followup>   </goldbot_followup>";
        let (clean, suggestion) = strip_followup(empty_tag);
        assert_eq!(clean, "已完成。");
        assert_eq!(suggestion, None);

        let tag_only = "  <goldbot_followup>单独标签不应清空正文</goldbot_followup> ";
        let (clean, suggestion) = strip_followup(tag_only);
        assert_eq!(clean, tag_only);
        assert_eq!(suggestion, None);

        let multiline = "正文\n<goldbot_followup>第一行\n第二行</goldbot_followup>";
        let (clean, suggestion) = strip_followup(multiline);
        assert_eq!(clean, multiline);
        assert_eq!(suggestion, None);

        let no_tag = "普通回复\n\n";
        let (clean, suggestion) = strip_followup(no_tag);
        assert_eq!(clean, no_tag);
        assert_eq!(suggestion, None);
    }

    #[test]
    fn recovers_when_second_open_tag_appears_on_same_line() {
        let sample = "说明 <goldbot_followup> 格式 <goldbot_followup>运行测试</goldbot_followup>";
        let (clean, suggestion) = strip_followup(sample);
        assert_eq!(clean, "说明 <goldbot_followup> 格式");
        assert_eq!(suggestion.as_deref(), Some("运行测试"));
        let (streamed, full, got) = stream_by_chars(sample, 2);
        assert_eq!(full, clean);
        assert_eq!(got, suggestion);
        assert!(clean.starts_with(&streamed));
    }

    #[test]
    fn strips_oversized_trailing_tag_without_emitting_suggestion() {
        let long = "测".repeat(MAX_FOLLOWUP_CHARS + 10);
        let sample = format!("已完成。\n<goldbot_followup>{long}</goldbot_followup>");
        let (clean, suggestion) = strip_followup(&sample);
        assert_eq!(clean, "已完成。");
        assert_eq!(suggestion, None);
    }
}
