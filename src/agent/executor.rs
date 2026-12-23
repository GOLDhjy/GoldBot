use std::sync::Arc;

use serde_json::Value;

use super::{events::EventSink, state::AgentState};
use crate::agent::approval::Reviewer;
use crate::agent::context::{ContextBudget, MIN_RECENT_MESSAGES_AFTER_COMPACTION};
use crate::agent::dispatch::{self, Local, Observation, ReadBatch, ReadOutput, Scan, Scope, Tool};
use crate::agent::engine::{self, ModelRequest, Policy, Step};
use crate::agent::provider::{Message, ThinkingDelta, Usage};
use crate::agent::react::{reply_to_tool, skip_remaining_edits};
use crate::agent::sub_agent::WorkerConfig;
use crate::agent::verification::{self, Verification};
use crate::session::{ActivityState, HistoryEvent, TurnStatus};
use crate::tools::safety::RiskLevel;
use crate::types::{
    AgentAction, AgentEvent, AssistMode, CommandTiming, LlmAction, TodoStatus, ToolResult,
};

fn shorten_text(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.into();
    }
    let mut result: String = text.chars().take(limit.saturating_sub(1)).collect();
    result.push('…');
    result
}

#[derive(Debug)]
pub(crate) enum ShellExecResult {
    Command {
        result: Result<crate::tools::shell::CommandResult, String>,
    },
    Text {
        result: Result<String, String>,
    },
    Reads(Vec<(Option<AgentEvent>, anyhow::Result<ReadOutput>)>),
}

pub(super) fn start_task(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    input: String,
    mut message: Message,
) {
    app.emit(out, AgentEvent::TaskStarted);
    app.task = input;
    app.file_edits = Default::default();
    app.pending_edits = Default::default();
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
    app.llm_call_started_at = None;
    app.task_started_at = Some(std::time::Instant::now());
    app.last_task_elapsed = None;
    app.needs_agent_executor = true;
    app.interrupt_llm_loop_requested = false;
    app.message_queue.clear();
    app.pending_confirm = None;
    app.pending_mcp = None;

    app.current_phase_summary = None;

    app.task_events.clear();
    app.final_summary = None;

    app.todo_items.clear();
    app.shell_task_running = false;
    app.shell_exec_rx = None;
    app.web_search_pending = false;
    app.total_usage = Default::default();

    // 新任务开始时清空已加载的 skill，避免将前一个任务的 skill 注入到新任务的 Sub-Agent。
    app.active_skill_contents.clear();
    // 按当前任务关键词过滤记忆，拼到 user 消息头部；assistant context 保持干净。
    // 默认不注入记忆，仅当 -M/--memory 启动或 /memory 命令切换开启后才注入。
    if app.use_memory
        && let Some(mem) = app.project.build_memory_message(Some(&message.content))
    {
        message.prepend(&format!("{mem}\n\n---\n\n"));
    }
    app.messages.push(message);
    report_context_budget(app, out);

    app.emit(
        out,
        AgentEvent::UserTask {
            text: app.task.clone(),
        },
    );
}

fn stop_terminal_progress(app: &mut AgentState, out: &mut dyn EventSink) {
    // emit 会立即重绘底栏，须先停止动画，并将执行中的待办恢复为待处理。
    app.running = false;
    app.needs_agent_executor = false;

    for item in &mut app.todo_items {
        if item.status == TodoStatus::Running {
            item.status = TodoStatus::Pending;
        }
    }
    app.emit(out, AgentEvent::Stopped);
    app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
}

fn stop_invalid_response(app: &mut AgentState, out: &mut dyn EventSink, reason: String) {
    app.needs_agent_executor = false;
    let sent = app
        .client_run
        .as_ref()
        .is_some_and(|run| !run.sent.is_empty());
    if !sent && verification::repair_failed(app, out, &reason) {
        return;
    }
    if app.client_run.is_some() {
        app.running = false;
        app.emit(out, AgentEvent::Failed(reason));
        return;
    }
    stop_terminal_progress(app, out);
    app.record_terminal(HistoryEvent::assistant(&reason));
    app.finish_terminal_turn(out, TurnStatus::Failed);
    app.emit(out, AgentEvent::Failed(reason));
}

pub(crate) fn process_llm_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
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
                app.emit(out, AgentEvent::Status(retry.status()));
            }
            report_context_budget(app, out);

            return;
        }
        Ok(Step::Failed(reason)) => return stop_invalid_response(app, out, reason),
        Ok(Step::Defer) => {
            app.subagents.collect_before_finish();
            app.needs_agent_executor = false;
            return;
        }
        Err(e) => {
            if verification::repair_failed(app, out, "模型请求失败。") {
                return;
            }
            if app.client_run.is_some() {
                app.running = false;
                app.emit(
                    out,
                    AgentEvent::Failed(
                        "模型请求失败，请检查 GoldBot 的模型、密钥及网络配置".into(),
                    ),
                );
                return;
            }
            stop_terminal_progress(app, out);
            if app.non_interactive {
                app.emit(out, AgentEvent::Failed(format!("模型请求失败：{e}")));
            }
            let ev = AgentEvent::Thinking {
                text: format!("[LLM error] {e}"),
            };
            app.task_event(out, ev);
            app.finish_terminal_turn(out, TurnStatus::Failed);
            return;
        }
    };
    let response = app.messages.last().expect("引擎已记录本步回复");
    if let Some(run) = &mut app.client_run {
        // 工具前言和已流出的前缀属于同一段模型正文，不能把后缀当成运行时通知。
        if !response.tool_calls.is_empty() && !response.content.trim().is_empty() {
            let tail = &response.content[run.sent.len()..];
            app.emit(out, AgentEvent::TextDelta(format!("{tail}\n\n")));
        }
    } else if !response.tool_calls.is_empty() {
        // 调用工具时附带的文字作为中间进度展示，不进入最终回复。
        let progress = response.content.clone();
        emit_phase_summary_event(app, out, &progress);
    }
    report_context_budget(app, out);

    execute_batch(app, out, None, actions.into_iter());
}

