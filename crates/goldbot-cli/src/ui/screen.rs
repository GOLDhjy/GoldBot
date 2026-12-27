use std::{
    io::{self, Write},
    ops::Range,
};

use crossterm::{
    cursor, queue,
    style::{Color, Print, Stylize},
    terminal::{Clear, ClearType},
};
use unicode_width::UnicodeWidthChar;

use crate::ui::agents::AgentPanel;
use crate::ui::symbols::Symbols;
use goldbot_core::{
    AgentView, AssistMode, IMAGE_LABEL, ImageInput, SessionSnapshot, TodoItem, TodoStatus,
};

const TITLE_BORDER_COLOR: Color = Color::Rgb {
    r: 221,
    g: 120,
    b: 255,
};
const TITLE_TEXT_COLOR: Color = Color::Rgb {
    r: 235,
    g: 142,
    b: 255,
};
const TITLE_MUTED_TEXT_COLOR: Color = Color::Rgb {
    r: 170,
    g: 170,
    b: 176,
};
const TITLE_LOGO_CYAN: Color = Color::Rgb {
    r: 61,
    g: 203,
    b: 255,
};
const TITLE_LOGO_MAGENTA: Color = Color::Rgb {
    r: 221,
    g: 120,
    b: 255,
};
const TITLE_LOGO_GOLD: Color = Color::Rgb {
    r: 255,
    g: 196,
    b: 61,
};
const TITLE_LOGO_GREEN: Color = Color::Rgb {
    r: 81,
    g: 245,
    b: 171,
};
const TITLE_CARD_MAX_INNER_WIDTH: usize = 72;

fn render_title_logo_line(row: usize) -> String {
    match row {
        0 => format!(
            "{}{}{}{}{}",
            "\u{256D}".with(TITLE_LOGO_CYAN).bold(),
            "\u{2500}".with(TITLE_LOGO_CYAN).bold(),
            "\u{2500}".with(TITLE_LOGO_CYAN).bold(),
            "\u{2500}".with(TITLE_LOGO_CYAN).bold(),
            "\u{256E}".with(TITLE_LOGO_CYAN).bold()
        ),
        1 => format!(
            "{}{}{}{}{}",
            "\u{2502}".with(TITLE_LOGO_CYAN).bold(),
            "<".with(TITLE_LOGO_MAGENTA).bold(),
            "/".with(TITLE_LOGO_GOLD).bold(),
            ">".with(TITLE_LOGO_MAGENTA).bold(),
            "\u{2502}".with(TITLE_LOGO_CYAN).bold()
        ),
        _ => format!(
            "{}{}{}{}{}",
            "\u{2570}".with(TITLE_LOGO_CYAN).bold(),
            "\u{2500}".with(TITLE_LOGO_CYAN).bold(),
            "\u{2581}".with(TITLE_LOGO_GREEN).bold(),
            "\u{2500}".with(TITLE_LOGO_CYAN).bold(),
            "\u{256F}".with(TITLE_LOGO_CYAN).bold()
        ),
    }
}

fn title_logo_width() -> usize {
    (0..3)
        .map(|row| rendered_text_width(&strip_ansi(&render_title_logo_line(row))))
        .max()
        .unwrap_or(0)
}

fn render_title_border(left: char, right: char, inner_width: usize) -> String {
    let horizontal = "\u{2500}".repeat(inner_width + 2);
    format!(
        "{}{}{}",
        left.with(TITLE_BORDER_COLOR).bold(),
        horizontal.as_str().with(TITLE_BORDER_COLOR).bold(),
        right.with(TITLE_BORDER_COLOR).bold()
    )
}

fn render_title_row(content: String, inner_width: usize) -> String {
    let width = rendered_text_width(&strip_ansi(&content));
    let padding = inner_width.saturating_sub(width);
    format!(
        "{} {}{} {}",
        "\u{2502}".with(TITLE_BORDER_COLOR).bold(),
        content,
        " ".repeat(padding),
        "\u{2502}".with(TITLE_BORDER_COLOR).bold()
    )
}

fn render_title_banner_lines(cols: usize, info_lines: &[String]) -> Vec<String> {
    let logo_width = title_logo_width();
    let available = cols.saturating_sub(4);
    let max_inner_width = available.min(TITLE_CARD_MAX_INNER_WIDTH);
    let min_inner_width = logo_width + 2 + 16;
    if max_inner_width < min_inner_width {
        return info_lines.to_vec();
    }

    let inner_width = max_inner_width;
    let text_budget = inner_width.saturating_sub(logo_width + 2);
    let mut lines = Vec::with_capacity(5);
    lines.push(render_title_border('\u{256D}', '\u{256E}', inner_width));
    for (i, raw_line) in info_lines.iter().take(3).enumerate() {
        let text = fit_single_line_tail(raw_line, text_budget);
        let styled = if i == 0 {
            text.with(TITLE_TEXT_COLOR).bold().to_string()
        } else {
            text.with(TITLE_MUTED_TEXT_COLOR).to_string()
        };
        lines.push(render_title_row(
            format!("{}  {}", render_title_logo_line(i), styled),
            inner_width,
        ));
    }
    lines.push(render_title_border('\u{2570}', '\u{256F}', inner_width));
    lines
}

