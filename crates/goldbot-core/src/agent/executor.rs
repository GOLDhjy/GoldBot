use std::sync::Arc;

use serde_json::Value;

use super::{batch::ToolBatch, events::EventSink, state::AgentState};
use crate::agent::approval::Reviewer;
use crate::agent::context::{ContextBudget, MIN_RECENT_MESSAGES_AFTER_COMPACTION};
use crate::agent::dispatch::{self, Local, Observation, Read, ReadOutput, Scope, Tool};
use crate::agent::engine::{self, ModelRequest, Policy, Step};
use crate::agent::provider::{Message, ThinkingDelta, Usage};
use crate::agent::react::reply_to_tool;
use crate::agent::sub_agent::WorkerConfig;
#[cfg(test)]
use crate::agent::sub_agent::WorkerPermit;
use crate::agent::verification;
use crate::session::{ActivityState, HistoryEvent, TurnStatus};
use crate::tools::safety::RiskLevel;
#[cfg(test)]
use crate::types::CommandReply;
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
    Read(anyhow::Result<ReadOutput>),
    Mcp(anyhow::Result<crate::tools::mcp::McpCallResult>),
}

impl AgentState {
    /// 声明工具只影响模型可见性。审批和执行时都重新读取会话模式、检查宿主边界。
    pub(super) fn prepare_tool<'a>(&self, action: &'a LlmAction) -> anyhow::Result<Tool<'a>> {
        dispatch::prepare(
            &self.workspace,
            &self.additional_directories,
            &self.session.settings(),
            self.file_scope(),
            action,
        )
    }

    fn file_scope(&self) -> Scope {
        if self.profile.policy().restrict_files {
            Scope::Workspace
        } else {
            Scope::Main
        }
    }

    pub(super) fn record_edit(&mut self, observed: &Observation) {
        let Observation::Edited { target, .. } = observed else {
            return;
        };
        // 未保存的新文件无法 canonicalize，沿用审批时已经解析的工作区路径。
        if self.file_edits.editor_wrote(target) {
            if let Ok(relative) = target.strip_prefix(&self.workspace) {
                self.verification.record_paths(vec![relative.to_owned()]);
            }
        } else {
            self.verification.record_file(&self.workspace, target);
        }
    }
}

