//! 终端展示适配器。颜色、按键提示、折叠和菜单都仅在这里处理。

use crossterm::style::Stylize;

use super::{
    format::{collapsed_lines, emit_live_event, sanitize_final_summary_for_tui},
    screen::Screen,
};
use goldbot_core::{
    agent::{events::EventSink, state::AgentState},
    types::AgentEvent,
};

pub(crate) fn display_summary(app: &AgentState, text: &str) -> String {
    let mut summary = sanitize_final_summary_for_tui(text);
    if app.total_usage.total_tokens > 0 {
        summary.push_str(&format!(
            "\n\n[Tokens Used: {} (Prompt: {}, Completion: {})]",
            app.total_usage.total_tokens,
            app.total_usage.prompt_tokens,
            app.total_usage.completion_tokens,
        ));
    }
    summary
}

impl Screen {
    pub(super) fn clear_preview(&mut self) {
        self.llm_stream_preview.clear();
        self.llm_preview_shown.clear();
    }

    /// 限制状态栏的缓存和刷新频率，完整正文仍由运行时处理。
    fn update_preview(&mut self, delta: &str) -> bool {
        self.llm_stream_preview.push_str(delta);
        let cut = self.llm_stream_preview.len().saturating_sub(16_384);
        self.llm_stream_preview
            .drain(..self.llm_stream_preview.ceil_char_boundary(cut));
        let collapsed = self
            .llm_stream_preview
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let preview: String = collapsed
            .chars()
            .skip(collapsed.chars().count().saturating_sub(240))
            .collect();
        if preview.is_empty() {
            return false;
        }

        let punctuation_flush = preview.ends_with(['。', '！', '？', '.', '!', '?', ';', '；']);
        let grew_by = preview
            .chars()
            .count()
            .saturating_sub(self.llm_preview_shown.chars().count());
        let should_refresh = self.llm_preview_shown.is_empty()
            || preview.chars().count() < self.llm_preview_shown.chars().count()
            || !preview.starts_with(&self.llm_preview_shown)
            || grew_by >= 24
            || punctuation_flush;
        if !should_refresh {
            return false;
        }

        self.llm_preview_shown = preview;
        true
    }
}

impl EventSink for Screen {
    fn on_event(&mut self, state: &AgentState, event: AgentEvent) {
        match event {
            AgentEvent::TaskStarted => {
                if state.messages.len() > 1 {
                    self.emit(&[String::new()]);
                }
                self.clear_preview();
                self.reset_task_lines();
                self.confirm_selected = None;
                self.input_focused = true;
                self.task_collapsed = false;
                self.message_queue_labels.clear();
                self.todo_items.clear();
            }
            AgentEvent::QueueChanged(labels) => self.message_queue_labels = labels,
            AgentEvent::Stopped => {
                self.is_running = false;
                self.status.clear();
                self.todo_items.clone_from(&state.todo_items);
            }
            AgentEvent::Status(status) => {
                if status.is_empty() {
                    self.clear_preview();
                }
                self.status = status;
                self.refresh();
            }
            AgentEvent::Notice(text) => self.emit(&[text]),
            AgentEvent::ModeChanged(mode) => self.assist_mode = mode,
            AgentEvent::Agents(views) => {
                if views.is_empty() {
                    self.clear_agents();
                } else {
                    self.set_agents(views);
                }
                self.refresh();
            }
            AgentEvent::Usage {
                used,
                left,
                compact,
                ..
            } => {
                let label = format!(
                    "{} used / {} left",
                    format_token_count_short(used),
                    format_token_count_short(left)
                );
                self.status_right = if compact {
                    label.dark_yellow().to_string()
                } else {
                    label.grey().to_string()
                };
            }
            AgentEvent::ModelStarted => self.clear_preview(),
            AgentEvent::LocalPreview(delta) => {
                if self.update_preview(&delta) {
                    self.on_event(state, AgentEvent::ModelProgress(None));
                }
            }
            AgentEvent::ModelProgress(retry) => {
                let base = if !self.llm_preview_shown.is_empty() {
                    &self.llm_preview_shown
                } else {
                    retry.as_deref().unwrap_or("Thinking...")
                };
                self.status = format_llm_status_with_elapsed(
                    base,
                    state.task_started_at.or(state.llm_call_started_at),
                );
                self.refresh_status_only();
            }
            AgentEvent::ShellOutput { text: output, .. } => self.show_shell_preview(
                state.verification_label().as_deref().unwrap_or("Shell"),
                &output,
            ),
            AgentEvent::PlanText(text) => render_plan(self, &text),
            AgentEvent::Plan(_) => {
                self.todo_items.clone_from(&state.todo_items);
                self.refresh();
            }
            AgentEvent::Question(question) => {
                emit_live_event(
                    self,
                    &AgentEvent::Thinking {
                        text: format!("❓ {}", question.text),
                    },
                );
                if let Some((_, options)) = &state.pending_question {
                    self.question_labels = super::session::question_labels(options);
                }
                self.confirm_selected = Some(0);
                self.input_focused = false;
                self.refresh();
            }
            AgentEvent::NeedsConfirmation { .. } => {
                emit_live_event(self, &event);
                if state.pending_mcp.is_some() {
                    self.question_labels = vec!["取消".into(), "保存 MCP 配置".into()];
                }
                self.confirm_selected = Some(0);
                self.input_focused = false;
                self.refresh();
            }
            AgentEvent::Final { summary } => {
                self.todo_items.clear();
                if !self.message_queue_labels.is_empty() {
                    emit_live_event(
                        self,
                        &AgentEvent::Final {
                            summary: display_summary(state, &summary),
                        },
                    );
                    self.status = format!(
                        "Queued follow-up pending ({})",
                        self.message_queue_labels.len()
                    )
                    .grey()
                    .to_string();
                } else {
                    self.task_collapsed = true;
                    self.collapse_to(&collapsed_lines(state));
                    self.is_running = false;
                    self.confirm_selected = None;
                    self.input_focused = true;
                    self.status = match state.last_task_elapsed {
                        Some(d) => {
                            format!("[Ctrl+d] full details · 总耗时 {}", format_elapsed_short(d))
                                .grey()
                                .to_string()
                        }
                        None => "[Ctrl+d] full details".grey().to_string(),
                    };
                }
                self.refresh();
            }
            AgentEvent::Failed(reason) if state.profile.is_headless() => {
                self.task_error.get_or_insert(reason);
            }
            AgentEvent::Failed(reason) => self.emit(&[reason.dark_yellow().to_string()]),
            _ => emit_live_event(self, &event),
        }
    }
}