pub(crate) struct Screen {
    // 把清除旧内容、绘制和光标归位一起提交，避免逐行刷新时露出空白。
    stdout: io::BufWriter<io::Stdout>,
    /// When true, all TUI rendering is suppressed (used with -p headless mode).
    pub headless: bool,
    pub(crate) task_error: Option<String>,
    pub task_collapsed: bool,
    pub(super) llm_stream_preview: String,
    pub(super) llm_preview_shown: String,
    pub status: String,
    pub status_right: String,
    pub input: String,
    /// 按输入顺序保存真实图片的字节位置，用户键入的同名文字不关联附件。
    pub(super) input_images: Vec<(usize, ImageInput)>,
    pub task_lines: usize,
    pub task_rendered: Vec<String>,
    pub managed_lines: usize,
    pub confirm_selected: Option<usize>,
    pub pending_undo: bool,
    pub input_focused: bool,
    /// When non-empty, the confirm menu renders these labels instead of the hardcoded Execute/Skip/Abort/Add Note.
    pub question_labels: Vec<String>,
    /// Active todo progress panel items.
    pub todo_items: Vec<TodoItem>,
    /// Current Shift+Tab assist mode.
    pub assist_mode: AssistMode,
    /// Whether the agent is currently running (shows animated spinner).
    pub is_running: bool,
    /// Spinner animation frame counter, incremented by the main loop.
    pub spinner_tick: u64,
    /// 输入光标字节偏移
    pub input_cursor: usize,
    /// 光标在 hint 行上方几行（0=hint 行，1=单行旧行为，N=多行）
    cursor_rows_above_hint: usize,
    /// 上次绘制时的终端尺寸和状态栏高度，变化后需要重新布局。
    last_size: (u16, u16),
    last_status_rows: usize,
    /// @ 文件选择器：待显示的候选文件路径（相对路径字符串）
    pub at_file_labels: Vec<String>,
    /// @ 文件选择器：当前选中的索引
    pub at_file_sel: usize,
    /// / 命令选择器：待显示的命令名+描述列表（"name  description" 格式）
    pub command_labels: Vec<String>,
    /// / 命令选择器：当前选中的索引
    pub command_sel: usize,
    /// /model 选择器：待显示的标签列表
    pub model_picker_labels: Vec<String>,
    /// /model 选择器：当前选中的索引
    pub model_picker_sel: usize,
    /// 同一轮的动态子代理和 DAG 节点共用活动面板。
    pub(super) agents: AgentPanel,
    /// 排队中的用户消息队列显示（预览文本）
    pub message_queue_labels: Vec<String>,
    /// 最新完成轮次顺带预测的下一步追问建议（仅内存保留）。
    pub followup_suggestion: Option<String>,
}

impl Screen {
    pub(crate) fn new_headless() -> io::Result<Self> {
        Ok(Self {
            stdout: io::BufWriter::new(io::stdout()),
            headless: true,
            task_error: None,
            task_collapsed: false,
            llm_stream_preview: String::new(),
            llm_preview_shown: String::new(),
            status: String::new(),
            status_right: String::new(),
            input: String::new(),
            input_images: Vec::new(),
            task_lines: 0,
            task_rendered: Vec::new(),
            managed_lines: 2,
            confirm_selected: None,
            pending_undo: false,
            input_focused: true,
            question_labels: Vec::new(),
            todo_items: Vec::new(),
            assist_mode: AssistMode::default(),
            is_running: false,
            spinner_tick: 0,
            input_cursor: 0,
            cursor_rows_above_hint: 0,
            last_size: (0, 0),
            last_status_rows: 1,
            at_file_labels: Vec::new(),
            at_file_sel: 0,
            command_labels: Vec::new(),
            command_sel: 0,
            model_picker_labels: Vec::new(),
            model_picker_sel: 0,
            agents: AgentPanel::default(),
            message_queue_labels: Vec::new(),
            followup_suggestion: None,
        })
    }

    pub(crate) fn new(snapshot: &SessionSnapshot) -> io::Result<Self> {
        let mut s = Self::new_headless()?;
        s.headless = false;
        let cols = crossterm::terminal::size()
            .map(|(c, _)| c.max(1) as usize)
            .unwrap_or(80);
        let subtitle_lines = startup_subtitle_lines(&snapshot.settings.backend, &snapshot.cwd);
        queue!(s.stdout, cursor::MoveToColumn(0), Print("\r\n"))?;
        for line in render_title_banner_lines(cols, &subtitle_lines) {
            queue!(
                s.stdout,
                cursor::MoveToColumn(0),
                Clear(ClearType::CurrentLine),
                Print(format!("{line}\r\n"))
            )?;
        }

        queue!(
            s.stdout,
            cursor::MoveToColumn(0),
            Clear(ClearType::CurrentLine),
            Print("\r\n"),
            Print(format!("{} ", Symbols::current().prompt))
        )?;
        let _ = queue!(s.stdout, cursor::Hide);
        s.stdout.flush()?;
        Ok(s)
    }

    fn clear_managed(&mut self) {
        if self.headless {
            return;
        }
        // 如果光标在 hint 行上方，先移回 hint 行（managed 区底部）
        if self.cursor_rows_above_hint > 0 {
            let down = self.cursor_rows_above_hint.min(u16::MAX as usize) as u16;
            let _ = queue!(self.stdout, cursor::MoveDown(down));
            self.cursor_rows_above_hint = 0;
        }
        let up = self.managed_lines.saturating_sub(1).min(u16::MAX as usize) as u16;
        let _ = queue!(
            self.stdout,
            cursor::MoveToColumn(0),
            cursor::MoveUp(up),
            Clear(ClearType::FromCursorDown),
        );
    }

    pub(crate) fn set_agents(&mut self, agents: Vec<AgentView>) {
        self.agents.update(agents);
    }

    pub(crate) fn clear_agents(&mut self) {
        self.agents = AgentPanel::default();
    }

