use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use super::{
    protocol,
    provider::{Message, Role, ToolCall},
};
use crate::tools::mcp::McpRegistry;
use crate::types::{AgentAction, LlmAction};

mod prompt;

pub(crate) use prompt::{
    build_client_context, build_client_system_prompt, find_nearest_agents_md, session_context,
    sync_worker_access, worker_prompt,
};
pub use prompt::{build_system_prompt, build_workspace_context};

/// 内置工具与 MCP 工具走同一个原生接口。保留 MCP 的嵌套参数和必填项。
pub(crate) fn model_tools(client: bool, registry: &McpRegistry) -> Vec<Value> {
    let mut tools = protocol::tools(client, false);
    for tool in registry.model_tools() {
        let access = if tool.destructive_hint == Some(true) {
            "potentially destructive"
        } else if tool.read_only_hint {
            "read-only"
        } else {
            "read/write"
        };
        let description = format!(
            "MCP ({access}) {} / {}. {}",
            tool.server_name, tool.tool_name, tool.description
        );
        let mut schema = tool.input_schema.clone();
        if !schema.is_object() {
            schema = json!({});
        }
        schema["type"] = json!("object");
        if !schema["properties"].is_object() {
            schema["properties"] = json!({});
        }
        tools.push(protocol::function(&tool.action_name, &description, schema));
    }
    tools
}

/// 把中途插话与初始任务区分开。
pub fn build_interjection_user_message(task: &str) -> String {
    format!(
        "User interrupted the current LLM loop and is interjecting mid-task.\n\
         Continue from the current conversation context.\n\
         \n\
         User interjection:\n{task}"
    )
}

/// 只允许主代理在批次开头追加计划等操作。后面的相邻调用必须属于同一类。
fn can_follow(previous: &LlmAction, next: &LlmAction, worker: bool) -> bool {
    if previous.is_parallel_read() {
        return next.is_parallel_read();
    }
    if previous.is_file_edit() {
        return next.is_file_edit();
    }
    if worker {
        return false;
    }
    match previous {
        LlmAction::Plan { .. }
        | LlmAction::Todo { .. }
        | LlmAction::SetMode { .. }
        | LlmAction::Memory { .. } => true,
        LlmAction::Agent(AgentAction::Spawn { .. }) => {
            matches!(next, LlmAction::Agent(AgentAction::Spawn { .. }))
        }
        _ => false,
    }
}

/// 只有主代理持有工具注册表。整批校验通过后，执行器才会接触这些动作。
pub(super) fn parse_llm_response(
    response: &mut Message,
    main: Option<&McpRegistry>,
) -> Result<Vec<LlmAction>> {
    if response.tool_calls.is_empty() {
        ensure!(
            !response.content.trim().is_empty(),
            "模型未返回正文或工具调用"
        );
        return Ok(vec![LlmAction::Final {
            summary: response.content.clone(),
        }]);
    }

    let mut actions = Vec::with_capacity(response.tool_calls.len());
    for (i, call) in response.tool_calls.iter_mut().enumerate() {
        let function = &mut call.function;
        let action = protocol::parse_call(&function.name, &function.arguments)
            .map_err(|error| anyhow!("第 {} 个调用校验失败，{error}", i + 1))?;
        if matches!(action, LlmAction::CreateMcp { .. }) {
            // 只在执行动作中保留配置，避免环境变量、命令行密钥进入历史和后续请求。
            function.arguments = "{}".into();
        }
        actions.push(action);
    }
    let registered =
        |tool: &str| main.is_some_and(|mcp| mcp.model_tools().any(|spec| spec.action_name == tool));
    for (i, pair) in actions.windows(2).enumerate() {
        if !can_follow(&pair[0], &pair[1], main.is_none()) {
            // 只回显已匹配的内置工具名和注册表中存在的 MCP 工具名。
            let name = |index: usize| match &actions[index] {
                LlmAction::Mcp { tool, .. } if !registered(tool) => "MCP",
                _ => response.tool_calls[index].function.name.as_str(),
            };
            bail!(
                "第 {} 个调用 {} 与第 {} 个调用 {} 不能同批执行，请在此处拆分，等前一批返回后再继续",
                i + 1,
                name(i),
                i + 2,
                name(i + 1)
            );
        }
    }
    for (i, action) in actions.iter().enumerate() {
        if let LlmAction::Mcp { tool, .. } = action {
            ensure!(registered(tool), "第 {} 个调用的 MCP 工具未注册", i + 1);
        }
    }
    Ok(actions)
}

