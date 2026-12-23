use std::sync::Arc;

use crossterm::style::Stylize;
use serde_json::Value;

use crate::App;
use crate::agent::context::{ContextBudget, MIN_RECENT_MESSAGES_AFTER_COMPACTION};
use crate::agent::dispatch::{self, Local, Observation, Scan, Scope, Tool};
use crate::agent::engine::{self, ModelRequest, Policy, Step};
use crate::agent::provider::{Message, Usage};
use crate::agent::react::reply_to_tool;
use crate::agent::sub_agent::WorkerConfig;
use crate::agent::verification::{self, Verification};
use crate::session::{HistoryEvent, TurnStatus};
use crate::tools::file_edits::Edit;
use crate::tools::safety::RiskLevel;
use crate::types::{AgentAction, AgentEvent, AssistMode, Event, LlmAction, Mode, TodoStatus};
use crate::ui::format::{
    collapsed_lines, emit_live_event, sanitize_final_summary_for_tui, shorten_text,
};
use crate::ui::screen::Screen;

#[derive(Debug)]
pub(crate) enum ShellExecResult {
    Command {
        result: Result<crate::tools::shell::CommandResult, String>,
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
    app.engine.begin_turn();
    app.verification_failed = false;
    app.verification = if app.client_run.is_some() {
        Verification::for_client(&app.workspace)
    } else {
        Verification::new(&app.workspace)
    };

    // 每次新任务重建 system prompt（使 AGENTS.md 变更立即生效）。
    app.rebuild_system_message();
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
    app.pending_mcp = None;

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
        match app.project.build_memory_message(Some(&task)) {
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

fn stop_terminal_progress(app: &mut App, screen: &mut Screen) {
    // emit 会立即重绘底栏，须先停止动画，并将执行中的待办恢复为待处理。
    app.running = false;
    app.needs_agent_executor = false;
    screen.is_running = false;
    screen.status.clear();
    for item in &mut app.todo_items {
        if item.status == TodoStatus::Running {
            item.status = TodoStatus::Pending;
        }
    }
    screen.todo_items.clone_from(&app.todo_items);
    app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
}

fn stop_invalid_response(app: &mut App, screen: &mut Screen, reason: String) {
    app.needs_agent_executor = false;
    let sent = app
        .client_run
        .as_ref()
        .is_some_and(|run| !run.sent.is_empty());
    if !sent && verification::repair_failed(app, screen, &reason) {
        return;
    }
    if app.client_run.is_some() {
        app.running = false;
        app.publish(AgentEvent::Failed(reason));
        return;
    }
    stop_terminal_progress(app, screen);
    app.record_terminal(HistoryEvent::assistant(&reason));
    app.finish_terminal_turn(screen, TurnStatus::Failed);
    if app.headless {
        app.headless_error = Some(reason);
        app.quit = true;
    } else {
        screen.emit(&[reason.dark_yellow().to_string()]);
    }
}

pub(crate) fn process_llm_result(
    app: &mut App,
    screen: &mut Screen,
    result: anyhow::Result<(Message, Usage)>,
) {
    if let Ok((_, usage)) = &result {
        app.total_usage.prompt_tokens += usage.prompt_tokens;
        app.total_usage.completion_tokens += usage.completion_tokens;
        app.total_usage.total_tokens += usage.total_tokens;
    }
    let policy = Policy::Main {
        sent: app.client_run.as_ref().map_or("", |run| &run.sent),
        unclaimed: app.subagents.manager.has_unclaimed(),
        mcp: &app.mcp_registry,
    };
    let actions = match app.engine.advance(&mut app.messages, result, policy) {
        Ok(Step::Actions(actions)) => actions,
        Ok(Step::Retry) => {
            app.needs_agent_executor = true;
            if let Some(retry) = &app.engine.retry {
                screen.status = retry.status().dark_yellow().to_string();
            }
            sync_context_budget(app, screen);
            screen.refresh();
            return;
        }
        Ok(Step::Failed(reason)) => return stop_invalid_response(app, screen, reason),
        Ok(Step::Defer) => {
            app.subagents.collect_before_finish();
            app.needs_agent_executor = false;
            return;
        }
        Err(e) => {
            if verification::repair_failed(app, screen, "模型请求失败。") {
                return;
            }
            if app.client_run.is_some() {
                app.running = false;
                app.publish(AgentEvent::Failed(
                    "模型请求失败，请检查 GoldBot 的模型、密钥及网络配置".into(),
                ));
                return;
            }
            stop_terminal_progress(app, screen);
            if app.headless {
                app.headless_error = Some(format!("模型请求失败：{e}"));
                app.quit = true;
            }
            let ev = Event::Thinking {
                text: format!("[LLM error] {e}"),
            };
            emit_live_event(screen, &ev);
            app.push_task_event(ev);
            app.finish_terminal_turn(screen, TurnStatus::Failed);
            return;
        }
    };
    let response = app.messages.last().expect("引擎已记录本步回复");
    if let Some(run) = &mut app.client_run {
        // 引擎已核对流式前缀，只补发尚未展示的进度。
        if !response.tool_calls.is_empty() && !response.content.trim().is_empty() {
            let tail = &response.content[run.sent.len()..];
            run.events.push_back(AgentEvent::Progress(tail.to_owned()));
        }
    } else if !response.tool_calls.is_empty()
        && !actions
            .iter()
            .any(|action| matches!(action, LlmAction::Phase { .. }))
    {
        let progress = response.content.clone();
        emit_phase_summary_event(app, screen, &progress);
    }
    sync_context_budget(app, screen);

    if app.client_run.is_some() {
        // 外部客户端在执行前要异步审批，不能阻塞协议读取。
        app.publish(AgentEvent::Actions(actions));
    } else {
        execute_actions(app, screen, actions);
    }
}

pub(crate) fn execute_actions(app: &mut App, screen: &mut Screen, actions: Vec<LlmAction>) {
    // 同批的创建请求按顺序登记并回填 ID，全部登记完再统一启动。
    let mut delegated = false;
    for action in actions {
        let settings = app.session.settings();
        match dispatch::prepare(&app.workspace, &settings, Scope::Main, &action) {
            Err(error) => {
                app.record_terminal(HistoryEvent::tool("会话权限检查".into()));
                record_tool_result(app, screen, "Tool result (exit=-1):", -1, error.to_string());
                continue;
            }
            Ok(Tool::Shell { command, risk }) => {
                request_shell(app, screen, command, risk);
                return;
            }
            Ok(Tool::Local(tool)) => {
                execute_local(app, screen, tool);
                app.needs_agent_executor = true;
                return;
            }
            Ok(Tool::Scan(scan)) => {
                execute_scan(app, screen, scan);
                app.needs_agent_executor = true;
                return;
            }
            Ok(Tool::Web(query)) => {
                execute_web_search(app, screen, query);
                app.needs_agent_executor = true;
                return;
            }
            Ok(Tool::MainOnly) => {}
        }
        match action {
            LlmAction::Plan { content } => {
                render_plan(screen, &content);
                app.record_terminal(HistoryEvent::assistant(content));
                reply_to_tool(&mut app.messages, "[plan shown]");
            }
            LlmAction::Phase { text } => {
                emit_phase_summary_event(app, screen, &text);
                reply_to_tool(&mut app.messages, "[phase updated]");
            }
            LlmAction::Memory { note } => {
                let (code, result) = app.save_project_memory(&note);
                app.record_terminal(HistoryEvent::tool("保存项目记忆".into()));
                app.record_terminal_result(code, result);
            }
            action @ (LlmAction::SubAgent { .. } | LlmAction::Agent(_)) => {
                delegated = true;
                if delegate(app, screen, action).is_none() {
                    poll_subagents(app, screen);
                    return;
                }
            }
            LlmAction::Question { text, options } => {
                let ev = Event::Thinking {
                    text: format!("❓ {text}"),
                };
                emit_live_event(screen, &ev);
                app.push_task_event(ev);
                screen.question_labels = crate::ui::session::question_labels(&options);
                screen.confirm_selected = Some(0);
                screen.input_focused = false;
                let body = app.ask_question(text, options);
                app.record_terminal(HistoryEvent::assistant(&body));
                if app.headless {
                    app.final_summary = Some(body);
                    app.quit = true;
                }
                app.finish_terminal_turn(screen, TurnStatus::WaitingForAnswer);
                screen.refresh();
                return;
            }
            LlmAction::SetMode { mode } => {
                apply_assist_mode_change(app, screen, mode);
                reply_to_tool(
                    &mut app.messages,
                    format!("[assist mode set: {}]", app.assist_mode.display_name()),
                );
            }
            LlmAction::Mcp { tool, arguments } => {
                execute_mcp_tool(app, screen, &tool, &arguments);
                app.needs_agent_executor = true;
                return;
            }
            LlmAction::CreateMcp { config } => {
                request_mcp_setup(app, screen, config);
                return;
            }
            LlmAction::Todo { items } => {
                let event = app.update_todos(items);
                app.record_terminal(event);
                screen.todo_items = app.todo_items.clone();
                screen.refresh();
            }
            LlmAction::Final { summary } => {
                verification::before_finish(app, screen, summary);
                return;
            }
            _ => unreachable!("通用工具已在上面分派"),
        }
    }

    // 本批只有无需等待的调用，继续请求模型。
    app.needs_agent_executor = true;
    if delegated {
        poll_subagents(app, screen);
    }
}

fn apply_assist_mode_change(app: &mut App, screen: &mut Screen, mode: AssistMode) {
    if app.assist_mode == mode {
        return;
    }
    app.change_mode(screen, mode);
    let ev = Event::Thinking {
        text: format!("assist mode -> {}", mode.display_name()),
    };
    emit_live_event(screen, &ev);
    app.push_task_event(ev);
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
    app.push_task_event(ev);
}

pub(crate) fn push_tool_result_to_llm(app: &mut App, header: &str, body: &str) {
    engine::observe(
        &mut app.messages,
        header,
        body,
        app.current_phase_summary.as_deref(),
    );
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
    app.push_task_event(ev);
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

fn request_shell(app: &mut App, screen: &mut Screen, command: &str, risk: RiskLevel) {
    match risk {
        RiskLevel::Safe => {
            execute_command(app, screen, command);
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
                app.push_task_event(ev);
                execute_command(app, screen, command);
            } else if app.headless {
                let reason = "命令需要确认，未执行。请在交互模式中审核后重试。";
                app.record_terminal(HistoryEvent::tool(command.to_owned()));
                record_tool_result(app, screen, "Tool result (exit=-1):", -1, reason);
                app.needs_agent_executor = true;
            } else {
                let label = crate::tools::shell::classify_command(command).label();
                let ev = Event::NeedsConfirmation {
                    command: command.to_owned(),
                    reason: label,
                };
                emit_live_event(screen, &ev);
                app.push_task_event(ev);
                app.pending_confirm = Some(command.to_owned());
                app.pending_confirm_note = false;
                screen.confirm_selected = Some(0);
                screen.input_focused = false;
                screen.refresh();
            }
        }
        RiskLevel::Block => {
            // 展示被拦截的命令类别。
            let label = crate::tools::shell::classify_command(command).label();
            let call_ev = Event::ToolCall {
                label,
                command: command.to_owned(),
                multiline: false,
            };
            emit_live_event(screen, &call_ev);
            app.push_task_event(call_ev);

            let msg = "Command blocked by safety policy";
            record_tool_result(app, screen, "Tool result:", -1, msg);
            app.needs_agent_executor = true;
        }
    }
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
    app.push_task_event(call_ev);

    // 命令执行期间 loop 被阻塞，先写入状态供 spinner 显示
    let short_cmd = truncate_utf8_prefix(cmd, 60);
    screen.status = if verifying {
        format!("{label} · {short_cmd}")
    } else {
        format!("Running: {short_cmd}")
    };
    screen.refresh();
    let cancel = app.turn_cancel.clone();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;

    let cmd_owned = cmd.to_string();
    let root = app.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let result =
            dispatch::shell(&root, &cmd_owned, verifying, &cancel).map_err(|e| format!("{e:#}"));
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
    app.push_task_event(call_ev);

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

fn execute_local(app: &mut App, screen: &mut Screen, tool: Local<'_>) {
    let (label, command) = match &tool {
        Local::Read {
            path,
            offset,
            limit,
            ..
        } => {
            let label = match (offset, limit) {
                (Some(o), Some(l)) => {
                    format!("Read({path}:{o}-{})", o.saturating_add(l.saturating_sub(1)))
                }
                (Some(o), None) => format!("Read({path}:{o}-)"),
                _ => format!("Read({path})"),
            };
            (label, *path)
        }
        Local::Edit {
            path,
            edit: Edit::Write(_),
            ..
        } => ("Write".into(), *path),
        Local::Edit { path, .. } => (format!("Update({path})"), *path),
        Local::Skill(name) => (format!("Skill({name})"), ""),
    };
    let call = Event::ToolCall {
        label,
        command: command.to_owned(),
        multiline: false,
    };
    emit_live_event(screen, &call);
    app.push_task_event(call);
    let observed = match tool.run(&mut app.file_edits, &app.skills) {
        Ok(value) => value,
        Err(error) => {
            record_tool_result(
                app,
                screen,
                "Tool result (exit=-1):",
                -1,
                format!("{error:#}"),
            );
            return;
        }
    };
    let display = match &observed {
        Observation::Text(_) => None,
        Observation::Edited {
            target,
            summary,
            diff,
        } => {
            app.verification.record_file(&app.workspace, target);
            let mut display = format!("{summary}\nDiff {command}:\n");
            for line in diff.lines() {
                display.push_str(&format!("  {line}\n"));
            }
            Some(display)
        }
        Observation::Skill {
            name,
            found,
            content,
        } => {
            // 上下文保留技能全文，界面只展示加载状态。
            Some(if *found {
                app.active_skill_contents.push(content.clone());
                format!("Loaded skill `{name}`")
            } else {
                format!("Skill `{name}` not found")
            })
        }
    };
    let (code, body) = observed.into_reply();
    let header = format!("Tool result (exit={code}):");
    push_tool_result_to_llm(app, &header, &body);
    emit_tool_result_event(app, screen, code, display.unwrap_or(body));
    sync_context_budget(app, screen);
}

fn execute_scan(app: &mut App, screen: &mut Screen, scan: Scan) {
    if app.shell_task_running {
        record_tool_result(
            app,
            screen,
            "Tool result (exit=-1):",
            -1,
            "Another task is still running. Please wait.",
        );
        return;
    }
    let (label, target) = match &scan {
        Scan::Search { pattern, target } => {
            let short = shorten_text(pattern, 40);
            screen.status = format!("Searching: {short}");
            (format!("Searching({short})"), target)
        }
        Scan::Glob { pattern, target } => (format!("Glob({})", shorten_text(pattern, 40)), target),
    };
    let path = target.strip_prefix(&app.workspace).unwrap_or(target);
    let command = if path.as_os_str().is_empty() {
        ".".into()
    } else {
        path.to_string_lossy().into_owned()
    };
    let call = Event::ToolCall {
        label,
        command,
        multiline: false,
    };
    emit_live_event(screen, &call);
    app.push_task_event(call);
    screen.refresh();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    let cancel = app.turn_cancel.clone();
    tokio::task::spawn_blocking(move || {
        let result = scan.run(&cancel).map_err(|e| format!("{e:#}"));
        let _ = tx.send(ShellExecResult::Text { result });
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
    app.push_task_event(call_ev);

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
            result = dispatch::web(&client, &query) => {
                let result = result.map_err(|e| format!("{e:#}"));
                let _ = tx.send(ShellExecResult::Text { result });
            }
            _ = tx.closed() => {}
        }
    });
}

/// 返回可立即交付的回执。需要等待的调用由管理器在后续轮询中完成。
pub(crate) fn delegate(
    app: &mut App,
    screen: &mut Screen,
    action: LlmAction,
) -> Option<(i32, String)> {
    let title = |text: &str| {
        let clean = text.replace(char::is_control, " ");
        shorten_text(clean.trim(), 46)
    };
    let label = match &action {
        LlmAction::SubAgent { graph } => format!("执行子任务图 · {} 个节点", graph.nodes.len()),
        LlmAction::Agent(action) => match action {
            AgentAction::Spawn {
                description,
                identity,
                ..
            } => {
                format!("启动子代理 · {}", title(&identity.title(description)))
            }
            AgentAction::Send { agent_id, .. } => format!("发送补充指令 · #{agent_id}"),
            AgentAction::Resume { agent_id, .. } => format!("恢复子代理 · #{agent_id}"),
            AgentAction::List => "查看子代理".into(),
            AgentAction::Wait { agent_id: Some(id) } => format!("等待子代理 · #{id}"),
            AgentAction::Wait { agent_id: None } => "等待任一子代理".into(),
            AgentAction::Cancel { agent_id } => format!("取消子代理 · #{agent_id}"),
        },
        _ => unreachable!(),
    };
    let event = Event::ToolCall {
        label,
        command: String::new(),
        multiline: false,
    };
    emit_live_event(screen, &event);
    app.push_task_event(event);
    let result = match action {
        _ if app.http_client.is_none() => Err(anyhow::anyhow!("子代理 HTTP 客户端未初始化")),
        LlmAction::SubAgent { graph } => app.subagents.graph(graph).map(|()| None),
        LlmAction::Agent(action) => app.subagents.manage(action),
        _ => unreachable!(),
    };
    let (failed, output) = match result {
        Ok(Some(output)) => (false, output),
        Ok(None) => {
            app.needs_agent_executor = false;
            return None;
        }
        Err(error) => (true, error.to_string()),
    };
    Some(record_agent_result(app, failed, output))
}

fn record_agent_result(app: &mut App, failed: bool, output: String) -> (i32, String) {
    let exit_code = if failed { -1 } else { 0 };
    push_tool_result_to_llm(app, &format!("Tool result (exit={exit_code}):"), &output);
    app.record_terminal_result(exit_code, &output);
    app.needs_agent_executor = true;
    (exit_code, output)
}

/// 原生函数列表会向模型公开配置入口。持久化启动命令前沿用项目命令的显式授权规则。
fn request_mcp_setup(app: &mut App, screen: &mut Screen, config: Value) {
    if app.external || app.assist_mode == AssistMode::Plan {
        reply_to_tool(&mut app.messages, "当前模式不允许配置 MCP 服务");
    } else if app.explicit_yes && app.assist_mode == AssistMode::Yolo {
        create_mcp(app, screen, &config);
    } else if app.headless {
        reply_to_tool(
            &mut app.messages,
            "未保存 MCP 配置。启动命令需要用户在交互模式中审核。",
        );
    } else {
        // 只在本次审批中展示启动命令，不记录到任务历史或调试日志。
        let mut command = format!("服务 {}\n启动命令 {}", config["name"], config["command"]);
        if let Some(cwd) = config.get("cwd") {
            command.push_str(&format!("\n工作目录 {cwd}"));
        }
        if let Some(env) = config.get("env").and_then(Value::as_object) {
            let keys = env.keys().collect::<Vec<_>>();
            command.push_str(&format!("\n环境变量名 {keys:?}"));
        }
        emit_live_event(
            screen,
            &Event::NeedsConfirmation {
                command,
                reason: "保存或覆盖 MCP 配置，重启时将运行此命令".into(),
            },
        );
        app.pending_mcp = Some(config);
        screen.question_labels = vec!["取消".into(), "保存 MCP 配置".into()];
        screen.confirm_selected = Some(0);
        screen.input_focused = false;
        screen.refresh();
        return;
    }
    app.needs_agent_executor = true;
}

pub(crate) fn resolve_mcp_setup(app: &mut App, screen: &mut Screen, approved: bool) {
    let Some(config) = app.pending_mcp.take() else {
        return;
    };
    if approved && app.assist_mode != AssistMode::Plan {
        create_mcp(app, screen, &config);
    } else {
        reply_to_tool(
            &mut app.messages,
            "未获授权，未保存 MCP 配置，请勿重试或绕过拒绝",
        );
    }
    app.needs_agent_executor = true;
}

fn create_mcp(app: &mut App, screen: &mut Screen, config: &Value) {
    let call_ev = Event::ToolCall {
        label: "CreateMCP".to_string(),
        command: String::new(),
        multiline: false,
    };
    emit_live_event(screen, &call_ev);
    app.push_task_event(call_ev);

    let name = config
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // 由配置模块规范化命令和可选参数。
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
        let tail = summary.strip_prefix(run.sent.as_str()).unwrap_or(&summary);
        app.publish(AgentEvent::Finished(tail.to_owned()));
        return;
    }
    app.record_terminal(HistoryEvent::assistant(summary.clone()));
    app.finish_terminal_turn(screen, TurnStatus::Completed);
    let mut summary = sanitize_final_summary_for_tui(&summary);
    if app.total_usage.total_tokens > 0 {
        summary.push_str(&format!(
            "\n\n[Tokens Used: {} (Prompt: {}, Completion: {})]",
            app.total_usage.total_tokens,
            app.total_usage.prompt_tokens,
            app.total_usage.completion_tokens,
        ));
    }

    if !app.message_queue.is_empty() {
        app.file_edits = Default::default();
        app.verification_failed = false;
        app.verification = Verification::new(&app.workspace);
        let ev = Event::Final {
            summary: summary.clone(),
        };
        emit_live_event(screen, &ev);
        app.push_task_event(ev);
        screen.status = format!("Queued follow-up pending ({})", app.message_queue.len())
            .grey()
            .to_string();
        screen.refresh();
        return;
    }

    app.final_summary = Some(summary.clone());
    app.task_collapsed = true;

    screen.collapse_to(&collapsed_lines(app));

    let total_elapsed = app.task_started_at.map(|t| t.elapsed());
    app.last_task_elapsed = total_elapsed;
    app.task_started_at = None;

    app.running = false;
    screen.is_running = false;
    app.llm_stream_preview.clear();
    app.llm_preview_shown.clear();
    app.pending_confirm = None;
    app.pending_mcp = None;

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

/// 调用方先按用户设置选择思考或正文分片，状态栏只缓存当前可见的文字。
pub(crate) fn handle_llm_stream_delta(app: &mut App, screen: &mut Screen, delta: &str) {
    if !app.llm_calling || delta.is_empty() {
        return;
    }

    app.llm_stream_preview.push_str(delta);
    trim_left_to_max_bytes(&mut app.llm_stream_preview, 16_384);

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
    let retry_status;
    let base = if !app.llm_preview_shown.is_empty() {
        &app.llm_preview_shown
    } else if let Some(retry) = &app.engine.retry {
        retry_status = retry.status();
        &retry_status
    } else {
        "Thinking..."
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
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    tail_chars(&collapsed, 240)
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
    app.engine
        .meter
        .budget(&app.messages, app.backend.context_window_tokens())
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

/// 终端负责同步设置和展示进度，压缩计划、摘要和提交与子代理共用。
async fn do_compact(app: &mut App, screen: &mut Screen) -> Option<(String, usize)> {
    let mut plan = current_context_budget(app).plan(&app.messages, 1)?;
    screen.status = "🧠 compacting context...".grey().to_string();
    screen.refresh();
    let (summary, messages_dropped) = loop {
        let summary = plan
            .summarize(&app.messages, app.http_client.as_ref(), &app.backend)
            .await;
        app.sync_session_settings(screen);
        let budget = current_context_budget(app);
        if let Some(dropped) = plan.commit(&mut app.messages, &summary, budget) {
            break (summary, dropped);
        }
    };
    sync_context_budget(app, screen);

    let ev = Event::ConversationCompacted {
        summary: summary.clone(),
        messages_dropped,
    };
    emit_live_event(screen, &ev);
    app.push_task_event(ev);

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
    let standalone = !app.session.is_active();
    if standalone && app.messages.len() <= 1 + MIN_RECENT_MESSAGES_AFTER_COMPACTION {
        screen.emit(&["  /compact: 当前消息较少，无需压缩。".into()]);
        return (String::new(), 0);
    }
    if standalone {
        let started = if app.http_client.is_some() {
            app.session.begin(vec![])
        } else {
            app.session.begin_edit(vec![])
        };
        if let Err(error) = started {
            app.report_session_error(screen, &error);
            return (String::new(), 0);
        }
    }
    let result = do_compact(app, screen).await;
    if standalone {
        app.finish_terminal_turn(screen, TurnStatus::Completed);
    }
    match result {
        Some((summary, dropped)) => (summary, dropped),
        None => {
            let total = app.messages.len();
            screen.emit(&[format!("  /compact: 只有 {} 条消息，无需压缩。", total)]);
            (String::new(), 0)
        }
    }
}

// ── LLM 重试策略 ──────────────────────────────────────────────────────────────

pub(crate) enum LlmWorkerEvent {
    Delta(String),
    ThinkingDelta(String),
    Done(anyhow::Result<(Message, Usage)>),
}

pub(crate) async fn maybe_spawn_llm_worker(
    app: &mut crate::App,
    screen: &mut Screen,
    tx: &tokio::sync::mpsc::Sender<LlmWorkerEvent>,
    http_client: &reqwest::Client,
) -> Option<tokio::task::JoinHandle<()>> {
    if !app.running
        || app.pending_confirm.is_some()
        || app.pending_mcp.is_some()
        || !app.needs_agent_executor
        || app.llm_calling
        || app.shell_task_running
        || app.subagents.blocking()
    {
        return None;
    }

    app.sync_session_settings(screen);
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
    let tools = Arc::clone(&app.llm_tools);
    let show_thinking = app.show_thinking;
    let preview = app.client_run.is_none();
    let mut forward_text =
        !app.subagents.manager.has_unclaimed() && (preview || app.verification.can_stream_answer());
    if let Some(run) = &mut app.client_run {
        run.sent.clear();
    }
    let backend = app.backend.clone();
    let retry = app.engine.retry.clone();

    Some(tokio::spawn(async move {
        let request = ModelRequest {
            backend: &backend,
            client: &client,
            messages: &messages,
            tools: &tools,
            retry: retry.as_ref(),
        };
        let result = request
            .send(
                show_thinking,
                |piece| {
                    // 队列满时客户端停止预览，结束后从完整答案补齐剩余正文。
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
                    if preview {
                        let _ = tx_delta.try_send(LlmWorkerEvent::ThinkingDelta(chunk.to_string()));
                    }
                },
            )
            .await;
        let _ = tx_done.send(LlmWorkerEvent::Done(result)).await;
    }))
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

// ── 轮询/生命周期辅助（从 main.rs 迁入）─────────────────────────────────────────

pub(crate) fn poll_subagents(app: &mut App, screen: &mut Screen) {
    let reply = app.subagents.poll();
    let manager = &mut app.subagents.manager;
    if manager.can_start() && !app.turn_cancel.is_cancelled() {
        if !app.subagents.watching {
            app.verification.before_external(&app.workspace);
            app.subagents.watching = true;
        }
        let client = app.http_client.clone().expect("派发前已检查 HTTP 客户端");
        let mut config = WorkerConfig::new(
            client,
            &app.session,
            Arc::new(app.skills.clone()),
            app.file_edits.fork(),
        );
        config.read_only = app.external;
        config.preloaded_skill_contexts = app.active_skill_contents.clone();
        manager.start_ready(&config, &app.turn_cancel);
    }
    if app.subagents.watching && !manager.busy() {
        app.verification.after_external(&app.workspace);
        app.subagents.watching = false;
    }
    if let Some(views) = manager.snapshot() {
        screen.set_agents(views);
        screen.refresh();
    }
    let notices = manager.notices();
    if app.turn_cancel.is_cancelled() {
        if !app.subagents.busy() && !app.shell_task_running && app.session.is_active() {
            app.finish_terminal_turn(screen, TurnStatus::Cancelled);
        }
        return;
    }
    for text in notices {
        app.publish(AgentEvent::Progress(text));
    }
    if let Some(reply) = reply {
        if reply.automatic {
            app.messages.push(Message::user(format!(
                "[后台子代理的工具结果，请核对后继续]\n{}",
                reply.output
            )));
            app.needs_agent_executor = true;
        } else {
            let (exit_code, output) = record_agent_result(app, reply.failed, reply.output);
            app.publish(AgentEvent::ToolResult { exit_code, output });
        }
        sync_context_budget(app, screen);
    }
}

pub(crate) fn should_run_pending_manual_compact(app: &App) -> bool {
    app.pending_manual_compact
        && app.pending_confirm.is_none()
        && app.pending_mcp.is_none()
        && !app.llm_calling
        && !app.shell_task_running
        && !app.subagents.busy()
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
    if !app.running && !app.external {
        app.finish_terminal_turn(screen, TurnStatus::Cancelled);
        return;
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
    app.turn_cancel.cancel();
    cancel_web_search(app);
    if app.shell_task_running {
        app.verification.interrupt();
    }
    app.subagents.cancel();
    app.interrupt_llm_loop_requested = false;
    if !app.shell_task_running && !app.subagents.busy() {
        app.finish_terminal_turn(screen, TurnStatus::Cancelled);
    }
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.pending_confirm_note = false;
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
    interrupt_active_llm_loop(app, screen, llm_task_handle);
    // 命令真正退出前仍持有会话锁，不能让下一轮与上轮的文件操作交叠。
    if let Some(mut rx) = app.shell_exec_rx.take() {
        let _ = rx.recv().await;
    }
    app.shell_task_running = false;
    app.subagents.manager.drain().await;
    poll_subagents(app, screen);
    app.finish_terminal_turn(screen, TurnStatus::Cancelled);
}

#[cfg(test)]
mod tests {
    use super::{
        format_token_count_short, should_run_pending_manual_compact, truncate_utf8_prefix,
    };
    use crate::App;
    use crate::agent::provider::{Message, ToolCall};
    use crate::types::AgentAction;

    #[tokio::test]
    async fn batch_spawn_returns_every_id_even_when_some_workers_must_queue() {
        let mut app = App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        app.http_client = Some(reqwest::Client::new());
        let mut response = Message::assistant("");
        response
            .tool_calls
            .push(ToolCall::new("p", "phase", r#"{"text":"检查六个模块"}"#));
        for n in 1..=6 {
            response.tool_calls.push(ToolCall::new(
                format!("spawn-{n}"),
                "spawn_agent",
                serde_json::json!({"description":format!("模块 {n}"),"prompt":"检查调用路径"})
                    .to_string(),
            ));
        }
        let start = app.messages.len();
        super::process_llm_result(&mut app, &mut screen, Ok((response, Default::default())));
        let replies = &app.messages[start + 1..];
        assert_eq!(replies.len(), 7);
        assert_eq!(replies[0].tool_call_id.as_deref(), Some("p"));
        for (n, reply) in replies.iter().enumerate().skip(1) {
            assert_eq!(reply.tool_call_id.as_ref().unwrap(), &format!("spawn-{n}"));
            let output = reply.content.lines().last().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(output).unwrap()["agent_id"],
                n
            );
        }
        assert_eq!(app.engine.steps, 1);
        assert!(app.needs_agent_executor && !app.subagents.blocking());
        let list = app.subagents.manage(AgentAction::List).unwrap().unwrap();
        let workers: Vec<serde_json::Value> = serde_json::from_str(&list).unwrap();
        assert_eq!(workers.len(), 6);
        assert!(workers[..4].iter().all(|a| a["status"] == "运行中"));
        assert!(workers[4..].iter().all(|a| a["status"] == "排队中"));
        // 单线程测试中先取消再让出执行权，子代理无需发起实际模型请求。
        app.subagents.cancel();
        app.subagents.manager.drain().await;
        assert!(!app.subagents.busy());
    }

    #[test]
    fn pending_manual_compact_waits_until_agent_is_idle() {
        let mut app = App::new();
        app.pending_manual_compact = true;
        assert!(should_run_pending_manual_compact(&app));

        app.llm_calling = true;
        assert!(!should_run_pending_manual_compact(&app));
        app.llm_calling = false;

        app.shell_task_running = true;
        assert!(!should_run_pending_manual_compact(&app));
        app.shell_task_running = false;

        app.subagents
            .manage(AgentAction::Spawn {
                description: "检查".into(),
                prompt: "示例".into(),
                identity: Default::default(),
            })
            .unwrap();
        assert!(!app.subagents.blocking());
        assert!(!should_run_pending_manual_compact(&app));
        app.subagents
            .manage(AgentAction::Wait { agent_id: None })
            .unwrap();
        assert!(app.subagents.blocking());
        assert!(!should_run_pending_manual_compact(&app));
        app.subagents.cancel();
        assert!(should_run_pending_manual_compact(&app));

        app.pending_confirm = Some("rm -rf target".to_string());
        assert!(!should_run_pending_manual_compact(&app));
    }

    #[test]
    fn cancelling_mcp_setup_replies_to_the_call_without_saving_arguments() {
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut app = crate::App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        app.assist_mode = crate::types::AssistMode::Yolo;
        app.running = true;
        app.headless = false;
        app.explicit_yes = false;
        let mut response = Message::assistant("");
        response.tool_calls.push(ToolCall::new(
            "setup",
            "create_mcp",
            r#"{"name":"fixture","command":["fixture-only"],"env":{"TOKEN":"private-setup"}}"#,
        ));
        super::process_llm_result(&mut app, &mut screen, Ok((response, Default::default())));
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
        use crate::types::{TodoItem, TodoStatus};

        let mut app = App::new();
        let mut screen = crate::ui::screen::Screen::new_headless().unwrap();
        app.running = true;
        screen.is_running = true;
        app.task_started_at = Some(std::time::Instant::now());
        app.todo_items = vec![
            TodoItem {
                label: "读取".into(),
                status: TodoStatus::Done,
            },
            TodoItem {
                label: "验证".into(),
                status: TodoStatus::Running,
            },
        ];
        for attempt in 1..=super::engine::MAX_INVALID_RESPONSE_RETRIES + 1 {
            let mut response = Message::assistant("");
            response.tool_calls.push(ToolCall::new("x", "shell", "{}"));
            super::process_llm_result(&mut app, &mut screen, Ok((response, Default::default())));
            if attempt <= super::engine::MAX_INVALID_RESPONSE_RETRIES {
                app.llm_calling = true;
                super::refresh_llm_status(&mut app, &mut screen);
                assert!(screen.status.contains("缺少工具参数 command"));
                assert!(screen.status.contains(&format!("正在重试 {attempt}/")));
                app.llm_calling = false;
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
        let send = |app: &mut crate::App,
                    screen: &mut crate::ui::screen::Screen,
                    (name, args): (&str, &str)| {
            app.needs_agent_executor = false;
            let mut response = Message::assistant("");
            response.tool_calls.push(ToolCall::new("edit", name, args));
            super::process_llm_result(app, screen, Ok((response, Default::default())));
        };
        let read = ("read", r#"{"path":"sample.txt"}"#);
        let write = ("write", r#"{"path":"sample.txt","content":"partial"#);
        let update = (
            "update",
            r#"{"path":"sample.txt","line_start":2,"line_end":2,"new_string":"partial"#,
        );
        for invalid in [write, update] {
            send(&mut app, &mut screen, read);
            assert!(app.engine.retry.is_none());
            send(&mut app, &mut screen, invalid);
            assert_eq!(app.engine.retry.as_ref().unwrap().attempt, 1);
            assert!(app.needs_agent_executor && app.running);
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            assert!(app.file_edits.undo_preview().unwrap().is_empty());
        }
        for _ in 0..super::engine::MAX_INVALID_RESPONSE_RETRIES {
            send(&mut app, &mut screen, write);
        }
        assert!(!app.needs_agent_executor && !app.running && app.quit);
        assert!(app.headless_error.is_some());
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        fs::remove_dir_all(root).unwrap();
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
    fn format_token_count_short_uses_compact_suffixes() {
        assert_eq!(format_token_count_short(980), "980");
        assert_eq!(format_token_count_short(1_250), "1.2k");
        assert_eq!(format_token_count_short(24_000), "24k");
    }
}
