//! 一组相邻工具只占一条对话行。折叠时不创建明细控件，也不计算文件差异。
use goldbot_core::{ToolCallRecord, ToolCategory, ToolName, ToolOutputPart, ToolStatus};
use gpui_kit::{
    component::{
        Sizable,
        diff::{Diff, DiffChangeIndicator, DiffFile, DiffHunkSeparator, DiffState},
        spinner::Spinner,
    },
    *,
};

use super::{copy_button, find::Marks, outputs};
use crate::{
    Chat, Goldesk,
    style::*,
    timeline::{Line, Timeline, ToolDetail, ToolStep},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Read,
    Edit,
    Run,
    Search,
    Web,
    Other,
}

impl Kind {
    fn of(call: &ToolCallRecord) -> Self {
        if call.is_mcp() || call.name.as_deref() == Some(ToolName::SKILL) {
            return Self::Other;
        }
        // 终端产生的旧回放可能只有工具名，统一回退核心工具类别表。
        let category = call
            .category
            .or_else(|| call.name.as_deref().and_then(ToolCategory::from_tool_name));
        match category {
            Some(ToolCategory::Read) => Self::Read,
            Some(ToolCategory::Edit) => Self::Edit,
            Some(ToolCategory::Search) => Self::Search,
            Some(ToolCategory::Execute) => Self::Run,
            Some(ToolCategory::Fetch) => Self::Web,
            Some(ToolCategory::Other) | None => Self::Other,
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Read => "file-text",
            Self::Edit => "pencil",
            Self::Run => "square-terminal",
            Self::Search => "search",
            Self::Web => "globe",
            Self::Other => "blocks",
        }
    }

    fn active(self) -> &'static str {
        match self {
            Self::Read => "正在读取文件",
            Self::Edit => "正在编辑文件",
            Self::Run => "正在运行命令",
            Self::Search => "正在搜索项目",
            Self::Web => "正在联网搜索",
            Self::Other => "正在调用工具",
        }
    }

    fn count(self, n: usize) -> String {
        match self {
            Self::Read => format!("读取 {n} 个文件"),
            Self::Edit => format!("编辑 {n} 个文件"),
            Self::Run => format!("运行 {n} 条命令"),
            Self::Search => format!("搜索项目 {n} 次"),
            Self::Web => format!("联网搜索 {n} 次"),
            Self::Other => format!("调用工具 {n} 次"),
        }
    }
}

struct Summary {
    label: String,
    glyph: &'static str,
    running: bool,
    failed: usize,
    interrupted: usize,
}

fn summarize(steps: &[ToolStep]) -> Summary {
    let mut groups = Vec::<(Kind, usize)>::new();
    let mut failed = 0;
    let mut interrupted = 0;
    let mut current = None;
    for step in steps {
        let kind = Kind::of(&step.call);
        if step.interrupted {
            interrupted += 1;
        } else if step.call.status == ToolStatus::Failed {
            failed += 1;
        } else if step.running() {
            current = Some(kind);
        }
        if let Some((_, n)) = groups.iter_mut().find(|(k, _)| *k == kind) {
            *n += 1;
        } else {
            groups.push((kind, 1));
        }
    }
    let glyph = match groups.as_slice() {
        [(kind, _)] => kind.icon(),
        _ => "square-terminal",
    };
    let label = if let Some(kind) = current {
        if steps.len() > 1 {
            format!("{} · {} 项操作", kind.active(), steps.len())
        } else {
            kind.active().to_owned()
        }
    } else if groups.len() > 2 {
        format!("{} 项工具操作", steps.len())
    } else {
        let mut label = groups
            .iter()
            .map(|(kind, count)| kind.count(*count))
            .collect::<Vec<_>>()
            .join("，");
        if failed + interrupted == 0 {
            label.insert(0, '已');
        }
        label
    };
    Summary {
        label,
        glyph,
        running: current.is_some(),
        failed,
        interrupted,
    }
}

fn step_title(step: &ToolStep, awaiting_approval: bool) -> String {
    let title = &step.call.title;
    if step.interrupted {
        return format!("已中断 {title}");
    }
    if step.call.status == ToolStatus::Failed {
        return format!("失败 {title}");
    }
    if awaiting_approval {
        return format!("待批准 · {title}");
    }
    let running = step.running();
    let prefix = if running { "正在" } else { "已" };
    match Kind::of(&step.call) {
        Kind::Run => format!("{prefix}运行 {title}"),
        Kind::Edit | Kind::Read | Kind::Search | Kind::Web => format!("{prefix}{title}"),
        Kind::Other => title.clone(),
    }
}