fn format_llm_status_with_elapsed(base: &str, started_at: Option<std::time::Instant>) -> String {
    let Some(started_at) = started_at else {
        return base.to_string();
    };
    let elapsed = format_elapsed_short(started_at.elapsed());
    format!("{base} ({elapsed} • esc to interrupt)")
}

fn format_elapsed_short(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        return format!("{secs}s");
    }
    if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        return format!("{m}m {s:02}s");
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h}h {m:02}m {s:02}s")
}

fn format_token_count_short(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        return format!("{:.1}M", tokens as f64 / 1_000_000.0);
    }
    if tokens >= 10_000 {
        return format!("{:.0}k", tokens as f64 / 1_000.0);
    }
    if tokens >= 1_000 {
        return format!("{:.1}k", tokens as f64 / 1_000.0);
    }
    tokens.to_string()
}

fn render_plan(screen: &mut Screen, content: &str) {
    use crate::ui::format::{
        is_markdown_rule_pub, render_inline_markdown_pub, split_key_value_parts_pub,
        strip_ordered_marker_pub,
    };
    let mut lines = vec![String::new()];
    for line in content.lines() {
        let trimmed = line.trim_start();
        // 识别一到六级标题。
        let heading_level = {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if hashes > 0 && hashes <= 6 && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                Some((hashes, trimmed[hashes + 1..].trim()))
            } else {
                None
            }
        };
        let styled = if let Some((level, rest)) = heading_level {
            let text = render_inline_markdown_pub(rest);
            match level {
                1 => format!("  {}", text.bold().green()),
                2 => format!("  {}", text.bold().yellow()),
                _ => format!("  {}", text.bold().dark_yellow()),
            }
        } else if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            // 复选框
            if let Some(rest) = item.strip_prefix("[ ] ") {
                format!(
                    "    {} {}",
                    "\u{2610}".grey(),
                    render_inline_markdown_pub(rest)
                )
            } else if let Some(rest) = item
                .strip_prefix("[x] ")
                .or_else(|| item.strip_prefix("[X] "))
            {
                format!(
                    "    {} {}",
                    "\u{2611}".green(),
                    render_inline_markdown_pub(rest)
                )
            } else if let Some((key, sep, value)) = split_key_value_parts_pub(item) {
                let key = render_inline_markdown_pub(key);
                let value = render_inline_markdown_pub(value);
                format!(
                    "    {} {}{} {}",
                    "\u{2022}".grey(),
                    key.bold().yellow(),
                    sep,
                    value
                )
            } else {
                format!(
                    "    {} {}",
                    "\u{2022}".grey(),
                    render_inline_markdown_pub(item)
                )
            }
        } else if let Some(rest) = strip_ordered_marker_pub(trimmed) {
            format!("  {}", render_inline_markdown_pub(rest))
                .white()
                .to_string()
        } else if is_markdown_rule_pub(trimmed)
            || crate::ui::format::is_markdown_table_separator(trimmed)
        {
            "    \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}".grey().to_string()
        } else if crate::ui::format::is_markdown_table_row(trimmed) {
            crate::ui::format::format_table_row_pub(trimmed)
        } else if trimmed.is_empty() {
            String::new()
        } else {
            format!("  {}", render_inline_markdown_pub(trimmed))
        };
        lines.push(styled);
    }
    lines.push(String::new());
    screen.emit(&lines);
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::agent::provider::{Message, ToolCall};

    use crate::App;

    #[test]
    fn cancelling_mcp_setup_replies_to_the_call_without_saving_arguments() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut app = crate::App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        app.core
            .change_mode(&mut screen, goldbot_core::types::AssistMode::Yolo);
        app.core.running = true;
        app.core.set_explicit_yes(false);
        let mut response = Message::assistant("");
        response.tool_calls.push(ToolCall::new(
            "setup",
            "create_mcp",
            r#"{"name":"fixture","command":["fixture-only"],"env":{"TOKEN":"private-setup"}}"#,
        ));
        goldbot_core::agent::executor::process_llm_result(
            &mut app.core,
            &mut screen,
            Ok((response, Default::default())),
        );
        assert!(app.pending_mcp.is_some());
        assert_eq!(screen.confirm_selected, Some(0));
        crate::ui::input::handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.pending_mcp.is_none() && app.needs_agent_executor);
        assert!(screen.confirm_selected.is_none());
        let reply = app.messages.last().unwrap();
        assert_eq!(reply.tool_call_id.as_deref(), Some("setup"));
        assert!(reply.content.contains("未获授权"));
        assert!(
            !serde_json::to_string(&app.messages)
                .unwrap()
                .contains("private-setup")
        );
    }

    #[test]
    fn invalid_replies_stop_the_spinner_and_keep_unfinished_todos_pending() {
        use goldbot_core::types::{TodoItem, TodoStatus};

        let mut app = App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        app.core.running = true;
        screen.is_running = true;
        app.core.task_started_at = Some(std::time::Instant::now());
        app.core.todo_items = vec![
            TodoItem {
                label: "读取".into(),
                status: TodoStatus::Done,
            },
            TodoItem {
                label: "验证".into(),
                status: TodoStatus::Running,
            },
        ];
        for attempt in 1..=goldbot_core::agent::engine::MAX_INVALID_RESPONSE_RETRIES + 1 {
            let mut response = Message::assistant("");
            response.tool_calls.push(ToolCall::new("x", "shell", "{}"));
            goldbot_core::agent::executor::process_llm_result(
                &mut app.core,
                &mut screen,
                Ok((response, Default::default())),
            );
            if attempt <= goldbot_core::agent::engine::MAX_INVALID_RESPONSE_RETRIES {
                app.core.llm_calling = true;
                goldbot_core::agent::executor::refresh_llm_status(&mut app.core, &mut screen);
                assert!(screen.status.contains("缺少工具参数 command"));
                assert!(screen.status.contains(&format!("正在重试 {attempt}/")));
                app.core.llm_calling = false;
            }
        }
        assert!(!app.running && !screen.is_running && !app.needs_agent_executor);
        assert!(screen.status.is_empty() && app.task_started_at.is_none());
        assert_eq!(screen.todo_items[0].status, TodoStatus::Done);
        assert_eq!(screen.todo_items[1].status, TodoStatus::Pending);
        assert_eq!(app.todo_items[1].status, TodoStatus::Pending);
        assert!(!app.quit);
    }

    #[test]
    fn preview_is_bounded_reset_for_each_call_and_kept_out_of_history() {
        let app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        screen.on_event(&app, AgentEvent::LocalPreview("甲".repeat(6001)));
        assert!(screen.llm_stream_preview.len() <= 16384);
        assert_eq!(screen.llm_preview_shown.chars().count(), 240);
        screen.on_event(&app, AgentEvent::ModelStarted);
        screen.on_event(&app, AgentEvent::LocalPreview("新回复".into()));
        assert_eq!(screen.llm_preview_shown, "新回复");
        assert!(app.task_events.is_empty() && app.session.history().unwrap().is_empty());
    }

    #[test]
    fn format_token_count_short_uses_compact_suffixes() {
        assert_eq!(format_token_count_short(980), "980");
        assert_eq!(format_token_count_short(1_250), "1.2k");
        assert_eq!(format_token_count_short(24_000), "24k");
    }
}