    fn draw_managed(&mut self) {
        if self.headless {
            return;
        }
        self.last_size = crossterm::terminal::size().unwrap_or((80, 24));
        let (cols, rows) = self.last_size;
        let cols = cols.max(1) as usize;

        let _ = queue!(self.stdout, cursor::Hide);

        // ── Todo panel (topmost in managed area) ──
        let todo_rows = self.draw_todo_panel(cols);

        // ── Queued input panel ──
        let queue_rows = self.draw_message_queue_panel(cols);

        // ── @ file picker panel ──
        let at_file_rows = self.draw_at_file_panel(cols);

        // ── / command picker panel ──
        let command_rows = self.draw_command_panel(cols);

        // ── /model picker panel ──
        let model_picker_rows = self.draw_model_picker_panel(cols);

        if let Some(selected) = self.confirm_selected {
            let sym = Symbols::current();
            let (labels, hint): (&[&str], String) = if self.pending_undo {
                (
                    &[],
                    format!("{} ↑/↓ 选择，Enter 确认，Esc 取消", sym.prompt),
                )
            } else if self.question_labels.is_empty() {
                (
                    &["Execute", "Skip", "Abort", "Add Note"],
                    format!("{} 直接输入补充说明，或 ↑/↓ 选择后 Enter", sym.prompt),
                )
            } else {
                (
                    &[],
                    format!("{} ↑/↓ 选择，Enter 确认，Esc 返回", sym.prompt),
                )
            };

            // 会话列表可以很长，只绘制选中项附近的窗口。
            let choices = self
                .question_labels
                .iter()
                .map(String::as_str)
                .chain(labels.iter().copied());
            let count = self.question_labels.len() + labels.len();
            let visible = count.min(8);
            let start = selected.saturating_sub(visible / 2).min(count - visible);
            for (i, item) in choices.enumerate().skip(start).take(visible) {
                let num = format!("{}.", i + 1);
                let label = fit_single_line_tail(item, cols.saturating_sub(6 + num.len()));
                let line = if i == selected {
                    format!(
                        "  {} {} {}\r\n",
                        sym.prompt.cyan().bold(),
                        num.cyan().bold(),
                        label.bold().white()
                    )
                } else {
                    format!("    {} {}\r\n", num, label).grey().to_string()
                };
                let _ = queue!(self.stdout, Print(line));
            }
            let hint = fit_single_line_tail(&hint, cols);
            let _ = queue!(self.stdout, Print(hint.dark_yellow().to_string()));
            self.managed_lines = todo_rows
                + queue_rows
                + at_file_rows
                + command_rows
                + model_picker_rows
                + visible
                + 1;
        } else {
            let sym = Symbols::current();
            let status_lines = self.status_lines(cols);
            let status_rows = status_lines.len().max(1);
            self.last_status_rows = status_rows;
            // 给输入、状态和提示行留足空间，避免面板挤出终端后无法原地刷新。
            let input_lines: Vec<&str> = self.input.split('\n').collect();
            let input_row_count = input_lines.len();
            let other_rows = todo_rows
                + queue_rows
                + at_file_rows
                + command_rows
                + model_picker_rows
                + status_rows
                + input_row_count
                + 1;
            let available = (rows as usize).saturating_sub(other_rows);
            let agent_lines = self.agents.lines(cols.saturating_sub(3), available);
            for line in &agent_lines {
                let _ = queue!(self.stdout, Print(format!("  {line}\r\n")));
            }
            if status_lines.is_empty() {
                let _ = queue!(self.stdout, Print("\r\n"));
            } else {
                for line in status_lines {
                    let _ = queue!(self.stdout, Print(format!("  {}\r\n", line)));
                }
            }

            // ── Multi-line input rendering ──
            let prompt_str = format!("{} ", sym.prompt);
            let prompt_width = rendered_text_width(&prompt_str);
            let input_budget = cols.saturating_sub(prompt_width);
            let indent = " ".repeat(prompt_width);

            for (i, line) in input_lines.iter().enumerate() {
                let rendered = if i == 0 {
                    if let Some(suggestion) = self.visible_followup_suggestion() {
                        format!(
                            "{}{}",
                            prompt_str,
                            Self::format_followup_placeholder(suggestion, input_budget)
                        )
                    } else {
                        let shown = fit_single_line_tail(line, input_budget);
                        if self.input_focused {
                            format!("{}{}", prompt_str, shown)
                        } else {
                            format!("{}{}", prompt_str, shown).grey().to_string()
                        }
                    }
                } else {
                    let shown = fit_single_line_tail(line, input_budget);
                    if self.input_focused {
                        format!("{}{}", indent, shown)
                    } else {
                        format!("{}{}", indent, shown).grey().to_string()
                    }
                };
                let _ = queue!(self.stdout, Print(format!("{}\r\n", rendered)));
            }

            let mode_hint = match self.assist_mode {
                AssistMode::Off => format!(
                    "  {} {}{}",
                    sym.arrow_right.dark_grey(),
                    "mode: agent".grey(),
                    " (shift+tab to cycle)".grey(),
                ),
                AssistMode::Yolo => format!(
                    "  {} {} {}{}",
                    format!("{}{}", sym.arrow_right, sym.arrow_right)
                        .green()
                        .bold(),
                    "mode:".grey(),
                    self.assist_mode.display_name().green().bold(),
                    " (shift+tab to cycle)".grey(),
                ),
                AssistMode::Plan => format!(
                    "  {} {} {}{}",
                    format!("{}{}", sym.arrow_right, sym.arrow_right)
                        .cyan()
                        .bold(),
                    "mode:".grey(),
                    "plan".cyan().bold(),
                    " (shift+tab to cycle)".grey(),
                ),
            };
            let _ = queue!(self.stdout, Print(mode_hint));
            self.managed_lines = other_rows + agent_lines.len();

            // 光标归位
            if self.input_focused {
                let (cursor_row, cursor_col) = self.cursor_row_col();
                let lines_below_cursor = input_row_count - cursor_row;
                let col_offset = prompt_width + cursor_col;
                let up = lines_below_cursor.min(u16::MAX as usize) as u16;
                let col = col_offset.min(u16::MAX as usize) as u16;
                let _ = queue!(
                    self.stdout,
                    cursor::MoveUp(up),
                    cursor::MoveToColumn(col),
                    cursor::Show
                );
                self.cursor_rows_above_hint = lines_below_cursor;
            } else {
                self.cursor_rows_above_hint = 0;
            }
        }
        let _ = self.stdout.flush();
    }

    /// Render the todo progress panel above the main status area.
    /// Returns the number of terminal rows consumed.
    fn draw_todo_panel(&mut self, cols: usize) -> usize {
        if self.todo_items.is_empty() {
            return 0;
        }

        let sym = Symbols::current();
        // Count stats
        let total = self.todo_items.len();
        let done = self
            .todo_items
            .iter()
            .filter(|t| t.status == TodoStatus::Done)
            .count();
        let header = format!("  {} Todos ({}/{})", sym.arrow_down.grey(), done, total);
        let _ = queue!(self.stdout, Print(format!("{}\r\n", header.grey())));

        let budget = cols.saturating_sub(rendered_text_width("      "));
        let mut rows = 1; // header
        for item in &self.todo_items {
            let (icon, styled_label) = match item.status {
                TodoStatus::Done => (
                    sym.check.to_string(),
                    item.label.as_str().green().to_string(),
                ),
                TodoStatus::Running => (
                    sym.running.to_string(),
                    item.label.as_str().bold().white().to_string(),
                ),
                TodoStatus::Pending => (
                    sym.pending.to_string(),
                    item.label.as_str().grey().to_string(),
                ),
            };
            let label = fit_single_line_tail(&strip_ansi(&styled_label), budget);
            let styled = match item.status {
                TodoStatus::Done => label.green().to_string(),
                TodoStatus::Running => label.bold().white().to_string(),
                TodoStatus::Pending => label.grey().to_string(),
            };
            let _ = queue!(self.stdout, Print(format!("    {} {}\r\n", icon, styled)));
            rows += 1;
        }
        rows
    }

