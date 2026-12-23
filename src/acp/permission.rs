use std::path::PathBuf;

use agent_client_protocol::{
    Result,
    v1::schema::{
        Diff, PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
        RequestPermissionRequest, ToolCall, ToolCallLocation, ToolCallStatus, ToolCallUpdateFields,
        ToolKind,
    },
};
use serde_json::json;
use uuid::Uuid;

use super::events::Turn;
use crate::{
    App,
    tools::{
        file_edits::Edit,
        safety::{RiskLevel, assess_command},
        workspace_path,
    },
    types::{AgentAction, LlmAction},
};

pub(super) enum Decision {
    Allow,
    Ask,
    Deny(String),
}

fn target(app: &App, path: &mut String) -> Option<PathBuf> {
    let resolved = workspace_path(&app.workspace, path)?;
    *path = resolved.to_str()?.to_owned();
    Some(resolved)
}

fn edit_preview(
    app: &App,
    path: &mut String,
    edit: Edit<'_>,
    call: ToolCall,
) -> (ToolCall, Decision) {
    // 保留文件编辑器禁止直接替换符号链接的限制，避免先解析成链接目标再修改。
    if app.workspace.join(&*path).is_symlink() {
        return (call, Decision::Deny("不能通过符号链接修改文件".into()));
    }
    let Some(resolved) = target(app, path) else {
        return (call, outside());
    };
    let display = super::protocol_path(&resolved);
    let call = call.locations(vec![ToolCallLocation::new(&display)]);
    match app.file_edits.preview(&resolved, edit) {
        Ok(change) => {
            let diff = Diff::new(display, change.after.to_string())
                .old_text(change.before.map(|text| text.to_string()));
            (call.content(vec![diff.into()]), Decision::Ask)
        }
        Err(error) => (call, Decision::Deny(error.to_string())),
    }
}

fn outside() -> Decision {
    Decision::Deny("文件工具只能访问当前工作区内的有效路径".into())
}