/// 只读批次逐个登记，再统一调度。所有失败结果均按模型发起顺序配对。
pub(crate) async fn resume_batch<R: Reviewer>(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    ui: &mut R,
    mut action: LlmAction,
    remaining: std::vec::IntoIter<LlmAction>,
) -> Result<(), R::Error> {
    if action.is_parallel_read() {
        let mut reads = Vec::with_capacity(1 + remaining.len());
        for mut read in std::iter::once(action).chain(remaining) {
            reads.push(match app.authorize(ui, &mut read).await? {
                Some(reason) => Err(reason),
                None => Ok(read),
            });
        }
        execute_read_batch(app, out, reads);
    } else if let Some(reason) = app.authorize(ui, &mut action).await? {
        record_tool_result(app, out, "Tool result (exit=-1):", -1, reason);
        if action.is_file_edit() {
            skip_remaining_edits(&mut app.messages);
            app.needs_agent_executor = true;
        } else {
            execute_batch(app, out, None, remaining);
        }
    } else if action.is_file_edit() {
        let observed = match dispatch::prepare(
            &app.workspace,
            &app.additional_directories,
            &app.session.settings(),
            Scope::Main,
            &action,
        ) {
            Ok(Tool::Local(edit)) => edit.apply_approved(&mut app.file_edits).await,
            Ok(_) => Err(anyhow::anyhow!("仅支持文件编辑")),
            Err(error) => Err(error),
        };
        let path = match &action {
            LlmAction::WriteFile { path, .. } | LlmAction::UpdateFile { path, .. } => path.as_str(),
            _ => unreachable!("已检查为文件编辑"),
        };
        let (code, output) = finish_local(app, path, observed);
        emit_tool_result_event(app, out, code, output);
        if code == 0 {
            execute_batch(app, out, None, remaining);
        } else {
            skip_remaining_edits(&mut app.messages);
            app.needs_agent_executor = true;
        }
    } else if let LlmAction::Mcp { tool, arguments } = action {
        app.verification.before_external(&app.workspace);
        let result = app
            .mcp_registry
            .call_client_tool(&tool, arguments)
            .await
            .map_err(|_| anyhow::anyhow!("MCP 工具执行失败或超时"));
        finish_mcp_tool(app, out, result);
    } else {
        execute_batch(app, out, Some(action), remaining);
    }
    Ok(())
}

pub(crate) async fn review_verification<R: Reviewer>(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    ui: &mut R,
) -> Result<(), R::Error> {
    if let Some(command) = app.pending_confirm.take() {
        let mut action = LlmAction::Shell {
            command: command.clone(),
        };
        if let Some(reason) = app.authorize(ui, &mut action).await? {
            emit_tool_result_event(app, out, -1, reason.clone());
            verification::skip(app, out, &reason);
        } else {
            execute_command(app, out, &command);
        }
    }
    Ok(())
}

/// 两端共用分派循环。异步审批只恢复当前动作，后续操作仍逐个检查最新的状态。
fn execute_batch(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    mut approved: Option<LlmAction>,
    mut actions: std::vec::IntoIter<LlmAction>,
) {
    let mut delegated = false;
    let external = app.client_run.is_some();
    loop {
        let action = if let Some(ready) = approved.take() {
            ready
        } else if let Some(next) = actions.next() {
            if let Some(run) = &mut app.client_run
                && !matches!(
                    next,
                    LlmAction::Plan { .. }
                        | LlmAction::Todo { .. }
                        | LlmAction::SetMode { .. }
                        | LlmAction::Final { .. }
                        | LlmAction::Question(_)
                )
            {
                run.pending = Some((next, actions));
                return;
            }
            next
        } else {
            break;
        };
        if action.is_parallel_read() && !actions.as_slice().is_empty() {
            // 整批已校验，首个只读操作之后只剩同类调用。
            let reads = std::iter::once(action).chain(actions).map(Ok).collect();
            execute_read_batch(app, out, reads);
            return;
        }
        if action.is_file_edit() {
            app.pending_edits = actions;
            execute_terminal_edit(app, out, &action);
            return;
        }
        let settings = app.session.settings();
        match dispatch::prepare(
            &app.workspace,
            &app.additional_directories,
            &settings,
            Scope::Main,
            &action,
        ) {
            Err(error) => {
                // 外部宿主不向模型开放切换模式。伪造调用只补齐模型回执，不能生成孤立的工具终态。
                if external && matches!(action, LlmAction::SetMode { .. }) {
                    reply_to_tool(&mut app.messages, error.to_string());
                    continue;
                }
                app.record_terminal(HistoryEvent::named_tool(
                    action.tool_name(),
                    "会话权限检查".into(),
                ));
                record_tool_result(app, out, "Tool result (exit=-1):", -1, error.to_string());
                continue;
            }
            Ok(Tool::Shell { command, risk }) => {
                if external && risk != RiskLevel::Block {
                    execute_command(app, out, command);
                } else {
                    request_shell(app, out, command, risk);
                }
                return;
            }
            Ok(Tool::Local(tool)) => {
                emit_local_call(app, out, local_call(&action));
                let (code, output) = run_local(app, tool);
                emit_tool_result_event(app, out, code, output);
                report_context_budget(app, out);
                continue;
            }
            Ok(Tool::Scan(scan)) => {
                execute_scan(app, out, scan, local_call(&action));
                app.needs_agent_executor = true;
                return;
            }
            Ok(Tool::Web(query)) => {
                execute_web_search(app, out, query);
                app.needs_agent_executor = true;
                return;
            }
            Ok(Tool::MainOnly) => {}
        }
        match action {
            LlmAction::Plan { content } => {
                if external {
                    app.emit(out, AgentEvent::TextDelta(format!("{content}\n\n")));
                } else {
                    app.emit(out, AgentEvent::PlanText(content.clone()));
                    app.record_terminal(HistoryEvent::assistant(content));
                }
                reply_to_tool(&mut app.messages, "[plan shown]");
            }
            LlmAction::Memory { note } => {
                let (code, result) = app.save_project_memory(&note);
                if external {
                    emit_tool_result_event(app, out, code, result);
                } else {
                    app.record_terminal(HistoryEvent::named_tool("memory", "保存项目记忆".into()));
                    app.record_terminal_result(&ToolResult::new(code, result));
                }
            }
            action @ (LlmAction::SubAgent { .. } | LlmAction::Agent(_)) => {
                delegated = true;
                if let Some((code, output)) = delegate(app, out, action) {
                    if external {
                        emit_tool_result_event(app, out, code, output);
                    }
                } else {
                    // 异步宿主须在恢复主循环后先登记子会话，再允许它向宿主请求资源。
                    if !external {
                        poll_subagents(app, out);
                    }
                    return;
                }
            }
            LlmAction::Question(question) => {
                if external {
                    app.emit(out, AgentEvent::Question(question));
                    return;
                }
                let body = app.ask_question(question.clone());
                app.emit(out, AgentEvent::Question(question));
                app.record_terminal(HistoryEvent::assistant(&body));
                if app.non_interactive {
                    app.final_summary = Some(body);
                }
                app.finish_terminal_turn(out, TurnStatus::WaitingForAnswer);

                return;
            }
            LlmAction::SetMode { .. } if external => {
                reply_to_tool(
                    &mut app.messages,
                    "[仅客户端可以切换模式，请按当前权限继续]",
                );
            }
            LlmAction::SetMode { mode } => {
                apply_assist_mode_change(app, out, mode);
                reply_to_tool(
                    &mut app.messages,
                    format!("[assist mode set: {}]", app.assist_mode.display_name()),
                );
            }
            LlmAction::Mcp { tool, arguments } => {
                execute_mcp_tool(app, out, &tool, &arguments);
                return;
            }
            LlmAction::CreateMcp { config } => {
                request_mcp_setup(app, out, config);
                return;
            }
            LlmAction::Todo { items } => {
                let event = app.update_todos(items);
                app.record_terminal(event.clone());
                app.emit(out, AgentEvent::Plan(event));
            }
            LlmAction::Final { summary } => {
                verification::before_finish(app, out, summary);
                return;
            }
            _ => unreachable!("通用工具已在上面分派"),
        }
    }

    // 所有同步回执均已配对后，才能继续请求模型。
    app.needs_agent_executor = true;
    if delegated && !external {
        poll_subagents(app, out);
    }
}

