//! 工具执行与后台轮询：Shell、MCP、本地文件/技能、只读搜索、联网搜索及子代理状态收集。

use std::sync::Arc;

use serde_json::Value;

use super::{
    compaction::report_context_budget,
    dispatch::{self, Local, Observation, Read, ReadOutput},
    engine,
    events::EventSink,
    executor::on_verification_result,
    permits::CommandPermit,
    react::reply_to_tool,
    state::AgentState,
    sub_agent::WorkerConfig,
};
#[cfg(test)]
use super::{executor::skip_verification, provider::Message};
#[cfg(test)]
use crate::agent::{dispatch::Tool, sub_agent::WorkerPermit};
#[cfg(test)]
use crate::types::CommandReply;
use crate::{
    session::{HistoryEvent, TurnStatus},
    tools::safety::RiskLevel,
    types::{AgentAction, AgentEvent, AssistMode, CommandTiming, LlmAction, ToolResult},
};

#[derive(Debug)]
pub(crate) enum ShellExecResult {
    Command {
        result: Result<crate::tools::shell::CommandResult, String>,
    },
    Text {
        result: Result<String, String>,
    },
    Read(anyhow::Result<ReadOutput>),
    Mcp(anyhow::Result<crate::tools::mcp::McpCallResult>),
}

fn shorten_text(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.into();
    }
    let mut result: String = text.chars().take(limit.saturating_sub(1)).collect();
    result.push('…');
    result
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