/// 路径归一化在审批前完成，执行时使用同一份动作，不重新解析模型文本。
fn prepare(app: &App, action: &mut LlmAction) -> (ToolCall, Decision) {
    let call = |kind, title: String| ToolCall::new(Uuid::new_v4().to_string(), title).kind(kind);
    match action {
        LlmAction::Shell { command } => {
            let tool =
                call(ToolKind::Execute, command.clone()).raw_input(json!({"command":command}));
            let (risk, reason) = assess_command(command);
            let decision = if risk == RiskLevel::Block {
                Decision::Deny(reason)
            } else {
                Decision::Ask
            };
            (tool, decision)
        }
        LlmAction::ReadFile { path, .. }
        | LlmAction::SearchFiles { path, .. }
        | LlmAction::GlobFiles { path, .. } => {
            let Some(resolved) = target(app, path) else {
                return (call(ToolKind::Read, format!("读取 {path}")), outside());
            };
            let resolved = super::protocol_path(&resolved);
            let tool = match action {
                LlmAction::SearchFiles { pattern, .. } => {
                    call(ToolKind::Search, format!("搜索 {pattern}"))
                }
                LlmAction::GlobFiles { pattern, .. } => {
                    call(ToolKind::Search, format!("查找 {pattern}"))
                }
                _ => call(ToolKind::Read, format!("读取 {}", resolved.display())),
            };
            (
                tool.locations(vec![ToolCallLocation::new(resolved)]),
                Decision::Allow,
            )
        }
        LlmAction::WriteFile { path, content } => {
            let tool = call(ToolKind::Edit, format!("写入 {path}"));
            edit_preview(app, path, Edit::Write(content), tool)
        }
        LlmAction::UpdateFile {
            path,
            line_start,
            line_end,
            new_string,
        } => {
            let tool = call(
                ToolKind::Edit,
                format!("修改 {path} 第 {line_start}–{line_end} 行"),
            );
            edit_preview(
                app,
                path,
                Edit::Update {
                    first: *line_start,
                    last: *line_end,
                    text: new_string,
                },
                tool,
            )
        }
        LlmAction::WebSearch { query } => (
            call(ToolKind::Fetch, format!("联网搜索 {query}")),
            Decision::Ask,
        ),
        LlmAction::Skill { name } => (
            call(ToolKind::Read, format!("加载技能 {name}")),
            Decision::Allow,
        ),
        LlmAction::Mcp { tool, arguments } => {
            let Some((_, spec)) = app.mcp_registry.client_tool(tool) else {
                return (
                    call(ToolKind::Other, tool.clone()),
                    Decision::Deny("未知的 MCP 工具".into()),
                );
            };
            let title = format!("MCP {} / {}", spec.server_name, spec.tool_name);
            (
                call(ToolKind::Other, title).raw_input(arguments.clone()),
                Decision::Ask,
            )
        }
        LlmAction::Memory { note } => (
            call(ToolKind::Other, format!("保存项目记忆：{note}")),
            Decision::Ask,
        ),
        LlmAction::SubAgent { graph } => (
            call(
                ToolKind::Other,
                format!("并行分析（{} 个只读子任务）", graph.nodes.len()),
            ),
            Decision::Allow,
        ),
        LlmAction::Agent(action) => {
            // ACP 子代理继承只读限制，管理操作仅作用于本轮的子代理。
            let title = match action {
                AgentAction::Spawn {
                    description,
                    identity,
                    ..
                } => format!("启动只读子任务 · {}", identity.title(description)),
                AgentAction::Send { agent_id, .. } => format!("向子任务 #{agent_id} 发送消息"),
                AgentAction::Resume { agent_id, .. } => format!("继续只读子任务 #{agent_id}"),
                AgentAction::List => "查看子任务状态".into(),
                AgentAction::Wait { agent_id: Some(id) } => format!("等待子任务 #{id}"),
                AgentAction::Wait { agent_id: None } => "等待任一子任务".into(),
                AgentAction::Cancel { agent_id } => format!("取消子任务 #{agent_id}"),
            };
            (call(ToolKind::Other, title), Decision::Allow)
        }
        _ => (
            call(ToolKind::Other, "不支持的操作".into()),
            Decision::Deny("此操作在 ACP 会话中不可用".into()),
        ),
    }
}

pub(super) async fn authorize(
    turn: &mut Turn,
    app: &mut App,
    action: &mut LlmAction,
) -> Result<Option<String>> {
    let (call, decision) = prepare(app, action);
    turn.start(call.clone().status(ToolCallStatus::Pending))?;
    if let Some(reason) = app.session.settings().action_denial(action) {
        return Ok(Some(reason.into()));
    }
    match decision {
        Decision::Deny(reason) => return Ok(Some(reason)),
        Decision::Ask => {
            let options = vec![
                PermissionOption::new("allow", "允许本次", PermissionOptionKind::AllowOnce),
                PermissionOption::new("reject", "拒绝本次", PermissionOptionKind::RejectOnce),
            ];
            let request = RequestPermissionRequest::new(turn.id.clone(), call.into(), options);
            let response = turn.cx.send_request(request).block_task().await;
            // 审批期间用户可能已经切换到只读模式，迟到的允许不能放行写入。
            if app.session.settings().action_denial(action).is_some() {
                return Ok(Some("会话已切换到计划模式，操作已取消".into()));
            }
            if !matches!(response.map(|r| r.outcome), Ok(RequestPermissionOutcome::Selected(s)) if &*s.option_id.0 == "allow")
            {
                return Ok(Some("未获得用户授权，请勿绕过或重复执行".into()));
            }
            if let LlmAction::WriteFile { path, .. } | LlmAction::UpdateFile { path, .. } = action
                && workspace_path(&app.workspace, path).as_deref() != Some(path.as_ref())
            {
                return Ok(Some("审批期间目标路径已变化，请重新读取文件".into()));
            }
        }
        Decision::Allow => {}
    }
    turn.update_tool(ToolCallUpdateFields::new().status(ToolCallStatus::InProgress))?;
    Ok(None)
}
