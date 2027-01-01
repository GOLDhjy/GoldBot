//! 只缩短已经成功、能由更新回执逐行核对的读取。无需访问磁盘、编辑器或用户历史。

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use super::{
    MIN_RECENT_MESSAGES_AFTER_COMPACTION, Message, Role, batch_start, estimate_text_tokens,
};
use crate::{ToolName, agent::protocol, types::LlmAction};

const SUCCESS: &str = "Tool result (exit=0):\n";
const SHORTENED: &str = "[已精简旧读取";
const MIN_SAVING: u32 = 64;

#[derive(Hash, Eq, PartialEq)]
struct Read {
    path: String,
    first: usize,
    limit: Option<usize>,
}

impl Read {
    fn parse(args: &str) -> Option<Self> {
        let LlmAction::ReadFile {
            path,
            offset,
            limit,
        } = protocol::parse_call(1, ToolName::READ, args).ok()?
        else {
            return None;
        };
        Some(Self {
            path,
            first: offset.unwrap_or(1),
            limit,
        })
    }

    /// 仅接受 FileRead 的行号格式和可选的分页尾注。未知截断格式、空读与旧标记都跳过。
    fn body<'a>(&self, content: &'a str) -> Option<&'a str> {
        let body = content.strip_prefix(SUCCESS)?;
        if !body.ends_with('\n') {
            return None;
        }
        let mut rows = body.split_terminator('\n').peekable();
        let mut n = 0usize;
        while let Some(row) = rows.next() {
            if let Some(rest) = row.strip_prefix("... (") {
                let remaining: usize = rest
                    .strip_suffix(" more lines, use offset and limit to read further)")?
                    .parse()
                    .ok()?;
                if self.limit != Some(n) || remaining == 0 || rows.peek().is_some() {
                    return None;
                }
                break;
            }
            let number = row
                .split_once(": ")?
                .0
                .trim_start_matches(' ')
                .parse::<usize>()
                .ok()?;
            if number != self.first.checked_add(n)? {
                return None;
            }
            n += 1;
        }
        (n > 0 && self.limit.is_none_or(|limit| n <= limit)).then_some(body)
    }
}

/// 行号和内容均相同才可省略。不同版本保留旧行、缺失行和原分页尾注，不推断文件当前状态。
fn shorter(read: &Read, old: &str, new: &str, position: usize) -> Option<String> {
    if old.len() < MIN_SAVING as usize {
        return None;
    }
    let mut text = format!("{SUCCESS}{SHORTENED}，相同行见后续同范围第 {position} 次成功 read]\n");
    if old != new {
        let mut latest = new.split_inclusive('\n');
        let mut start = None;
        let mut end = 0;
        for (index, line) in old.split_inclusive('\n').enumerate() {
            let same = latest.next() == Some(line) && !line.starts_with("... (");
            if same {
                let number = read.first + index;
                start.get_or_insert(number);
                end = number;
            } else {
                if let Some(first) = start.take() {
                    let _ = writeln!(text, "[相同行 {first}–{end}]");
                }
                text.push_str(line);
            }
        }
        if end == 0 {
            return None;
        }
        if let Some(first) = start {
            let _ = writeln!(text, "[相同行 {first}–{end}]");
        }
    }
    // 旧值不含成功头，按更保守的下界验收，短输出不值得替换。
    (estimate_text_tokens(old).saturating_sub(estimate_text_tokens(&text)) >= MIN_SAVING)
        .then_some(text)
}