    /// Render the queued input panel below the todo panel.
    /// Returns the number of terminal rows consumed.
    fn draw_message_queue_panel(&mut self, cols: usize) -> usize {
        if !self.is_running || self.message_queue_labels.is_empty() {
            return 0;
        }

        let sym = Symbols::current();
        let count = self.message_queue_labels.len();
        let header = format!("  {} Queued ({count})", sym.arrow_down.grey());
        let _ = queue!(self.stdout, Print(format!("{}\r\n", header.grey())));

        let max_visible = 3.min(count);
        let budget = cols.saturating_sub(rendered_text_width("      "));
        let mut rows = 1;
        for (idx, label) in self
            .message_queue_labels
            .iter()
            .take(max_visible)
            .enumerate()
        {
            let trimmed = fit_single_line_tail(label, budget);
            let line = if idx == 0 {
                format!(
                    "  {} {}\r\n",
                    sym.record.cyan().bold(),
                    trimmed.bold().white()
                )
            } else {
                format!("    {}\r\n", trimmed).grey().to_string()
            };
            let _ = queue!(self.stdout, Print(line));
            rows += 1;
        }

        if count > max_visible {
            let remaining = count - max_visible;
            let _ = queue!(
                self.stdout,
                Print(format!("    {}\r\n", format!("+{remaining} more").grey()))
            );
            rows += 1;
        }

        rows
    }

    /// Render the @ file picker panel below the todo panel.
    /// Returns the number of terminal rows consumed.
    fn draw_at_file_panel(&mut self, cols: usize) -> usize {
        if self.at_file_labels.is_empty() {
            return 0;
        }

        let sym = Symbols::current();
        let count = self.at_file_labels.len();
        let header = format!("  {} 文件 ({count})", sym.arrow_down);
        let _ = queue!(self.stdout, Print(format!("{}\r\n", header.grey())));

        let max_visible = 8.min(count);
        // Sliding window: keep selected item visible
        let half = max_visible / 2;
        let start = if self.at_file_sel > half {
            (self.at_file_sel - half).min(count.saturating_sub(max_visible))
        } else {
            0
        };
        let end = (start + max_visible).min(count);

        let budget = cols.saturating_sub(6);
        let mut rows = 1; // header row
        for i in start..end {
            let label = &self.at_file_labels[i];
            let trimmed = fit_single_line_tail(label, budget);
            let line = if i == self.at_file_sel {
                format!(
                    "  {} {}\r\n",
                    sym.prompt.cyan().bold(),
                    trimmed.bold().white()
                )
            } else {
                format!("    {}\r\n", trimmed).grey().to_string()
            };
            let _ = queue!(self.stdout, Print(line));
            rows += 1;
        }
        rows
    }

    /// Render the / command picker panel. Returns the number of terminal rows consumed.
    fn draw_command_panel(&mut self, cols: usize) -> usize {
        if self.command_labels.is_empty() {
            return 0;
        }

        let count = self.command_labels.len();
        let max_visible = 8.min(count);
        let half = max_visible / 2;
        let start = if self.command_sel > half {
            (self.command_sel - half).min(count.saturating_sub(max_visible))
        } else {
            0
        };
        let end = (start + max_visible).min(count);

        let sym = Symbols::current();
        let budget = cols.saturating_sub(6);
        let mut rows = 0;
        for i in start..end {
            let label = &self.command_labels[i];
            let trimmed = fit_single_line_tail(label, budget);
            let line = if i == self.command_sel {
                format!(
                    "  {} {}\r\n",
                    sym.prompt.cyan().bold(),
                    trimmed.bold().white()
                )
            } else {
                format!("    {}\r\n", trimmed).grey().to_string()
            };
            let _ = queue!(self.stdout, Print(line));
            rows += 1;
        }
        rows
    }

    /// Render the /model picker panel. Returns the number of terminal rows consumed.
    fn draw_model_picker_panel(&mut self, cols: usize) -> usize {
        if self.model_picker_labels.is_empty() {
            return 0;
        }
        let count = self.model_picker_labels.len();
        let max_visible = 8.min(count);
        let half = max_visible / 2;
        let start = if self.model_picker_sel > half {
            (self.model_picker_sel - half).min(count.saturating_sub(max_visible))
        } else {
            0
        };
        let end = (start + max_visible).min(count);
        let sym = Symbols::current();
        let budget = cols.saturating_sub(6);
        let mut rows = 0;
        for i in start..end {
            let label = &self.model_picker_labels[i];
            let trimmed = fit_single_line_tail(label, budget);
            let line = if i == self.model_picker_sel {
                format!(
                    "  {} {}\r\n",
                    sym.prompt.cyan().bold(),
                    trimmed.bold().white()
                )
            } else {
                format!("    {}\r\n", trimmed).grey().to_string()
            };
            let _ = queue!(self.stdout, Print(line));
            rows += 1;
        }
        rows
    }

    pub(crate) fn emit(&mut self, lines: &[String]) {
        if self.headless {
            return;
        }
        self.task_lines += lines.iter().map(|l| self.rendered_rows(l)).sum::<usize>();
        self.task_rendered.extend(lines.iter().cloned());
        self.clear_managed();
        for line in lines {
            let _ = queue!(self.stdout, Print(format!("{}\r\n", line)));
        }
        self.draw_managed();
    }

    pub(crate) fn refresh(&mut self) {
        if self.headless {
            return;
        }
        self.clear_managed();
        self.draw_managed();
    }

