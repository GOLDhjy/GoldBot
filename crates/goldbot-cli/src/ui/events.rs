//! 终端展示适配器。将 `CoreEvent` 映射为终端输出、状态栏、折叠视图与确认菜单。

use std::time::Instant;

use crossterm::style::Stylize;
use goldbot_core::{
    ActivityState, AgentEvent, ApprovalKind, ContextUsage, CoreEvent, HistoryItem, NoticeLevel,
    SessionSnapshot, ToolOutputPart, ToolResult, ToolStatus, TurnStatus,
};

use super::{
    format::{collapsed_lines, emit_live_event, safe_text, sanitize_final_summary_for_tui},
    screen::{Screen, format_mcp_status_line},
};
use crate::App;

pub(crate) fn display_summary(app: &App, text: &str) -> String {
    let mut summary = sanitize_final_summary_for_tui(text);
    let usage = &app.snapshot.total_usage;
    if usage.total_tokens > 0 {
        summary.push_str(&format!(
            "\n\n[Tokens Used: {} (Prompt: {}, Completion: {})]",
            usage.total_tokens, usage.prompt_tokens, usage.completion_tokens,
        ));
    }
    summary
}

pub(crate) fn sync_context_usage(snapshot: &SessionSnapshot, screen: &mut Screen) {
    if let Some(usage) = snapshot.context_usage {
        apply_context_usage(usage, screen);
    }
}

fn apply_context_usage(usage: ContextUsage, screen: &mut Screen) {
    let label = format!(
        "{} used / {} left",
        format_token_count_short(usage.used),
        format_token_count_short(usage.left)
    );
    screen.status_right = if usage.should_compact {
        label.dark_yellow().to_string()
    } else {
        label.grey().to_string()
    };
}

pub(crate) fn refresh_llm_status(app: &App, screen: &mut Screen) {
    let base = if !screen.llm_preview_shown.is_empty() {
        screen.llm_preview_shown.as_str()
    } else {
        app.last_retry_status.as_deref().unwrap_or("Thinking...")
    };
    screen.status = format_llm_status_with_elapsed(base, app.task_started_at);
    screen.refresh_status_only();
}

impl Screen {
    pub(super) fn clear_preview(&mut self) {
        self.llm_stream_preview.clear();
        self.llm_preview_shown.clear();
    }

