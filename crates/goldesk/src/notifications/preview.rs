//! 只处理核心随完成事件交付的模型原文，不读取聊天记录或模型配置。
use std::sync::LazyLock;

use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use regex::Regex;
use unicode_segmentation::UnicodeSegmentation;

const LIMIT: usize = 80;

// 去掉代码和图片后可能只剩标点或不可见字符。允许仅由表情组成的回复。
static HAS_CONTENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}\p{So}]").expect("通知有效正文表达式"));

// 系统通知可能在锁屏和通知中心可见。命中明显凭据、地址或路径时整条退回通用文案。
// 在 Markdown 展平和空白归一化后检查，避免格式标记和截断把密钥特征切断。
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        bearer\s+\S+ | -----BEGIN\s+[^-]*PRIVATE\s+KEY
        | (?:^|[^a-z0-9])(?:sk[-_]|gh[pousr]_|github_pat_|glpat-|xox[baprs]-)[a-z0-9_-]{6,}
        | (?:AKIA|ASIA)[A-Z0-9]{16} | eyJ[\w-]+\.[\w-]+\.
        | (?:api[\s_-]?key|token|secret|password|passwd|authorization|cookie|密钥|令牌|密码|口令)
            ["']?\s*(?:[:=：]|为|是|\bis\b|\s+["']?[a-z0-9_-]{8,})
        | :// | www\. | mailto: | [a-z]:[\\/] | \\\\
        | (?:^|[\s(（"'：:])(?:\.{1,2}/|~/|/)[^\s/]+
        | [\x00-\x1f\x7f-\x9f\u200b\u202a-\u202e\u2066-\u2069]
    "#,
    )
    .expect("通知隐私过滤表达式")
});

pub(super) fn text(source: &str) -> Option<String> {
    let mut plain = String::new();
    let mut skip = 0;
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(_) if skip > 0 => skip += 1,
            Event::End(_) if skip > 0 => skip -= 1,
            _ if skip > 0 => continue,
            Event::Start(
                Tag::CodeBlock(_)
                | Tag::HtmlBlock
                | Tag::Image { .. }
                | Tag::Strikethrough
                | Tag::Link {
                    link_type: LinkType::Autolink | LinkType::Email,
                    ..
                },
            ) => {
                plain.push(' ');
                skip = 1;
            }
            Event::Text(text) => plain.push_str(&text),
            Event::InlineHtml(_) => return None,
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::Code(_)
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::TableCell,
            ) => plain.push(' '),
            _ => {}
        }
    }
    let mut body = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if !HAS_CONTENT.is_match(&body)
        || SENSITIVE.is_match(&body)
        || (body.contains('*') && SENSITIVE.is_match(&body.replace('*', "")))
    {
        return None;
    }
    if let Some((cut, _)) = body.grapheme_indices(true).nth(LIMIT) {
        body.truncate(cut);
        body.push('…');
    }
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::text;

    #[test]
    fn markdown_keeps_visible_labels_and_skips_code_and_targets() {
        let source = concat!(
            "## **导出已修复**\n\n- 通过\t[测试](https://example.invalid/?key=123)\n",
            "- [x]  查看  **报告**\n\n~~~sh\nprivate command\n~~~\n",
            "![图片说明](file:///private.png) <https://private.invalid> ~~过期~~\n",
            "结果见 [文档][doc]。\n\n[doc]: https://private.invalid/",
        );
        assert_eq!(
            text(source).as_deref(),
            Some("导出已修复 通过 测试 查看 报告 结果见 文档。")
        );
        assert_eq!(
            text("已**修复**。\n\n    仅代码\n\n继续").as_deref(),
            Some("已修复。 继续")
        );
        assert_eq!(text("🎉").as_deref(), Some("🎉"));
        for empty in [
            "",
            " \n \t",
            "~~~\n隐藏",
            "`仅行内代码`",
            "![图片](x)",
            "![图片](x)。",
            "\u{200d}…",
            "<https://private.invalid>",
            "---",
        ] {
            assert_eq!(text(empty), None);
        }
    }

    #[test]
    fn only_overflow_adds_an_ellipsis_after_eighty_whole_graphemes() {
        assert_eq!(text(&"a".repeat(81)), Some(format!("{}…", "a".repeat(80))));
        for last in ["中", "e\u{301}", "👨‍👩‍👧‍👦", "👩🏽‍💻", "🇨🇳"]
        {
            let exact = format!("{}{last}", "好".repeat(79));
            assert_eq!(text(&exact), Some(exact.clone()));
            assert_eq!(text(&format!("{exact}余")), Some(format!("{exact}…")));
        }
    }

    #[test]
    fn unsafe_text_falls_back_before_truncation() {
        for risky in [
            "sk-proj-synthetic123",
            "ghp_synthetic123",
            "Bearer example",
            "password=demo",
            "密钥为 abc123",
            "API_KEY: abc",
            "API key: abc",
            r#"{"access_token":"example"}"#,
            "**token**：demo",
            "授权 s**k-**12345678",
            "-----BEGIN RSA PRIVATE KEY-----",
            "https://private.invalid",
            r"C:\Users\example\private",
            "/home/test/file",
            "<think>不公开</think>",
            "说明\u{202e}伪装",
            "示例\u{1b}[31m",
        ] {
            assert_eq!(
                text(&format!("{} {risky}", "前".repeat(78))),
                None,
                "{risky}"
            );
        }
    }
}
