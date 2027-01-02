//! 主代理 ReAct 回合响应处理、工具批次调度以及验证状态机的薄驱动壳。

use super::{
    approval::{Authorization, Reviewer},
    batch::ToolBatch,
    compaction::report_context_budget,
    dispatch::{self, DispatchScope, Observation, Tool},
    engine::{Policy, Step},
    events::EventSink,
    provider::Message,
    react::reply_to_tool,
    state::AgentState,
    tool_runner::{
        create_mcp, delegate, emit_phase_summary_event, emit_shell_result, emit_tool_result_event,
        execute_command, execute_mcp_tool, execute_read, execute_web_search, finish_local,
        finish_mcp_tool, local_call, poll_subagents, record_tool_result, request_mcp_setup,
        request_shell, run_local,
    },
    verification::{Next, ScheduleDecision, StartOutcome},
};
use crate::{
    session::{HistoryEvent, TurnStatus},
    tools::{safety::RiskLevel, shell::CommandResult},
    types::{AgentEvent, AssistMode, LlmAction, TodoStatus},
};

impl AgentState {
    /// 声明工具只影响模型可见性。审批和执行时都重新读取会话模式、检查宿主边界。
    pub(super) fn prepare_tool<'a>(&self, action: &'a LlmAction) -> anyhow::Result<Tool<'a>> {
        self.prepare_in_scope(action, self.file_scope())
    }

    pub(super) fn prepare_in_scope<'a>(
        &self,
        action: &'a LlmAction,
        scope: DispatchScope,
    ) -> anyhow::Result<Tool<'a>> {
        dispatch::protect_storage(&self.workspace, self.session.manager.data_dir(), action)?;
        if matches!(action, LlmAction::Shell { .. }) {
            self.profile.policy().check_shell(self.current_mode())?;
        }
        dispatch::prepare(
            &self.workspace,
            &self.additional_directories,
            &self.session.settings(),
            scope,
            action,
        )
    }

    pub(super) fn file_scope(&self) -> DispatchScope {
        if self.profile.policy().restrict_files {
            DispatchScope::Workspace
        } else {
            DispatchScope::Main
        }
    }

    pub(super) fn record_edit(&mut self, observed: &Observation) {
        if !self.verification.tracks_changes() {
            return;
        }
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
    // 仅标记查询原文。每次请求在临时副本注入，持久化上下文及压缩输入始终保持干净。
    message.memory_target = true;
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
    if !sent && repair_failed(app, out, &reason) {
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
    result: anyhow::Result<super::engine::ModelReply>,
) {
    if let Ok(reply) = &result {
        app.total_usage.accumulate(&reply.usage);
    }
    let recovery = app.client_run.as_mut().and_then(|run| run.retry.take());
    let text_only = recovery.is_some_and(crate::ModelRetry::text_only);
    let policy = if text_only {
        // 沿用引擎的纯文字策略，服务端忽略工具列表、返回新调用 ID 也不能分派。
        Policy::Summary
    } else {
        Policy::Main {
            sent: app.client_run.as_ref().map_or("", |run| &run.sent),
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
        Ok(Step::Defer) => unreachable!("仅子代理在收到新指令时推迟答复"),
        Err(e) => {
            if repair_failed(app, out, "模型请求失败。") {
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
    let response = app.messages.last_mut().expect("引擎已记录本步回复");
    // 动作已经解析。丢弃模型提出的敏感记忆参数，避免被历史快照和后续请求继续携带。
    for call in &mut response.tool_calls {
        if crate::ToolName::is_memory(&call.function.name)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
            && value.as_object().is_some_and(|args| {
                args.values()
                    .filter_map(|v| v.as_str())
                    .any(crate::MemorySource::sensitive)
            })
        {
            call.function.arguments = "{}".into();
        }
    }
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
    let scope = match app.authorize(ui, &mut action).await? {
        Authorization::Allowed(scope) => scope,
        Authorization::Command(permit) => {
            let LlmAction::Shell { command } = action else {
                unreachable!()
            };
            execute_command(app, out, &command, Some(permit));
            return Ok(());
        }
        Authorization::Denied(reason) => {
            record_tool_result(app, out, "Tool result (exit=-1):", -1, reason);
            if action.is_file_edit() {
                app.batch.fail_edit();
            }
            app.needs_agent_executor = true;
            return Ok(());
        }
    };
    if action.is_file_edit() {
        let observed = match app.prepare_in_scope(&action, scope) {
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
    } else if matches!(scope, DispatchScope::Approved(_)) {
        match app.prepare_in_scope(&action, scope.clone()) {
            Ok(Tool::Read(read)) => execute_read(app, out, read, local_call(&action), scope),
            result => {
                let reason = result
                    .err()
                    .map_or_else(|| "文件授权操作不匹配".into(), |e| e.to_string());
                record_tool_result(app, out, "Tool result (exit=-1):", -1, reason);
                app.needs_agent_executor = true;
            }
        }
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
        match app.authorize(ui, &mut action).await? {
            Authorization::Denied(reason) => {
                emit_tool_result_event(app, out, -1, reason.clone());
                skip_verification(app, out, &reason);
            }
            Authorization::Command(permit) => execute_command(app, out, &command, Some(permit)),
            Authorization::Allowed(_) => execute_command(app, out, &command, None),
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
                    execute_command(app, out, command, None);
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
                execute_read(app, out, read, local_call(&action), app.file_scope());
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
            LlmAction::Memory { operation, epoch } => {
                let (code, result) = match app.memory_operation(epoch, &operation, true) {
                    Ok(output) => (0, output),
                    Err(reason) => (-1, reason.into()),
                };
                if !hosted {
                    app.record_history(
                        out,
                        HistoryEvent::named_tool(operation.name(), "项目记忆".into()),
                    );
                }
                reply_to_tool(&mut app.messages, &result);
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
                if app.subagents.manager.has_unclaimed() {
                    // 阶段答复已在模型上下文中。保留轮次和写锁，休息到有插话或结果。
                    app.followup_suggestion = None;
                    if let Some(run) = &app.client_run {
                        let tail = summary.strip_prefix(&run.sent).unwrap_or(&summary);
                        app.emit(out, AgentEvent::TextDelta(format!("{tail}\n\n")));
                    } else {
                        app.record_history(out, HistoryEvent::assistant(&summary));
                        app.emit(out, AgentEvent::PlanText(summary));
                    }
                    return;
                }
                before_finish(app, out, summary);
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

fn finish(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    reply: String,
    with_report: Option<String>,
) {
    app.last_task_elapsed = app.task_started_at.take().map(|t| t.elapsed());
    app.running = false;
    app.needs_agent_executor = false;
    app.pending_confirm = None;
    app.pending_mcp = None;
    app.current_phase_summary = None;
    if let Some(run) = &app.client_run {
        // 异步驱动只补齐已发送正文的尾部，回收任务并提交后才返回终态。
        let summary = with_report.as_deref().unwrap_or(&reply);
        let tail = summary.strip_prefix(&run.sent).unwrap_or(summary);
        app.emit(
            out,
            AgentEvent::Final {
                summary: tail.to_owned(),
            },
        );
        // 仅保留最终采用的模型原文，验证器组装的命令和日志只进入对话。
        app.final_summary = (!reply.trim().is_empty()).then_some(reply);
    } else {
        app.finish_polled_turn(
            out,
            TurnStatus::Completed,
            Some(with_report.unwrap_or(reply)),
        );
    }
}

// ── 验证状态机驱动壳（消费 Verification 纯状态机输出）──────────────────────────

fn before_finish(app: &mut AgentState, out: &mut dyn EventSink, summary: String) {
    match app.verification.begin(summary, || {
        app.file_edits.has_unverified_editor_writes(&app.workspace)
    }) {
        StartOutcome::PassThrough(summary) => finish(app, out, summary, None),
        StartOutcome::Skip { draft, report } => report_and_finish(app, out, draft, report, false),
        StartOutcome::Started => {
            app.needs_agent_executor = false;
            schedule_verification(app, out);
        }
    }
}

fn schedule_verification(app: &mut AgentState, out: &mut dyn EventSink) {
    let mode = app.current_mode();
    if let Err(reason) = app.profile.policy().check_shell(mode) {
        skip_verification(app, out, &reason.to_string());
        return;
    }
    match app.verification.next_command(
        &app.workspace,
        mode,
        app.explicit_yes,
        app.profile.is_hosted(),
        app.profile.is_headless(),
    ) {
        ScheduleDecision::None => {}
        ScheduleDecision::Skip { draft, report } => {
            report_and_finish(app, out, draft, report, false);
        }
        ScheduleDecision::Confirm { command, label } => {
            app.task_event(
                out,
                AgentEvent::NeedsConfirmation {
                    command: command.clone(),
                    reason: label,
                },
            );
            app.pending_confirm = Some(command);
        }
        ScheduleDecision::Run { command } => {
            execute_command(app, out, &command, None);
        }
    }
}

pub(super) fn skip_verification(app: &mut AgentState, out: &mut dyn EventSink, reason: &str) {
    if let Some((draft, report)) = app.verification.take_skip(reason) {
        report_and_finish(app, out, draft, report, false);
    }
}

fn repair_failed(app: &mut AgentState, out: &mut dyn EventSink, reason: &str) -> bool {
    let Some(report) = app.verification.take_repair_failure(reason) else {
        return false;
    };
    report_and_finish(app, out, String::new(), report, false);
    true
}

pub(super) fn on_verification_result(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    result: Result<CommandResult, String>,
) {
    app.emit(out, AgentEvent::Status(String::new()));
    let Some(run) = app.verification.take_active_run() else {
        return;
    };
    if !app.running || app.turn_cancel.is_cancelled() {
        return;
    }
    let (code, output) = match result {
        Ok(receipt) => {
            emit_shell_result(app, out, &receipt);
            app.verification.record_check_changes(receipt.changed_paths);
            (receipt.exit_code, receipt.output)
        }
        Err(e) => {
            emit_tool_result_event(app, out, -1, &e);
            (-1, e)
        }
    };
    match app.verification.advance(run, code, &output) {
        Next::Check => schedule_verification(app, out),
        Next::Finish {
            draft,
            report,
            passed,
        } => report_and_finish(app, out, draft, report, passed),
        Next::Repair { status, feedback } => {
            app.followup_suggestion = None;
            app.messages.push(Message::user(feedback));
            app.needs_agent_executor = true;
            app.emit(out, AgentEvent::PhaseSummary { text: status });
            report_context_budget(app, out);
        }
    }
}

fn report_and_finish(
    app: &mut AgentState,
    out: &mut dyn EventSink,
    draft: String,
    report: String,
    passed: bool,
) {
    app.verification_failed = !passed;
    if !passed {
        app.followup_suggestion = None;
    }
    let (report, summary) = app.verification.format_report(&draft, report, passed);
    app.messages
        .push(Message::user(format!("[GoldBot 自动验证]\n{report}")));
    finish(app, out, draft, Some(summary));
}

#[cfg(test)]
mod tests {
    use crate::agent::{
        engine::MAX_INVALID_RESPONSE_RETRIES,
        events::EventSink,
        llm_worker::{can_update_context, interrupt_active_llm_loop},
        provider::{Message, ToolCall},
        state::{AgentState, test_state},
        tool_runner::{ShellExecResult, handle_shell_exec_result, poll_shell_exec_result},
        verification::Verification,
    };
    use crate::tools::shell::CommandResult;
    use crate::types::{AgentAction, AgentEvent, AssistMode};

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
        super::process_llm_result(
            &mut app,
            &mut events,
            Ok((response, Default::default()).into()),
        );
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
            super::process_llm_result(
                &mut app,
                &mut events,
                Ok((reply, Default::default()).into()),
            );
            assert!(!app.batch.is_empty());
            assert_eq!(
                app.messages.last().unwrap().tool_call_id.as_deref(),
                Some("first")
            );
            assert!(!can_update_context(&app));
            if interrupt {
                interrupt_active_llm_loop(&mut app, &mut events, &mut None);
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
        let send =
            |app: &mut AgentState, events: &mut dyn EventSink, (name, args): (&str, &str)| {
                app.needs_agent_executor = false;
                let mut response = Message::assistant("");
                response.tool_calls.push(ToolCall::new("edit", name, args));
                super::process_llm_result(app, events, Ok((response, Default::default()).into()));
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
                poll_shell_exec_result(&mut app, &mut events);
            }
            assert!(app.engine.retry.is_none());
            send(&mut app, &mut events, invalid);
            assert_eq!(app.engine.retry.as_ref().unwrap().attempt, 1);
            assert!(app.needs_agent_executor && app.running);
            assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
            assert!(app.file_edits.undo_preview().unwrap().is_empty());
        }
        for _ in 0..MAX_INVALID_RESPONSE_RETRIES {
            send(&mut app, &mut events, write);
        }
        assert!(!app.needs_agent_executor && !app.running);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Failed { .. }))
        );
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_llm_result_preserves_structured_llm_error_with_retry_after_and_request_id() {
        use std::time::Duration;

        use crate::agent::provider::LlmError;

        let (_dir, mut app) = test_state();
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
    }

    #[test]
    fn final_reply_excludes_verification_reports_and_does_not_survive_failure() {
        use crate::session::TurnStatus;

        let (_dir, mut app) = test_state();
        app.client_run = Some(Default::default());
        for passed in [true, false] {
            let mut events = std::collections::VecDeque::new();
            super::report_and_finish(
                &mut app,
                &mut events,
                "最终答复".into(),
                "检查日志".into(),
                passed,
            );
            assert!(
                matches!(events.back(), Some(AgentEvent::Final { summary }) if summary.contains("检查日志"))
            );
            assert_eq!(
                app.take_final_reply(TurnStatus::Completed).as_deref(),
                Some("最终答复")
            );
            assert!(app.take_final_reply(TurnStatus::Completed).is_none());
        }
        let mut events = std::collections::VecDeque::new();
        super::report_and_finish(
            &mut app,
            &mut events,
            String::new(),
            "仅有检查日志".into(),
            false,
        );
        assert!(app.take_final_reply(TurnStatus::Completed).is_none());
        super::finish(&mut app, &mut events, "未提交".into(), None);
        assert!(app.take_final_reply(TurnStatus::Failed).is_none());
        assert!(app.take_final_reply(TurnStatus::Completed).is_none());
    }

    #[test]
    fn custom_checks_require_confirmation_and_restart_at_first_command_after_repair() {
        let (_dir, mut app) = test_state();
        let mut events = std::collections::VecDeque::new();
        app.running = true;
        app.change_mode(&mut events, AssistMode::Yolo);
        app.verification = Verification::test_configured(2);
        let result = |exit_code, changed_paths| ShellExecResult::Command {
            result: Ok(CommandResult {
                exit_code,
                output: "test diagnostic".into(),
                duration_ms: 1,
                timed_out: false,
                changed_paths,
            }),
        };
        // 即使命令失败，只要写过文件也要检查。
        handle_shell_exec_result(&mut app, &mut events, result(1, vec!["app.py".into()]));
        let respond = |app: &mut AgentState, events: &mut dyn EventSink| {
            super::process_llm_result(
                app,
                events,
                Ok((Message::assistant("draft"), Default::default()).into()),
            );
        };
        respond(&mut app, &mut events);
        assert_eq!(app.pending_confirm.take().as_deref(), Some("cargo check"));
        assert!(!app.shell_task_running && !app.needs_agent_executor);
        handle_shell_exec_result(&mut app, &mut events, result(0, vec![]));
        assert_eq!(app.pending_confirm.take().as_deref(), Some("cargo test"));
        handle_shell_exec_result(
            &mut app,
            &mut events,
            result(1, vec!["generated.lock".into()]),
        );
        assert!(app.needs_agent_executor && app.final_summary.is_none());
        let feedback = &app.messages.last().unwrap().content;
        assert!(feedback.contains("test diagnostic") && feedback.contains("generated.lock"));
        respond(&mut app, &mut events);
        assert_eq!(app.pending_confirm.as_deref(), Some("cargo check"));
        app.verification.decline_with_note();
        assert!(!app.verification.is_running());
        assert!(app.verification.test_is_skipped());
    }

    #[test]
    fn interrupted_command_does_not_launch_checks_or_repair_after_resume() {
        let (_dir, mut app) = test_state();
        let mut events = std::collections::VecDeque::new();
        app.verification = Verification::test_configured(2);
        app.verification.test_start_draft("stale");
        app.verification.interrupt();
        app.running = true;
        super::on_verification_result(&mut app, &mut events, Err("cancelled".into()));
        assert!(!app.verification.is_running());
        assert!(!app.needs_agent_executor && !app.shell_task_running);
        assert!(app.final_summary.is_none());
        assert_eq!(app.verification.test_repairs(), 0);
    }

    #[test]
    fn switching_session_to_plan_mid_turn_skips_next_verification_command() {
        let (_dir, mut app) = test_state();
        let mut events = std::collections::VecDeque::new();
        app.running = true;
        app.verification = Verification::test_configured(1);
        app.verification.record_paths(vec!["src/lib.rs".into()]);
        // 直接更新会话真值，不调用 sync_session_settings，验证不再误读旧 assist_mode 影子字段。
        app.session
            .change(|settings| {
                settings.mode = AssistMode::Plan;
                Ok(())
            })
            .unwrap();
        super::before_finish(&mut app, &mut events, "done".into());
        assert!(!app.shell_task_running && app.pending_confirm.is_none());
        assert!(app.verification_failed);
    }
}