fn apply_assist_mode_change(app: &mut AgentState, out: &mut dyn EventSink, mode: AssistMode) {
    if app.assist_mode == mode {
        return;
    }
    app.change_mode(out, mode);
    let ev = AgentEvent::Thinking {
        text: format!("assist mode -> {}", mode.display_name()),
    };
    app.task_event(out, ev);
}

pub(crate) fn emit_phase_summary_event(app: &mut AgentState, out: &mut dyn EventSink, text: &str) {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let normalized = shorten_text(&normalized, 180);
    if normalized.is_empty() {
        return;
    }
    if app.current_phase_summary.as_deref() == Some(normalized.as_str()) {
        return;
    }
    app.current_phase_summary = Some(normalized.clone());
    let ev = AgentEvent::PhaseSummary { text: normalized };
    app.task_event(out, ev);
}

pub(crate) fn push_tool_result_to_llm(app: &mut AgentState, header: &str, body: &str) {
    engine::observe(&mut app.messages, header, body);
}

pub(super) fn emit_tool_result_event(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    exit_code: i32,
    display_output: impl Into<String>,
) {
    emit_result(app, out, ToolResult::new(exit_code, display_output));
}

fn emit_result(app: &mut AgentState, out: &mut dyn EventSink, result: ToolResult) {
    app.task_event(out, AgentEvent::ToolResult(result));
}

fn record_tool_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    header: &str,
    exit_code: i32,
    output: impl Into<String>,
) {
    let output = output.into();
    push_tool_result_to_llm(app, header, &output);
    emit_tool_result_event(app, out, exit_code, output);
}

fn request_shell(app: &mut AgentState, out: &mut dyn EventSink, command: &str, risk: RiskLevel) {
    match risk {
        RiskLevel::Safe => {
            execute_command(app, out, command);
        }
        RiskLevel::Confirm => {
            if app.assist_mode == AssistMode::Yolo {
                let ev = AgentEvent::Thinking {
                    text: format!("Yolo approved: {command}"),
                };
                app.task_event(out, ev);
                execute_command(app, out, command);
            } else if app.non_interactive {
                let reason = "命令需要确认，未执行。请在交互模式中审核后重试。";
                app.record_terminal(HistoryEvent::named_tool("shell", command.to_owned()));
                record_tool_result(app, out, "Tool result (exit=-1):", -1, reason);
                app.needs_agent_executor = true;
            } else {
                let label = crate::tools::shell::classify_command(command).label();
                let ev = AgentEvent::NeedsConfirmation {
                    command: command.to_owned(),
                    reason: label,
                };
                app.task_event(out, ev);
                app.pending_confirm = Some(command.to_owned());
            }
        }
        RiskLevel::Block => {
            // 展示被拦截的命令类别。
            let label = crate::tools::shell::classify_command(command).label();
            let call_ev = AgentEvent::ToolCall {
                name: "shell".into(),
                label,
                command: command.to_owned(),
                multiline: false,
            };
            app.task_event(out, call_ev);

            let msg = "Command blocked by safety policy";
            record_tool_result(app, out, "Tool result:", -1, msg);
            app.needs_agent_executor = true;
        }
    }
}

pub(crate) fn execute_command(app: &mut AgentState, out: &mut dyn EventSink, cmd: &str) {
    if app.shell_task_running {
        let msg = "Another shell task is still running. Please wait.";
        record_tool_result(app, out, "Tool result (exit=-1):", -1, msg);
        app.needs_agent_executor = true;
        return;
    }

    let verifying = app.verification.is_running();
    let label = app
        .verification
        .label()
        .unwrap_or_else(|| crate::tools::shell::classify_command(cmd).label());
    let call_ev = AgentEvent::ToolCall {
        name: "shell".into(),
        label: label.clone(),
        command: cmd.to_string(),
        multiline: false,
    };
    app.task_event(out, call_ev);

    // 命令开始后先显示命令本身，收到管道输出后在同一状态区刷新预览。
    let short_cmd = truncate_utf8_prefix(cmd, 60);
    let status = if verifying {
        format!("{label} · {short_cmd}")
    } else {
        format!("Running: {short_cmd}")
    };
    app.emit(out, AgentEvent::Status(status));
    let cancel = app.turn_cancel.clone();

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;

    // 命令回执必须可靠送达，预览单独使用只保留最新一帧的通道。
    let preview = (app.external || !app.non_interactive).then(|| {
        let (sender, receiver) = tokio::sync::watch::channel(String::new());
        app.shell_preview_rx = Some(receiver);
        sender
    });
    let cmd_owned = cmd.to_string();
    let root = app.workspace.clone();
    let terminal = app.client_run.as_mut().and_then(|r| r.terminal.take());
    tokio::task::spawn_blocking(move || {
        let result = dispatch::shell(
            &root,
            &cmd_owned,
            verifying,
            &cancel,
            preview.as_ref(),
            terminal,
        )
        .map_err(|e| format!("{e:#}"));
        let _ = tx.send(ShellExecResult::Command { result });
    });
}