/// 工具结果按调用顺序回填，紧跟在本批助手消息之后。
fn pending_calls(messages: &[Message]) -> &[ToolCall] {
    let Some((answered, request)) = messages
        .iter()
        .rev()
        .enumerate()
        .find(|(_, m)| m.role != Role::Tool)
    else {
        return &[];
    };
    request.tool_calls.get(answered..).unwrap_or_default()
}

pub(crate) fn reply_to_tool(messages: &mut Vec<Message>, content: impl Into<String>) {
    if let Some(call) = pending_calls(messages).first() {
        messages.push(Message::tool(call.id.clone(), content));
    }
}

/// 审批或异步工具被打断时仍需关闭整批调用，否则续聊请求中会出现悬空的调用 ID。
pub(crate) fn close_pending_calls(messages: &mut Vec<Message>, reason: &str) {
    let replies = pending_calls(messages)
        .iter()
        .map(|call| Message::tool(call.id.clone(), reason))
        .collect::<Vec<_>>();
    messages.extend(replies);
}

/// 后续编辑的行号可能依赖前一次写入，失败后等待模型根据实际结果重新决定。
pub(crate) fn skip_remaining_edits(messages: &mut Vec<Message>) {
    close_pending_calls(
        messages,
        "Tool result (exit=-1):\n同批前一项编辑失败或被拒绝，已跳过本次编辑。请核对文件版本和行号，不要重复被拒绝的操作。",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_main(response: &mut Message) -> Result<Vec<LlmAction>> {
        parse_llm_response(response, Some(&McpRegistry::default()))
    }

    #[test]
    fn tool_examples_in_content_are_only_text() {
        for sample in [
            "<tool>shell</tool><command>echo example</command>",
            r#"{"name":"write","arguments":{"path":"x","content":"hello"}}"#,
            "Vec<String> 以及 a < b",
        ] {
            let mut response = Message::assistant(sample);
            let actions = parse_main(&mut response).unwrap();
            assert!(matches!(&actions[..], [LlmAction::Final { summary }] if summary == sample));
        }
        assert!(parse_main(&mut Message::assistant("   ")).is_err());
    }

    #[test]
    fn file_batches_keep_their_prefix_and_call_order() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("p", "plan", r#"{"content":"先读后写"}"#),
            ToolCall::new("r", "read", r#"{"path":"a"}"#),
            ToolCall::new("g", "glob", r#"{"pattern":"*.rs"}"#),
            ToolCall::new("s", "search", r#"{"pattern":"a"}"#),
            ToolCall::new("r2", "read", r#"{"path":"b"}"#),
        ];
        let actions = parse_main(&mut response).unwrap();
        assert!(matches!(
            actions.as_slice(),
            [
                LlmAction::Plan { .. },
                LlmAction::ReadFile { .. },
                LlmAction::GlobFiles { .. },
                LlmAction::SearchFiles { .. },
                LlmAction::ReadFile { .. },
            ]
        ));
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"new"}"#),
            ToolCall::new(
                "u",
                "update",
                r#"{"path":"a","line_start":1,"line_end":1,"new_string":"updated"}"#,
            ),
        ];
        let actions = parse_main(&mut response).unwrap();
        assert!(matches!(
            actions.as_slice(),
            [
                LlmAction::Todo { .. },
                LlmAction::WriteFile { .. },
                LlmAction::UpdateFile { .. },
            ]
        ));
    }

    #[test]
    fn batch_errors_identify_the_conflict_without_revealing_model_input() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("g", "glob", r#"{"pattern":"*.rs"}"#),
            ToolCall::new("r", "read", r#"{"path":"private-file"}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"private-data"}"#),
        ];
        let error = parse_main(&mut response).unwrap_err().to_string();
        assert!(error.contains("第 3 个调用 read") && error.contains("第 4 个调用 write"));
        assert!(error.contains("拆分") && !error.contains("private"));

        let mcp = ToolCall::new("m", "mcp_private-name", r#"{"token":"private-key"}"#);
        let read = response.tool_calls[2].clone();
        for calls in [vec![mcp.clone(), read.clone()], vec![read, mcp]] {
            response.tool_calls = calls;
            let error = parse_main(&mut response).unwrap_err().to_string();
            assert!(error.contains("MCP") && error.contains("read") && !error.contains("private"));
        }
    }

    #[test]
    fn file_batches_cannot_include_late_prefixes_or_other_tools() {
        let read = ToolCall::new("r", "read", r#"{"path":"a"}"#);
        let write = ToolCall::new("w", "write", r#"{"path":"a","content":"b"}"#);
        let plan = ToolCall::new("p", "plan", r#"{"content":"确认"}"#);
        let shell = ToolCall::new("s", "shell", r#"{"command":"pwd"}"#);
        let mut response = Message::assistant("");
        for calls in [
            vec![read.clone(), plan.clone()],
            vec![write.clone(), plan],
            vec![read.clone(), shell.clone()],
            vec![shell.clone(), shell.clone()],
            vec![shell, write.clone()],
            vec![write, read],
        ] {
            response.tool_calls = calls;
            assert!(parse_main(&mut response).is_err());
            assert!(parse_llm_response(&mut response, None).is_err());
        }
    }

    fn spawn(id: &str) -> ToolCall {
        ToolCall::new(
            id,
            "spawn_agent",
            json!({"description":id,"prompt":format!("检查 {id}")}).to_string(),
        )
    }

    #[test]
    fn one_or_more_spawns_can_follow_the_existing_prefix_in_order() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![spawn("a"), spawn("b")];
        let actions = parse_main(&mut response).unwrap();
        assert!(matches!(
            &actions[..],
            [
                LlmAction::Agent(AgentAction::Spawn { description: first, .. }),
                LlmAction::Agent(AgentAction::Spawn { description: second, .. }),
            ] if first == "a" && second == "b"
        ));
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("plan", "plan", r#"{"content":"检查代码和测试"}"#),
            ToolCall::new("s", "set_mode", r#"{"mode":"plan"}"#),
            ToolCall::new("m", "memory", r#"{"note":"项目规则"}"#),
            spawn("a"),
        ];
        assert_eq!(parse_main(&mut response).unwrap().len(), 5);
        response.tool_calls.extend([spawn("b"), spawn("c")]);
        assert_eq!(parse_main(&mut response).unwrap().len(), 7);
    }

    #[test]
    fn invalid_or_mixed_spawn_batches_are_rejected_as_a_whole() {
        let mut response = Message::assistant("");
        let plan = ToolCall::new("p", "plan", r#"{"content":"并行分析"}"#);
        let read = ToolCall::new("r", "read", r#"{"path":"a"}"#);
        let invalid = ToolCall::new("bad", "spawn_agent", r#"{"description":"缺少任务"}"#);
        for calls in [
            vec![plan.clone(), spawn("a"), invalid],
            vec![spawn("a"), plan.clone(), spawn("b")],
            vec![spawn("a"), spawn("b"), plan],
            vec![read.clone(), spawn("a")],
            vec![spawn("a"), read],
            vec![spawn("a"), ToolCall::new("w", "wait_agent", "{}")],
            vec![spawn("a"), ToolCall::new("l", "list_agents", "{}")],
            vec![
                spawn("a"),
                ToolCall::new("s", "shell", r#"{"command":"pwd"}"#),
            ],
        ] {
            response.tool_calls = calls;
            assert!(parse_main(&mut response).is_err());
        }
    }

    #[test]
    fn other_agent_management_calls_still_require_a_tool_reply() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("w", "wait_agent", "{}"),
            ToolCall::new("l", "list_agents", "{}"),
        ];
        assert!(parse_main(&mut response).is_err());
    }

    #[test]
    fn results_and_interruption_close_each_call_in_order() {
        let mut response = Message::assistant("进度");
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("a", "plan", r#"{"content":"1. Read"}"#),
            ToolCall::new(
                "q",
                "question",
                r#"{"text":"继续吗","options":["是","否"]}"#,
            ),
        ];
        let actions = parse_main(&mut response).unwrap();
        assert!(matches!(
            &actions[..],
            [
                LlmAction::Todo { .. },
                LlmAction::Plan { .. },
                LlmAction::Question(_)
            ]
        ));
        let mut messages = vec![response];
        reply_to_tool(&mut messages, "shown");
        close_pending_calls(&mut messages, "cancelled");
        close_pending_calls(&mut messages, "ignored");
        let replies = messages
            .iter()
            .filter_map(|m| Some((m.tool_call_id.as_deref()?, m.content.as_str())))
            .collect::<Vec<_>>();
        assert_eq!(
            replies,
            [("t", "shown"), ("a", "cancelled"), ("q", "cancelled")]
        );
    }

    #[test]
    fn mcp_setup_arguments_only_reach_the_executor() {
        let mut response = Message::assistant("");
        response.tool_calls.push(ToolCall::new(
            "c",
            "create_mcp",
            r#"{"name":"example","command":["test"],"env":{"token":"private"}}"#,
        ));
        let actions = parse_main(&mut response).unwrap();
        assert!(
            matches!(&actions[..], [LlmAction::CreateMcp {config}] if config["env"]["token"] == "private")
        );
        assert!(
            !serde_json::to_string(&response)
                .unwrap()
                .contains("private")
        );
    }
}