fn diff_stat(parts: &[ToolOutputPart]) -> Option<(usize, usize)> {
    let mut tally = None;
    for part in parts {
        let ToolOutputPart::Diff(file) = part else {
            continue;
        };
        let (file_added, file_removed) = file.line_stats()?;
        let (added, removed) = tally.get_or_insert((0, 0));
        *added += file_added;
        *removed += file_removed;
    }
    tally
}

const DIFF_FONT: f32 = 13.;

fn tool_detail(part: &ToolOutputPart, cx: &mut App) -> ToolDetail {
    let file = match part {
        ToolOutputPart::Text(text) => return ToolDetail::Text(text.clone()),
        ToolOutputPart::Diff(file) => file,
    };
    let patch = file.unified_diff();
    // 仅为组件补齐文件头，路径中的控制字符不能变成补丁指令。
    let path = file.path.to_string_lossy().replace(['\r', '\n', '\t'], " ");
    let old = if file.old_text.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".into()
    };
    let view = DiffFile::parse(&format!("--- {old}\n+++ b/{path}\n{patch}"))
        .ok()
        .filter(|files| !patch.is_empty() && files.len() == 1)
        .map(|files| cx.new(|cx| DiffState::new(files, cx)));
    // 按组件的行高和分段线估算短补丁高度，长补丁由组件虚拟滚动。
    let mut height = 10.;
    for line in patch.lines() {
        height += match line.as_bytes().first() {
            Some(b'@') => 4.,
            Some(b'\\') => 24.,
            _ => DIFF_FONT * 1.6,
        };
        if height >= 300. {
            break;
        }
    }
    ToolDetail::Edit {
        path: file.path.display().to_string(),
        patch,
        view,
        height: px(height.min(300.)),
    }
}

fn detail_block(
    detail: &ToolDetail,
    show_path: bool,
    marks: Marks<'_>,
    offset: &mut usize,
    p: Palette,
) -> Div {
    match detail {
        ToolDetail::Text(text) => {
            let content = marks.plain(text, *offset, p);
            *offset += text.len() + 1;
            div().p_2().child(content)
        }
        ToolDetail::Edit {
            path,
            patch,
            view,
            height,
        } => {
            let mut block = div().w_full();
            if show_path {
                block = block.child(div().px_2().py_1().text_color(p.muted).child(path.clone()));
            }
            if let Some(view) = view {
                block.child(
                    Diff::new(view)
                        .header_visible(false)
                        .change_indicator(DiffChangeIndicator::Bars)
                        .hunk_separator(DiffHunkSeparator::Simple)
                        .font_family(mono())
                        .text_size(px(DIFF_FONT))
                        .border_0()
                        .h(*height),
                )
            } else if patch.is_empty() {
                block.child(
                    div()
                        .p_2()
                        .text_color(p.muted)
                        .child("没有可显示的文本差异"),
                )
            } else {
                block.child(div().p_2().child(patch.clone()))
            }
        }
    }
}

fn step_output(step: &ToolStep, key: &str, marks: Marks<'_>, p: Palette, cx: &mut App) -> Div {
    let parts = &step.call.outputs;
    let details = step.details.get_or_init(|| {
        if parts
            .iter()
            .any(|part| matches!(part, ToolOutputPart::Diff(_)))
        {
            parts.iter().map(|part| tool_detail(part, cx)).collect()
        } else {
            Vec::new()
        }
    });
    let mut lines = vec![step.call.title.as_str()];
    let plain;
    if details.is_empty() {
        plain = outputs(parts);
        if !plain.is_empty() {
            lines.push(&plain);
        }
    }
    for detail in details {
        match detail {
            ToolDetail::Text(value) => lines.push(value),
            ToolDetail::Edit { path, patch, .. } => lines.extend([path.as_str(), patch.as_str()]),
        }
    }
    let exit = step.exit_code.map(|exit| format!("退出码 {exit}"));
    let tail = [
        Some(step.preview.as_str()).filter(|s| !s.is_empty()),
        exit.as_deref(),
    ];
    lines.extend(tail.into_iter().flatten());
    let text = lines.join("\n");
    let copy_id = SharedString::from(format!("tool-copy-{key}"));
    let mut body = div()
        .id(SharedString::from(format!("tool-output-{key}")))
        .min_w_0()
        .max_h(px(300.))
        .overflow_y_scroll()
        .font_family(mono())
        .text_size(px(12.))
        .line_height(px(19.))
        .test_support();
    if let Some(scroll) = marks.scroll() {
        body = body.track_scroll(scroll);
    }
    if details.is_empty() {
        return row()
            .items_start()
            .w_full()
            .py_1()
            .pl_1()
            .gap_1()
            .rounded_lg()
            .bg(p.rail)
            .child(body.p_2().flex_1().child(marks.plain(&text, 0, p)))
            .child(copy_button(copy_id, text, p));
    }

    let title = match details.as_slice() {
        [ToolDetail::Edit { path, .. }] if marks.is_empty() => path,
        _ => &step.call.title,
    };
    let mut offset = step.call.title.len() + 1;
    col()
        .w_full()
        .rounded_lg()
        .overflow_hidden()
        .border_1()
        .border_color(p.line)
        .child(
            row()
                .w_full()
                .pl_2()
                .bg(p.rail)
                .text_size(px(13.))
                .text_color(p.muted)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(marks.plain(title, 0, p)),
                )
                .child(copy_button(copy_id, text, p).test_support()),
        )
        .child(
            body.w_full()
                .children(
                    details.iter().map(|detail| {
                        detail_block(detail, details.len() > 1, marks, &mut offset, p)
                    }),
                )
                .children(
                    tail.into_iter()
                        .flatten()
                        .map(|line| div().px_2().child(line.to_owned())),
                ),
        )
}