pub(crate) fn execute_mcp_tool(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    tool: &str,
    arguments: &Value,
) {
    let args_text = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_string());
    let call_ev = AgentEvent::ToolCall {
        name: tool.into(),
        label: format!("MCP({tool})"),
        command: args_text,
        multiline: false,
    };
    app.task_event(out, call_ev);

    app.verification.before_external(&app.workspace);
    let result = run_blocking_compat(|| app.mcp_registry.execute_tool(tool, arguments));
    finish_mcp_tool(app, out, result);
}

fn finish_mcp_tool(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: anyhow::Result<crate::tools::mcp::McpCallResult>,
) {
    app.verification.after_external(&app.workspace);
    app.needs_agent_executor = true;
    match result {
        Ok(receipt) => {
            let header = format!("Tool result (exit={}):", receipt.exit_code);
            record_tool_result(app, out, &header, receipt.exit_code, receipt.output);
        }
        Err(e) => {
            let err = if app.external {
                e.to_string()
            } else {
                format!("MCP execution failed: {e}")
            };
            record_tool_result(app, out, "Tool result (exit=-1):", -1, err);
        }
    }
}

pub(super) fn emit_shell_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: &crate::tools::shell::CommandResult,
) {
    let outcome = ToolResult {
        exit_code: result.exit_code,
        output: result.output.clone(),
        timing: Some(CommandTiming {
            duration_ms: result.duration_ms,
            timed_out: result.timed_out,
            interrupted: false,
        }),
    };
    emit_result(app, out, outcome);
}

pub(crate) fn handle_shell_exec_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: ShellExecResult,
) {
    match result {
        ShellExecResult::Command { result } if app.verification.is_running() => {
            verification::on_result(app, out, result);
            return;
        }
        ShellExecResult::Command { result } => match result {
            Ok(receipt) => {
                let header = format!("Tool result (exit={}):", receipt.exit_code);
                push_tool_result_to_llm(app, &header, &receipt.output);
                emit_shell_result(app, out, &receipt);
                app.verification.record_paths(receipt.changed_paths);
            }
            Err(err) => {
                record_tool_result(app, out, "Tool result (exit=-1):", -1, err);
            }
        },
        ShellExecResult::Text { result } => match result {
            Ok(output) => record_tool_result(app, out, "Tool result (exit=0):", 0, output),
            Err(err) => record_tool_result(app, out, "Tool result (exit=-1):", -1, err),
        },
        ShellExecResult::Reads(results) => {
            for (call, result) in results {
                // 终端历史按开始、结果成对记录。ACP 已在发起时登记了各自的调用 ID。
                if let Some(call) = call {
                    emit_local_call(app, out, call);
                }
                let (code, body) = dispatch::read_reply(&mut app.file_edits, result);
                record_tool_result(app, out, &format!("Tool result (exit={code}):"), code, body);
            }
        }
    }

    app.emit(out, AgentEvent::Status(String::new()));
    report_context_budget(app, out);
    app.needs_agent_executor = true;
}

fn local_call(action: &LlmAction) -> AgentEvent {
    let (label, command) = match action {
        LlmAction::ReadFile {
            path,
            offset,
            limit,
        } => {
            let label = match (offset, limit) {
                (Some(o), Some(l)) => {
                    format!("Read({path}:{o}-{})", o.saturating_add(l.saturating_sub(1)))
                }
                (Some(o), None) => format!("Read({path}:{o}-)"),
                _ => format!("Read({path})"),
            };
            (label, path.as_str())
        }
        LlmAction::SearchFiles { pattern, path } => (
            format!("Searching({})", shorten_text(pattern, 40)),
            path.as_str(),
        ),
        LlmAction::GlobFiles { pattern, path } => (
            format!("Glob({})", shorten_text(pattern, 40)),
            path.as_str(),
        ),
        LlmAction::WriteFile { path, .. } => ("Write".into(), path.as_str()),
        LlmAction::UpdateFile { path, .. } => (format!("Update({path})"), path.as_str()),
        LlmAction::Skill { name } => (format!("Skill({name})"), ""),
        _ => unreachable!("非本地工具"),
    };
    AgentEvent::ToolCall {
        name: action.tool_name().into(),
        label,
        command: command.to_owned(),
        multiline: false,
    }
}

fn emit_local_call(app: &mut AgentState, out: &mut dyn EventSink, call: AgentEvent) {
    app.task_event(out, call);
}

pub(super) fn poll_terminal_edit(app: &mut AgentState, out: &mut dyn EventSink) {
    if app.running
        && !app.turn_cancel.is_cancelled()
        && let Some(action) = app.pending_edits.next()
    {
        execute_terminal_edit(app, out, &action);
    }
}

fn execute_terminal_edit(app: &mut AgentState, out: &mut dyn EventSink, action: &LlmAction) {
    emit_local_call(app, out, local_call(action));
    let (code, output) = execute_file_edit(app, action);
    emit_tool_result_event(app, out, code, output);
    if code != 0 {
        skip_remaining_edits(&mut app.messages);
        app.pending_edits = Default::default();
    }
    app.needs_agent_executor = true;
    report_context_budget(app, out);
}

/// 终端和 ACP 每项写入前都重新检查权限，使用上一次操作完成时的版本。
pub(crate) fn execute_file_edit(app: &mut AgentState, action: &LlmAction) -> (i32, String) {
    let settings = app.session.settings();
    let reason = match dispatch::prepare(
        &app.workspace,
        &app.additional_directories,
        &settings,
        Scope::Main,
        action,
    ) {
        Ok(Tool::Local(edit @ Local::Edit { .. })) => return run_local(app, edit),
        Ok(_) => "仅支持文件编辑".into(),
        Err(error) => error.to_string(),
    };
    push_tool_result_to_llm(app, "Tool result (exit=-1):", &reason);
    (-1, reason)
}