    /// 限制状态栏的缓存和刷新频率，完整正文仍由运行时处理。
    pub(super) fn update_preview(&mut self, delta: &str) -> bool {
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

pub(crate) fn handle_core_event(app: &mut App, screen: &mut Screen, event: CoreEvent) {
    match event {
        CoreEvent::TurnStarted { input } => {
            app.sync_snapshot();
            if app.snapshot.message_count > 1 {
                screen.emit(&[String::new()]);
            }
            screen.clear_preview();
            screen.reset_task_lines();
            screen.followup_suggestion = None;
            screen.confirm_selected = None;
            screen.question_labels.clear();
            screen.input_focused = true;
            screen.task_collapsed = false;
            screen.todo_items.clear();
            screen.is_running = true;

            app.task_events.clear();
            app.turn_assistant_text.clear();
            app.shown_assistant_bytes = 0;
            app.final_summary = None;
            app.turn_finished = false;
            app.last_retry_status = None;
            app.active_tools.clear();
            app.task_started_at = Some(Instant::now());
            app.last_task_elapsed = None;

            let user_text = summarize_user_items(&input);
            app.task = user_text.clone();
            if !user_text.is_empty() {
                emit_live_event(screen, &AgentEvent::UserTask { text: user_text });
            }
            screen.refresh();
        }
        CoreEvent::TurnFinished { status, .. } => {
            app.sync_snapshot();
            app.llm_calling = false;
            app.last_retry_status = None;
            app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
            app.turn_finished = true;
            app.pending_approval = None;
            app.deferred_approval = None;
            app.pending_live_question = None;
            app.answering_question = false;
            app.pending_confirm_note = false;

            screen.clear_preview();
            screen.todo_items.clear();
            screen.is_running = app.is_running();

            match status {
                TurnStatus::Completed => {
                    let summary = app.turn_assistant_text.trim().to_string();
                    app.final_summary = Some(summary.clone());
                    if !screen.message_queue_labels.is_empty() {
                        screen.followup_suggestion = None;
                        emit_live_event(
                            screen,
                            &AgentEvent::Final {
                                summary: display_summary(
                                    app,
                                    app.turn_assistant_text[app.shown_assistant_bytes..].trim(),
                                ),
                            },
                        );
                        screen.status = format!(
                            "Queued follow-up pending ({})",
                            screen.message_queue_labels.len()
                        )
                        .grey()
                        .to_string();
                    } else {
                        screen.task_collapsed = true;
                        screen.collapse_to(&collapsed_lines(app));
                        screen.confirm_selected = None;
                        screen.input_focused = true;
                        screen.status = match app.last_task_elapsed {
                            Some(d) => format!(
                                "[Ctrl+d] full details · 总耗时 {}",
                                format_elapsed_short(d)
                            )
                            .grey()
                            .to_string(),
                            None => "[Ctrl+d] full details".grey().to_string(),
                        };
                    }
                }
                TurnStatus::WaitingForAnswer => {
                    screen.followup_suggestion = None;
                    let summary = app.turn_assistant_text.trim().to_string();
                    if app.headless {
                        app.final_summary = Some(summary);
                    } else if let Some(question) = &app.snapshot.pending_question {
                        screen.question_labels = super::session::question_labels(question);
                        screen.confirm_selected = Some(0);
                        screen.input_focused = false;
                    }
                    screen.status.clear();
                }
                TurnStatus::Cancelled
                | TurnStatus::Failed
                | TurnStatus::LimitReached
                | TurnStatus::ContextCleared => {
                    screen.followup_suggestion = None;
                    screen.status.clear();
                    screen.confirm_selected = None;
                    screen.question_labels.clear();
                    screen.input_focused = true;
                    if status == TurnStatus::LimitReached
                        && let Some(reason) = status.interruption()
                    {
                        if app.headless {
                            screen.task_error.get_or_insert_with(|| reason.to_owned());
                        } else {
                            screen.emit(&[reason.dark_yellow().to_string()]);
                        }
                    }
                }
            }
            sync_context_usage(&app.snapshot, screen);
            screen.refresh();
        }
        CoreEvent::ModelStarted => {
            app.llm_calling = true;
            app.last_retry_status = None;
            screen.clear_preview();
            refresh_llm_status(app, screen);
        }
        CoreEvent::ModelProgress(retry) => {
            app.last_retry_status = retry;
            refresh_llm_status(app, screen);
        }
        CoreEvent::Status(status) => {
            if status.is_empty() {
                app.llm_calling = false;
                screen.clear_preview();
            }
            screen.status = status;
            screen.refresh();
        }
        CoreEvent::ThoughtSummary(delta) | CoreEvent::WorkerProgress(delta) => {
            if screen.update_preview(&delta) {
                refresh_llm_status(app, screen);
            }
        }
        CoreEvent::AgentsChanged(views) => {
            if views.is_empty() {
                screen.clear_agents();
            } else {
                screen.set_agents(views);
            }
            screen.refresh();
        }
        CoreEvent::TodosChanged(items) => {
            screen.todo_items = items;
            screen.refresh();
        }
        CoreEvent::ShellOutput { text, .. } => {
            let label = app
                .snapshot
                .verification_label
                .as_deref()
                .unwrap_or("Shell");
            screen.show_shell_preview(label, &text);
        }
        CoreEvent::ContextUsage(usage) => {
            app.snapshot.context_usage = Some(usage);
            apply_context_usage(usage, screen);
        }
        CoreEvent::SettingsChanged(settings) => {
            app.snapshot.supports_images = settings.backend.supports_images();
            app.snapshot.settings = settings;
            screen.assist_mode = app.snapshot.settings.mode;
        }
        CoreEvent::TitleChanged(title) => {
            app.snapshot.title = Some(title);
        }
        CoreEvent::FollowUpSuggestion(text) => {
            screen.followup_suggestion = text;
            screen.refresh();
        }
        CoreEvent::QueueChanged(labels) => {
            app.snapshot.queued_messages = labels.clone();
            screen.message_queue_labels = labels;
            screen.refresh();
        }
        CoreEvent::QueuedMessagesReturned(messages) => {
            for text in messages {
                screen.emit(&[format!("未发送的补充信息：{text}")]);
            }
        }
        CoreEvent::ApprovalRequested(req) if app.pending_live_question.is_some() => {
            app.deferred_approval = Some(req);
        }
        CoreEvent::ApprovalRequested(req) => {
            let (command, reason, is_create_mcp) = match &req.kind {
                ApprovalKind::ShellCommand { command, .. } => {
                    (command.clone(), "需要确认后执行的 Shell 命令".into(), false)
                }
                ApprovalKind::VerificationCommand { command, .. } => {
                    (command.clone(), "需要确认后执行的验证命令".into(), false)
                }
                ApprovalKind::CreateMcp { summary } => (
                    summary.clone(),
                    "保存或覆盖 MCP 配置，重启时将运行此命令".into(),
                    true,
                ),
                ApprovalKind::ExternalFile {
                    operation, target, ..
                } => (
                    format!(
                        "{operation} {}",
                        goldbot_core::paths::display_path(target).display()
                    ),
                    "工作区外文件操作".into(),
                    false,
                ),
                ApprovalKind::WriteFile(path) => (
                    goldbot_core::paths::display_path(path)
                        .display()
                        .to_string(),
                    "写入文件".into(),
                    false,
                ),
                ApprovalKind::UpdateFile(path) => (
                    goldbot_core::paths::display_path(path)
                        .display()
                        .to_string(),
                    "修改文件".into(),
                    false,
                ),
                ApprovalKind::McpTool { name, arguments } => {
                    (format!("{name} {arguments}"), "调用 MCP 工具".into(), false)
                }
                ApprovalKind::WebSearch(query) => (query.clone(), "联网搜索".into(), false),
                ApprovalKind::SaveMemory(note) => (note.clone(), "保存项目记忆".into(), false),
            };
            let ev = AgentEvent::NeedsConfirmation { command, reason };
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
            if is_create_mcp {
                screen.question_labels = vec!["取消".into(), "保存 MCP 配置".into()];
            } else {
                screen.question_labels.clear();
            }
            app.pending_approval = Some(req);
            screen.confirm_selected = Some(0);
            screen.input_focused = false;
            screen.refresh();
        }
        CoreEvent::ApprovalCancelled { id } => {
            if app.deferred_approval.as_ref().is_some_and(|r| r.id == id) {
                app.deferred_approval = None;
            } else if app.pending_approval.as_ref().is_some_and(|r| r.id == id) {
                app.pending_approval = None;
                app.pending_confirm_note = false;
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                screen.status.clear();
                screen.refresh();
            }
        }
        CoreEvent::QuestionRequested(req) => {
            let ev = AgentEvent::Thinking {
                text: format!("❓ {}", req.question.text),
            };
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
            screen.question_labels = super::session::question_labels(&req.question);
            app.pending_live_question = Some(req);
            screen.confirm_selected = Some(0);
            screen.input_focused = false;
            screen.refresh();
        }
        CoreEvent::QuestionCancelled { id } => {
            if app
                .pending_live_question
                .as_ref()
                .is_some_and(|r| r.id == id)
            {
                app.pending_live_question = None;
                app.answering_question = false;
                screen.confirm_selected = None;
                screen.question_labels.clear();
                screen.input_focused = true;
                screen.refresh();
            }
        }
        CoreEvent::McpConsentRequested(req) => {
            let names = req.servers.join(", ");
            app.pending_mcp_consent = Some(req);
            screen.emit(&[format!(
                "  {}",
                format!(
                    "已跳过未信任的项目 MCP 配置（{names}）。输入 /mcp trust 可信任并立即加载（无需开启 Yolo）。"
                )
                .dark_yellow()
            )]);
        }
        CoreEvent::McpStatusChanged(status) => {
            app.snapshot.mcp_status = status.clone();
            if !app.mcp_status_announced && (!status.ok.is_empty() || !status.failed.is_empty()) {
                app.mcp_status_announced = true;
                if let Some(line) = format_mcp_status_line(&status.ok, &status.failed) {
                    screen.emit(&[line]);
                }
            }
        }
        CoreEvent::Notice { level, message, .. } => {
            let line = match level {
                NoticeLevel::Info => message,
                NoticeLevel::Warning | NoticeLevel::Error => {
                    format!("  {}", message.dark_yellow())
                }
            };
            screen.emit(&[line]);
        }
        CoreEvent::Failed { message, llm_error } => {
            let reason = match llm_error {
                Some(err) => err.diagnostic(),
                None => message,
            };
            if app.headless {
                screen.task_error.get_or_insert(reason);
            } else {
                screen.emit(&[reason.dark_yellow().to_string()]);
            }
        }
        CoreEvent::HistoryAppended(item) => handle_history_item(app, screen, item),
    }
}

fn handle_history_item(app: &mut App, screen: &mut Screen, item: HistoryItem) {
    match item {
        HistoryItem::AssistantText { text } => {
            app.turn_assistant_text.push_str(&text);
            // 模型结束后核心补齐本段末尾。成员仍在工作时，把完整回答放在任务区，
            // 避免下一条进度提示覆盖状态栏中的流式预览。
            if !app.llm_calling && screen.agents.has_active() {
                let reply = app.turn_assistant_text[app.shown_assistant_bytes..].trim();
                if !reply.is_empty() {
                    emit_live_event(
                        screen,
                        &AgentEvent::Final {
                            summary: sanitize_final_summary_for_tui(reply),
                        },
                    );
                    app.shown_assistant_bytes = app.turn_assistant_text.len();
                }
            } else if screen.update_preview(&text) {
                refresh_llm_status(app, screen);
            }
        }
        HistoryItem::UserText { text } => {
            // 轮内插话产生的追加用户消息展示到屏幕。
            if !text.is_empty() && text != app.task {
                let ev = AgentEvent::UserTask { text };
                emit_live_event(screen, &ev);
                app.task_events.push(ev);
            }
        }
        HistoryItem::ToolCall(call) => {
            if app.active_tools.contains_key(&call.id) {
                return;
            }
            let label = safe_text(&call.title);
            let name = call.name.unwrap_or_default();
            app.active_tools.insert(call.id, label.clone());
            let ev = AgentEvent::ToolCall {
                name,
                label,
                command: String::new(),
                multiline: false,
            };
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
        }
        HistoryItem::ToolUpdate(update) => {
            if matches!(
                update.status,
                Some(ToolStatus::Pending | ToolStatus::InProgress)
            ) {
                return;
            }
            let output = update
                .outputs
                .iter()
                .filter_map(|part| match part {
                    ToolOutputPart::Text(text) => Some(text.as_str()),
                    ToolOutputPart::Diff(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let failed = update.status == Some(ToolStatus::Failed);
            if output.is_empty() && !failed {
                return;
            }
            let exit_code = update.exit_code.unwrap_or(if failed { -1 } else { 0 });
            let ev = AgentEvent::ToolResult(ToolResult {
                exit_code,
                output: safe_text(&output),
                timing: update.timing,
            });
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
        }
        HistoryItem::Todo { items } => {
            screen.todo_items = items;
            screen.refresh();
        }
        HistoryItem::Compaction { state, dropped, .. } => match state {
            ActivityState::Running => {
                screen.status = "🧠 compacting context...".into();
                screen.refresh();
            }
            ActivityState::Completed => {
                let ev = AgentEvent::PhaseSummary {
                    text: format!("上下文已压缩，合并了 {dropped} 条消息"),
                };
                emit_live_event(screen, &ev);
                screen.status = "🧠 context compacted".into();
                screen.refresh();
            }
            ActivityState::Failed => {
                screen.emit(&["  上下文压缩失败".dark_yellow().to_string()]);
                screen.status.clear();
                screen.refresh();
            }
            ActivityState::Cancelled => {
                screen.emit(&["  上下文压缩已取消".grey().to_string()]);
                screen.status.clear();
                screen.refresh();
            }
        },
        HistoryItem::Worker { title, state, .. } => {
            let status = match state {
                ActivityState::Running => return,
                ActivityState::Completed => "已完成",
                ActivityState::Failed => "失败",
                ActivityState::Cancelled => "已取消",
            };
            let ev = AgentEvent::PhaseSummary {
                text: format!("子任务 {} {status}", safe_text(&title)),
            };
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
        }
        HistoryItem::UserImage { .. }
        | HistoryItem::UserResource { .. }
        | HistoryItem::UserEmbeddedResource { .. }
        | HistoryItem::WorkerDetail { .. }
        | HistoryItem::ContextCleared => {}
    }
}

fn summarize_user_items(items: &[HistoryItem]) -> String {
    let mut parts = Vec::new();
    for item in items {
        match item {
            HistoryItem::UserText { text } => parts.push(text.clone()),
            HistoryItem::UserImage { .. } => parts.push(goldbot_core::IMAGE_LABEL.to_owned()),
            HistoryItem::UserResource { name, .. } => parts.push(format!("@{name}")),
            HistoryItem::UserEmbeddedResource { resource } => {
                parts.push(resource.text().to_owned())
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn format_llm_status_with_elapsed(base: &str, started_at: Option<Instant>) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use goldbot_core::{ApprovalId, ApprovalRequest, ToolCallRecord, ToolOrigin};
    use uuid::Uuid;

    #[tokio::test]
    async fn cancelling_mcp_setup_approval_clears_menu_and_pending_request() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let req = ApprovalRequest {
            id: ApprovalId(Uuid::new_v4()),
            kind: ApprovalKind::CreateMcp {
                summary: "服务 fixture\n启动命令 [\"fixture-only\"]\n环境变量名 [\"TOKEN\"]".into(),
            },
            tool_call: ToolCallRecord {
                id: "setup".into(),
                name: Some("create_mcp".into()),
                title: "CreateMCP".into(),
                status: ToolStatus::Pending,
                category: None,
                origin: ToolOrigin::Builtin,
                input: None,
                locations: Vec::new(),
                outputs: Vec::new(),
            },
            worker_id: None,
        };
        handle_core_event(&mut app, &mut screen, CoreEvent::ApprovalRequested(req));
        assert!(app.is_create_mcp_approval());
        assert_eq!(screen.confirm_selected, Some(0));
        assert_eq!(screen.question_labels, ["取消", "保存 MCP 配置"]);
        crate::ui::input::handle_key(&mut app, &mut screen, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(app.pending_approval.is_none());
        assert!(screen.confirm_selected.is_none());
        assert!(screen.question_labels.is_empty());
    }

    #[tokio::test]
    async fn retry_progress_and_failed_turn_update_status_and_clear_running() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: "检查".into(),
                }],
            },
        );
        handle_core_event(&mut app, &mut screen, CoreEvent::ModelStarted);
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::ModelProgress(Some("缺少工具参数 command，正在重试 1/3".into())),
        );
        assert!(screen.status.contains("缺少工具参数 command"));
        assert!(screen.status.contains("正在重试 1/3"));

        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Failed,
            },
        );
        assert!(!app.llm_calling && !screen.is_running);
        assert!(screen.status.is_empty() && app.task_started_at.is_none());
        assert!(!app.quit);
    }

