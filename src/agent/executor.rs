use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use crossterm::style::Stylize;
use serde_json::Value;

use crate::agent::dag::{DagConfig, build_dag_tree, execute as execute_dag};
use crate::agent::plan::is_plan_echo;
use crate::agent::provider::{Message, is_incomplete_response};
use crate::agent::react::parse_llm_response;
use crate::agent::verification::{self, Verification};
use crate::memory::Session;
use crate::memory::project::ProjectStore;
use crate::tools::file_edits::Edit;
use crate::tools::safety::{RiskLevel, assess_command};
use crate::tools::shell::{
    clear_running_shell_cancel_request, request_cancel_running_shell_commands,
};
use crate::tools::skills::skill_tool_result;
use crate::types::{AgentEvent, AssistMode, Event, LlmAction, Mode};
use crate::ui::format::{
    collapsed_lines, emit_live_event, sanitize_final_summary_for_tui, shorten_text,
};
use crate::ui::screen::Screen;
use crate::{App, KEEP_RECENT_MESSAGES_AFTER_COMPACTION, MAX_COMPACTION_SUMMARY_ITEMS};

const MIN_RECENT_MESSAGES_AFTER_COMPACTION: usize = 6;
const MIN_COMPACT_RESERVE_TOKENS: u32 = 8_192;
const MAX_COMPACT_RESERVE_TOKENS: u32 = 32_768;
const COMPLETION_RESERVE_MULTIPLIER: u32 = 3;

pub(crate) const LLM_MAX_RETRIES: usize = 5;
const LLM_RETRY_BASE_DELAY_MS: u64 = 500;
pub(super) const MAX_INVALID_RESPONSE_RETRIES: usize = 2;
pub(super) const RETRY_INSTRUCTION: &str = "上一条回复不完整或格式无效，未执行其中的操作。请重新生成一条完整的工具调用或 <final>。修改已有文件前先 read，写入必须包含闭合的 <content> 或 <new_string>。长文件请分段 update，不要用 Shell 绕过文件检查。";

#[derive(Debug, Clone, Copy)]
struct ContextBudget {
    context_window_tokens: u32,
    used_prompt_tokens: u32,
    hard_left_tokens: u32,
    compact_reserve_tokens: u32,
    should_compact: bool,
}

#[derive(Debug)]
pub(crate) enum ShellExecResult {
    Command {
        result: Result<crate::tools::shell::CommandResult, String>,
    },
    Search {
        result: Result<crate::tools::search::SearchResult, String>,
    },
    Text {
        result: Result<String, String>,
    },
}

pub(crate) fn start_task(app: &mut App, screen: &mut Screen, task: String) {
    if app.messages.len() > 1 {
        screen.emit(&[String::new()]);
    }
    screen.reset_task_lines();

    app.task = task.clone();
    app.file_edits = Default::default();
    app.invalid_responses = 0;
    app.verification_failed = false;
    app.verification = if app.client_run.is_some() {
        Verification::for_client(&app.workspace)
    } else {
        Verification::new(&app.workspace)
    };

    // 每次新任务重建 system prompt（使 AGENTS.md 变更立即生效）。
    app.rebuild_system_message();
    app.steps_taken = 0;
    app.running = true;
    app.llm_stream_preview.clear();
    app.llm_preview_shown.clear();
    app.llm_call_started_at = None;
    app.task_started_at = Some(std::time::Instant::now());
    app.last_task_elapsed = None;
    app.needs_agent_executor = true;
    app.interrupt_llm_loop_requested = false;
    app.interjection_mode = false;
    app.clear_message_queue(screen);
    app.pending_confirm = None;

    app.pending_confirm_note = false;
    app.current_phase_summary = None;
    screen.confirm_selected = None;
    screen.input_focused = true;
    app.task_events.clear();
    app.final_summary = None;
    app.task_collapsed = false;
    app.todo_items.clear();
    app.shell_task_running = false;
    app.shell_exec_rx = None;
    app.web_search_pending = false;
    app.total_usage = Default::default();
    screen.todo_items.clear();
    // 新任务开始时清空已加载的 skill，避免将前一个任务的 skill 注入到新任务的 Sub-Agent。
    app.active_skill_contents.clear();
    // 按当前任务关键词过滤记忆，拼到 user 消息头部；assistant context 保持干净。
    // 默认不注入记忆，仅当 -M/--memory 启动或 /memory 命令切换开启后才注入。
    let user_content = if app.use_memory {
        let store = ProjectStore::new(&app.workspace);
        match store.build_memory_message(Some(&task)) {
            Some(mem) => format!("{mem}\n\n---\n\n{task}"),
            None => task.clone(),
        }
    } else {
        task.clone()
    };
    app.messages.push(Message::user(user_content));
    sync_context_budget(app, screen);

    // TUI 显示用 override（如命令展开时只显示占位符），否则显示完整 task
    let display = app.task_display_override.take().unwrap_or(task);
    emit_live_event(screen, &Event::UserTask { text: display });
}

fn retry_invalid_response(app: &mut App, screen: &mut Screen) {
    if app
        .client_run
        .as_ref()
        .is_some_and(|run| !run.stream.sent().is_empty())
    {
        app.running = false;
        app.publish(AgentEvent::Failed(
            "流式答复不完整，已停止本轮，未执行后续操作",
        ));
        return;
    }
    app.invalid_responses += 1;
    if app.invalid_responses <= MAX_INVALID_RESPONSE_RETRIES {
        app.messages.push(Message::user(RETRY_INSTRUCTION));
        app.needs_agent_executor = true;
        screen.status = format!(
            "回复不完整或格式无效，重新请求 {}/{}",
            app.invalid_responses, MAX_INVALID_RESPONSE_RETRIES
        )
        .dark_yellow()
        .to_string();
        sync_context_budget(app, screen);
        screen.refresh();
        return;
    }
    app.needs_agent_executor = false;
    if verification::repair_failed(app, screen) {
        return;
    }
    let reason = "连续收到不完整或无效的模型回复，已停止重试，未执行这些回复中的操作。";
    app.publish(AgentEvent::Failed(reason));
    app.running = false;
    screen.status.clear();
    if app.headless {
        app.headless_error = Some(reason.to_owned());
        app.quit = true;
    } else {
        screen.emit(&[reason.to_owned()]);
        screen.refresh();
    }
}

pub(crate) fn process_llm_result(
    app: &mut App,
    screen: &mut Screen,
    result: anyhow::Result<(String, crate::agent::provider::Usage)>,
) {
    app.steps_taken += 1;

    let (response, usage) = match result {
        Ok((r, u)) => (r, u),
        Err(e) if is_incomplete_response(&e) => {
            return retry_invalid_response(app, screen);
        }
        Err(e) => {
            if verification::repair_failed(app, screen) {
                return;
            }
            if app.client_run.is_some() {
                app.running = false;
                app.publish(AgentEvent::Failed(
                    "模型请求失败，请检查 GoldBot 的模型、密钥及网络配置",
                ));
                return;
            }
            if app.headless {
                app.headless_error = Some(format!("模型请求失败：{e}"));
                app.quit = true;
            }
            let ev = Event::Thinking {
                text: format!("[LLM error] {e}"),
            };
            emit_live_event(screen, &ev);
            app.task_events.push(ev);
            app.running = false;
            return;
        }
    };
    update_prompt_token_scale(app, usage.prompt_tokens);
    update_completion_token_ema(app, usage.completion_tokens);
    app.total_usage.prompt_tokens += usage.prompt_tokens;
    app.total_usage.completion_tokens += usage.completion_tokens;
    app.total_usage.total_tokens += usage.total_tokens;

    let Ok((_, actions)) = parse_llm_response(&response) else {
        return retry_invalid_response(app, screen);
    };
    if let Some(run) = &app.client_run
        && !run.stream.sent().is_empty()
        && !run.stream.matches_final(&actions)
    {
        return retry_invalid_response(app, screen);
    }
    app.invalid_responses = 0;

    // 结构化 <thought> 不再写入持久事件，避免在工具调用前刷屏；
    // 但仍保留在 assistant 原始响应里回灌到下一轮上下文，维持轨迹完整性。
    app.messages.push(Message::assistant(response));
    sync_context_budget(app, screen);

    if app.client_run.is_some() {
        // 外部客户端在执行前要异步审批，不能阻塞协议读取。
        app.publish(AgentEvent::Actions(actions));
    } else {
        execute_actions(app, screen, actions);
    }
}