fn run_local(app: &mut AgentState, tool: Local<'_>) -> (i32, String) {
    let command = match &tool {
        Local::Edit { path, .. } => *path,
        _ => "",
    };
    let result = tool.run(&mut app.file_edits, &app.skills);
    finish_local(app, command, result)
}

fn finish_local(
    app: &mut AgentState,
    command: &str,
    result: anyhow::Result<Observation>,
) -> (i32, String) {
    let observed = match result {
        Ok(value) => value,
        Err(error) => {
            let reason = format!("{error:#}");
            push_tool_result_to_llm(app, "Tool result (exit=-1):", &reason);
            return (-1, reason);
        }
    };
    let display = match &observed {
        Observation::Text(_) => None,
        Observation::Edited {
            target,
            summary,
            diff,
        } => {
            // 未保存的新文件无法 canonicalize，沿用审批时已经解析的工作区路径。
            if app.file_edits.editor_wrote(target) {
                if let Ok(relative) = target.strip_prefix(&app.workspace) {
                    app.verification.record_paths(vec![relative.to_owned()]);
                }
            } else {
                app.verification.record_file(&app.workspace, target);
            }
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
    (code, display.unwrap_or(body))
}

pub(crate) fn execute_read_batch(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    reads: Vec<Result<LlmAction, String>>,
) {
    let batch = ReadBatch {
        workspace: app.workspace.clone(),
        additional_directories: app.additional_directories.clone(),
        settings: app.session.subscribe(),
        scope: if app.external {
            Scope::ClientRead
        } else {
            Scope::Main
        },
        cancel: app.turn_cancel.clone(),
    };
    let calls: Vec<_> = reads
        .iter()
        .map(|read| {
            if app.external {
                None
            } else {
                read.as_ref().ok().map(local_call)
            }
        })
        .collect();
    app.emit(
        out,
        AgentEvent::Status(format!("正在并行读取和搜索，共 {} 项", reads.len())),
    );

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    app.needs_agent_executor = false;
    let reader = app.file_edits.reader();
    tokio::spawn(async move {
        let results = batch.run_with_reader(reads, |_, _| {}, reader).await;
        let _ = tx.send(ShellExecResult::Reads(
            calls.into_iter().zip(results).collect(),
        ));
    });
}

fn execute_scan(app: &mut AgentState, out: &mut dyn EventSink, scan: Scan, call: AgentEvent) {
    if app.shell_task_running {
        record_tool_result(
            app,
            out,
            "Tool result (exit=-1):",
            -1,
            "Another task is still running. Please wait.",
        );
        return;
    }
    if let Scan::Search { pattern, .. } = &scan {
        app.emit(
            out,
            AgentEvent::Status(format!("Searching: {}", shorten_text(pattern, 40))),
        );
    }
    emit_local_call(app, out, call);

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    let cancel = app.turn_cancel.clone();
    tokio::task::spawn_blocking(move || {
        let result = scan.run(&cancel).map_err(|e| format!("{e:#}"));
        let _ = tx.send(ShellExecResult::Text { result });
    });
}

pub(crate) fn execute_web_search(app: &mut AgentState, out: &mut dyn EventSink, query: &str) {
    if app.shell_task_running {
        let msg = "Another task is still running. Please wait.";
        record_tool_result(app, out, "Tool result (exit=-1):", -1, msg);
        return;
    }

    let call_ev = AgentEvent::ToolCall {
        name: "web_search".into(),
        label: format!("WebSearch({query})"),
        command: query.to_string(),
        multiline: false,
    };
    app.task_event(out, call_ev);

    let Some(client) = app.http_client.clone() else {
        let msg = "Web search HTTP client is unavailable.";
        record_tool_result(app, out, "Tool result (exit=-1):", -1, msg);
        return;
    };

    app.emit(
        out,
        AgentEvent::Status(format!("Searching web: {}", shorten_text(query, 40))),
    );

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
    app: &mut AgentState,
    out: &mut dyn EventSink,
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
    let event = AgentEvent::ToolCall {
        name: action.tool_name().into(),
        label,
        command: String::new(),
        multiline: false,
    };
    app.task_event(out, event);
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

fn record_agent_result(app: &mut AgentState, failed: bool, output: String) -> (i32, String) {
    let exit_code = if failed { -1 } else { 0 };
    push_tool_result_to_llm(app, &format!("Tool result (exit={exit_code}):"), &output);
    if !app.external {
        app.record_terminal_result(&ToolResult::new(exit_code, &output));
    }
    app.needs_agent_executor = true;
    (exit_code, output)
}

/// 原生函数列表会向模型公开配置入口。持久化启动命令前沿用项目命令的显式授权规则。
fn request_mcp_setup(app: &mut AgentState, out: &mut dyn EventSink, config: Value) {
    if app.external || app.assist_mode == AssistMode::Plan {
        reply_to_tool(&mut app.messages, "当前模式不允许配置 MCP 服务");
    } else if app.explicit_yes && app.assist_mode == AssistMode::Yolo {
        create_mcp(app, out, &config);
    } else if app.non_interactive {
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
        app.pending_mcp = Some(config);
        app.emit(
            out,
            AgentEvent::NeedsConfirmation {
                command,
                reason: "保存或覆盖 MCP 配置，重启时将运行此命令".into(),
            },
        );

        return;
    }
    app.needs_agent_executor = true;
}

pub(crate) fn resolve_mcp_setup(app: &mut AgentState, out: &mut dyn EventSink, approved: bool) {
    let Some(config) = app.pending_mcp.take() else {
        return;
    };
    if approved && app.assist_mode != AssistMode::Plan {
        create_mcp(app, out, &config);
    } else {
        reply_to_tool(
            &mut app.messages,
            "未获授权，未保存 MCP 配置，请勿重试或绕过拒绝",
        );
    }
    app.needs_agent_executor = true;
}

fn create_mcp(app: &mut AgentState, out: &mut dyn EventSink, config: &Value) {
    let call_ev = AgentEvent::ToolCall {
        name: "create_mcp".into(),
        label: "CreateMCP".to_string(),
        command: String::new(),
        multiline: false,
    };
    app.task_event(out, call_ev);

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

    record_tool_result(app, out, "Tool result:", exit_code, result_msg);
}

pub(crate) fn finish(app: &mut AgentState, out: &mut dyn EventSink, summary: String) {
    app.todo_items.clear();
    app.verification = Verification::default();
    let queued = !app.message_queue.is_empty();
    let visible = if let Some(run) = &app.client_run {
        summary
            .strip_prefix(run.sent.as_str())
            .unwrap_or(&summary)
            .to_owned()
    } else {
        app.record_terminal(HistoryEvent::assistant(&summary));
        app.finish_terminal_turn(out, TurnStatus::Completed);
        summary
    };
    if queued {
        app.file_edits = Default::default();
        app.verification_failed = false;
        app.verification = Verification::new(&app.workspace);
        app.task_event(out, AgentEvent::Final { summary: visible });
        return;
    }
    app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
    app.running = false;
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.current_phase_summary = None;
    if !app.external {
        app.final_summary = Some(visible.clone());
        report_context_budget(app, out);
    }
    app.emit(out, AgentEvent::Final { summary: visible });
}

pub(crate) fn refresh_llm_status(app: &mut AgentState, out: &mut dyn EventSink) {
    if !app.llm_calling {
        return;
    }
    report_context_budget(app, out);
    app.emit(
        out,
        AgentEvent::ModelProgress(app.engine.retry.as_ref().map(|r| r.status())),
    );
}

fn run_blocking_compat<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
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

pub(crate) fn sync_context_budget(app: &AgentState, out: &mut dyn EventSink) {
    emit_budget(app, out, current_context_budget(app));
}

fn emit_budget(app: &AgentState, out: &mut dyn EventSink, budget: ContextBudget) {
    app.emit(
        out,
        AgentEvent::Usage {
            used: budget.used_prompt_tokens,
            size: app.backend.context_window_tokens(),
            left: budget.hard_left_tokens,
            compact: budget.should_compact,
        },
    );
}

pub(super) fn report_context_budget(app: &mut AgentState, out: &mut dyn EventSink) {
    let budget = current_context_budget(app);
    let usage = (
        budget.used_prompt_tokens,
        app.backend.context_window_tokens(),
    );
    if let Some(run) = &mut app.client_run
        && run.usage.replace(usage) == Some(usage)
    {
        return;
    }
    emit_budget(app, out, budget);
}

fn current_context_budget(app: &AgentState) -> ContextBudget {
    app.engine
        .meter
        .budget(&app.messages, app.backend.context_window_tokens())
}

/// 终端负责同步设置和展示进度，压缩计划、摘要和提交与子代理共用。
async fn do_compact(app: &mut AgentState, out: &mut dyn EventSink) -> Option<(String, usize)> {
    let mut plan = current_context_budget(app).plan(&app.messages, 1)?;
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(run) = &mut app.client_run {
        run.compaction = Some(id.clone());
    }
    app.record_activity(
        out,
        HistoryEvent::Compaction {
            id: id.clone(),
            state: ActivityState::Running,
            dropped: 0,
        },
    );
    app.emit(out, AgentEvent::Status("🧠 compacting context...".into()));

    let (summary, messages_dropped) = loop {
        let summary = plan
            .summarize(&app.messages, app.http_client.as_ref(), &app.backend)
            .await;
        app.sync_session_settings(out);
        let budget = current_context_budget(app);
        if let Some(dropped) = plan.commit(&mut app.messages, &summary, budget) {
            break (summary, dropped);
        }
    };
    report_context_budget(app, out);

    if let Some(run) = &mut app.client_run {
        run.compaction = None;
    }
    // 压缩摘要是下一次模型调用的内部上下文，界面只需知道压缩结果。
    app.record_activity(
        out,
        HistoryEvent::Compaction {
            id,
            state: ActivityState::Completed,
            dropped: messages_dropped,
        },
    );
    let ev = AgentEvent::ConversationCompacted {
        summary: summary.clone(),
        messages_dropped,
    };
    app.task_event(out, ev);

    app.emit(out, AgentEvent::Status("🧠 context compacted".into()));

    Some((summary, messages_dropped))
}

pub(crate) async fn maybe_flush_and_compact_before_call(
    app: &mut AgentState,
    out: &mut dyn EventSink,
) {
    let budget = current_context_budget(app);
    if !budget.should_compact {
        return;
    }
    do_compact(app, out).await;
}

/// 用户手动触发 compact（/compact 命令）
pub(crate) async fn perform_manual_compact(
    app: &mut AgentState,
    out: &mut dyn EventSink,
) -> (String, usize) {
    if let Err(error) = app.backend.check_image_context(&app.messages) {
        app.emit(out, AgentEvent::Notice(error.to_string()));
        return (String::new(), 0);
    }
    let standalone = !app.session.is_active();
    if standalone && app.messages.len() <= 1 + MIN_RECENT_MESSAGES_AFTER_COMPACTION {
        app.emit(out, AgentEvent::Notice("当前消息较少，无需压缩。".into()));
        return (String::new(), 0);
    }
    if standalone {
        let started = if app.http_client.is_some() {
            app.session.begin(vec![])
        } else {
            app.session.begin_edit(vec![])
        };
        if let Err(error) = started {
            app.report_session_error(out, &error);
            return (String::new(), 0);
        }
    }
    let result = do_compact(app, out).await;
    if standalone {
        app.finish_terminal_turn(out, TurnStatus::Completed);
    }
    match result {
        Some((summary, dropped)) => (summary, dropped),
        None => {
            let total = app.messages.len();
            app.emit(
                out,
                AgentEvent::Notice(format!("只有 {total} 条消息，无需压缩。")),
            );
            (String::new(), 0)
        }
    }
}

// ── LLM 重试策略 ──────────────────────────────────────────────────────────────

pub(crate) enum LlmWorkerEvent {
    Delta(String),
    ThinkingDelta(String),
    ThoughtSummary(String),
    Done(anyhow::Result<(Message, Usage)>),
}

pub(crate) async fn maybe_spawn_llm_worker(
    app: &mut crate::AgentState,
    out: &mut dyn EventSink,
    tx: &tokio::sync::mpsc::Sender<LlmWorkerEvent>,
    http_client: &reqwest::Client,
) -> Option<tokio::task::JoinHandle<()>> {
    if !app.running
        || !app.pending_edits.as_slice().is_empty()
        || app.pending_confirm.is_some()
        || app.pending_mcp.is_some()
        || !app.needs_agent_executor
        || app.llm_calling
        || app.shell_task_running
        || app.subagents.blocking()
    {
        return None;
    }

    app.sync_session_settings(out);
    maybe_flush_and_compact_before_call(app, out).await;
    app.needs_agent_executor = false;
    app.llm_calling = true;
    app.llm_call_started_at = Some(std::time::Instant::now());
    app.emit(out, AgentEvent::ModelStarted);
    refresh_llm_status(app, out);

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
            step_instruction: None,
        };
        let mut pending_summary = String::new();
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
                |delta| match delta {
                    ThinkingDelta::Private(chunk) if preview => {
                        let _ = tx_delta.try_send(LlmWorkerEvent::ThinkingDelta(chunk.to_string()));
                    }
                    ThinkingDelta::Summary(chunk) if !preview && show_thinking => {
                        // 摘要不保存在最终回复中，队列满时合并待发片段。
                        pending_summary.push_str(chunk);
                        if let Ok(slot) = tx_delta.try_reserve() {
                            slot.send(LlmWorkerEvent::ThoughtSummary(std::mem::take(
                                &mut pending_summary,
                            )));
                        }
                    }
                    _ => {}
                },
            )
            .await;
        if !pending_summary.is_empty() {
            let _ = tx_done
                .send(LlmWorkerEvent::ThoughtSummary(pending_summary))
                .await;
        }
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

pub(crate) fn poll_subagents(app: &mut AgentState, out: &mut dyn EventSink) {
    let reply = app.subagents.poll();
    for event in app.subagents.manager.transitions() {
        app.record_activity(out, event);
    }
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
        config.additional_directories = app.additional_directories.clone();
        config.system_prompt_append = app.system_prompt_append.clone();
        config.preloaded_skill_contexts = app.active_skill_contents.clone();
        manager.start_ready(&config, &app.turn_cancel);
    }
    if app.subagents.watching && !manager.busy() {
        app.verification.after_external(&app.workspace);
        app.subagents.watching = false;
    }
    let notices = manager.notices();
    if let Some(views) = manager.snapshot() {
        app.emit(out, AgentEvent::Agents(views));
    }

    if app.turn_cancel.is_cancelled() {
        if !app.subagents.busy() && !app.shell_task_running && app.session.is_active() {
            app.finish_terminal_turn(out, TurnStatus::Cancelled);
        }
        return;
    }
    for text in notices {
        app.emit(out, AgentEvent::WorkerProgress(text));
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
            app.emit(
                out,
                AgentEvent::ToolResult(ToolResult::new(exit_code, output)),
            );
        }
        report_context_budget(app, out);
    }
}