    /// 清空整个终端屏幕，重置任务记录，重新绘制底部管理区。
    pub(crate) fn clear_screen(&mut self) {
        if self.headless {
            self.reset_task_lines();
            self.input_cursor = 0;
            return;
        }
        let reserve_rows = self.managed_lines.max(3);
        self.task_lines = 0;
        self.task_rendered.clear();
        self.managed_lines = 3;
        self.input_cursor = 0;
        self.cursor_rows_above_hint = 0;
        let target_row = crossterm::terminal::size()
            .map(|(_, rows)| rows.saturating_sub(reserve_rows.min(u16::MAX as usize) as u16))
            .unwrap_or(0);
        let _ = queue!(
            self.stdout,
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            cursor::MoveTo(0, target_row)
        );
        self.draw_managed();
    }

    /// 只刷新末两行，不把中间快照追加到滚动区或会话历史。
    pub(crate) fn show_shell_preview(&mut self, label: &str, output: &str) {
        let plain = strip_ansi(output);
        let mut tail = plain
            .rsplit(['\r', '\n'])
            .filter(|line| !line.trim().is_empty())
            .take(2)
            .map(|line| fit_single_line_tail(&super::format::safe_text(line), 120))
            .collect::<Vec<_>>();
        if !tail.is_empty() {
            tail.reverse();
            self.status = format!("{label} · {}", tail.join("\n"));
            self.refresh_status_only();
        }
    }

    fn status_lines(&self, cols: usize) -> Vec<String> {
        let budget = cols.saturating_sub(2);
        if !self.is_running {
            return compose_status_lines(&self.status, &self.status_right, budget, 1);
        }
        let frames = Symbols::current().spinner_frames;
        let frame = frames[self.spinner_tick as usize % frames.len()];
        let label = if self.status.is_empty() {
            "Working..."
        } else {
            &self.status
        };
        let status = format!("{} {label}", frame.cyan().bold());
        compose_status_lines(&status, &self.status_right, budget, 3)
    }

    /// 从输入行或提示行向上定位。待办和子代理都在状态栏上方，不影响偏移。
    fn status_row_offset(&self, size: (u16, u16), rows: usize) -> Option<u16> {
        if size != self.last_size
            || rows != self.last_status_rows
            || self.confirm_selected.is_some()
            || !self.message_queue_labels.is_empty()
            || !self.at_file_labels.is_empty()
            || !self.command_labels.is_empty()
            || !self.model_picker_labels.is_empty()
            || self.input.contains('\n')
        {
            return None;
        }
        Some((rows + usize::from(self.cursor_rows_above_hint == 0)) as u16)
    }

    /// 动画和流式预览只更新状态行，布局变化时重绘整个底部区域。
    pub(crate) fn refresh_status_only(&mut self) {
        if self.headless {
            return;
        }

        let size = crossterm::terminal::size().unwrap_or((80, 24));
        let new_lines = self.status_lines(size.0.max(1) as usize);
        let Some(up) = self.status_row_offset(size, new_lines.len().max(1)) else {
            self.refresh();
            return;
        };

        let _ = queue!(
            self.stdout,
            cursor::Hide,
            cursor::MoveToColumn(0),
            cursor::MoveUp(up)
        );

        if new_lines.is_empty() {
            let _ = queue!(self.stdout, Clear(ClearType::CurrentLine), Print("\r\n"));
        } else {
            for line in &new_lines {
                let _ = queue!(
                    self.stdout,
                    Clear(ClearType::CurrentLine),
                    Print(format!("  {}\r\n", line))
                );
            }
        }

        // 打印完状态行后，光标位于 prompt 行开头，恢复到原来位置
        if self.cursor_rows_above_hint > 0 {
            let prompt_str = format!("{} ", Symbols::current().prompt);
            let prompt_width = rendered_text_width(&prompt_str);
            let (_, cursor_col) = self.cursor_row_col();
            let input_col = (prompt_width + cursor_col).min(u16::MAX as usize) as u16;
            let _ = queue!(self.stdout, cursor::MoveToColumn(input_col), cursor::Show);
        } else {
            // 移回 hint 行（仅向下一行，不显示光标）
            let _ = queue!(self.stdout, cursor::MoveDown(1));
        }

        let _ = self.stdout.flush();
    }

    pub(crate) fn reset_task_lines(&mut self) {
        self.task_lines = 0;
        self.task_rendered.clear();
    }

    pub(crate) fn rendered_rows(&self, line: &str) -> usize {
        let cols = crossterm::terminal::size()
            .map(|(c, _)| c.max(1) as usize)
            .unwrap_or(80);
        let plain = strip_ansi(line);
        let width = rendered_text_width(plain.as_str());
        width.saturating_sub(1) / cols + 1
    }

    pub(crate) fn collapse_to(&mut self, kept: &[String]) {
        if self.headless {
            return;
        }
        let rendered_rows = self
            .task_rendered
            .iter()
            .map(|line| self.rendered_rows(line))
            .sum::<usize>();
        let up = rendered_rows
            .saturating_add(self.managed_lines.saturating_sub(1))
            .min(u16::MAX as usize) as u16;
        let _ = queue!(
            self.stdout,
            cursor::MoveToColumn(0),
            cursor::MoveUp(up),
            Clear(ClearType::FromCursorDown),
        );
        self.task_lines = 0;
        self.task_rendered.clear();
        for line in kept {
            let _ = queue!(self.stdout, Print(format!("{}\r\n", line)));
            self.task_lines += self.rendered_rows(line);
            self.task_rendered.push(line.clone());
        }
        self.draw_managed();
    }

    // ── Cursor helper methods ────────────────────────────────────────────────

    /// Move cursor left by one char. Returns true if moved.
    pub fn cursor_left(&mut self) -> bool {
        if self.input_cursor == 0 {
            return false;
        }
        // Find the previous char boundary
        let mut pos = self.input_cursor - 1;
        while pos > 0 && !self.input.is_char_boundary(pos) {
            pos -= 1;
        }
        self.input_cursor = self.image_start_at(pos).unwrap_or(pos);
        true
    }