pub(super) fn spinner(p: Palette) -> Spinner {
    Spinner::new()
        .icon(icon("loader-circle", 16.))
        .with_size(px(16.))
        .color(p.muted)
        .ease(|t| t)
}

fn arrow(open: bool) -> &'static str {
    if open {
        "chevron-down"
    } else {
        "chevron-right"
    }
}

fn elapsed(history: &Timeline) -> String {
    super::format_elapsed(
        history
            .started
            .map(|start| start.elapsed())
            .unwrap_or_default(),
    )
}

pub(super) fn running_tool(history: &Timeline) -> bool {
    matches!(history.lines.last(), Some(Line::Tools(steps)) if steps.iter().any(ToolStep::running))
}

pub(super) fn progress(chat: &Chat, p: Palette) -> Option<impl IntoElement> {
    let history = &chat.history;
    if !chat.handle.snapshot().running
        || running_tool(history)
        || (!history.needs_attention() && history.live_worker_heads().next().is_some())
    {
        return None;
    }
    let mut status = row()
        .id("turn-progress")
        .py_2()
        .gap_2()
        .text_color(p.muted)
        .text_size(px(13.));
    if let Some(waiting) = history.waiting() {
        status = status.child(icon("clock", 16.)).child(waiting);
    } else {
        let label = if history.summary.is_empty() {
            "正在处理…".to_owned()
        } else {
            history.summary.clone()
        };
        status = status
            .child(spinner(p))
            .child(div().min_w_0().truncate().child(label))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .child(elapsed(history)),
            );
    }
    Some(status.test_support())
}