pub(crate) fn can_compact(app: &AgentState) -> bool {
    app.pending_edits.as_slice().is_empty()
        && app.pending_confirm.is_none()
        && app.pending_mcp.is_none()
        && !app.llm_calling
        && !app.shell_task_running
        && !app.subagents.busy()
}

fn poll_shell_preview(app: &mut AgentState, out: &mut dyn EventSink) {
    let Some(rx) = &mut app.shell_preview_rx else {
        return;
    };
    if app.turn_cancel.is_cancelled() || !rx.has_changed().unwrap_or(false) {
        return;
    }
    let snapshot = rx.borrow_and_update().clone();
    if let Some(id) = app.session.active_shell() {
        app.emit(out, AgentEvent::ShellOutput { id, text: snapshot });
    }
}

fn record_interrupted_command(app: &AgentState, result: ShellExecResult) {
    // 外部宿主还需按调用 ID 发送中断通知，由它记录同一份回执。
    if !app.external
        && let ShellExecResult::Command {
            result: Ok(command),
        } = result
    {
        app.record_terminal_result(&ToolResult::interrupted(
            "任务已取消",
            Some(command.duration_ms),
        ));
    }
}

pub(crate) fn poll_shell_exec_result(app: &mut AgentState, out: &mut dyn EventSink) {
    let Some(rx) = app.shell_exec_rx.as_mut() else {
        return;
    };

    let result = match rx.try_recv() {
        Ok(result) => result,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => ShellExecResult::Command {
            result: Err("tool worker disconnected unexpectedly".to_string()),
        },
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
            return poll_shell_preview(app, out);
        }
    };
    app.shell_preview_rx = None;
    app.shell_exec_rx = None;
    app.shell_task_running = false;
    app.web_search_pending = false;
    if !app.running && !app.external {
        record_interrupted_command(app, result);
        app.finish_terminal_turn(out, TurnStatus::Cancelled);
        return;
    }
    handle_shell_exec_result(app, out, result);
}