    /// Move cursor right by one char. Returns true if moved.
    pub fn cursor_right(&mut self) -> bool {
        if self.input_cursor >= self.input.len() {
            return false;
        }
        let ch = self.input[self.input_cursor..].chars().next().unwrap();
        self.input_cursor += ch.len_utf8();
        if let Some(start) = self.image_start_at(self.input_cursor) {
            self.input_cursor = start + IMAGE_LABEL.len();
        }
        true
    }

    /// Move cursor left by one word (Ctrl+Left).
    pub fn cursor_word_left(&mut self) {
        if self.input_cursor == 0 {
            return;
        }
        let bytes = self.input.as_bytes();
        let mut pos = self.input_cursor;
        // Skip whitespace
        while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        // Skip word chars
        while pos > 0 && !bytes[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        self.input_cursor = pos;
    }

    /// Move cursor right by one word (Ctrl+Right).
    pub fn cursor_word_right(&mut self) {
        let len = self.input.len();
        if self.input_cursor >= len {
            return;
        }
        let bytes = self.input.as_bytes();
        let mut pos = self.input_cursor;
        // Skip word chars
        while pos < len && !bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        // Skip whitespace
        while pos < len && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        self.input_cursor = pos;
    }

    /// Move cursor up one line. Returns true if moved.
    pub fn cursor_up(&mut self) -> bool {
        let (row, col) = self.cursor_row_col();
        if row == 0 {
            return false;
        }
        self.move_cursor_to_line_col(row - 1, col);
        true
    }

    /// Move cursor down one line. Returns true if moved.
    pub fn cursor_down(&mut self) -> bool {
        let (row, col) = self.cursor_row_col();
        let line_count = self.input_line_count();
        if row + 1 >= line_count {
            return false;
        }
        self.move_cursor_to_line_col(row + 1, col);
        true
    }

    /// Move cursor to start of current line.
    pub fn cursor_home(&mut self) {
        // Find the start of the current line
        let before = &self.input[..self.input_cursor];
        if let Some(nl_pos) = before.rfind('\n') {
            self.input_cursor = nl_pos + 1;
        } else {
            self.input_cursor = 0;
        }
    }

    /// Move cursor to end of current line.
    pub fn cursor_end(&mut self) {
        let after = &self.input[self.input_cursor..];
        if let Some(nl_pos) = after.find('\n') {
            self.input_cursor += nl_pos;
        } else {
            self.input_cursor = self.input.len();
        }
    }

    // 图片标记是一个整体，光标不能停在标记内部。
    fn image_start_at(&self, pos: usize) -> Option<usize> {
        self.input_images.iter().find_map(|&(start, _)| {
            (start < pos && pos < start + IMAGE_LABEL.len()).then_some(start)
        })
    }

    /// 所有局部编辑都在此同步附件位置，删除标记时同时释放图片。
    pub(super) fn replace_input(&mut self, range: Range<usize>, text: &str) {
        self.input_images.retain_mut(|(offset, _)| {
            if *offset >= range.end {
                *offset = *offset - range.len() + text.len();
                true
            } else {
                *offset + IMAGE_LABEL.len() <= range.start
            }
        });
        self.input_cursor = range.start + text.len();
        self.input.replace_range(range, text);
    }

    pub(crate) fn visible_followup_suggestion(&self) -> Option<&str> {
        if !self.input.is_empty()
            || !self.input_focused
            || self.is_running
            || self.confirm_selected.is_some()
            || !self.at_file_labels.is_empty()
            || !self.command_labels.is_empty()
            || !self.model_picker_labels.is_empty()
        {
            return None;
        }
        self.followup_suggestion.as_deref()
    }

    pub(crate) fn format_followup_placeholder(suggestion: &str, max_width: usize) -> String {
        if max_width == 0 {
            return String::new();
        }
        let badge = " [Tab]";
        let badge_width = rendered_text_width(badge);
        if max_width > badge_width + 4 {
            let shown = fit_single_line_head(suggestion, max_width - badge_width);
            format!("{}{}", shown.grey(), badge.dark_grey())
        } else {
            fit_single_line_head(suggestion, max_width)
                .grey()
                .to_string()
        }
    }

    pub(super) fn clear_input(&mut self) {
        self.input.clear();
        self.input_images.clear();
        self.input_cursor = 0;
    }

    pub fn insert_char_at_cursor(&mut self, c: char) {
        self.insert_at_cursor(c.encode_utf8(&mut [0; 4]));
    }

    /// Insert a string at cursor position.
    pub fn insert_at_cursor(&mut self, s: &str) {
        self.replace_input(self.input_cursor..self.input_cursor, s);
    }

    pub fn delete_char_before_cursor(&mut self) {
        let end = self.input_cursor;
        if self.cursor_left() {
            self.replace_input(self.input_cursor..end, "");
        }
    }

    /// Calculate cursor row and column (display width).
    pub fn cursor_row_col(&self) -> (usize, usize) {
        let before = &self.input[..self.input_cursor];
        let row = before.matches('\n').count();
        let last_nl = before.rfind('\n').map(|p| p + 1).unwrap_or(0);
        let col = rendered_text_width(&self.input[last_nl..self.input_cursor]);
        (row, col)
    }

    /// Count total lines in input.
    pub fn input_line_count(&self) -> usize {
        if self.input.is_empty() {
            1
        } else {
            self.input.matches('\n').count() + 1
        }
    }

    /// Move cursor to specified line and column (by display width).
    fn move_cursor_to_line_col(&mut self, target_line: usize, target_col: usize) {
        let mut line = 0;
        let mut line_start = 0;
        for (i, ch) in self.input.char_indices() {
            if line == target_line {
                line_start = i;
                break;
            }
            if ch == '\n' {
                line += 1;
                line_start = i + 1;
            }
        }
        if line < target_line {
            // target_line is beyond input
            self.input_cursor = self.input.len();
            return;
        }
        // Now walk from line_start to find the right column
        let mut col = 0;
        let mut pos = line_start;
        for (i, ch) in self.input[line_start..].char_indices() {
            if ch == '\n' {
                pos = line_start + i;
                break;
            }
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if col + w > target_col {
                pos = line_start + i;
                self.input_cursor = self.image_start_at(pos).unwrap_or(pos);
                return;
            }
            col += w;
            pos = line_start + i + ch.len_utf8();
        }
        self.input_cursor = pos;
    }
}

fn startup_subtitle_lines(
    backend: &goldbot_core::LlmBackend,
    cwd: &std::path::Path,
) -> Vec<String> {
    let version = env!("CARGO_PKG_VERSION");
    let (model, base_url) = backend.display_info();
    let provider = extract_host_from_url(&base_url).unwrap_or_else(|| "本地配置".into());
    let cwd = goldbot_core::paths::display_path(cwd)
        .to_string_lossy()
        .replace('\\', "/");

    vec![
        format!("GoldBot v{version}"),
        format!("{model} · {provider}"),
        cwd,
    ]
}

fn extract_host_from_url(url: &str) -> Option<String> {
    // 只呈现主机和端口，忽略私有网关 URL 携带的登录信息和查询参数。
    let url = reqwest::Url::parse(url).ok()?;
    let mut host = url.host_str()?.to_owned();
    if let Some(port) = url.port() {
        host.push_str(&format!(":{port}"));
    }
    Some(host)
}

pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && matches!(chars.peek(), Some('[')) {
            let _ = chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn rendered_text_width(s: &str) -> usize {
    const TAB_STOP: usize = 8;
    let mut col = 0usize;
    for ch in s.chars() {
        match ch {
            '\t' => {
                let advance = TAB_STOP - (col % TAB_STOP);
                col += advance;
            }
            '\r' | '\n' => {}
            c if c.is_control() => {}
            c => col += UnicodeWidthChar::width(c).unwrap_or(0),
        }
    }
    col
}

pub(crate) fn fit_single_line_head(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }

    let plain = strip_ansi(s).replace('\t', " ");
    if rendered_text_width(plain.as_str()) <= max_width {
        return plain;
    }

    let ellipsis = Symbols::current().ellipsis;
    let ellipsis_width = rendered_text_width(ellipsis);
    if max_width <= ellipsis_width {
        return ellipsis.to_string();
    }
    let budget = max_width - ellipsis_width;

    let mut out = String::new();
    let mut used = 0usize;
    for ch in plain.chars() {
        if ch == '\r' || ch == '\n' || ch.is_control() {
            continue;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

pub(crate) fn fit_single_line_tail(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }

    let plain = strip_ansi(s).replace('\t', " ");
    if rendered_text_width(plain.as_str()) <= max_width {
        return plain;
    }

    let ellipsis = Symbols::current().ellipsis;
    let ellipsis_width = rendered_text_width(ellipsis);
    if max_width <= ellipsis_width {
        return ellipsis.to_string();
    }
    let budget = max_width - ellipsis_width;

    let mut kept_rev: Vec<char> = Vec::new();
    let mut used = 0usize;
    for ch in plain.chars().rev() {
        if ch == '\r' || ch == '\n' || ch.is_control() {
            continue;
        }
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        if used + w > budget {
            break;
        }
        kept_rev.push(ch);
        used += w;
    }

    kept_rev.reverse();
    let mut out = String::new();
    out.push_str(ellipsis);
    out.extend(kept_rev);
    out
}

pub(crate) fn split_tail_lines_by_width(
    s: &str,
    max_width: usize,
    max_lines: usize,
) -> Vec<String> {
    if max_width == 0 || max_lines == 0 {
        return Vec::new();
    }

    let mut wrapped = Vec::new();
    for raw_line in s.lines() {
        let raw_line = raw_line.replace('\t', " ");
        let mut cur = String::new();
        let mut cur_w = 0usize;
        let mut chars = raw_line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                continue;
            }
            if ch == '\u{1b}' && matches!(chars.peek(), Some('[')) {
                // Keep ANSI style sequence in output, but treat it as zero-width.
                cur.push(ch);
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
                for c in chars.by_ref() {
                    cur.push(c);
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
                continue;
            }
            if ch.is_control() {
                continue;
            }
            let w = UnicodeWidthChar::width(ch).unwrap_or(0);
            if w == 0 {
                continue;
            }
            if cur_w + w > max_width && !cur.is_empty() {
                wrapped.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.push(ch);
            cur_w += w;
        }
        if !cur.is_empty() {
            wrapped.push(cur);
        }
    }

    if wrapped.is_empty() {
        return Vec::new();
    }
    if wrapped.len() <= max_lines {
        return wrapped;
    }

    let mut tail = wrapped[wrapped.len() - max_lines..].to_vec();
    if let Some(first) = tail.first_mut() {
        let plain = strip_ansi(first);
        let ellipsis = Symbols::current().ellipsis;
        *first = fit_single_line_tail(&format!("{}{}", ellipsis, plain), max_width);
    }
    tail
}

fn compose_status_lines(
    status_left: &str,
    status_right: &str,
    max_width: usize,
    max_lines: usize,
) -> Vec<String> {
    let mut lines = split_tail_lines_by_width(status_left, max_width, max_lines);
    let right_plain = strip_ansi(status_right);
    if right_plain.is_empty() || max_width == 0 {
        return lines;
    }

    let gap = "  ";
    let gap_width = rendered_text_width(gap);
    let right_width = rendered_text_width(&right_plain);
    if right_width >= max_width {
        return vec![fit_single_line_tail(status_right, max_width)];
    }

    let last = lines.pop().unwrap_or_default();
    let left_budget = max_width.saturating_sub(right_width + gap_width);
    let left = if left_budget == 0 {
        String::new()
    } else {
        fit_single_line_tail(&last, left_budget)
    };
    let left_width = rendered_text_width(&strip_ansi(&left));
    let padding = max_width
        .saturating_sub(left_width)
        .saturating_sub(right_width);

    let mut combined = String::new();
    combined.push_str(&left);
    combined.push_str(&" ".repeat(padding));
    combined.push_str(status_right);
    lines.push(combined);
    lines
}

/// Format discovered skills as a single styled line for `Screen::emit()`.
/// Returns `None` if no skills were found.
pub(crate) fn format_skills_status_line(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let cols = crossterm::terminal::size()
        .map(|(c, _)| c.max(1) as usize)
        .unwrap_or(80);
    let prefix = "Skills  ";
    let sep = format!(" {} ", Symbols::current().dot);
    let mut budget = cols.saturating_sub(rendered_text_width(prefix));

    let mut shown: Vec<String> = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let needed = if i == 0 { 0 } else { rendered_text_width(&sep) };
        let name_w = rendered_text_width(name);
        let remaining = names.len() - i;
        // Reserve space for "+N more" if we can't fit all remaining.
        let more_w = if remaining > 1 {
            rendered_text_width(&sep) + rendered_text_width(&format!("+{}", remaining - 1))
        } else {
            0
        };
        if needed + name_w + more_w <= budget {
            budget = budget.saturating_sub(needed + name_w);
            shown.push(name.as_str().green().to_string());
        } else {
            let more = names.len() - shown.len();
            shown.push(format!("+{more}").grey().to_string());
            break;
        }
    }

    let sep_styled = sep.grey().to_string();
    Some(format!("  {}{}", prefix.grey(), shown.join(&sep_styled)))
}

/// Format the MCP discovery result as a single styled line for `Screen::emit()`.
/// Returns `None` if there are no servers at all.
pub(crate) fn format_mcp_status_line(ok: &[(String, usize)], failed: &[String]) -> Option<String> {
    if ok.is_empty() && failed.is_empty() {
        return None;
    }
    let sep = format!(" {} ", Symbols::current().dot).grey().to_string();
    let mut parts: Vec<String> = ok
        .iter()
        .map(|(name, _)| name.as_str().dark_cyan().to_string())
        .collect();
    for name in failed {
        parts.push(name.as_str().red().to_string());
    }
    Some(format!("  {}{}", "MCP  ".grey(), parts.join(&sep)))
}

#[cfg(test)]
mod tests {
    use super::{
        AgentView, Screen, TodoItem, TodoStatus, extract_host_from_url, render_title_banner_lines,
        startup_subtitle_lines, strip_ansi,
    };

    #[test]
    fn shell_preview_shows_only_latest_lines_without_terminal_controls() {
        let mut screen = Screen::new_headless().unwrap();
        screen.show_shell_preview("Shell", "旧输出\n\x1b[2J编译中\x07\r\n最新进度\n");
        assert_eq!(screen.status, "Shell · 编译中\n最新进度");
        screen.show_shell_preview("自动验证", "20%\r30%\r40%");
        assert_eq!(screen.status, "自动验证 · 30%\n40%");
    }

    #[test]
    fn spinner_and_preview_update_in_place_with_todos_and_agents() {
        let mut screen = Screen::new_headless().unwrap();
        screen.is_running = true;
        screen.todo_items.push(TodoItem {
            label: "核对接口".into(),
            status: TodoStatus::Running,
        });
        let agent = AgentView {
            active: true,
            status: "运行中",
            ..Default::default()
        };
        screen.set_agents(vec![agent; 3]);
        screen.status_right = "24k used / 976k left".into();
        screen.cursor_rows_above_hint = 1;
        let size = (120, 30);
        screen.last_size = size;
        let first = screen.status_lines(120);
        screen.last_status_rows = first.len();

        screen.spinner_tick += 1;
        let next = screen.status_lines(120);
        assert_ne!(first, next);
        assert_eq!(screen.status_row_offset(size, next.len()), Some(1));

        screen.status = "正在比对接口".into();
        let preview = screen.status_lines(120);
        assert_eq!(screen.status_row_offset(size, preview.len()), Some(1));
        screen.cursor_rows_above_hint = 0;
        assert_eq!(screen.status_row_offset(size, preview.len()), Some(2));
        assert_eq!(screen.status_row_offset((80, 30), preview.len()), None);
    }

    #[test]
    fn status_refresh_falls_back_when_preview_wraps_or_menu_opens() {
        let mut screen = Screen::new_headless().unwrap();
        screen.is_running = true;
        let size = (40, 24);
        screen.last_size = size;
        screen.status = "正在比对接口".repeat(5);
        let rows = screen.status_lines(40).len();
        assert!(rows > 1);
        assert_eq!(screen.status_row_offset(size, rows), None);

        screen.last_status_rows = rows;
        screen.confirm_selected = Some(0);
        assert_eq!(screen.status_row_offset(size, rows), None);
    }

    #[test]
    fn title_reads_the_session_model_effort_and_directory() {
        let mut backend =
            goldbot_core::LlmBackend::from_label("DeepSeek", "deepseek-v4-pro").unwrap();
        backend.set_thought_level("max");
        let dir = std::env::temp_dir();
        let lines = startup_subtitle_lines(&backend, &dir);
        assert!(lines[1].starts_with("deepseek-v4-pro · max · "));
        assert_eq!(
            lines[2],
            goldbot_core::paths::display_path(&dir)
                .to_string_lossy()
                .replace('\\', "/")
        );
        let host = extract_host_from_url("https://name:secret@example.test:8443/v1?key=private");
        assert_eq!(host.as_deref(), Some("example.test:8443"));
    }

    #[test]
    fn title_banner_renders_frame() {
        let lines = render_title_banner_lines(
            80,
            &[
                "GoldBot v0.9.7".to_string(),
                "glm-5.1 · open.bigmodel.cn".to_string(),
                "E:/GoldBot".to_string(),
            ],
        );
        assert_eq!(lines.len(), 5);
        assert!(strip_ansi(&lines[0]).starts_with('\u{256D}'));
        assert!(strip_ansi(&lines[4]).starts_with('\u{2570}'));
    }

    #[test]
    fn title_banner_contains_wrapped_info_lines() {
        let lines = render_title_banner_lines(
            80,
            &[
                "GoldBot v0.9.7".to_string(),
                "glm-5.1 · open.bigmodel.cn".to_string(),
                "E:/GoldBot".to_string(),
            ],
        );
        let body = lines
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        assert!(body[1].contains("\u{256D}\u{2500}\u{2500}\u{2500}\u{256E}"));
        assert!(body[1].contains("GoldBot v0.9.7"));
        assert!(body[2].contains("</>"));
        assert!(body[2].contains("glm-5.1 · open.bigmodel.cn"));
        assert!(body[3].contains("E:/GoldBot"));
    }
}