pub(super) fn emit_phase_summary_event(app: &mut AgentState, out: &mut dyn EventSink, text: &str) {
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

pub(super) fn push_tool_result_to_llm(app: &mut AgentState, header: &str, body: &str) {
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

pub(super) fn record_tool_result(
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

pub(super) fn request_shell(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    command: &str,
    risk: RiskLevel,
) {
    match risk {
        RiskLevel::Safe => {
            execute_command(app, out, command, None);
        }
        RiskLevel::Confirm => {
            if app.current_mode() == AssistMode::Yolo {
                let ev = AgentEvent::Thinking {
                    text: format!("Yolo approved: {command}"),
                };
                app.task_event(out, ev);
                execute_command(app, out, command, None);
            } else if app.profile.is_headless() {
                let reason = "命令需要确认，未执行。请在交互模式中审核后重试。";
                app.record_history(out, HistoryEvent::named_tool("shell", command.to_owned()));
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

            let (_, msg) = crate::tools::safety::assess_command_in(&app.workspace, command);
            record_tool_result(app, out, "Tool result:", -1, msg);
            app.needs_agent_executor = true;
        }
    }
}

/// 轮询宿主只提交选择，执行器复核最新权限并配对模型回执。
#[cfg(test)]
pub(crate) fn resolve_command(app: &mut AgentState, out: &mut dyn EventSink, reply: CommandReply) {
    let Some(cmd) = app.pending_confirm.take() else {
        return;
    };
    if app.turn_cancel.is_cancelled() {
        return;
    }
    if let Some(request) = app.subagents.pending_command.take() {
        let result = match reply {
            CommandReply::Run => Ok(WorkerPermit::Run {
                permit: None,
                terminal: None,
                auto: false,
            }),
            CommandReply::Skip => Err(anyhow::anyhow!("用户拒绝执行命令")),
            CommandReply::Revise(note) => Ok(WorkerPermit::Revise(note)),
        };
        let _ = request.reply.send((request.files, result));
        return;
    }
    let reason = match reply {
        CommandReply::Run => {
            let action = LlmAction::Shell {
                command: cmd.clone(),
            };
            match app.prepare_tool(&action) {
                Ok(Tool::Shell { command, risk }) if risk != RiskLevel::Block => {
                    return execute_command(app, out, command, None);
                }
                Ok(_) => "命令被安全策略拦截".to_owned(),
                Err(error) => error.to_string(),
            }
        }
        CommandReply::Skip if app.verification.is_running() => "用户跳过了验证命令".to_owned(),
        CommandReply::Skip => format!("User chose to skip this command: {cmd}"),
        CommandReply::Revise(note) => {
            app.record_history(out, HistoryEvent::user(&note));
            app.verification.decline_with_note();
            app.batch = Default::default();
            super::react::close_pending_calls(&mut app.messages, "用户拒绝执行命令");
            app.messages.push(Message::user(format!(
                "User rejected the pending risky command and added instruction:\n{note}\nPending command was:\n{cmd}"
            )));
            report_context_budget(app, out);
            app.task_event(
                out,
                AgentEvent::Thinking {
                    text: format!("User note: {note}"),
                },
            );
            app.needs_agent_executor = true;
            return;
        }
    };
    if app.verification.is_running() {
        return skip_verification(app, out, &reason);
    }
    app.record_history(out, HistoryEvent::named_tool("shell", cmd));
    record_tool_result(app, out, "Tool result:", -1, reason);
    app.needs_agent_executor = true;
}

pub(super) fn execute_command(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    cmd: &str,
    permit: Option<CommandPermit>,
) {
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
    let preview = (!app.profile.is_headless()).then(|| {
        let (sender, receiver) = tokio::sync::watch::channel(String::new());
        app.shell_preview_rx = Some(receiver);
        sender
    });
    let cmd_owned = cmd.to_string();
    let root = app.workspace.clone();
    let terminal = app.client_run.as_mut().and_then(|r| r.terminal.take());
    let access = dispatch::ShellAccess {
        policy: app.profile.policy(),
        permit,
    };
    tokio::task::spawn_blocking(move || {
        let result = dispatch::shell(
            &root,
            &cmd_owned,
            verifying,
            &cancel,
            preview.as_ref(),
            terminal,
            access,
        )
        .map_err(|e| format!("{e:#}"));
        let _ = tx.send(ShellExecResult::Command { result });
    });
}

pub(super) fn execute_mcp_tool(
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
    app.emit(out, AgentEvent::Status(format!("Running MCP: {tool}")));

    app.verification.before_external(&app.workspace);
    let registry = app.mcp_registry.clone();
    let tool = tool.to_owned();
    let arguments = arguments.clone();
    let cancel = app.turn_cancel.clone();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    app.needs_agent_executor = false;

    tokio::task::spawn_blocking(move || {
        let result = registry.execute_tool_with_cancel(&tool, &arguments, Some(&cancel));
        let _ = tx.send(ShellExecResult::Mcp(result));
    });
}

pub(super) fn finish_mcp_tool(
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
            let err = if !app.profile.policy().uses_local_mcp() {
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
            on_verification_result(app, out, result);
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
        ShellExecResult::Read(result) => {
            let (code, body) = dispatch::read_reply(&mut app.file_edits, result);
            record_tool_result(app, out, &format!("Tool result (exit={code}):"), code, body);
        }
        ShellExecResult::Mcp(result) => {
            finish_mcp_tool(app, out, result);
        }
    }

    app.emit(out, AgentEvent::Status(String::new()));
    report_context_budget(app, out);
    app.needs_agent_executor = true;
}

pub(super) fn local_call(action: &LlmAction) -> AgentEvent {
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

pub(super) fn run_local(app: &mut AgentState, tool: Local<'_>) -> (i32, String) {
    let command = match &tool {
        Local::Edit { display, .. } => display.clone(),
        _ => String::new(),
    };
    let result = tool.run(&mut app.file_edits, &app.skills);
    finish_local(app, &command, result)
}

pub(super) fn finish_local(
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
    app.record_edit(&observed);
    let display = match &observed {
        Observation::Text(_) => None,
        Observation::Edited {
            target: _,
            summary,
            diff,
        } => {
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

pub(super) fn execute_read(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    read: Read,
    call: AgentEvent,
    scope: dispatch::DispatchScope,
) {
    app.task_event(out, call);
    let context = dispatch::ReadContext {
        excluded: Some(dispatch::storage_root(app.session.manager.data_dir())),
        workspace: app.workspace.clone(),
        directories: app.additional_directories.clone(),
        scope,
        settings: app.session.subscribe(),
        reader: app.file_edits.reader(),
        cancel: app.turn_cancel.clone(),
        on_scan: None,
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    app.shell_exec_rx = Some(rx);
    app.shell_task_running = true;
    tokio::spawn(async move {
        let result = read.run(context).await;
        let _ = tx.send(ShellExecResult::Read(result));
    });
}

pub(super) fn execute_web_search(app: &mut AgentState, out: &mut dyn EventSink, query: &str) {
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
    let meter = app.session.meter();
    tokio::spawn(async move {
        tokio::select! {
            result = dispatch::web(&client, &query, &meter) => {
                let result = result.map_err(|e| format!("{e:#}"));
                let _ = tx.send(ShellExecResult::Text { result });
            }
            _ = tx.closed() => {}
        }
    });
}

/// 已立即回执时返回 true，需要等待的调用由管理器在后续轮询中完成。
pub(super) fn delegate(app: &mut AgentState, out: &mut dyn EventSink, action: LlmAction) -> bool {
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
            AgentAction::Wait {
                agent_id: Some(id), ..
            } => format!("等待子代理 · #{id}"),
            AgentAction::Wait { agent_id: None, .. } => "等待任一子代理".into(),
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
        LlmAction::Agent(action) => app.subagents.manage(action, &mut app.batch),
        _ => unreachable!(),
    };
    let (failed, output) = match result {
        Ok(Some(output)) => (false, output),
        Ok(None) => {
            app.needs_agent_executor = false;
            return false;
        }
        Err(error) => (true, error.to_string()),
    };
    record_agent_result(app, out, failed, output);
    true
}

fn record_agent_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    failed: bool,
    output: String,
) {
    let exit_code = if failed { -1 } else { 0 };
    push_tool_result_to_llm(app, &format!("Tool result (exit={exit_code}):"), &output);
    emit_tool_result_event(app, out, exit_code, output);
    app.needs_agent_executor = true;
}

/// 原生函数列表会向模型公开配置入口。持久化启动命令前沿用项目命令的显式授权规则。
pub(super) fn request_mcp_setup(app: &mut AgentState, out: &mut dyn EventSink, config: Value) {
    let mode = app.current_mode();
    if !app.profile.policy().allows_mcp_setup() || mode == AssistMode::Plan {
        reply_to_tool(&mut app.messages, "当前模式不允许配置 MCP 服务");
    } else if app.explicit_yes && mode == AssistMode::Yolo {
        create_mcp(app, out, &config);
    } else if app.profile.is_headless() {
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

pub(super) fn create_mcp(app: &mut AgentState, out: &mut dyn EventSink, config: &Value) {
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

pub(crate) fn poll_subagents(app: &mut AgentState, out: &mut dyn EventSink) {
    let reply = app.subagents.poll(&mut app.batch);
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
            app.profile,
        );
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
            app.finish_polled_turn(out, TurnStatus::Cancelled, None);
        }
        return;
    }
    for text in notices {
        app.emit(out, AgentEvent::WorkerProgress(text));
    }
    // 子任务可能在等待用户确认期间超时。先关闭旧菜单，再在下一次轮询展示其他请求。
    if app
        .subagents
        .pending_command
        .as_ref()
        .is_some_and(|request| request.expired())
    {
        app.subagents.pending_command = None;
        app.pending_confirm = None;
        app.emit(
            out,
            AgentEvent::Notice("子任务已结束，命令确认已失效。".into()),
        );
    } else if !app.profile.is_hosted()
        && app.subagents.blocking()
        && app.pending_confirm.is_none()
        && let Some((_, request)) = app.subagents.manager.next_review()
        && let LlmAction::Shell { command } = &request.action
    {
        let command = command.clone();
        app.pending_confirm = Some(command.clone());
        app.subagents.pending_command = Some(request);
        app.emit(
            out,
            AgentEvent::NeedsConfirmation {
                command,
                reason: "子任务命令".into(),
            },
        );
    }
    if let Some(reply) = reply {
        record_agent_result(app, out, reply.failed, reply.output);
        report_context_budget(app, out);
    }
}

fn poll_shell_preview(app: &mut AgentState, out: &mut dyn EventSink) {
    if app.turn_cancel.is_cancelled() {
        app.buffered_preview = None;
        return;
    }
    let snapshot = if let Some(snapshot) = app.buffered_preview.take() {
        snapshot
    } else {
        let Some(rx) = &mut app.shell_preview_rx else {
            return;
        };
        if !rx.has_changed().unwrap_or(false) {
            return;
        }
        rx.borrow_and_update().clone()
    };
    if let Some(id) = app.session.active_shell() {
        app.emit(out, AgentEvent::ShellOutput { id, text: snapshot });
    }
}

pub(super) fn record_interrupted_command(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: ShellExecResult,
) {
    // 外部宿主还需按调用 ID 发送中断通知，由它记录同一份回执。
    if !app.profile.is_hosted()
        && let ShellExecResult::Command {
            result: Ok(command),
        } = result
    {
        emit_result(
            app,
            out,
            ToolResult::interrupted("任务已取消", Some(command.duration_ms)),
        );
    }
}

pub(crate) fn poll_shell_exec_result(app: &mut AgentState, out: &mut dyn EventSink) {
    let result = if let Some(result) = app.buffered_shell.take() {
        result
    } else {
        let Some(rx) = app.shell_exec_rx.as_mut() else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => result,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => ShellExecResult::Command {
                result: Err("tool worker disconnected unexpectedly".to_string()),
            },
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                return poll_shell_preview(app, out);
            }
        }
    };
    app.shell_preview_rx = None;
    app.buffered_preview = None;
    app.shell_exec_rx = None;
    app.shell_task_running = false;
    app.web_search_pending = false;
    if !app.running && !app.profile.is_hosted() {
        record_interrupted_command(app, out, result);
        app.finish_polled_turn(out, TurnStatus::Cancelled, None);
        return;
    }
    handle_shell_exec_result(app, out, result);
}

pub(super) fn cancel_web_search(app: &mut AgentState) {
    if std::mem::take(&mut app.web_search_pending) {
        app.shell_exec_rx = None;
        app.buffered_shell = None;
        app.buffered_preview = None;
        app.shell_task_running = false;
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_utf8_prefix;
    use crate::agent::state::test_state;
    use crate::tools::safety::RiskLevel;
    use crate::types::{AgentEvent, AssistMode};

    #[test]
    fn agent_mode_waits_for_confirmation_before_starting_shell() {
        let (_dir, mut app) = test_state();
        let mut events = std::collections::VecDeque::new();
        app.change_mode(&mut events, AssistMode::Off);
        events.clear();
        let cmd = "git add --dry-run README.md";
        super::request_shell(&mut app, &mut events, cmd, RiskLevel::Confirm);
        assert!(!app.shell_task_running);
        assert_eq!(app.pending_confirm.as_deref(), Some(cmd));
        assert!(matches!(
            events.front(),
            Some(AgentEvent::NeedsConfirmation { command, .. }) if command == cmd
        ));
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
