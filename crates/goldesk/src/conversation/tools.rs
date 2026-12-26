//! 一组相邻工具只占一条对话行。折叠时不创建明细控件，也不计算文件差异。
use std::time::Duration;

use goldbot_core::{ToolCallRecord, ToolOutputPart, ToolStatus, types::ToolCategory};
use gpui_kit::{
    component::{Sizable, spinner::Spinner},
    *,
};
use similar::{ChangeTag, TextDiff};

use super::{copy_button, outputs};
use crate::{
    Chat, Goldesk,
    style::*,
    timeline::{Line, Timeline, ToolStep},
};

#[derive(Clone, Copy, PartialEq, Eq)]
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
        if call.title.starts_with("MCP ") || call.name.as_deref() == Some("skill") {
            return Self::Other;
        }
        match call.category {
            Some(ToolCategory::Read) => Self::Read,
            Some(ToolCategory::Edit) => Self::Edit,
            Some(ToolCategory::Search) => Self::Search,
            Some(ToolCategory::Execute) => Self::Run,
            Some(ToolCategory::Fetch) => Self::Web,
            // 终端产生的旧回放可能只有工具名。
            _ => match call.name.as_deref() {
                Some("read") => Self::Read,
                Some("write" | "update") => Self::Edit,
                Some("shell") => Self::Run,
                Some("search" | "glob") => Self::Search,
                Some("web_search") => Self::Web,
                _ => Self::Other,
            },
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
        let old = file.old_text.as_deref().unwrap_or_default();
        if old.len() + file.new_text.len() > 256 * 1024 {
            return None;
        }
        let changes = TextDiff::configure()
            .timeout(Duration::from_millis(5))
            .diff_lines(old, file.new_text.as_str());
        let (added, removed) = tally.get_or_insert((0, 0));
        for change in changes.iter_all_changes() {
            match change.tag() {
                ChangeTag::Insert => *added += 1,
                ChangeTag::Delete => *removed += 1,
                ChangeTag::Equal => {}
            }
        }
    }
    tally
}

fn step_body(step: &ToolStep) -> String {
    let mut parts = vec![step.call.title.clone()];
    let output = outputs(&step.call.outputs);
    if !output.is_empty() {
        parts.push(output);
    }
    if !step.preview.is_empty() {
        parts.push(step.preview.clone());
    }
    if let Some(exit) = step.exit_code {
        parts.push(format!("退出码 {exit}"));
    }
    parts.join("\n")
}

fn spinner(p: Palette) -> Spinner {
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
    let secs = history.started.map_or(0, |start| start.elapsed().as_secs());
    if secs < 60 {
        format!("{secs} 秒")
    } else {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    }
}

pub(super) fn progress(chat: &Chat, p: Palette) -> Option<impl IntoElement> {
    let history = &chat.history;
    if !chat.handle.snapshot().running
        || matches!(history.lines.last(), Some(Line::Tools(steps)) if steps.iter().any(ToolStep::running))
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

impl Goldesk {
    pub(super) fn tool_group(
        &self,
        id: &str,
        history: &Timeline,
        row_index: usize,
        steps: &[ToolStep],
        p: Palette,
        cx: &mut Context<Self>,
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
            .on_click(cx.listener(move |desk, _, _, cx| {
                desk.toggle_detail(&group_id, row_index, None, cx)
            }));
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
            head = head.child(div().min_w_0().truncate().child(summary.label));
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_detail(&id, row_index, Some(i), cx)
                }));
            if step.call.status == ToolStatus::Completed
                && let Some((added, removed)) =
                    *step.stat.get_or_init(|| diff_stat(&step.call.outputs))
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
                let body = step_body(step);
                details = details.child(
                    row()
                        .items_start()
                        .w_full()
                        .py_1()
                        .pl_1()
                        .gap_1()
                        .rounded_lg()
                        .bg(p.rail)
                        .child(
                            div()
                                .id(SharedString::from(format!("tool-output-{row_index}-{i}")))
                                .p_2()
                                .min_w_0()
                                .flex_1()
                                .max_h(px(300.))
                                .overflow_y_scroll()
                                .font_family(mono())
                                .text_size(px(12.))
                                .line_height(px(19.))
                                .child(body.clone())
                                .test_support(),
                        )
                        .child(copy_button(
                            SharedString::from(format!("tool-copy-{row_index}-{i}")),
                            body,
                            p,
                        )),
                );
            }
        }
        block.child(div().w_full().pl(px(12.)).mt_1().child(details))
    }
}