pub(super) fn start_task(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    input: String,
    mut message: Message,
) {
    app.emit(out, AgentEvent::TaskStarted);
    app.task = input;
    app.task_events.clear();
    app.todo_items.clear();
    app.total_usage = Default::default();
    // 按当前任务关键词过滤记忆，拼到 user 消息头部；assistant context 保持干净。
    // 仅按本次打开会话时的偏好注入项目记忆。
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

pub(super) fn stop_progress(app: &mut AgentState, out: &mut dyn EventSink) {
    // emit 会立即重绘底栏，须先停止动画，并将执行中的待办恢复为待处理。
    app.running = false;
    app.needs_agent_executor = false;

    let mut todos_changed = false;
    for item in &mut app.todo_items {
        if item.status == TodoStatus::Running {
            item.status = TodoStatus::Pending;
            todos_changed = true;
        }
    }
    if todos_changed {
        app.emit(out, AgentEvent::Todo(app.todo_items.clone()));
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
    stop_progress(app, out);
    if !app.profile.is_hosted() {
        app.record_history(out, HistoryEvent::assistant(&reason));
        app.finish_polled_turn(out, TurnStatus::Failed, None);
    }
    app.emit(out, AgentEvent::failed(reason));
}

pub fn process_llm_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: anyhow::Result<(Message, Usage)>,
) {
    if let Ok((_, usage)) = &result {
        app.total_usage.prompt_tokens += usage.prompt_tokens;
        app.total_usage.completion_tokens += usage.completion_tokens;
        app.total_usage.total_tokens += usage.total_tokens;
    }
    let recovery = app.client_run.as_mut().and_then(|run| run.retry.take());
    let text_only = recovery.is_some_and(crate::ModelRetry::text_only);
    let policy = if text_only {
        // 沿用引擎的纯文字策略，服务端忽略工具列表、返回新调用 ID 也不能分派。
        Policy::Summary
    } else {
        Policy::Main {
            sent: app.client_run.as_ref().map_or("", |run| &run.sent),
            unclaimed: app.subagents.manager.has_unclaimed(),
            mcp: &app.mcp_registry,
            suggest_followup: app.profile.policy().suggest_followup,
        }
    };
    let (actions, followup, content) = match app.engine.advance(&mut app.messages, result, policy) {
        Ok(Step::Actions {
            actions,
            followup,
            content,
        }) => (actions, followup, content),
        Ok(Step::Retry { .. }) if recovery.is_some() => {
            return stop_invalid_response(
                app,
                out,
                "重试未获得有效答复，未执行本次回复中的操作。".into(),
            );
        }
        Ok(Step::Retry { preface_tail }) => {
            if let Some(run) = &mut app.client_run {
                run.sent.clear();
            }
            if let Some(tail) = preface_tail {
                app.emit(out, AgentEvent::TextDelta(format!("{tail}\n\n")));
            }
            app.needs_agent_executor = true;
            if let Some(retry) = &app.engine.retry {
                app.emit(out, AgentEvent::Status(retry.status()));
            }
            report_context_budget(app, out);

            return;
        }
        Ok(Step::Failed(reason)) => {
            let reason = if text_only {
                "已有工具结果保留在对话中。未获得有效文字答复，未执行新的工具。请先核对进度再继续。"
                    .into()
            } else {
                reason
            };
            return stop_invalid_response(app, out, reason);
        }
        Ok(Step::Defer) => {
            app.subagents.collect_before_finish();
            app.needs_agent_executor = false;
            return;
        }
        Err(e) => {
            if verification::repair_failed(app, out, "模型请求失败。") {
                return;
            }
            stop_progress(app, out);
            let llm_error = e.downcast_ref::<super::provider::LlmError>().cloned();
            if app.profile.is_hosted() {
                app.model_retry = llm_error
                    .as_ref()
                    .and_then(|error| app.retry_candidate(error, text_only));
                app.emit(
                    out,
                    AgentEvent::Failed {
                        message: "模型请求失败，请检查 GoldBot 的模型、密钥及网络配置".into(),
                        llm_error,
                    },
                );
                return;
            }
            if app.profile.is_headless() {
                app.emit(
                    out,
                    AgentEvent::Failed {
                        message: format!("模型请求失败：{e}"),
                        llm_error,
                    },
                );
            }
            let ev = AgentEvent::Thinking {
                text: format!("[LLM error] {e}"),
            };
            app.task_event(out, ev);
            app.finish_polled_turn(out, TurnStatus::Failed, None);
            return;
        }
    };
    let response = app.messages.last().expect("引擎已记录本步回复");
    app.followup_suggestion = if response.tool_calls.is_empty() {
        followup
    } else {
        None
    };
    if let Some(run) = &mut app.client_run {
        // 工具前言和已流出的前缀属于同一段模型正文，不能把后缀当成运行时通知。
        if !response.tool_calls.is_empty() && !content.trim().is_empty() {
            let tail = &content[run.sent.len()..];
            app.emit(out, AgentEvent::TextDelta(format!("{tail}\n\n")));
        }
    } else if !response.tool_calls.is_empty() {
        // 调用工具时附带的文字作为中间进度展示，不进入最终回复。
        emit_phase_summary_event(app, out, &content);
    }
    report_context_budget(app, out);

    app.batch = ToolBatch::new(actions);
    execute_batch(app, out, None);
}

/// 宿主只审批当前操作，下一项等本次回执到达后再检查。
pub(super) async fn resume_batch<R: Reviewer>(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    ui: &mut R,
    mut action: LlmAction,
) -> Result<(), R::Error> {
    if let Some(reason) = app.authorize(ui, &mut action).await? {
        record_tool_result(app, out, "Tool result (exit=-1):", -1, reason);
        if action.is_file_edit() {
            app.batch.fail_edit();
        }
        app.needs_agent_executor = true;
    } else if action.is_file_edit() {
        let observed = match app.prepare_tool(&action) {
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
        if code != 0 {
            app.batch.fail_edit();
        }
        app.needs_agent_executor = true;
    } else if let LlmAction::Mcp { tool, arguments } = action {
        if app.profile.policy().uses_local_mcp() {
            execute_mcp_tool(app, out, &tool, &arguments);
        } else {
            app.verification.before_external(&app.workspace);
            let result = app
                .mcp_registry
                .call_client_tool(&tool, arguments)
                .await
                .map_err(|_| anyhow::anyhow!("MCP 工具执行失败或超时"));
            finish_mcp_tool(app, out, result);
        }
    } else {
        execute_batch(app, out, Some(action));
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
pub(super) fn execute_batch(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    mut approved: Option<LlmAction>,
) {
    let mut delegated = false;
    let hosted = app.profile.is_hosted();
    while !app.turn_cancel.is_cancelled() {
        app.needs_agent_executor = false;
        let reviewed = approved.is_some();
        let Some(action) = approved
            .take()
            .or_else(|| app.batch.next(&mut app.messages))
        else {
            break;
        };
        if hosted
            && !reviewed
            && !matches!(
                action,
                LlmAction::Plan { .. }
                    | LlmAction::Todo { .. }
                    | LlmAction::SetMode { .. }
                    | LlmAction::Final { .. }
                    | LlmAction::Question(_)
            )
        {
            let Some(run) = &mut app.client_run else {
                app.running = false;
                app.emit(out, AgentEvent::failed("当前轮次缺少宿主审批接口"));
                return;
            };
            run.pending = Some(action);
            return;
        }
        match app.prepare_tool(&action) {
            Err(error) => {
                // 外部宿主不向模型开放切换模式。伪造调用只补齐模型回执，不能生成孤立的工具终态。
                if !app.profile.policy().allow_model_mode_change
                    && matches!(action, LlmAction::SetMode { .. })
                {
                    reply_to_tool(&mut app.messages, error.to_string());
                    continue;
                }
                if !hosted {
                    app.record_history(
                        out,
                        HistoryEvent::named_tool(action.tool_name(), "会话权限检查".into()),
                    );
                }
                record_tool_result(app, out, "Tool result (exit=-1):", -1, error.to_string());
                if action.is_file_edit() {
                    app.batch.fail_edit();
                }
                continue;
            }
            Ok(Tool::Shell { command, risk }) => {
                if reviewed && risk != RiskLevel::Block {
                    execute_command(app, out, command);
                } else {
                    request_shell(app, out, command, risk);
                }
                return;
            }
            Ok(Tool::Local(tool)) => {
                app.task_event(out, local_call(&action));
                let (code, output) = run_local(app, tool);
                emit_tool_result_event(app, out, code, output);
                report_context_budget(app, out);
                if action.is_file_edit() {
                    // 每次轮询最多修改一次文件，允许用户在相邻两次写入之间取消。
                    if code != 0 {
                        app.batch.fail_edit();
                    }
                    app.needs_agent_executor = true;
                    return;
                }
                continue;
            }
            Ok(Tool::Read(read)) => {
                execute_read(app, out, read, local_call(&action));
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
                if hosted {
                    app.emit(out, AgentEvent::TextDelta(format!("{content}\n\n")));
                } else {
                    app.emit(out, AgentEvent::PlanText(content.clone()));
                    app.record_history(out, HistoryEvent::assistant(content));
                }
                reply_to_tool(&mut app.messages, "[plan shown]");
            }
            LlmAction::Memory { note } => {
                let (code, result) = app.save_project_memory(&note);
                if !hosted {
                    app.record_history(
                        out,
                        HistoryEvent::named_tool("memory", "保存项目记忆".into()),
                    );
                }
                emit_tool_result_event(app, out, code, result);
            }
            action @ (LlmAction::SubAgent { .. } | LlmAction::Agent(_)) => {
                delegated = true;
                if !delegate(app, out, action) {
                    // 异步宿主须在恢复主循环后先登记子会话，再允许它向宿主请求资源。
                    if !hosted {
                        poll_subagents(app, out);
                    }
                    return;
                }
            }
            LlmAction::Question(question) => {
                if app.subagents.manager.has_unclaimed() {
                    reply_to_tool(
                        &mut app.messages,
                        "[尚有未领取的子代理结果，请先用 wait_agent 领取后再提问]",
                    );
                    continue;
                }
                if hosted {
                    app.emit(out, AgentEvent::Question(question));
                    return;
                }
                let body = app.ask_question(question.clone());
                app.finish_polled_turn(out, TurnStatus::WaitingForAnswer, Some(body));
                if app.pending_question.is_some() {
                    app.emit(out, AgentEvent::Question(question));
                }

                return;
            }
            LlmAction::SetMode { .. } if !app.profile.policy().allow_model_mode_change => {
                reply_to_tool(
                    &mut app.messages,
                    "[仅客户端可以切换模式，请按当前权限继续]",
                );
            }
            LlmAction::SetMode { mode } => {
                apply_assist_mode_change(app, out, mode);
                let label = app.current_mode().display_name();
                reply_to_tool(&mut app.messages, format!("[assist mode set: {label}]"));
            }
            LlmAction::Mcp { tool, arguments } => {
                execute_mcp_tool(app, out, &tool, &arguments);
                return;
            }
            LlmAction::CreateMcp { config } => {
                if reviewed {
                    create_mcp(app, out, &config);
                    app.needs_agent_executor = true;
                } else {
                    request_mcp_setup(app, out, config);
                }
                return;
            }
            LlmAction::Todo { items } => {
                app.update_todos(items);
                if !hosted
                    && app.session.is_active()
                    && let Err(error) = app.session.record_todo(app.todo_items.clone())
                {
                    app.report_session_error(out, &error);
                }
                app.emit(out, AgentEvent::Todo(app.todo_items.clone()));
            }
            LlmAction::Final { summary } => {
                verification::before_finish(app, out, summary);
                return;
            }
            _ => unreachable!("通用工具已在上面分派"),
        }
    }

    // 所有同步回执均已配对后，才能继续请求模型。
    app.needs_agent_executor = !app.turn_cancel.is_cancelled();
    if delegated && !hosted {
        poll_subagents(app, out);
    }
}

fn apply_assist_mode_change(app: &mut AgentState, out: &mut dyn EventSink, mode: AssistMode) {
    if app.current_mode() == mode {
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
            if app.current_mode() == AssistMode::Yolo {
                let ev = AgentEvent::Thinking {
                    text: format!("Yolo approved: {command}"),
                };
                app.task_event(out, ev);
                execute_command(app, out, command);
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
                    return execute_command(app, out, command);
                }
                Ok(_) => "命令被安全策略拦截".to_owned(),
                Err(error) => error.to_string(),
            }
        }
        CommandReply::Skip if app.verification.is_running() => "用户跳过了验证命令".to_owned(),
        CommandReply::Skip => format!("User chose to skip this command: {cmd}"),
        CommandReply::Revise(note) => {
            app.record_history(out, HistoryEvent::user(&note));
            verification::decline_with_note(app);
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
        return verification::skip(app, out, &reason);
    }
    app.record_history(out, HistoryEvent::named_tool("shell", cmd));
    record_tool_result(app, out, "Tool result:", -1, reason);
    app.needs_agent_executor = true;
}

pub(super) fn execute_command(app: &mut AgentState, out: &mut dyn EventSink, cmd: &str) {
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

fn run_local(app: &mut AgentState, tool: Local<'_>) -> (i32, String) {
    let command = match &tool {
        Local::Edit { display, .. } => display.clone(),
        _ => String::new(),
    };
    let result = tool.run(&mut app.file_edits, &app.skills);
    finish_local(app, &command, result)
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

fn execute_read(app: &mut AgentState, out: &mut dyn EventSink, read: Read, call: AgentEvent) {
    app.task_event(out, call);
    let context = dispatch::ReadContext {
        workspace: app.workspace.clone(),
        directories: app.additional_directories.clone(),
        scope: app.file_scope(),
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

/// 已立即回执时返回 true，需要等待的调用由管理器在后续轮询中完成。
fn delegate(app: &mut AgentState, out: &mut dyn EventSink, action: LlmAction) -> bool {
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
fn request_mcp_setup(app: &mut AgentState, out: &mut dyn EventSink, config: Value) {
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
    app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
    app.running = false;
    app.needs_agent_executor = false;
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.current_phase_summary = None;
    if let Some(run) = &app.client_run {
        // 异步驱动只补齐已发送正文的尾部，回收任务并提交后才返回终态。
        let tail = summary.strip_prefix(&run.sent).unwrap_or(&summary);
        app.emit(
            out,
            AgentEvent::Final {
                summary: tail.to_owned(),
            },
        );
    } else {
        app.finish_polled_turn(out, TurnStatus::Completed, Some(summary));
    }
}

pub fn refresh_llm_status(app: &mut AgentState, out: &mut dyn EventSink) {
    if !app.llm_calling {
        return;
    }
    report_context_budget(app, out);
    app.emit(
        out,
        AgentEvent::ModelProgress(app.engine.retry.as_ref().map(|r| r.status())),
    );
}

pub fn run_blocking_compat<T>(f: impl FnOnce() -> T) -> T {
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

pub fn sync_context_budget(app: &AgentState, out: &mut dyn EventSink) {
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

pub(super) fn current_context_budget(app: &AgentState) -> ContextBudget {
    app.engine.meter.budget_for(&app.messages, &app.backend)
}

/// 供核心门面构造实时上下文占用快照，避免向 `agent` 外部暴露内部预算类型。
pub(crate) fn current_context_usage(app: &AgentState) -> (u32, u32, u32, bool) {
    let budget = current_context_budget(app);
    (
        budget.used_prompt_tokens,
        app.backend.context_window_tokens(),
        budget.hard_left_tokens,
        budget.should_compact,
    )
}

pub(super) fn should_auto_compact(app: &AgentState) -> bool {
    current_context_budget(app).should_compact
}

/// 轮内压缩由原轮次提交。空闲时单独持锁，只有摘要保存成功后才报告完成。
async fn do_compact(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> crate::session::Result<Option<(String, usize)>> {
    let Some(mut plan) = current_context_budget(app).plan(&app.messages, 1) else {
        return Ok(None);
    };
    let standalone = if app.session.is_active() {
        None
    } else {
        let guard = app.session.begin_compaction(app.http_client.is_some())?;
        app.turn_cancel = guard.cancel.clone();
        Some(guard)
    };
    let id = uuid::Uuid::new_v4().to_string();
    let activity = |state, dropped| HistoryEvent::Compaction {
        id: id.clone(),
        state,
        dropped,
    };
    if let Some(run) = &mut app.client_run {
        run.compaction = Some(id.clone());
    }
    app.record_activity(out, activity(ActivityState::Running, 0));
    app.emit(out, AgentEvent::Status("🧠 compacting context...".into()));

    if standalone.is_some() {
        // 本地摘要也给宿主一次在提交前取消的机会。
        tokio::task::yield_now().await;
    }
    let (summary, messages_dropped) = loop {
        let summary = tokio::select! {
            biased;
            _ = app.turn_cancel.cancelled() => {
                if let Some(run) = &mut app.client_run {
                    run.compaction = None;
                }
                let cancelled = activity(ActivityState::Cancelled, 0);
                if standalone.is_some() {
                    app.emit(out, AgentEvent::History(cancelled));
                } else {
                    app.record_activity(out, cancelled);
                }
                app.emit(out, AgentEvent::Status(String::new()));
                if require_model_summary {
                    return Err(crate::session::SessionError::Operation(
                        "已取消压缩，原上下文已保留。".into(),
                    ));
                }
                return Ok(None);
            }
            summary = async {
                let client = app.http_client.as_ref();
                if require_model_summary {
                    plan.recovery_summary(&app.messages, client, &app.backend).await
                } else {
                    Some(plan.summarize(&app.messages, client, &app.backend).await)
                }
            } => summary,
        };
        let Some(summary) = summary else {
            // 独立压缩未提交，释放租约时丢弃暂存的活动记录。界面只收到失败终态。
            app.emit(out, AgentEvent::History(activity(ActivityState::Failed, 0)));
            app.emit(out, AgentEvent::Status(String::new()));
            return Err(crate::session::SessionError::Operation(
                "压缩失败，未获得有效的短摘要。原上下文已保留，可切换模型后重试。".into(),
            ));
        };
        app.sync_session_settings(out);
        let budget = current_context_budget(app);
        if let Some(dropped) = plan.commit(&mut app.messages, &summary, budget) {
            break (summary, dropped);
        }
    };
    if let Some(run) = &mut app.client_run {
        run.compaction = None;
    }
    // 压缩摘要是下一次模型调用的内部上下文，界面只需知道压缩结果。
    let completed = activity(ActivityState::Completed, messages_dropped);
    if standalone.is_some() {
        app.session.record(completed.clone())?;
        if let Err(error) = app.commit_context(TurnStatus::Completed) {
            app.emit(out, AgentEvent::History(activity(ActivityState::Failed, 0)));
            app.emit(out, AgentEvent::Status(String::new()));
            return Err(error);
        }
        app.emit(out, AgentEvent::History(completed));
    } else {
        app.record_activity(out, completed);
    }
    report_context_budget(app, out);
    let ev = AgentEvent::ConversationCompacted {
        summary: summary.clone(),
        messages_dropped,
    };
    app.task_event(out, ev);

    app.emit(out, AgentEvent::Status("🧠 context compacted".into()));

    Ok(Some((summary, messages_dropped)))
}

pub(crate) async fn maybe_flush_and_compact_before_call(
    app: &mut AgentState,
    out: &mut dyn EventSink,
) {
    let budget = current_context_budget(app);
    if !budget.should_compact {
        return;
    }
    if let Err(error) = do_compact(app, out, false).await {
        app.report_session_error(out, &error);
    }
}

/// 用户手动触发 compact（/compact 命令）
pub(super) async fn perform_manual_compact(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    require_model_summary: bool,
) -> crate::session::Result<Option<(String, usize)>> {
    app.sync_session_settings(out);
    app.backend.check_image_context(&app.messages)?;
    if app.messages.len() <= 1 + MIN_RECENT_MESSAGES_AFTER_COMPACTION {
        if !require_model_summary {
            app.emit(out, AgentEvent::Notice("当前消息较少，无需压缩。".into()));
        }
        return Ok(None);
    }
    do_compact(app, out, require_model_summary).await
}

// ── LLM 重试策略 ──────────────────────────────────────────────────────────────

pub(crate) enum LlmWorkerEvent {
    Delta(String),
    ThinkingDelta(String),
    ThoughtSummary(String),
    Done(anyhow::Result<(Message, Usage)>),
}

pub(super) async fn spawn_llm_worker(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    tx: &tokio::sync::mpsc::Sender<LlmWorkerEvent>,
    http_client: &reqwest::Client,
) -> Option<tokio::task::JoinHandle<()>> {
    app.sync_session_settings(out);
    let manual_recovery = app.engine.manual_recovery;
    let recovery = app.client_run.as_ref().and_then(|run| run.retry);
    if app.profile.is_hosted() && recovery.is_none() {
        maybe_flush_and_compact_before_call(app, out).await;
    }
    if app.turn_cancel.is_cancelled() {
        app.needs_agent_executor = false;
        return None;
    }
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
    let text_only = recovery.is_some_and(crate::ModelRetry::text_only);
    let suggest_followup = app.profile.policy().suggest_followup && !text_only;
    let preview = !app.profile.is_hosted();
    let mut forward_text = !text_only
        && !app.subagents.manager.has_unclaimed()
        && (preview || app.verification.can_stream_answer());
    if let Some(run) = &mut app.client_run {
        run.sent.clear();
    }
    let backend = app.backend.clone();
    let retry = app.engine.retry.clone();
    let retry_log = engine::RetryLog::new(&app.session);

    tokio::spawn(async move {
        let instruction = text_only.then(|| {
            Message::user(
                "请根据已有进度和工具回执直接用文字答复，说明尚未完成的部分，不要再次调用工具。",
            )
        });
        let request = ModelRequest {
            manual_recovery,
            resuming: recovery.is_some(),
            backend: &backend,
            client: &client,
            messages: &messages,
            tools: if text_only { &[] } else { &tools },
            retry: retry.as_ref(),
            retry_log: &retry_log,
            worker_id: None,
            step_instruction: instruction.as_ref(),
        };
        let mut pending_summary = String::new();
        let mut followup_filter = suggest_followup.then(super::react::FollowUpFilter::new);
        let result = request
            .send(
                show_thinking,
                |piece| {
                    let filtered = match &mut followup_filter {
                        Some(filter) => filter.push(piece),
                        None => piece.to_string(),
                    };
                    if filtered.is_empty() {
                        return;
                    }
                    // 队列满时客户端停止预览，结束后从完整答案补齐剩余正文。
                    if forward_text
                        && tx_delta.try_send(LlmWorkerEvent::Delta(filtered)).is_err()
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
    })
    .into()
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
        if reply.automatic {
            app.messages.push(Message::user(format!(
                "[后台子代理的工具结果，请核对后继续]\n{}",
                reply.output
            )));
            app.needs_agent_executor = true;
        } else {
            record_agent_result(app, out, reply.failed, reply.output);
        }
        report_context_budget(app, out);
    }
}

pub(crate) fn can_update_context(app: &AgentState) -> bool {
    !app.interrupt_llm_loop_requested
        && !app.compacting
        && app
            .client_run
            .as_ref()
            .is_none_or(|run| run.pending.is_none())
        && app.batch.is_empty()
        && app.pending_confirm.is_none()
        && app.pending_mcp.is_none()
        && !app.llm_calling
        && !app.shell_task_running
        && !app.subagents.busy()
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

fn record_interrupted_command(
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

fn cancel_web_search(app: &mut AgentState) {
    if std::mem::take(&mut app.web_search_pending) {
        app.shell_exec_rx = None;
        app.buffered_shell = None;
        app.buffered_preview = None;
        app.shell_task_running = false;
    }
}

pub(crate) fn interrupt_active_llm_loop(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    llm_task_handle: &mut Option<tokio::task::JoinHandle<()>>,
) {
    app.turn_cancel.cancel();
    app.batch = Default::default();
    app.buffered_shell = None;
    app.buffered_preview = None;
    cancel_web_search(app);
    if app.shell_task_running {
        app.verification.interrupt();
    }
    app.subagents.cancel();
    app.interrupt_llm_loop_requested = false;
    if !app.shell_task_running && !app.subagents.busy() {
        app.finish_polled_turn(out, TurnStatus::Cancelled, None);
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
        record_interrupted_command(app, out, result);
    }
    app.shell_task_running = false;
    app.subagents.manager.drain().await;
    poll_subagents(app, out);
    app.finish_polled_turn(out, TurnStatus::Cancelled, None);
}

#[cfg(test)]
mod tests {
    use super::{can_update_context, truncate_utf8_prefix};
    use crate::agent::provider::{Message, ToolCall};
    use crate::agent::state::{AgentState, test_state};
    use crate::tools::safety::RiskLevel;
    use crate::types::{AgentAction, AgentEvent, AssistMode};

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

    #[tokio::test]
    async fn batch_spawn_returns_every_id_even_when_some_workers_must_queue() {
        let (_dir, mut app) = test_state();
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
        let list = app
            .subagents
            .manage(AgentAction::List, &mut app.batch)
            .unwrap()
            .unwrap();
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
        let (_dir, mut app) = test_state();
        assert!(can_update_context(&app));

        app.llm_calling = true;
        assert!(!can_update_context(&app));
        app.llm_calling = false;

        app.shell_task_running = true;
        assert!(!can_update_context(&app));
        app.shell_task_running = false;

        app.subagents
            .manage(
                AgentAction::Spawn {
                    description: "检查".into(),
                    prompt: "示例".into(),
                    identity: Default::default(),
                },
                &mut app.batch,
            )
            .unwrap();
        assert!(!app.subagents.blocking());
        assert!(!can_update_context(&app));
        app.subagents
            .manage(
                AgentAction::Wait {
                    agent_id: None,
                    timeout_ms: None,
                },
                &mut app.batch,
            )
            .unwrap();
        assert!(app.subagents.blocking());
        assert!(!can_update_context(&app));
        app.subagents.cancel();
        assert!(can_update_context(&app));

        app.pending_confirm = Some("rm -rf target".to_string());
        assert!(!can_update_context(&app));
    }

    #[test]
    fn terminal_edits_stop_on_failure_or_interruption_between_writes() {
        use std::fs;

        let root = std::env::temp_dir().join(format!("goldbot-batch-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for interrupt in [false, true] {
            let (_dir, mut app) = test_state();
            app.workspace = root.clone();
            app.running = true;
            let mut events = std::collections::VecDeque::new();
            let mut reply = Message::assistant("");
            reply.tool_calls = vec![
                ToolCall::new("first", "write", r#"{"path":"a","content":"first"}"#),
                ToolCall::new(
                    "bad",
                    "update",
                    r#"{"path":"a","edits":[{"oldText":"missing","newText":"invalid"}]}"#,
                ),
                ToolCall::new("last", "write", r#"{"path":"a","content":"last"}"#),
            ];
            super::process_llm_result(&mut app, &mut events, Ok((reply, Default::default())));
            assert!(!app.batch.is_empty());
            assert_eq!(
                app.messages.last().unwrap().tool_call_id.as_deref(),
                Some("first")
            );
            assert!(!super::can_update_context(&app));
            if interrupt {
                super::interrupt_active_llm_loop(&mut app, &mut events, &mut None);
                assert!(!app.needs_agent_executor);
            } else {
                let mut runtime = crate::agent::runtime::AgentRuntime::new();
                runtime.poll(&mut app, &mut events);
                runtime.poll(&mut app, &mut events);
                let last = app.messages.last().unwrap();
                assert_eq!(last.tool_call_id.as_deref(), Some("last"));
                assert!(last.content.contains("已跳过") && app.needs_agent_executor);
            }
            assert!(app.batch.is_empty());
            assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "first");
            assert_eq!(app.file_edits.undo().unwrap(), 1);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn truncated_edits_do_not_reach_disk_and_retries_stop() {
        use std::fs;

        let (_dir, mut app) = test_state();
        let mut events = std::collections::VecDeque::new();
        let root = std::env::temp_dir().join(format!("goldbot-truncated-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        app.workspace = root.clone();
        app.running = true;
        app.profile = crate::agent::profile::HostProfile::headless("");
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
            r#"{"path":"sample.txt","edits":[{"oldText":"bravo","newText":"partial"#,
        );
        for invalid in [write, update] {
            send(&mut app, &mut events, read);
            while app.shell_task_running {
                tokio::task::yield_now().await;
                super::poll_shell_exec_result(&mut app, &mut events);
            }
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
                .any(|e| matches!(e, crate::types::AgentEvent::Failed { .. }))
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

    fn compactable_session() -> AgentState {
        use crate::{agent::profile::HostProfile, session::SessionManager, types::SessionSettings};

        let root = std::env::temp_dir().join(format!("goldbot-compact-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let session = SessionManager::new(root.clone())
            .create(root, SessionSettings::defaults())
            .unwrap();
        let mut app =
            AgentState::for_session(session, Default::default(), HostProfile::hosted("", ""))
                .unwrap();
        app.session
            .begin_edit(vec![super::HistoryEvent::user("任务")])
            .unwrap();
        app.messages
            .extend((0..32).map(|i| Message::user(format!("消息 {i}"))));
        app.finish_turn(
            &mut std::collections::VecDeque::new(),
            super::TurnStatus::Completed,
        )
        .unwrap();
        app
    }

    #[tokio::test]
    async fn hosted_manual_compaction_commits_only_its_own_turn() {
        let mut app = compactable_session();
        let mut events = std::collections::VecDeque::new();
        assert!(app.request_compaction());
        assert!(!app.request_compaction());
        let (_, dropped) = app.compact(&mut events).await.unwrap().unwrap();
        assert!(!app.pending_manual_compact);
        assert!(dropped > 0);
        app.session.check_idle().unwrap();
        let saved = app
            .session
            .manager
            .inspect(&app.workspace, app.session.id())
            .unwrap();
        assert_eq!(saved.history().unwrap().len(), 1);
        assert_eq!(saved.context().unwrap().messages.len(), 33 - dropped);

        app.turn_cancel = app.session.begin_edit(vec![]).unwrap();
        app.running = true;
        app.client_run = Some(Default::default());
        app.interrupt_llm_loop_requested = true;
        assert!(!can_update_context(&app));
        app.interrupt_llm_loop_requested = false;
        app.client_run.as_mut().unwrap().pending = Some(super::LlmAction::Shell {
            command: "echo test".into(),
        });
        assert!(matches!(
            app.compact(&mut events).await,
            Err(crate::session::SessionError::Busy)
        ));
        app.client_run.as_mut().unwrap().pending = None;
        assert!(app.compact(&mut events).await.unwrap().is_some());
        assert!(app.session.is_active() && !app.turn_cancel.is_cancelled());
        app.finish_turn(&mut events, super::TurnStatus::Completed)
            .unwrap();
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }

    #[tokio::test]
    async fn aborted_manual_compaction_keeps_the_snapshot_and_releases_the_lease() {
        use crate::session::{ActivityState, HistoryEvent, SessionError};

        struct CancelOnStart;
        impl super::EventSink for CancelOnStart {
            fn on_event(&mut self, app: &AgentState, event: AgentEvent) {
                if matches!(
                    event,
                    AgentEvent::History(HistoryEvent::Compaction {
                        state: ActivityState::Running,
                        ..
                    })
                ) {
                    app.turn_cancel.cancel();
                }
            }
        }

        let mut app = compactable_session();
        let mut events = std::collections::VecDeque::new();
        let other = app
            .session
            .manager
            .inspect(&app.workspace, app.session.id())
            .unwrap();
        // 丢弃等待中的请求也必须释放跨进程锁，不能依赖调用方再次驱动。
        {
            let mut operation = Box::pin(app.compact(&mut events));
            tokio::select! {
                biased;
                _ = &mut operation => panic!("摘要提交前应允许取消"),
                _ = std::future::ready(()) => {}
            }
            assert!(matches!(other.check_idle(), Err(SessionError::Busy)));
        }
        other.check_idle().unwrap();
        assert!(app.compact(&mut CancelOnStart).await.unwrap().is_none());
        assert_eq!(app.messages.len(), 33);
        other.check_idle().unwrap();

        // 未配对的工具回执会令快照提交失败，原有上下文应当恢复。
        app.messages.push(Message::tool("unknown", "无效回执"));
        assert!(matches!(
            app.compact(&mut events).await,
            Err(SessionError::Corrupt)
        ));
        assert_eq!(app.messages.len(), 33);
        assert_eq!(app.messages[1].content, "消息 0");
        assert_eq!(app.session.history().unwrap()[0].events.len(), 1);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ConversationCompacted { .. }))
        );
        app.session.check_idle().unwrap();
        other.check_idle().unwrap();
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }

    #[test]
    fn process_llm_result_preserves_structured_llm_error_with_retry_after_and_request_id() {
        use std::time::Duration;

        use crate::agent::provider::LlmError;

        let mut app = compactable_session();
        app.profile = crate::agent::profile::HostProfile::hosted("img", "no-img");
        let mut events = std::collections::VecDeque::new();
        let err = LlmError::RateLimited {
            retry_after: Some(Duration::from_secs(12)),
            request_id: Some("req-exec-1".into()),
            detail: "slow down".into(),
        };
        super::process_llm_result(&mut app, &mut events, Err(anyhow::Error::new(err.clone())));
        let found = events.into_iter().find_map(|ev| match ev {
            AgentEvent::Failed { message, llm_error } => Some((message, llm_error)),
            _ => None,
        });
        let (message, llm_error) = found.expect("hosted 模式下应发出 AgentEvent::Failed");
        assert!(!message.is_empty());
        assert_eq!(llm_error, Some(err));
        std::fs::remove_dir_all(app.session.manager.data_dir()).unwrap();
    }
}