pub(super) fn tool_group(
    id: &str,
    history: &Timeline,
    row_index: usize,
    steps: &[ToolStep],
    marks: Marks<'_>,
    p: Palette,
    cx: &mut Context<Goldesk>,
) -> Div {
    let group_id = id.to_owned();
    let open = history.expanded.contains(&row_index);
    let summary = summarize(steps);
    let waiting = history.waiting().filter(|_| summary.running);
    let mut head = control(("tool-group", row_index), p)
        .max_w_full()
        .px_1()
        .gap_2()
        .text_size(px(14.))
        .text_color(p.muted)
        .on_click(
            cx.listener(move |desk, _, _, cx| desk.toggle_detail(&group_id, row_index, None, cx)),
        );
    if let Some(waiting) = waiting {
        head = head
            .child(icon("clock", 16.).text_color(p.warn))
            .child(waiting);
    } else {
        head = if summary.running {
            head.child(spinner(p))
        } else {
            head.child(icon(summary.glyph, 16.))
        };
        head = head.child(div().min_w_0().truncate().child(super::process_label(
            history,
            row_index,
            summary.label,
        )));
        if summary.running {
            head = head.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.))
                    .child(elapsed(history)),
            );
        }
    }
    if summary.failed > 0 {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(p.bad)
                .child(format!("{} 项失败", summary.failed)),
        );
    }
    if summary.interrupted > 0 {
        head = head.child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .child(format!("{} 项中断", summary.interrupted)),
        );
    }
    let block = col()
        .w_full()
        .items_start()
        .py_1()
        .child(head.child(icon(arrow(open), 14.)).test_support());
    if !open {
        return block;
    }
    let mut details = col()
        .flex_shrink_0()
        .w_full()
        .border_l_1()
        .border_color(p.line)
        .pl(px(12.))
        .gap(px(1.))
        .items_start();
    for (i, step) in steps.iter().enumerate() {
        let id = id.to_owned();
        let kind = Kind::of(&step.call);
        let awaiting_approval = history.awaiting_approval(step);
        let (glyph, color) = if awaiting_approval {
            ("clock", p.warn)
        } else if step.interrupted {
            ("circle-stop", p.muted)
        } else if step.call.status == ToolStatus::Failed {
            ("circle-x", p.bad)
        } else {
            (kind.icon(), p.muted)
        };
        let mut line = control(SharedString::from(format!("tool-step-{row_index}-{i}")), p)
            .max_w_full()
            .h(px(31.))
            .px_1()
            .gap_2()
            .text_size(px(13.))
            .text_color(color)
            .child(icon(glyph, 15.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(step_title(step, awaiting_approval)),
            )
            .on_click(
                cx.listener(move |this, _, _, cx| this.toggle_detail(&id, row_index, Some(i), cx)),
            );
        if step.call.status == ToolStatus::Completed
            && let Some((added, removed)) = *step.stat.get_or_init(|| diff_stat(&step.call.outputs))
        {
            line = line
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(p.good)
                        .child(format!("+{added}")),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(p.bad)
                        .child(format!("-{removed}")),
                );
        }
        if let Some(ms) = step.duration_ms {
            let duration = if ms < 1000 {
                format!("{ms} ms")
            } else {
                format!("{:.1} 秒", ms as f64 / 1000.)
            };
            line = line.child(div().flex_shrink_0().text_size(px(12.)).child(duration));
        }
        details = details.child(line.child(icon(arrow(step.expanded), 12.)).test_support());
        if step.expanded {
            details = details.child(step_output(
                step,
                &format!("{row_index}-{i}"),
                marks.step(i),
                p,
                cx,
            ));
        }
    }
    block.child(div().w_full().pl(px(12.)).mt_1().child(details))
}

#[cfg(test)]
mod tests {
    use goldbot_core::{ToolCallRecord, ToolOrigin, ToolStatus, types::ToolCategory};

    use super::Kind;

    #[test]
    fn kind_uses_structured_origin_instead_of_title_prefix() {
        let mcp_call = ToolCallRecord {
            id: "1".into(),
            name: Some("custom_tool".into()),
            title: "查询接口文档".into(),
            status: ToolStatus::Completed,
            category: Some(ToolCategory::Read),
            origin: ToolOrigin::Mcp,
            input: None,
            locations: vec![],
            outputs: vec![],
        };
        assert_eq!(Kind::of(&mcp_call), Kind::Other);

        let builtin_call = ToolCallRecord {
            id: "2".into(),
            name: Some("read".into()),
            title: "MCP 配置说明.md".into(),
            status: ToolStatus::Completed,
            category: Some(ToolCategory::Read),
            origin: ToolOrigin::Builtin,
            input: None,
            locations: vec![],
            outputs: vec![],
        };
        assert_eq!(Kind::of(&builtin_call), Kind::Read);
    }

    #[test]
    fn kind_keeps_skill_override_and_falls_back_via_core_tool_category() {
        let legacy = |name: &str, category: Option<ToolCategory>| ToolCallRecord {
            id: name.into(),
            name: Some(name.into()),
            title: name.into(),
            status: ToolStatus::Completed,
            category,
            origin: ToolOrigin::Builtin,
            input: None,
            locations: vec![],
            outputs: vec![],
        };

        // 桌面端保留对 skill 的展示覆写，无论是否带 ToolCategory::Read 均归为 Other。
        assert_eq!(
            Kind::of(&legacy("skill", Some(ToolCategory::Read))),
            Kind::Other
        );
        assert_eq!(Kind::of(&legacy("skill", None)), Kind::Other);

        // 旧回放 category == None 时回退到 ToolCategory::from_tool_name。
        assert_eq!(Kind::of(&legacy("read", None)), Kind::Read);
        assert_eq!(Kind::of(&legacy("write", None)), Kind::Edit);
        assert_eq!(Kind::of(&legacy("update", None)), Kind::Edit);
        assert_eq!(Kind::of(&legacy("shell", None)), Kind::Run);
        assert_eq!(Kind::of(&legacy("search", None)), Kind::Search);
        assert_eq!(Kind::of(&legacy("glob", None)), Kind::Search);
        assert_eq!(Kind::of(&legacy("web_search", None)), Kind::Web);
        assert_eq!(Kind::of(&legacy("memory", None)), Kind::Other);
    }
}