fn cancel_web_search(app: &mut AgentState) {
    if std::mem::take(&mut app.web_search_pending) {
        app.shell_exec_rx = None;
        app.shell_task_running = false;
    }
}

pub(crate) fn interrupt_active_llm_loop(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    app.turn_cancel.cancel();
    app.pending_edits = Default::default();
    cancel_web_search(app);
    if app.shell_task_running {
        app.verification.interrupt();
    }
    app.subagents.cancel();
    app.interrupt_llm_loop_requested = false;
    if !app.shell_task_running && !app.subagents.busy() {
        app.finish_terminal_turn(out, TurnStatus::Cancelled);
    }
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.running = false;
    app.needs_agent_executor = false;
    app.llm_calling = false;
    app.llm_call_started_at = None;
    app.emit(out, AgentEvent::Status(String::new()));
    if let Some(handle) = llm_task_handle.take() {
        handle.abort();
    }
}

pub(crate) async fn shutdown_background_work(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    interrupt_active_llm_loop(app, out, llm_task_handle);
    // 命令真正退出前仍持有会话锁，不能让下一轮与上轮的文件操作交叠。
    app.shell_preview_rx = None;
    if let Some(mut rx) = app.shell_exec_rx.take()
        && let Some(result) = rx.recv().await
    {
        record_interrupted_command(app, result);
    }
    app.shell_task_running = false;
    app.subagents.manager.drain().await;
    poll_subagents(app, out);
    app.finish_terminal_turn(out, TurnStatus::Cancelled);
}

#[cfg(test)]
mod tests {
    use super::{can_compact, truncate_utf8_prefix};
    use crate::agent::provider::{Message, ToolCall};
    use crate::agent::state::{AgentState, test_state};
    use crate::tools::safety::RiskLevel;
    use crate::types::{AgentAction, AgentEvent, AssistMode};