pub(crate) fn execute_actions(app: &mut App, screen: &mut Screen, actions: Vec<LlmAction>) {
    // Execute actions in document order.
    // - Plan: render immediately (unless it's an echo after confirmation), push [plan shown].
    // - All other actions: execute and break (they either need LLM feedback or user input).
    // If plan was the only action (no follow-up), set needs_agent_executor so the LLM continues.

    // Pre-check: if this response contains plan + final but no question, the LLM is echoing
    // the plan back after the user confirmed.  Skip re-rendering to avoid duplication and let
    // Final run immediately.  If there's a question too (user wants changes), always render.
    let plan_is_echo = is_plan_echo(&actions);

    let mut plan_shown_without_followup = false;
    // Track whether we only saw non-blocking actions (Plan/Todo) without a
    // follow-up that sets needs_agent_executor or breaks the loop.  When true
    // we must kick the next LLM call ourselves.
    let mut had_non_blocking_only = false;

    'actions: for action in actions {
        match action {
            LlmAction::Plan { content } => {
                if !plan_is_echo {
                    render_plan(screen, &content);
                    // Push immediately so the LLM knows the plan was shown in this turn,
                    // even when a question follows in the same response.
                    app.messages.push(Message::user("[plan shown]".to_string()));
                }
                plan_shown_without_followup = true;
                // Don't break — continue to next action in this response.
            }
            LlmAction::Phase { text } => {
                let text = text.trim();
                if !text.is_empty() {
                    emit_phase_summary_event(app, screen, text);
                }
                had_non_blocking_only = true;
            }
            LlmAction::Memory { note } => {
                let _ = ProjectStore::new(&app.workspace).append_memory(&note);
                had_non_blocking_only = true;
            }
            LlmAction::Shell { command } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                let (risk, _reason) = assess_command(&command);
                match risk {
                    RiskLevel::Safe => {
                        execute_command(app, screen, &command);
                    }
                    RiskLevel::Confirm => {
                        if matches!(app.mode, Mode::GeInterview | Mode::GeRun | Mode::GeIdle)
                            || app.assist_mode == AssistMode::Yolo
                        {
                            let ev = Event::Thinking {
                                text: if app.assist_mode == AssistMode::Yolo {
                                    format!("Yolo approved: {command}")
                                } else {
                                    format!("GE auto-approved confirm command: {command}")
                                },
                            };
                            emit_live_event(screen, &ev);
                            app.task_events.push(ev);
                            execute_command(app, screen, &command);
                        } else {
                            let label = crate::tools::shell::classify_command(&command).label();
                            let ev = Event::NeedsConfirmation {
                                command: command.clone(),
                                reason: label,
                            };
                            emit_live_event(screen, &ev);
                            app.task_events.push(ev);
                            app.pending_confirm = Some(command);
                            app.pending_confirm_note = false;
                            screen.confirm_selected = Some(0);
                            screen.input_focused = false;
                            screen.refresh();
                        }
                    }
                    RiskLevel::Block => {
                        // Show the command label so the user knows what was blocked.
                        let label = crate::tools::shell::classify_command(&command).label();
                        let call_ev = Event::ToolCall {
                            label,
                            command: command.clone(),
                            multiline: false,
                        };
                        emit_live_event(screen, &call_ev);
                        app.task_events.push(call_ev);

                        let msg = "Command blocked by safety policy";
                        record_tool_result(app, screen, "Tool result:", -1, msg);
                        app.needs_agent_executor = true;
                    }
                }
                break 'actions;
            }
            LlmAction::UpdateFile {
                path,
                line_start,
                line_end,
                new_string,
            } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                let edit = Edit::Update {
                    first: line_start,
                    last: line_end,
                    text: &new_string,
                };
                execute_edit(app, screen, &path, edit);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::WriteFile { path, content } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_edit(app, screen, &path, Edit::Write(&content));
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::SearchFiles { pattern, path } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_search_files(app, screen, &pattern, &path);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::GlobFiles { pattern, path } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_glob_files(app, screen, &pattern, &path);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::ReadFile {
                path,
                offset,
                limit,
            } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_read_file(app, screen, &path, offset, limit);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::WebSearch { query } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_web_search(app, screen, &query);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::Task {
                description,
                subagent_type,
                prompt,
            } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_task(app, screen, &description, &subagent_type, &prompt);
                break 'actions;
            }
            LlmAction::Question { text, options } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                let ev = Event::Thinking {
                    text: format!("❓ {text}"),
                };
                emit_live_event(screen, &ev);
                app.task_events.push(ev);
                screen.question_labels = options
                    .iter()
                    .map(|o| {
                        if o == "<user_input>" {
                            "自定义输入".to_string()
                        } else {
                            o.clone()
                        }
                    })
                    .collect();
                screen.confirm_selected = Some(0);
                screen.input_focused = false;
                app.pending_question = Some((text, options));
                app.running = false;
                screen.refresh();
                break 'actions;
            }
            LlmAction::SetMode { mode } => {
                apply_assist_mode_change(app, screen, mode);
                app.messages.push(Message::user(format!(
                    "[assist mode set: {}]",
                    mode.display_name()
                )));
                // Non-blocking local state update; continue to the next action.
                had_non_blocking_only = true;
            }
            LlmAction::Mcp { tool, arguments } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                execute_mcp_tool(app, screen, &tool, &arguments);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::Skill { name } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                load_skill(app, screen, &name);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::CreateMcp { config } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;
                create_mcp(app, screen, &config);
                app.needs_agent_executor = true;
                break 'actions;
            }
            LlmAction::Todo { items } => {
                // LLM explicitly sets/updates the todo progress panel.
                app.todo_items = items.clone();
                screen.todo_items = items;
                screen.refresh();
                app.messages
                    .push(Message::user("[todo updated]".to_string()));
                had_non_blocking_only = true;
            }
            LlmAction::SubAgent { graph } => {
                plan_shown_without_followup = false;
                had_non_blocking_only = false;

                // 构建 DAG 树形显示（使用共享函数，初始无完成标记）
                let dag_tree = crate::agent::dag::build_dag_tree(
                    &graph.nodes,
                    &graph.output_nodes,
                    &std::collections::HashMap::new(),
                );

                // 保存节点信息供进度更新时重建树形
                app.dag_graph_nodes = graph.nodes.clone();
                app.dag_output_nodes = graph.output_nodes.clone();
                app.dag_node_done.clear();

                // 显示在 managed area，实现原地更新
                screen.dag_tree = Some(dag_tree);
                screen.refresh();

                // 获取 http_client
                let Some(http_client) = app.http_client.clone() else {
                    record_tool_result(
                        app,
                        screen,
                        "Tool result (exit=-1):",
                        -1,
                        "[SubAgent error: HTTP client not initialized]",
                    );
                    app.needs_agent_executor = true;
                    break 'actions;
                };

                start_dag(app, http_client, graph);
                // 不设置 needs_agent_executor，等 poll_dag_result 收到结果后再触发
                break 'actions;
            }
            LlmAction::Final { summary } => {
                verification::before_finish(app, screen, summary);
                return;
            }
        }
    }

    // Plan/Todo were shown but no follow-up action in this response.
    // Trigger the next LLM call so the agent continues working.
    if plan_shown_without_followup || had_non_blocking_only {
        app.needs_agent_executor = true;
    }
}

fn apply_assist_mode_change(app: &mut App, screen: &mut Screen, mode: AssistMode) {
    if app.assist_mode == mode {
        return;
    }
    app.assist_mode = mode;
    screen.assist_mode = mode;
    app.rebuild_system_message();
    let ev = Event::Thinking {
        text: format!("assist mode -> {}", mode.display_name()),
    };
    emit_live_event(screen, &ev);
    app.task_events.push(ev);
    screen.refresh();
}