    #[tokio::test]
    async fn preview_is_bounded_reset_for_each_call_and_kept_out_of_history() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::ThoughtSummary("甲".repeat(6001)),
        );
        assert!(screen.llm_stream_preview.len() <= 16384);
        assert_eq!(screen.llm_preview_shown.chars().count(), 240);
        handle_core_event(&mut app, &mut screen, CoreEvent::ModelStarted);
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::ThoughtSummary("新回复".into()),
        );
        assert_eq!(screen.llm_preview_shown, "新回复");
        assert!(app.task_events.is_empty() && app.handle.raw_history().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_worker_update_cannot_displace_an_answer_after_streaming_ends() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let text =
            |s: &str| CoreEvent::HistoryAppended(HistoryItem::AssistantText { text: s.to_owned() });
        screen.set_agents(vec![goldbot_core::AgentView {
            active: true,
            ..Default::default()
        }]);
        for tail in ["答复\n\n", "\n\n"] {
            handle_core_event(&mut app, &mut screen, CoreEvent::ModelStarted);
            let shown = app.shown_assistant_bytes;
            handle_core_event(&mut app, &mut screen, text("阶段"));
            assert_eq!(app.shown_assistant_bytes, shown);
            handle_core_event(&mut app, &mut screen, CoreEvent::Status(String::new()));
            handle_core_event(&mut app, &mut screen, text(tail));
            handle_core_event(
                &mut app,
                &mut screen,
                CoreEvent::WorkerProgress("读文件".into()),
            );
            assert_eq!(app.shown_assistant_bytes, app.turn_assistant_text.len());
            assert!(!app.turn_finished && !app.llm_calling);
        }
        screen.clear_agents();
        handle_core_event(&mut app, &mut screen, text("最终汇报"));
        assert_eq!(
            &app.turn_assistant_text[app.shown_assistant_bytes..],
            "最终汇报"
        );
    }

    #[test]
    fn format_token_count_short_uses_compact_suffixes() {
        assert_eq!(format_token_count_short(980), "980");
        assert_eq!(format_token_count_short(1_250), "1.2k");
        assert_eq!(format_token_count_short(24_000), "24k");
    }

    #[tokio::test]
    async fn core_event_turn_stream_populates_task_events_and_collapses_on_finish() {
        use goldbot_core::ToolUpdateRecord;

        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::TurnStarted {
                input: vec![HistoryItem::UserText {
                    text: "分析构建".into(),
                }],
            },
        );
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::HistoryAppended(HistoryItem::ToolCall(ToolCallRecord {
                id: "t1".into(),
                name: Some("read".into()),
                title: "Read(Cargo.toml)".into(),
                status: ToolStatus::InProgress,
                category: None,
                origin: ToolOrigin::Builtin,
                input: None,
                locations: Vec::new(),
                outputs: Vec::new(),
            })),
        );
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(ToolUpdateRecord {
                id: "t1".into(),
                status: Some(ToolStatus::Completed),
                outputs: vec![ToolOutputPart::Text("ok".into())],
                exit_code: Some(0),
                timing: None,
                raw_output: None,
            })),
        );
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::HistoryAppended(HistoryItem::AssistantText {
                text: "分析完成".into(),
            }),
        );
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::TurnFinished {
                final_reply: None,
                duration_ms: None,
                status: TurnStatus::Completed,
            },
        );

        assert_eq!(app.task, "分析构建");
        assert_eq!(app.task_events.len(), 2);
        assert_eq!(app.final_summary.as_deref(), Some("分析完成"));
        assert!(screen.task_collapsed);
        assert!(screen.status.contains("[Ctrl+d] full details"));
    }

    #[tokio::test]
    async fn failed_event_with_llm_error_uses_core_authoritative_diagnostic() {
        let mut app = App::new().await;
        app.headless = true;
        let mut screen = Screen::new_headless().unwrap();
        let err = goldbot_core::LlmError::RateLimited {
            retry_after: Some(std::time::Duration::from_secs(12)),
            request_id: Some("req-tui-1".into()),
            detail: "too busy".into(),
        };
        handle_core_event(
            &mut app,
            &mut screen,
            CoreEvent::Failed {
                message: "fallback".into(),
                llm_error: Some(err.clone()),
            },
        );
        assert_eq!(
            screen.task_error.as_deref(),
            Some(err.diagnostic().as_str())
        );
    }
}
