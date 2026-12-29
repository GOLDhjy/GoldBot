//! 屏外行只解析文本，不创建 TextView、图片或代码高亮控件。
use gpui_kit::base::text::editor_host::{BlockNode, Paragraph, parse_markdown};

pub(super) fn needs_parse(text: &str) -> bool {
    text.trim() != text
        || text
            .bytes()
            .any(|b| b.is_ascii_punctuation() || b.is_ascii_control())
}

pub(super) fn visible(source: &str) -> String {
    let mut text = String::new();
    if let Ok(blocks) = parse_markdown(source, Default::default()) {
        for block in &blocks {
            push_block(block, &mut text);
        }
    }
    text
}

fn push_paragraph(paragraph: &Paragraph, text: &mut String) {
    for run in paragraph.children() {
        text.push_str(run.text());
    }
}

// 与 TextViewState::rendered_text 的 UTF-8 坐标一致。链接只取标签，跳过定义和地址。
fn push_block(block: &BlockNode, text: &mut String) {
    let start = text.len();
    match block {
        BlockNode::Root { children, .. }
        | BlockNode::Blockquote { children, .. }
        | BlockNode::List { children, .. }
        | BlockNode::ListItem { children, .. }
        | BlockNode::Surface { children, .. } => {
            for child in children {
                push_block(child, text);
            }
            if !matches!(block, BlockNode::Root { .. } | BlockNode::Blockquote { .. }) {
                return;
            }
        }
        BlockNode::Paragraph(p) | BlockNode::Heading { children: p, .. } => push_paragraph(p, text),
        BlockNode::CodeBlock(code) => {
            let body = code.code();
            if code
                .lang()
                .is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
            {
                // 图表源码不作为正文；保留后续文字的字节偏移。
                text.extend(std::iter::repeat_n('\n', body.len()));
            } else {
                text.push_str(&body);
            }
        }
        BlockNode::Table(table) => {
            for row in table.rows() {
                for (i, cell) in row.enumerate() {
                    if i > 0 {
                        text.push(' ');
                    }
                    push_paragraph(cell, text);
                }
                text.push('\n');
            }
        }
        _ => {}
    }
    if text.len() > start {
        text.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext, TestAppContext, component::text::TextViewState};

    #[gpui_kit::test]
    fn offscreen_offsets_match_rendered_markdown(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        for source in [
            "欢迎 **中文** [标签](https://invalid.example/private) 与 `命令`。",
            "# 标题\n\n> 引用\n\n- 列表一\n- 列表二\n\n末尾",
            "| 列一 | 列二 |\n| --- | --- |\n| 甲 | **乙** |\n\n表后",
            "正文\n\n```rs\nlet x = 1;\n```\n\n代码后",
        ] {
            let view = cx.new(|cx| TextViewState::markdown(source, cx));
            let rendered = cx.read(|cx| view.read(cx).rendered_text());
            assert_eq!(super::visible(source), rendered.as_str());
        }
    }
}