fn render_plan(screen: &mut Screen, content: &str) {
    use crate::ui::format::{
        is_markdown_rule_pub, render_inline_markdown_pub, split_key_value_parts_pub,
        strip_ordered_marker_pub,
    };
    let mut lines = vec![String::new()];
    for line in content.lines() {
        let trimmed = line.trim_start();
        // Count leading '#' to support all heading levels (1-6)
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
            // Checkbox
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
        } else if is_markdown_rule_pub(trimmed) {
            "    \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}".grey().to_string()
        } else if crate::ui::format::is_markdown_table_separator(trimmed) {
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

pub(crate) fn emit_phase_summary_event(app: &mut App, screen: &mut Screen, text: &str) {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = shorten_text(&normalized, 180);
    if normalized.is_empty() {
        return;
    }
    if app.current_phase_summary.as_deref() == Some(normalized.as_str()) {
        return;
    }
    app.current_phase_summary = Some(normalized.clone());
    let ev = Event::PhaseSummary { text: normalized };
    emit_live_event(screen, &ev);
    app.task_events.push(ev);
}

pub(crate) fn push_tool_result_to_llm(app: &mut App, header: &str, body: &str) {
    // 这里只维护 LLM 上下文里的协议消息，绝不复用 TUI 展示层的折叠/美化结果。
    let mut context_message = String::new();
    context_message.push_str(header);
    context_message.push('\n');
    if let Some(phase) = app.current_phase_summary.as_deref().map(str::trim) {
        if !phase.is_empty() {
            context_message.push_str("Current phase: ");
            context_message.push_str(phase);
            context_message.push_str("\nResult:\n");
        }
    }
    context_message.push_str(body);
    app.messages.push(Message::user(context_message));
}

pub(super) fn emit_tool_result_event(
    app: &mut App,
    screen: &mut Screen,
    exit_code: i32,
    display_output: impl Into<String>,
) {
    let output = display_output.into();
    if app.client_run.is_some() {
        app.publish(AgentEvent::ToolResult { exit_code, output });
        return;
    }
    let ev = Event::ToolResult { exit_code, output };
    emit_live_event(screen, &ev);
    app.task_events.push(ev);
}

fn record_tool_result(
    app: &mut App,
    screen: &mut Screen,
    header: &str,
    exit_code: i32,
    output: impl Into<String>,
) {
    let output = output.into();
    push_tool_result_to_llm(app, header, &output);
    emit_tool_result_event(app, screen, exit_code, output);
}

fn record_tool_result_with_display<C: Into<String>, D: Into<String>>(
    app: &mut App,
    screen: &mut Screen,
    header: &str,
    exit_code: i32,
    context_body: C,
    display_output: D,
) {
    let context_body = context_body.into();
    push_tool_result_to_llm(app, header, &context_body);
    emit_tool_result_event(app, screen, exit_code, display_output);
}

pub(crate) fn execute_command(app: &mut App, screen: &mut Screen, cmd: &str) {
    if app.shell_task_running {
        let msg = "Another shell task is still running. Please wait.";
        record_tool_result(app, screen, "Tool result (exit=-1):", -1, msg);
        app.needs_agent_executor = true;
        return;
    }

    let verifying = app.verification.is_running();
    let label = app
        .verification
        .label()
        .unwrap_or_else(|| crate::tools::shell::classify_command(cmd).label());
    let call_ev = Event::ToolCall {
        label: label.clone(),
        command: cmd.to_string(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    // 命令执行期间 loop 被阻塞，先写入状态供 spinner 显示
    let short_cmd = truncate_utf8_prefix(cmd, 60);
    screen.status = if verifying {
        format!("{label} · {short_cmd}")
    } else {
        format!("Running: {short_cmd}")
    };
    screen.refresh();
    let cancel = app.client_run.as_ref().map(|run| run.cancel.clone());
    if cancel.is_none() {
        clear_running_shell_cancel_request();
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;

    let cmd_owned = cmd.to_string();
    let root = app.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let result = if let Some(cancel) = cancel {
            crate::tools::shell::run_for_client(&root, &cmd_owned, verifying, &cancel)
        } else if verifying {
            crate::tools::shell::run_verification(&root, &cmd_owned)
        } else {
            crate::tools::shell::run_command(&cmd_owned)
        }
        .map_err(|e| format!("execution failed: {e}"));
        let _ = tx.send(ShellExecResult::Command { result });
    });
}

pub(crate) fn execute_mcp_tool(app: &mut App, screen: &mut Screen, tool: &str, arguments: &Value) {
    let args_text = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
    let call_ev = Event::ToolCall {
        label: format!("MCP({tool})"),
        command: args_text,
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    app.verification.before_external(&app.workspace);
    let result = run_blocking_compat(|| app.mcp_registry.execute_tool(tool, arguments));
    app.verification.after_external(&app.workspace);
    match result {
        Ok(out) => {
            let header = format!("Tool result (exit={}):", out.exit_code);
            record_tool_result(app, screen, &header, out.exit_code, out.output);
        }
        Err(e) => {
            let err = format!("MCP execution failed: {e}");
            record_tool_result(app, screen, "Tool result (exit=-1):", -1, err);
        }
    }
}

pub(crate) fn handle_shell_exec_result(
    app: &mut App,
    screen: &mut Screen,
    result: ShellExecResult,
) {
    match result {
        ShellExecResult::Command { result } if app.verification.is_running() => {
            verification::on_result(app, screen, result);
            return;
        }
        ShellExecResult::Command { result } => match result {
            Ok(out) => {
                app.verification.record_paths(out.changed_paths);
                let header = format!("Tool result (exit={}):", out.exit_code);
                record_tool_result(app, screen, &header, out.exit_code, out.output);
            }
            Err(err) => {
                record_tool_result(app, screen, "Tool result (exit=-1):", -1, err);
            }
        },
        ShellExecResult::Search { result } => match result {
            Ok(r) => {
                let summary = format!(
                    "{} match{} in {} file{}",
                    r.match_count,
                    if r.match_count == 1 { "" } else { "es" },
                    r.file_count,
                    if r.file_count == 1 { "" } else { "s" },
                );
                let llm_msg = format!("{}\n{}", summary, r.output);
                record_tool_result(app, screen, "Tool result (exit=0):", 0, llm_msg);
            }
            Err(err) => {
                record_tool_result(app, screen, "Tool result (exit=-1):", -1, err);
            }
        },
        ShellExecResult::Text { result } => match result {
            Ok(output) => record_tool_result(app, screen, "Tool result (exit=0):", 0, output),
            Err(err) => record_tool_result(app, screen, "Tool result (exit=-1):", -1, err),
        },
    }

    screen.status.clear();
    sync_context_budget(app, screen);
    app.needs_agent_executor = true;
    screen.refresh();
}

fn execute_edit(app: &mut App, screen: &mut Screen, path: &str, edit: Edit<'_>) {
    let (label, summary) = match &edit {
        Edit::Write(_) => ("Write".to_string(), format!("File written: {path}")),
        Edit::Update { first, last, text } => (
            format!("Update({path})"),
            format!(
                "File updated: lines {first}-{last} replaced (+{} -{})",
                text.lines().count(),
                last.saturating_sub(*first).saturating_add(1)
            ),
        ),
    };
    let call = Event::ToolCall {
        label,
        command: path.to_owned(),
        multiline: false,
    };
    emit_live_event(screen, &call);
    app.task_events.push(call);

    let abs_path = app.workspace.join(path);
    match app.file_edits.apply(&abs_path, edit) {
        Ok(Some(change)) => {
            app.verification.record_file(&app.workspace, &abs_path);
            let before = change
                .before
                .as_deref()
                .unwrap_or_default()
                .replace("\r\n", "\n");
            let after = change.after.replace("\r\n", "\n");
            let diff = crate::tools::shell::render_unified_diff(&before, &after, 0);
            if app.client_run.is_none() {
                let _ = Session::current()
                    .append_diff_to_session(path, &[(path.to_owned(), diff.clone())]);
            }
            let mut display = format!("{summary}\nDiff {path}:\n");
            for line in diff.lines() {
                display.push_str(&format!("  {line}\n"));
            }
            record_tool_result_with_display(
                app,
                screen,
                "Tool result:",
                0,
                format!("{summary}\n{diff}"),
                display,
            );
        }
        Ok(None) => record_tool_result(app, screen, "Tool result:", 0, "文件内容未变"),
        Err(e) => record_tool_result(
            app,
            screen,
            "Tool result:",
            1,
            format!("文件修改失败：{e:#}"),
        ),
    }
}

fn execute_read_file(
    app: &mut App,
    screen: &mut Screen,
    path: &str,
    offset: Option<usize>,
    limit: Option<usize>,
) {
    let label = match (offset, limit) {
        (Some(o), Some(l)) => format!("Read({path}:{o}-{})", o.saturating_add(l.saturating_sub(1))),
        (Some(o), None) => format!("Read({path}:{o}-)"),
        _ => format!("Read({path})"),
    };
    let call_ev = Event::ToolCall {
        label,
        command: path.to_string(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    match app
        .file_edits
        .read(&app.workspace.join(path), offset, limit)
    {
        Ok(output) => record_tool_result(app, screen, "Tool result:", 0, output),
        Err(e) => record_tool_result(app, screen, "Tool result:", 1, format!("读取失败：{e:#}")),
    }
}

pub(crate) fn execute_search_files(app: &mut App, screen: &mut Screen, pattern: &str, path: &str) {
    if app.shell_task_running {
        let msg = "Another task is still running. Please wait.";
        record_tool_result(app, screen, "Tool result (exit=-1):", -1, msg);
        app.needs_agent_executor = true;
        return;
    }

    let display_path = if path == "." || path.is_empty() {
        ".".to_string()
    } else {
        path.to_string()
    };
    let short_pattern = shorten_text(pattern, 40);
    let call_ev = Event::ToolCall {
        label: format!("Searching({short_pattern})"),
        command: display_path.clone(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    screen.status = format!("Searching: {short_pattern}");
    screen.refresh();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;

    let pattern_owned = pattern.to_string();
    let path_owned = path.to_string();
    let cancel = app.client_run.as_ref().map(|run| run.cancel.clone());
    tokio::task::spawn_blocking(move || {
        let result =
            crate::tools::search::search_files(&pattern_owned, &path_owned, cancel.as_deref())
                .map_err(|e| format!("search failed: {e}"));
        let _ = tx.send(ShellExecResult::Search { result });
    });
}

pub(crate) fn execute_web_search(app: &mut App, screen: &mut Screen, query: &str) {
    if app.shell_task_running {
        let msg = "Another task is still running. Please wait.";
        record_tool_result(app, screen, "Tool result (exit=-1):", -1, msg);
        return;
    }

    let call_ev = Event::ToolCall {
        label: format!("WebSearch({query})"),
        command: query.to_string(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    let Some(client) = app.http_client.clone() else {
        let msg = "Web search HTTP client is unavailable.";
        record_tool_result(app, screen, "Tool result (exit=-1):", -1, msg);
        return;
    };

    screen.status = format!("Searching web: {}", shorten_text(query, 40));
    screen.refresh();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    app.web_search_pending = true;

    let query = query.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            result = crate::tools::web_search::search(&client, &query) => {
                let result = result.map_err(|e| format!("web search failed: {e}"));
                let _ = tx.send(ShellExecResult::Text { result });
            }
            _ = tx.closed() => {}
        }
    });
}

pub(crate) fn execute_glob_files(app: &mut App, screen: &mut Screen, pattern: &str, path: &str) {
    let short_pattern = shorten_text(pattern, 40);
    let call_ev = Event::ToolCall {
        label: format!("Glob({short_pattern})"),
        command: path.to_string(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    let glob = |pattern: &str, path: &str, cancel: Option<&AtomicBool>| {
        crate::tools::glob::glob_files(pattern, path, cancel)
            .map(|result| {
                let summary = format!(
                    "{} file{} matched",
                    result.match_count,
                    if result.match_count == 1 { "" } else { "s" }
                );
                format!("{}\n{}", summary, result.output)
            })
            .map_err(|e| format!("glob failed: {e}"))
    };
    if let Some(run) = &app.client_run {
        // 大目录遍历时仍需响应取消和其他会话的消息。
        let cancel = run.cancel.clone();
        let (pattern, path) = (pattern.to_owned(), path.to_owned());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.shell_exec_rx = Some(rx);
        app.shell_task_running = true;
        tokio::task::spawn_blocking(move || {
            let result = glob(&pattern, &path, Some(&cancel));
            let _ = tx.send(ShellExecResult::Text { result });
        });
    } else {
        let result = run_blocking_compat(|| glob(pattern, path, None));
        handle_shell_exec_result(app, screen, ShellExecResult::Text { result });
    }
}

pub(crate) fn execute_task(
    app: &mut App,
    screen: &mut Screen,
    description: &str,
    subagent_type: &str,
    prompt: &str,
) {
    let call_ev = Event::ToolCall {
        label: format!("Task({description})"),
        command: subagent_type.to_string(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    let role = match subagent_type.trim().to_ascii_lowercase().as_str() {
        "explore" => Some("search".to_string()),
        _ => None,
    };

    let graph = crate::agent::sub_agent::TaskGraph {
        nodes: vec![crate::agent::sub_agent::TaskNode {
            id: "task".to_string(),
            task: prompt.to_string(),
            model: None,
            role,
            system_prompt: None,
            depends_on: vec![],
            input_merge: crate::agent::sub_agent::InputMerge::Concat,
        }],
        output_nodes: vec!["task".to_string()],
        output_merge: crate::agent::sub_agent::OutputMerge::All,
    };

    let dag_tree = crate::agent::dag::build_dag_tree(
        &graph.nodes,
        &graph.output_nodes,
        &std::collections::HashMap::new(),
    );

    app.dag_graph_nodes = graph.nodes.clone();
    app.dag_output_nodes = graph.output_nodes.clone();
    app.dag_node_done.clear();

    screen.dag_tree = Some(dag_tree);
    screen.refresh();

    let Some(http_client) = app.http_client.clone() else {
        record_tool_result(
            app,
            screen,
            "Tool result (exit=-1):",
            -1,
            "[Task error: HTTP client not initialized]",
        );
        app.needs_agent_executor = true;
        return;
    };

    start_dag(app, http_client, graph);
}

fn start_dag(
    app: &mut App,
    http_client: reqwest::Client,
    graph: crate::agent::sub_agent::TaskGraph,
) {
    app.verification.before_external(&app.workspace);
    let (progress_tx, progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut dag_config = DagConfig::new(
        http_client,
        app.backend.clone(),
        app.base_prompt.clone(),
        Arc::new(app.skills.clone()),
        app.file_edits.fork(),
    );
    if let Some(run) = &app.client_run {
        dag_config.read_only_root = Some(app.workspace.clone());
        dag_config.session_settings = Some(run.settings.clone());
    }
    dag_config.preloaded_skill_contexts = app.active_skill_contents.clone();
    dag_config.cancel_flag = Some(Arc::clone(&app.dag_cancel_flag));
    dag_config.progress_tx = Some(progress_tx);
    app.dag_progress_rx = Some(progress_rx);

    let (mut dag_tx, dag_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        tokio::select! {
            result = execute_dag(graph, dag_config) => { let _ = dag_tx.send(result); }
            _ = dag_tx.closed() => {}
        }
    });
    app.dag_result_rx = Some(dag_rx);
    app.dag_task_running = true;
}

pub(crate) fn load_skill(app: &mut App, screen: &mut Screen, name: &str) {
    let call_ev = Event::ToolCall {
        label: format!("Skill({name})"),
        command: String::new(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    let found = app.skills.iter().any(|skill| skill.name == name);
    let context_msg = skill_tool_result(&app.skills, name);
    let display_msg = if found {
        format!("Loaded skill `{name}`")
    } else {
        format!("Skill `{name}` not found")
    };
    let header = if found {
        "Tool result (exit=0):"
    } else {
        "Tool result (exit=-1):"
    };
    let exit_code = if found { 0 } else { -1 };
    // 成功加载时登记到 active_skill_contents，俩就后续 Sub-Agent。
    if found {
        app.active_skill_contents.push(context_msg.clone());
    }
    // 上下文里需要注入完整 skill 内容，供下一轮继续执行；
    // TUI 只显示一条短结果，避免把整份 skill 文本刷到事件流里。
    record_tool_result_with_display(app, screen, header, exit_code, context_msg, display_msg);
    sync_context_budget(app, screen);
}

pub(crate) fn create_mcp(app: &mut App, screen: &mut Screen, config: &serde_json::Value) {
    let call_ev = Event::ToolCall {
        label: "CreateMCP".to_string(),
        command: serde_json::to_string(config).unwrap_or_default(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.task_events.push(call_ev);

    let name = config
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // create_mcp_server handles spec cleanup (strips name, type, empty fields).
    let (exit_code, result_msg) = match crate::tools::mcp::create_mcp_server(&name, config) {
        Ok(path) => (
            0,
            format!(
                "MCP server `{name}` saved to `{}`. Restart GoldBot to activate it.",
                path.display()
            ),
        ),
        Err(e) => (1, format!("Failed to create MCP server: {e}")),
    };

    record_tool_result(app, screen, "Tool result:", exit_code, result_msg);
}

pub(crate) fn finish(app: &mut App, screen: &mut Screen, summary: String) {
    app.todo_items.clear();
    screen.todo_items.clear();
    app.verification = Verification::default();
    if let Some(run) = &app.client_run {
        app.running = false;
        app.task_started_at = None;
        let tail = summary.strip_prefix(run.stream.sent()).unwrap_or(&summary);
        app.publish(AgentEvent::Finished(tail.to_owned()));
        return;
    }
    let mut summary = sanitize_final_summary_for_tui(&summary);
    if app.total_usage.total_tokens > 0 {
        summary.push_str(&format!(
            "\n\n[Tokens Used: {} (Prompt: {}, Completion: {})]",
            app.total_usage.total_tokens,
            app.total_usage.prompt_tokens,
            app.total_usage.completion_tokens,
        ));
    }

    let session_task = session_task_for_round(&app.task, &app.task_events).to_string();

    if !app.message_queue.is_empty() {
        app.file_edits = Default::default();
        app.verification_failed = false;
        app.verification = Verification::new(&app.workspace);
        let _ = Session::current().append_to_session(&session_task, &summary);
        let ev = Event::Final {
            summary: summary.clone(),
        };
        emit_live_event(screen, &ev);
        app.task_events.push(ev);
        screen.status = format!("Queued follow-up pending ({})", app.message_queue.len())
            .grey()
            .to_string();
        screen.refresh();
        return;
    }

    app.final_summary = Some(summary.clone());
    app.task_collapsed = true;

    screen.collapse_to(&collapsed_lines(app));

    let _ = Session::current().append_to_session(&session_task, &summary);

    let total_elapsed = app.task_started_at.map(|t| t.elapsed());
    app.last_task_elapsed = total_elapsed;
    app.task_started_at = None;

    app.running = false;
    app.llm_stream_preview.clear();
    app.llm_preview_shown.clear();
    app.pending_confirm = None;

    app.pending_confirm_note = false;
    app.current_phase_summary = None;
    screen.confirm_selected = None;
    screen.input_focused = true;
    screen.status = match total_elapsed {
        Some(d) => format!("[Ctrl+d] full details · 总耗时 {}", format_elapsed_short(d))
            .grey()
            .to_string(),
        None => "[Ctrl+d] full details".grey().to_string(),
    };
    // headless 模式（-p 启动）：任务完成后自动退出
    if app.headless {
        app.quit = true;
    }
    sync_context_budget(app, screen);
    screen.refresh();
}

fn session_task_for_round<'a>(root_task: &'a str, events: &'a [Event]) -> &'a str {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::UserTask { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or(root_task)
}

/// Called with native thinking block deltas from the LLM.
/// Shows them directly in the status bar as preview.
pub(crate) fn handle_llm_thinking_delta(app: &mut App, screen: &mut Screen, chunk: &str) {
    if !app.llm_calling || chunk.is_empty() {
        return;
    }

    app.llm_stream_preview.push_str(chunk);
    trim_left_to_max_bytes(&mut app.llm_stream_preview, 16_384);

    let collapsed = app
        .llm_stream_preview
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let preview = tail_chars(&collapsed, 240);
    if preview.is_empty() {
        return;
    }

    let punctuation_flush = preview.ends_with(['。', '！', '？', '.', '!', '?', ';', '；']);
    let grew_by = preview
        .chars()
        .count()
        .saturating_sub(app.llm_preview_shown.chars().count());
    let should_refresh = app.llm_preview_shown.is_empty()
        || preview.chars().count() < app.llm_preview_shown.chars().count()
        || !preview.starts_with(&app.llm_preview_shown)
        || grew_by >= 24
        || punctuation_flush;
    if !should_refresh {
        return;
    }

    app.llm_preview_shown = preview;
    refresh_llm_status(app, screen);
}

pub(crate) fn handle_llm_stream_delta(app: &mut App, screen: &mut Screen, delta: &str) {
    if !app.llm_calling || delta.is_empty() {
        return;
    }

    app.llm_stream_preview.push_str(delta);
    trim_left_to_max_bytes(&mut app.llm_stream_preview, 16_384);

    // When native thinking is on, preview comes from ThinkingDelta events; skip here.
    if app.show_thinking {
        return;
    }

    let preview = extract_live_preview(&app.llm_stream_preview);
    if preview.is_empty() {
        return;
    }

    let punctuation_flush = preview.ends_with(['。', '！', '？', '.', '!', '?', ';', '；']);
    let grew_by = preview
        .chars()
        .count()
        .saturating_sub(app.llm_preview_shown.chars().count());
    let should_refresh = app.llm_preview_shown.is_empty()
        || preview.chars().count() < app.llm_preview_shown.chars().count()
        || !preview.starts_with(&app.llm_preview_shown)
        || grew_by >= 24
        || punctuation_flush;
    if !should_refresh {
        return;
    }

    app.llm_preview_shown = preview;
    refresh_llm_status(app, screen);
}

pub(crate) fn refresh_llm_status(app: &mut App, screen: &mut Screen) {
    if !app.llm_calling {
        return;
    }
    let base = if app.llm_preview_shown.is_empty() {
        "Thinking..."
    } else {
        &app.llm_preview_shown
    };
    let started_at = app.task_started_at.or(app.llm_call_started_at);
    screen.status = format_llm_status_with_elapsed(base, started_at);
    sync_context_budget(app, screen);
    screen.refresh_status_only();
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

fn run_blocking_compat<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

fn extract_live_preview(raw: &str) -> String {
    let mut s = if let Some(start) = raw.rfind("<thought>") {
        &raw[start + "<thought>".len()..]
    } else {
        raw
    };
    if let Some(end) = s.rfind("</thought>") {
        s = &s[..end];
    }

    let no_tags = strip_xml_tags(s);
    let collapsed = no_tags.split_whitespace().collect::<Vec<_>>().join(" ");
    tail_chars(&collapsed, 240)
}

fn strip_xml_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

pub(super) fn tail_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

fn trim_left_to_max_bytes(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }

    let mut cut = s.len().saturating_sub(max_bytes);
    while cut < s.len() && !s.is_char_boundary(cut) {
        cut += 1;
    }
    s.drain(..cut);
}

pub(crate) fn sync_context_budget(app: &App, screen: &mut Screen) {
    let budget = current_context_budget(app);
    let label = format!(
        "{} used / {} left",
        format_token_count_short(budget.used_prompt_tokens),
        format_token_count_short(budget.hard_left_tokens)
    );
    screen.status_right = if budget.should_compact {
        label.dark_yellow().to_string()
    } else {
        label.grey().to_string()
    };
}

fn current_context_budget(app: &App) -> ContextBudget {
    let estimated_prompt_tokens = estimate_prompt_tokens(&app.messages, app.prompt_token_scale);
    let context_window_tokens = app.backend.context_window_tokens();
    let hard_left_tokens = context_window_tokens.saturating_sub(estimated_prompt_tokens);
    let compact_reserve_tokens =
        dynamic_compact_reserve_tokens(app.recent_completion_tokens_ema, context_window_tokens);
    ContextBudget {
        context_window_tokens,
        used_prompt_tokens: estimated_prompt_tokens,
        hard_left_tokens,
        compact_reserve_tokens,
        should_compact: hard_left_tokens <= compact_reserve_tokens,
    }
}

fn update_prompt_token_scale(app: &mut App, prompt_tokens: u32) {
    if prompt_tokens == 0 {
        return;
    }

    let estimated = estimate_prompt_tokens(&app.messages, 1.0);
    if estimated == 0 {
        return;
    }

    let observed = (prompt_tokens as f32 / estimated as f32).clamp(0.5, 4.0);
    app.prompt_token_scale = if (app.prompt_token_scale - 1.0).abs() < f32::EPSILON {
        observed
    } else {
        (app.prompt_token_scale * 0.7) + (observed * 0.3)
    };
}

fn update_completion_token_ema(app: &mut App, completion_tokens: u32) {
    if completion_tokens == 0 {
        return;
    }

    app.recent_completion_tokens_ema = if app.recent_completion_tokens_ema == 0 {
        completion_tokens
    } else {
        ((app.recent_completion_tokens_ema * 3) + completion_tokens) / 4
    };
}

fn dynamic_compact_reserve_tokens(
    recent_completion_tokens_ema: u32,
    context_window_tokens: u32,
) -> u32 {
    let dynamic = recent_completion_tokens_ema.saturating_mul(COMPLETION_RESERVE_MULTIPLIER);
    let reserve = dynamic.max(MIN_COMPACT_RESERVE_TOKENS);
    let max_reserve =
        MAX_COMPACT_RESERVE_TOKENS.min(context_window_tokens.saturating_div(4).max(1));
    reserve
        .min(max_reserve.max(MIN_COMPACT_RESERVE_TOKENS.min(context_window_tokens)))
        .min(context_window_tokens.saturating_sub(1_024).max(1))
}

fn estimate_prompt_tokens(messages: &[Message], scale: f32) -> u32 {
    let raw = estimate_prompt_tokens_raw(messages);
    ((raw as f32) * scale.clamp(0.5, 4.0)).ceil() as u32
}

fn estimate_prompt_tokens_raw(messages: &[Message]) -> u32 {
    let mut total = 3u32;
    for msg in messages {
        total = total
            .saturating_add(estimate_text_tokens(&msg.content))
            .saturating_add(8);
    }
    total
}

fn estimate_text_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }

    let bytes = text.len() as u32;
    let non_ws_chars = text.chars().filter(|c| !c.is_whitespace()).count() as u32;
    let lines = text.lines().count() as u32;

    bytes
        .div_ceil(4)
        .max(non_ws_chars.div_ceil(2))
        .saturating_add(lines.min(32))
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

/// 执行 compact 的核心逻辑，返回 (summary, messages_dropped)
async fn do_compact(app: &mut App, screen: &mut Screen) -> Option<(String, usize)> {
    let prefix_end = app.messages.len().min(1);
    if app.messages.len() <= prefix_end + 1 {
        return None;
    }

    let total = app.messages.len();
    let preferred_recent =
        KEEP_RECENT_MESSAGES_AFTER_COMPACTION.min(total.saturating_sub(prefix_end));
    let min_recent = MIN_RECENT_MESSAGES_AFTER_COMPACTION.min(total.saturating_sub(prefix_end));
    let max_split_at = total.saturating_sub(min_recent.max(1));
    if max_split_at <= prefix_end {
        return None;
    }

    let mut chosen_split_at = total.saturating_sub(preferred_recent);
    if chosen_split_at <= prefix_end {
        chosen_split_at = prefix_end + 1;
    }
    chosen_split_at = chosen_split_at.min(max_split_at);

    // 在确定 split 点后，用 LLM 生成摘要（同步等待）
    let older = app.messages[prefix_end..chosen_split_at].to_vec();
    screen.status = "🧠 compacting context...".grey().to_string();
    screen.refresh();

    let summary = match &app.http_client {
        Some(client) => llm_summarize_for_compaction(&older, client, &app.backend).await,
        None => summarize_for_compaction_fallback(&older),
    };

    // 等待摘要期间可能切换模型，按最新模型的上下文窗口保留消息。
    app.sync_client_settings(screen);
    let budget = current_context_budget(app);
    let compacted = loop {
        let mut candidate = app.messages[..prefix_end].to_vec();
        candidate.push(Message::user(format!("[Context compacted]\n{summary}")));
        candidate.extend_from_slice(&app.messages[chosen_split_at..]);

        let candidate_tokens = estimate_prompt_tokens(&candidate, app.prompt_token_scale);
        if candidate_tokens.saturating_add(budget.compact_reserve_tokens)
            <= budget.context_window_tokens
            || chosen_split_at >= max_split_at
        {
            break candidate;
        }
        chosen_split_at += 1;
    };

    let messages_dropped = chosen_split_at - prefix_end;
    app.messages = compacted;
    sync_context_budget(app, screen);

    let ev = Event::ConversationCompacted {
        summary: summary.clone(),
        messages_dropped,
    };
    emit_live_event(screen, &ev);
    app.task_events.push(ev);

    if app.client_run.is_none()
        && let Err(e) =
            Session::current().rewrite_session_after_compaction(&summary, messages_dropped)
    {
        eprintln!("[compaction] 会话文件覆写失败: {e}");
    }

    screen.status = "🧠 context compacted".grey().to_string();
    screen.refresh();

    Some((summary, messages_dropped))
}

pub(crate) async fn maybe_flush_and_compact_before_call(app: &mut App, screen: &mut Screen) {
    let budget = current_context_budget(app);
    if !budget.should_compact {
        return;
    }
    do_compact(app, screen).await;
}

/// 用户手动触发 compact（/compact 命令）
pub(crate) async fn perform_manual_compact(app: &mut App, screen: &mut Screen) -> (String, usize) {
    match do_compact(app, screen).await {
        Some((summary, dropped)) => (summary, dropped),
        None => {
            let total = app.messages.len();
            screen.emit(&[format!("  /compact: 只有 {} 条消息，无需压缩。", total)]);
            (String::new(), 0)
        }
    }
}

const COMPACTION_SYSTEM_PROMPT: &str = "\
你是一个对话历史压缩助手。请将下面这段 AI Agent 与用户的对话历史压缩成一份简洁的结构化摘要，\
用于让 Agent 在压缩后的上下文中继续工作。

摘要须包含：
1. 用户的原始任务目标
2. 已完成的关键步骤和结果
3. 重要的工具调用结果或文件变更
4. 当前进度和下一步计划

要求：输出纯文本，不超过 400 字，不要输出任何 XML 标签或 markdown 标题。";

/// 调用 LLM 生成摘要；失败时降级到本地提取。
async fn llm_summarize_for_compaction(
    messages: &[Message],
    client: &reqwest::Client,
    backend: &crate::agent::provider::LlmBackend,
) -> String {
    // 把待压缩的消息拼成纯文本喂给摘要模型
    let mut history = String::new();
    for msg in messages {
        let role = match msg.role {
            crate::agent::provider::Role::User => "user",
            crate::agent::provider::Role::Assistant => "assistant",
            crate::agent::provider::Role::System => continue,
        };
        history.push_str(&format!("[{}]: {}\n\n", role, msg.content));
    }

    let prompt_messages = vec![
        Message::system(COMPACTION_SYSTEM_PROMPT),
        Message::user(history),
    ];

    match backend
        .chat_stream_with(client, &prompt_messages, false, |_| {}, |_| {})
        .await
    {
        Ok((summary, _)) => {
            let s = summary.trim().to_string();
            if s.is_empty() {
                summarize_for_compaction_fallback(messages)
            } else {
                s
            }
        }
        Err(e) => {
            eprintln!("[compaction] LLM 摘要失败，降级到本地提取: {e}");
            format!(
                "[context compaction failed, messages truncated]\n{}",
                summarize_for_compaction_fallback(messages)
            )
        }
    }
}

// ── LLM 重试策略 ──────────────────────────────────────────────────────────────

pub(crate) fn parse_retryable_http_status(message: &str) -> Option<u16> {
    let marker = "API error ";
    let start = message.find(marker)? + marker.len();
    let digits: String = message[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() != 3 {
        return None;
    }
    digits.parse().ok()
}

pub(crate) fn should_retry_llm_error(message: &str, streamed_any: bool) -> bool {
    if streamed_any {
        return false;
    }
    if let Some(status) = parse_retryable_http_status(message) {
        // 5xx 通常是服务端瞬时故障；403 常见于网关/鉴权服务短暂抖动（如限流误判）；
        // 429 在多账号中转站场景下往往只是当前上游账号额度用完，重试会路由到其他账号
        return (500..600).contains(&status) || status == 403 || status == 429;
    }
    [
        "HTTP request failed",
        "failed reading stream chunk",
        "error sending request for url",
        "connection error",
        "connection reset",
        "connection closed",
        "timed out",
        "dns error",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

// ── LLM Worker ────────────────────────────────────────────────────────────────

pub(crate) enum LlmWorkerEvent {
    Delta(String),
    ThinkingDelta(String),
    Done(anyhow::Result<(String, crate::agent::provider::Usage)>),
}

pub(crate) async fn maybe_spawn_llm_worker(
    app: &mut crate::App,
    screen: &mut Screen,
    tx: &tokio::sync::mpsc::Sender<LlmWorkerEvent>,
    http_client: &reqwest::Client,
) -> Option<tokio::task::JoinHandle<()>> {
    if !(app.running
        && app.pending_confirm.is_none()
        && app.needs_agent_executor
        && !app.llm_calling
        && !app.shell_task_running)
    {
        return None;
    }

    app.sync_client_settings(screen);
    maybe_flush_and_compact_before_call(app, screen).await;
    app.needs_agent_executor = false;
    app.llm_calling = true;
    app.llm_call_started_at = Some(std::time::Instant::now());
    app.llm_stream_preview.clear();
    app.llm_preview_shown.clear();
    refresh_llm_status(app, screen);

    let tx_done = tx.clone();
    let tx_delta = tx.clone();
    let client = http_client.clone();
    let messages = app.messages.clone();
    let show_thinking = app.show_thinking;
    let preview = app.client_run.is_none();
    let mut forward_text = preview || app.verification.can_stream_answer();
    if let Some(run) = &mut app.client_run {
        run.stream = Default::default();
    }
    let backend = app.backend.clone();

    Some(tokio::spawn(async move {
        let mut retry_index = 0usize;
        let result = loop {
            let streamed_any = Arc::new(AtomicBool::new(false));
            let delta_streamed_any = streamed_any.clone();
            let thinking_streamed_any = streamed_any.clone();
            let result = backend
                .chat_stream_with(
                    &client,
                    &messages,
                    show_thinking,
                    |piece| {
                        delta_streamed_any.store(true, Ordering::Relaxed);
                        // 队列满时客户端停止预览，结束后从完整答案补齐剩余正文，避免中间丢字。
                        if forward_text
                            && tx_delta
                                .try_send(LlmWorkerEvent::Delta(piece.to_string()))
                                .is_err()
                            && !preview
                        {
                            forward_text = false;
                        }
                    },
                    |chunk| {
                        thinking_streamed_any.store(true, Ordering::Relaxed);
                        if preview {
                            let _ =
                                tx_delta.try_send(LlmWorkerEvent::ThinkingDelta(chunk.to_string()));
                        }
                    },
                )
                .await;

            match result {
                Ok(response) => break Ok(response),
                Err(err)
                    if retry_index < LLM_MAX_RETRIES
                        && should_retry_llm_error(
                            &err.to_string(),
                            streamed_any.load(Ordering::Relaxed),
                        ) =>
                {
                    retry_index += 1;
                    tokio::time::sleep(retry_delay_for_attempt(retry_index)).await;
                }
                Err(err) => break Err(err),
            }
        };
        let _ = tx_done.send(LlmWorkerEvent::Done(result)).await;
    }))
}

pub(crate) fn retry_delay_for_attempt(retry_attempt: usize) -> Duration {
    let shift = retry_attempt.saturating_sub(1).min(3) as u32;
    Duration::from_millis(LLM_RETRY_BASE_DELAY_MS.saturating_mul(1u64 << shift))
}

/// 本地降级摘要：提取 <final>、<phase>、user 任务等关键信息。
fn summarize_for_compaction_fallback(messages: &[Message]) -> String {
    let mut items = Vec::new();
    for msg in messages.iter().rev() {
        match msg.role {
            crate::agent::provider::Role::User => {
                if msg.content.starts_with("Tool result")
                    || msg
                        .content
                        .starts_with("Your last response could not be parsed")
                    || msg.content.starts_with("[Context compacted]")
                {
                    continue;
                }
                let one_line = msg.content.split_whitespace().collect::<Vec<_>>().join(" ");
                items.push(format!("- user: {}", shorten_text(&one_line, 120)));
            }
            crate::agent::provider::Role::Assistant => {
                if let Some(final_text) = extract_last_tag_text(&msg.content, "final") {
                    let one_line = final_text.split_whitespace().collect::<Vec<_>>().join(" ");
                    items.push(format!("- final: {}", shorten_text(&one_line, 120)));
                }
            }
            crate::agent::provider::Role::System => {}
        }
        if items.len() >= MAX_COMPACTION_SUMMARY_ITEMS {
            break;
        }
    }
    items.reverse();
    items.join("\n")
}

fn extract_last_tag_text(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let end = text.rfind(&close)?;
    let head = &text[..end];
    let start = head.rfind(&open)? + open.len();
    Some(head[start..].trim().to_string())
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

// ── Todo progress tracking ────────────────────────────────────────────────────
// All todo progress is driven by the LLM via <tool>todo</tool>.
// GoldBot only renders what the LLM sends — no automatic advancement.

// ── 轮询/生命周期辅助（从 main.rs 迁入）─────────────────────────────────────────

pub(crate) fn poll_dag_result(app: &mut App, screen: &mut Screen) {
    // 轮询节点进度，更新 managed area 中的 DAG 树形显示
    let mut tree_needs_refresh = false;
    if let Some(rx) = app.dag_progress_rx.as_mut() {
        while let Ok(progress) = rx.try_recv() {
            if let Some(run) = &mut app.client_run {
                let status = if progress.success { "完成" } else { "失败" };
                run.events.push_back(AgentEvent::Progress(format!(
                    "子任务 {} {status}",
                    progress.node_id
                )));
            }
            app.dag_node_done.insert(
                progress.node_id.clone(),
                (progress.success, progress.elapsed.as_secs_f64()),
            );
            tree_needs_refresh = true;
        }
    }
    if tree_needs_refresh {
        let new_tree = build_dag_tree(
            &app.dag_graph_nodes,
            &app.dag_output_nodes,
            &app.dag_node_done,
        );
        screen.dag_tree = Some(new_tree);
        screen.refresh();
    }

    let Some(rx) = app.dag_result_rx.as_mut() else {
        return;
    };
    match rx.try_recv() {
        Ok(result) => {
            app.verification.after_external(&app.workspace);
            app.dag_result_rx = None;
            app.dag_task_running = false;
            app.dag_cancel_flag.store(false, Ordering::SeqCst);
            // 清掉 managed area 中的 live 树形
            screen.dag_tree = None;
            match result {
                Ok(dag_result) => {
                    let status = if dag_result.has_failures {
                        "completed with failures"
                    } else {
                        "completed"
                    };
                    // 把最终带完成标记的树形输出为 task event（滚回记录）
                    let final_tree = build_dag_tree(
                        &app.dag_graph_nodes,
                        &app.dag_output_nodes,
                        &app.dag_node_done,
                    );
                    let tree_ev = Event::ToolCall {
                        label: format!(
                            "SubAgent DAG {} ({:.1}s)",
                            status,
                            dag_result.elapsed.as_secs_f64()
                        ),
                        command: final_tree,
                        multiline: true,
                    };
                    emit_live_event(screen, &tree_ev);
                    app.task_events.push(tree_ev);
                    let header = if dag_result.has_failures {
                        "Tool result (exit=-1):"
                    } else {
                        "Tool result (exit=0):"
                    };
                    // DAG 结果完整写回 messages，供主代理消费；
                    // 展示层继续用树形 ToolCall 事件，避免重复输出大段 result。
                    push_tool_result_to_llm(app, header, &dag_result.output);
                    app.publish(AgentEvent::ToolResult {
                        exit_code: if dag_result.has_failures { -1 } else { 0 },
                        output: dag_result.output,
                    });
                }
                Err(e) => {
                    push_tool_result_to_llm(
                        app,
                        "Tool result (exit=-1):",
                        &format!("[SubAgent DAG failed: {e}]"),
                    );
                    app.publish(AgentEvent::ToolResult {
                        exit_code: -1,
                        output: "子任务执行失败".into(),
                    });
                }
            }
            app.needs_agent_executor = true;
        }
        Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
        Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
            app.verification.after_external(&app.workspace);
            app.dag_result_rx = None;
            app.dag_task_running = false;
            push_tool_result_to_llm(
                app,
                "Tool result (exit=-1):",
                "[SubAgent DAG: worker disconnected]",
            );
            app.publish(AgentEvent::ToolResult {
                exit_code: -1,
                output: "子任务连接已关闭".into(),
            });
            app.needs_agent_executor = true;
        }
    }
}

pub(crate) fn should_run_pending_manual_compact(app: &App) -> bool {
    app.pending_manual_compact
        && app.pending_confirm.is_none()
        && !app.llm_calling
        && !app.shell_task_running
        && !app.dag_task_running
}

pub(crate) fn poll_shell_exec_result(app: &mut App, screen: &mut Screen) {
    let Some(rx) = app.shell_exec_rx.as_mut() else {
        return;
    };

    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => ShellExecResult::Command {
            result: Err("tool worker disconnected unexpectedly".to_string()),
        },
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return,
    };
    app.shell_exec_rx = None;
    app.shell_task_running = false;
    app.web_search_pending = false;
    if app.client_run.is_none() {
        clear_running_shell_cancel_request();
    }
    handle_shell_exec_result(app, screen, result);
}

fn cancel_web_search(app: &mut App) {
    if std::mem::take(&mut app.web_search_pending) {
        app.shell_exec_rx = None;
        app.shell_task_running = false;
    }
}

pub(crate) fn interrupt_active_llm_loop(
    app: &mut App,
    screen: &mut Screen,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    cancel_web_search(app);
    if app.shell_task_running {
        app.verification.interrupt();
        if let Some(run) = &app.client_run {
            run.cancel.store(true, Ordering::SeqCst);
        } else {
            request_cancel_running_shell_commands();
        }
    }
    if app.dag_task_running {
        app.verification.after_external(&app.workspace);
        app.dag_cancel_flag.store(true, Ordering::SeqCst);
        app.dag_task_running = false;
        app.dag_result_rx = None;
        app.dag_progress_rx = None;
        app.dag_tree_event_idx = None;
        app.dag_node_done.clear();
        app.dag_graph_nodes.clear();
        app.dag_output_nodes.clear();
        screen.dag_tree = None;
    }
    app.interrupt_llm_loop_requested = false;
    app.running = false;
    app.needs_agent_executor = false;
    app.llm_calling = false;
    app.llm_call_started_at = None;
    app.llm_stream_preview.clear();
    app.llm_preview_shown.clear();
    screen.status.clear();
    if let Some(handle) = llm_task_handle.take() {
        handle.abort();
    }
    screen.refresh();
}

pub(crate) async fn shutdown_background_work(
    app: &mut App,
    screen: &mut Screen,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    cancel_web_search(app);
    if app.shell_task_running {
        request_cancel_running_shell_commands();
        let deadline = std::time::Instant::now() + Duration::from_millis(300);
        while app.shell_task_running && std::time::Instant::now() < deadline {
            poll_shell_exec_result(app, screen);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    if let Some(handle) = llm_task_handle.take() {
        handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COMPLETION_RESERVE_MULTIPLIER, MIN_COMPACT_RESERVE_TOKENS, dynamic_compact_reserve_tokens,
        estimate_prompt_tokens_raw, format_token_count_short, session_task_for_round,
        truncate_utf8_prefix,
    };
    use crate::agent::provider::Message;
    use crate::types::{Event, TodoItem, TodoStatus};

    #[test]
    fn truncated_edits_do_not_reach_disk_and_retries_stop() {
        use std::fs;

        let mut app = crate::App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        let root = std::env::temp_dir().join(format!("goldbot-truncated-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        app.workspace = root.clone();
        app.running = true;
        app.headless = true;
        let path = root.join("sample.txt");
        let original = "alpha\r\nbravo\r\ncharlie\r\n";
        fs::write(&path, original).unwrap();
        let send = |app: &mut crate::App, screen: &mut crate::ui::screen::Screen, text: &str| {
            app.needs_agent_executor = false;
            super::process_llm_result(app, screen, Ok((text.to_string(), Default::default())));
        };
        let read = "<tool>read</tool><path>sample.txt</path>";
        let write = "<tool>write</tool><path>sample.txt</path><content>partial";
        let update = "<tool>update</tool><path>sample.txt</path><line_start>2</line_start>\
                      <line_end>2</line_end><new_string>partial";
        for invalid in [write, update] {
            send(&mut app, &mut screen, read);
            assert_eq!(app.invalid_responses, 0);
            send(&mut app, &mut screen, invalid);
            assert_eq!(app.invalid_responses, 1);
            assert!(app.needs_agent_executor && app.running);
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            assert!(app.file_edits.undo_preview().unwrap().is_empty());
        }
        for _ in 0..super::MAX_INVALID_RESPONSE_RETRIES {
            send(&mut app, &mut screen, write);
        }
        assert!(!app.needs_agent_executor && !app.running && app.quit);
        assert!(app.headless_error.is_some());
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parse_todo_json_roundtrip() {
        // Verify the LLM-style JSON can create TodoItems.
        let json = r#"[{"label":"分析代码","status":"done"},{"label":"编写测试","status":"running"},{"label":"提交","status":"pending"}]"#;
        let items: Vec<TodoItem> = serde_json::from_str::<Vec<serde_json::Value>>(json)
            .unwrap()
            .into_iter()
            .map(|v| {
                let label = v.get("label").unwrap().as_str().unwrap().to_string();
                let status = match v
                    .get("status")
                    .and_then(|s| s.as_str())
                    .unwrap_or("pending")
                {
                    "done" => TodoStatus::Done,
                    "running" => TodoStatus::Running,
                    _ => TodoStatus::Pending,
                };
                TodoItem { label, status }
            })
            .collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].status, TodoStatus::Done);
        assert_eq!(items[1].status, TodoStatus::Running);
        assert_eq!(items[2].status, TodoStatus::Pending);
    }

    #[test]
    fn truncate_utf8_prefix_handles_multibyte_chars() {
        let s = r#"Select-String -Path src/ui/input.rs -Pattern "文件选择器" -Context 2,2"#;
        let out = truncate_utf8_prefix(s, 60);
        assert!(s.starts_with(out));
        assert!(out.is_char_boundary(out.len()));
        assert!(out.len() <= 60);
    }

    #[test]
    fn estimate_prompt_tokens_adds_message_overhead() {
        let messages = vec![
            Message::system("BASE"),
            Message::user("整理当前目录里的大文件"),
        ];
        assert!(estimate_prompt_tokens_raw(&messages) > 16);
    }

    #[test]
    fn format_token_count_short_uses_compact_suffixes() {
        assert_eq!(format_token_count_short(980), "980");
        assert_eq!(format_token_count_short(1_250), "1.2k");
        assert_eq!(format_token_count_short(24_000), "24k");
    }

    #[test]
    fn dynamic_compact_reserve_starts_from_small_floor() {
        assert_eq!(
            dynamic_compact_reserve_tokens(0, 200_000),
            MIN_COMPACT_RESERVE_TOKENS
        );
    }

    #[test]
    fn dynamic_compact_reserve_grows_with_recent_completion_usage() {
        assert_eq!(
            dynamic_compact_reserve_tokens(10_000, 200_000),
            10_000 * COMPLETION_RESERVE_MULTIPLIER
        );
    }

    #[test]
    fn session_task_for_round_prefers_latest_user_turn() {
        let events = vec![
            Event::Thinking {
                text: "outline plan".to_string(),
            },
            Event::UserTask {
                text: "请把风险再拆细一点".to_string(),
            },
            Event::Thinking {
                text: "refined".to_string(),
            },
        ];
        assert_eq!(
            session_task_for_round("最初任务", &events),
            "请把风险再拆细一点"
        );
    }

    #[test]
    fn session_task_for_round_falls_back_to_root_task() {
        let events = vec![Event::Thinking {
            text: "only assistant output".to_string(),
        }];
        assert_eq!(session_task_for_round("最初任务", &events), "最初任务");
    }
}