    #[test]
    fn agent_mode_waits_for_confirmation_before_starting_shell() {
        let mut app = test_state();
        app.assist_mode = AssistMode::Off;
        let mut events = std::collections::VecDeque::new();
        let cmd = "git add --dry-run README.md";
        super::request_shell(&mut app, &mut events, cmd, RiskLevel::Confirm);
        assert!(!app.shell_task_running);
        assert_eq!(app.pending_confirm.as_deref(), Some(cmd));
        assert!(matches!(
            events.front(),
            Some(AgentEvent::NeedsConfirmation { command, .. }) if command == cmd
        ));
    }

    #[tokio::test]
    async fn batch_spawn_returns_every_id_even_when_some_workers_must_queue() {
        let mut app = test_state();
        app.subagents.manager = crate::agent::sub_agent::Manager::with_parallel_limit(None);
        let mut events = std::collections::VecDeque::new();
        app.http_client = Some(reqwest::Client::new());
        let mut response = Message::assistant("");
        response
            .tool_calls
            .push(ToolCall::new("p", "plan", r#"{"content":"检查十个模块"}"#));
        for n in 1..=10 {
            response.tool_calls.push(ToolCall::new(
                format!("spawn-{n}"),
                "spawn_agent",
                serde_json::json!({"description":format!("模块 {n}"),"prompt":"检查调用路径"})
                    .to_string(),
            ));
        }
        let start = app.messages.len();
        super::process_llm_result(&mut app, &mut events, Ok((response, Default::default())));
        let replies = &app.messages[start + 1..];
        assert_eq!(replies.len(), 11);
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
        assert_eq!(workers.len(), 10);
        assert!(workers[..8].iter().all(|a| a["status"] == "运行中"));
        assert!(workers[8..].iter().all(|a| a["status"] == "排队中"));
        // 单线程测试中先取消再让出执行权，子代理无需发起实际模型请求。
        app.subagents.cancel();
        app.subagents.manager.drain().await;
        assert!(!app.subagents.busy());
    }

    #[test]
    fn pending_manual_compact_waits_until_agent_is_idle() {
        let mut app = test_state();
        assert!(can_compact(&app));

        app.llm_calling = true;
        assert!(!can_compact(&app));
        app.llm_calling = false;

        app.shell_task_running = true;
        assert!(!can_compact(&app));
        app.shell_task_running = false;

        app.subagents
            .manage(AgentAction::Spawn {
                description: "检查".into(),
                prompt: "示例".into(),
                identity: Default::default(),
            })
            .unwrap();
        assert!(!app.subagents.blocking());
        assert!(!can_compact(&app));
        app.subagents
            .manage(AgentAction::Wait { agent_id: None })
            .unwrap();
        assert!(app.subagents.blocking());
        assert!(!can_compact(&app));
        app.subagents.cancel();
        assert!(can_compact(&app));

        app.pending_confirm = Some("rm -rf target".to_string());
        assert!(!can_compact(&app));
    }

    #[test]
    fn terminal_edits_stop_on_failure_or_interruption_between_writes() {
        use std::fs;

        let root = std::env::temp_dir().join(format!("goldbot-batch-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for interrupt in [false, true] {
            let mut app = test_state();
            app.workspace = root.clone();
            app.running = true;
            let mut events = std::collections::VecDeque::new();
            let mut reply = Message::assistant("");
            reply.tool_calls = vec![
                ToolCall::new("first", "write", r#"{"path":"a","content":"first"}"#),
                ToolCall::new(
                    "bad",
                    "update",
                    r#"{"path":"a","line_start":2,"line_end":2,"new_string":"invalid"}"#,
                ),
                ToolCall::new("last", "write", r#"{"path":"a","content":"last"}"#),
            ];
            super::process_llm_result(&mut app, &mut events, Ok((reply, Default::default())));
            assert_eq!(app.pending_edits.len(), 2);
            assert_eq!(
                app.messages.last().unwrap().tool_call_id.as_deref(),
                Some("first")
            );
            assert!(!super::can_compact(&app));
            if interrupt {
                super::interrupt_active_llm_loop(&mut app, &mut events, &mut None);
                assert!(!app.needs_agent_executor);
            } else {
                super::poll_terminal_edit(&mut app, &mut events);
                let last = app.messages.last().unwrap();
                assert_eq!(last.tool_call_id.as_deref(), Some("last"));
                assert!(last.content.contains("已跳过") && app.needs_agent_executor);
            }
            assert_eq!(app.pending_edits.len(), 0);
            assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "first");
            assert_eq!(app.file_edits.undo().unwrap(), 1);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn truncated_edits_do_not_reach_disk_and_retries_stop() {
        use std::fs;

        let mut app = test_state();
        let mut events = std::collections::VecDeque::new();
        let root = std::env::temp_dir().join(format!("goldbot-truncated-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        app.workspace = root.clone();
        app.running = true;
        app.non_interactive = true;
        let path = root.join("sample.txt");
        let original = "alpha\r\nbravo\r\ncharlie\r\n";
        fs::write(&path, original).unwrap();
        let send = |app: &mut AgentState,
                    events: &mut dyn crate::agent::events::EventSink,
                    (name, args): (&str, &str)| {
            app.needs_agent_executor = false;
            let mut response = Message::assistant("");
            response.tool_calls.push(ToolCall::new("edit", name, args));
            super::process_llm_result(app, events, Ok((response, Default::default())));
        };
        let read = ("read", r#"{"path":"sample.txt"}"#);
        let write = ("write", r#"{"path":"sample.txt","content":"partial"#);
        let update = (
            "update",
            r#"{"path":"sample.txt","line_start":2,"line_end":2,"new_string":"partial"#,
        );
        for invalid in [write, update] {
            send(&mut app, &mut events, read);
            assert!(app.engine.retry.is_none());
            send(&mut app, &mut events, invalid);
            assert_eq!(app.engine.retry.as_ref().unwrap().attempt, 1);
            assert!(app.needs_agent_executor && app.running);
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            assert!(app.file_edits.undo_preview().unwrap().is_empty());
        }
        for _ in 0..super::engine::MAX_INVALID_RESPONSE_RETRIES {
            send(&mut app, &mut events, write);
        }
        assert!(!app.needs_agent_executor && !app.running);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, crate::types::AgentEvent::Failed(_)))
        );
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
}