/// 逆序索引每个精确读取范围最后一份完整证据。调用 ID 只在所属批次内匹配。
pub(super) fn replacements(messages: &[Message]) -> HashMap<usize, String> {
    let protected = batch_start(
        messages,
        messages
            .len()
            .saturating_sub(MIN_RECENT_MESSAGES_AFTER_COMPACTION),
    );
    let mut edits = HashMap::new();
    let mut latest: HashMap<Read, (&str, usize)> = HashMap::new();
    if protected == 0 {
        return edits;
    }
    for (index, request) in messages.iter().enumerate().rev() {
        let calls = &request.tool_calls;
        if request.role != Role::Assistant
            || calls.is_empty()
            || !calls.iter().any(|c| c.function.name == ToolName::READ)
        {
            continue;
        }
        let Some(replies) = messages[index + 1..].get(..calls.len()) else {
            continue;
        };
        let mut ids = HashSet::new();
        if messages
            .get(index + 1 + calls.len())
            .is_some_and(|m| m.role == Role::Tool)
            || !calls.iter().zip(replies).all(|(call, reply)| {
                !call.id.trim().is_empty()
                    && ids.insert(&call.id)
                    && reply.role == Role::Tool
                    && reply.tool_calls.is_empty()
                    && reply.tool_call_id.as_ref() == Some(&call.id)
            })
        {
            continue;
        }
        for (offset, (call, reply)) in calls.iter().zip(replies).enumerate().rev() {
            if call.function.name != ToolName::READ {
                continue;
            }
            let Some(read) = Read::parse(&call.function.arguments) else {
                continue;
            };
            if !reply.content.starts_with(SUCCESS) {
                continue;
            }
            let body = read.body(&reply.content);
            if let Some((newer, position)) = latest.get_mut(&read) {
                // 同一路径可能先改变后还原，跨批次也可能复用调用 ID。
                // 以相对次序指向证据，后续追加、重开或过滤记忆工具时仍能核对。
                *position += 1;
                if index < protected
                    && let Some(body) = body
                    && let Some(shortened) = shorter(&read, body, newer, *position)
                {
                    edits.insert(index + 1 + offset, shortened);
                }
            } else if let Some(body) = body {
                latest.insert(read, (body, 0));
            }
        }
    }
    edits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{context::TokenMeter, provider::ToolCall};

    fn pair(id: &str, name: &str, args: &str, output: &str) -> [Message; 2] {
        let mut request = Message::assistant("公开计划");
        request.tool_calls.push(ToolCall::new(id, name, args));
        [request, Message::tool(id, format!("{SUCCESS}{output}"))]
    }

    fn sample(old: [Message; 2], new: [Message; 2]) -> Vec<Message> {
        let mut messages = vec![Message::system("系统约束"), Message::user("原始意图")];
        messages.extend(old);
        messages.extend((0..4).map(|i| Message::assistant(format!("工作 {i}"))));
        messages.extend(new);
        messages
    }

    const PATH: &str = r#"{"path":"file"}"#;

    #[test]
    fn duplicate_and_changed_reads_preserve_pairs_and_unique_lines() {
        for changed in [false, true] {
            let body = format!("1: {}\n2: 旧值\n3: {}\n", "a".repeat(1024), "b".repeat(512));
            let latest = if changed {
                body.replace("旧值", "新值")
            } else {
                body.clone()
            };
            let mut messages = sample(
                pair("reused", "read", PATH, &body),
                pair("reused", "read", PATH, &latest),
            );
            let before = serde_json::to_value(&messages).unwrap();
            let mut meter = TokenMeter::default();
            assert_eq!(meter.prune(&mut messages), 1);
            let after = serde_json::to_value(&messages).unwrap();
            for i in 0..messages.len() {
                if i != 3 {
                    assert_eq!(before[i], after[i]);
                }
            }
            assert_eq!(before[3]["tool_call_id"], after[3]["tool_call_id"]);
            assert!(messages[3].content.contains(SHORTENED));
            assert_eq!(messages[3].content.contains("2: 旧值"), changed);
            assert_eq!(messages[9].content, format!("{SUCCESS}{latest}"));
            assert_eq!(meter.prune(&mut messages), 0);
            let captured = crate::session::SessionContext::capture(&messages, None, "");
            let mut restored = vec![Message::system("系统约束")];
            captured.restore(&mut restored);
            assert_eq!(serde_json::to_value(&restored).unwrap(), after);
            assert_eq!(TokenMeter::default().prune(&mut restored), 0);
        }
    }

    #[test]
    fn a_reverted_version_points_past_the_intervening_read_even_with_reused_ids() {
        let a = pair("same", "read", PATH, &format!("1: {}\n", "a".repeat(512)));
        let b = pair("same", "read", PATH, &format!("1: {}\n", "b".repeat(512)));
        let mut messages = sample(a.clone(), a.clone());
        messages.splice(4..4, b.clone());
        let mut meter = TokenMeter::default();
        assert_eq!(meter.prune(&mut messages), 1);
        let first = messages[3].content.clone();
        assert!(first.contains("第 2 次成功 read"));
        assert_eq!(messages[5].content, b[1].content);
        assert_eq!(messages[11].content, a[1].content);

        messages.extend(b);
        assert_eq!(meter.prune(&mut messages), 1);
        assert_eq!(messages[3].content, first);
        assert!(messages[5].content.contains("第 2 次成功 read"));
        assert_eq!(messages[11].content, a[1].content);
        assert!(replacements(&messages).is_empty());
    }

    #[test]
    fn skips_mismatched_ranges_edits_errors_incomplete_and_small_or_unknown_output() {
        let body = format!("1: {}\n", "x".repeat(512));
        let old = pair("old", "read", PATH, &body);
        for other in [
            pair("n", "read", PATH, &format!("1: {}\n", "z".repeat(512))),
            pair("n", "read", r#"{"path":"other"}"#, &body),
            pair("n", "read", r#"{"path":"file","limit":1}"#, &body),
            pair(
                "n",
                "read",
                r#"{"path":"file","offset":2}"#,
                &body.replace("1:", "2:"),
            ),
            pair("n", "read", r#"{"path":"file","path":"file"}"#, &body),
            pair("n", "write", PATH, &body),
            pair("n", "shell", PATH, &body),
        ] {
            assert!(replacements(&sample(old.clone(), other)).is_empty());
        }
        for (name, output) in [
            ("read", "1: ok\n"),
            ("read", "unknown"),
            ("read", &body[1..]),
            ("update", &body),
            ("memory_search", &body),
            ("shell", &body),
        ] {
            let a = pair("old", name, PATH, output);
            assert!(replacements(&sample(a.clone(), a)).is_empty());
        }
        for i in [2, 8] {
            let mut failed = sample(old.clone(), old.clone());
            failed[i + 1].content = format!("Tool result (exit=-1):\n{body}");
            assert!(replacements(&failed).is_empty());
            let mut broken = sample(old.clone(), old.clone());
            broken[i]
                .tool_calls
                .push(ToolCall::new("pending", "write", "{}"));
            assert!(replacements(&broken).is_empty());
            let mut mismatched = sample(old.clone(), old.clone());
            mismatched[i + 1].tool_call_id = Some("wrong".into());
            assert!(replacements(&mismatched).is_empty());
        }
    }

    #[test]
    fn protects_whole_recent_batch_and_preserves_non_read_replies() {
        let body = format!("1: {}\n", "x".repeat(512));
        let mut request = pair("read", "read", PATH, &body);
        request[0]
            .tool_calls
            .push(ToolCall::new("write", "update", "{}"));
        let mut messages = request.to_vec();
        messages.push(Message::tool("write", "变更"));
        messages.extend(pair("n", "read", PATH, &body));
        assert!(replacements(&messages).is_empty());
        messages.extend([Message::user("追问"), Message::assistant("回复")]);
        assert!(replacements(&messages).is_empty());
        messages.extend([Message::user("追问"), Message::assistant("回复")]);
        let mut meter = TokenMeter::default();
        assert_eq!(meter.prune(&mut messages), 1);
        assert_eq!(messages[2].content, "变更");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("write"));
        assert_eq!(messages[4].content, format!("{SUCCESS}{body}"));
    }

    #[test]
    fn same_range_preserves_an_old_pagination_note_and_removed_lines() {
        let args = r#"{"path":"file","offset":2,"limit":2}"#;
        let prefix = format!("2: {}\n", "x".repeat(1024));
        let tail = "3: 已删除\n... (4 more lines, use offset and limit to read further)\n";
        let messages = sample(
            pair("old", "read", args, &format!("{prefix}{tail}")),
            pair("new", "read", args, &prefix),
        );
        let changes = replacements(&messages);
        assert!(changes[&3].ends_with(tail));
        assert!(!changes[&3].contains(&prefix));
    }
}
