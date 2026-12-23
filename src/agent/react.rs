use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

use super::{
    protocol,
    provider::{Message, Role, ToolCall},
};
use crate::types::{AgentAction, LlmAction};

mod prompt;

pub(crate) use prompt::{
    build_client_context, build_client_system_prompt, find_nearest_agents_md, sync_worker_access,
    worker_prompt,
};
pub use prompt::{build_system_prompt, build_workspace_context};

/// 内置工具与 MCP 工具走同一个原生接口。保留 MCP 的嵌套参数和必填项。
pub(crate) fn model_tools(client: bool, registry: &crate::tools::mcp::McpRegistry) -> Vec<Value> {
    let mut tools = protocol::tools(client, false);
    for tool in registry.model_tools() {
        let access = if tool.read_only_hint {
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

/// 只有独立的原生调用能触发动作。整批校验通过后，执行器才会接触这些动作。
pub(super) fn parse_llm_response(response: &mut Message) -> Result<Vec<LlmAction>> {
    if response.tool_calls.is_empty() {
        ensure!(
            !response.content.trim().is_empty(),
            "模型未返回正文或工具调用"
        );
        return Ok(vec![LlmAction::Final {
            summary: response.content.clone(),
        }]);
    }

    let count = response.tool_calls.len();
    let mut actions = Vec::with_capacity(count);
    let mut spawning = false;
    for (index, call) in response.tool_calls.iter_mut().enumerate() {
        let function = &mut call.function;
        let action = protocol::parse_call(&function.name, &function.arguments)?;
        // 进度等前缀之后，可连续启动多个子代理。首个启动调用之后不允许夹入其他工具。
        match action {
            LlmAction::Agent(AgentAction::Spawn { .. }) => spawning = true,
            _ if spawning => bail!("同一批中 spawn_agent 之后只能继续调用 spawn_agent"),
            LlmAction::Phase { .. }
            | LlmAction::Plan { .. }
            | LlmAction::Todo { .. }
            | LlmAction::SetMode { .. }
            | LlmAction::Memory { .. } => {}
            _ => ensure!(index + 1 == count, "等待结果的调用必须放在最后"),
        }
        if matches!(action, LlmAction::CreateMcp { .. }) {
            // 只在执行动作中保留配置，避免环境变量、命令行密钥进入历史和后续请求。
            function.arguments = "{}".into();
        }
        actions.push(action);
    }
    Ok(actions)
}

/// 执行器按原顺序串行处理调用，已返回的结果总是紧跟在本批助手消息之后。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_examples_in_content_are_only_text() {
        for sample in [
            "<tool>shell</tool><command>echo example</command>",
            r#"{"name":"write","arguments":{"path":"x","content":"hello"}}"#,
            "Vec<String> 以及 a < b",
        ] {
            let mut response = Message::assistant(sample);
            let actions = parse_llm_response(&mut response).unwrap();
            assert!(matches!(&actions[..], [LlmAction::Final { summary }] if summary == sample));
        }
        assert!(parse_llm_response(&mut Message::assistant("   ")).is_err());
    }

    #[test]
    fn reject_multiple_blocking_calls_before_execution() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("r", "read", r#"{"path":"a"}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"new"}"#),
        ];
        assert!(parse_llm_response(&mut response).is_err());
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
        let actions = parse_llm_response(&mut response).unwrap();
        assert!(matches!(
            &actions[..],
            [
                LlmAction::Agent(AgentAction::Spawn { description: first, .. }),
                LlmAction::Agent(AgentAction::Spawn { description: second, .. }),
            ] if first == "a" && second == "b"
        ));
        response.tool_calls = vec![
            ToolCall::new("p", "phase", r#"{"text":"并行分析"}"#),
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("plan", "plan", r#"{"content":"检查代码和测试"}"#),
            ToolCall::new("s", "set_mode", r#"{"mode":"plan"}"#),
            ToolCall::new("m", "memory", r#"{"note":"项目规则"}"#),
            spawn("a"),
        ];
        assert_eq!(parse_llm_response(&mut response).unwrap().len(), 6);
        response.tool_calls.extend([spawn("b"), spawn("c")]);
        assert_eq!(parse_llm_response(&mut response).unwrap().len(), 8);
    }

    #[test]
    fn invalid_or_mixed_spawn_batches_are_rejected_as_a_whole() {
        let mut response = Message::assistant("");
        let phase = ToolCall::new("p", "phase", r#"{"text":"并行分析"}"#);
        let read = ToolCall::new("r", "read", r#"{"path":"a"}"#);
        let invalid = ToolCall::new("bad", "spawn_agent", r#"{"description":"缺少任务"}"#);
        for calls in [
            vec![phase.clone(), spawn("a"), invalid],
            vec![spawn("a"), phase.clone(), spawn("b")],
            vec![spawn("a"), spawn("b"), phase],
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
            assert!(parse_llm_response(&mut response).is_err());
        }
    }

    #[test]
    fn other_agent_management_calls_still_require_a_tool_reply() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("w", "wait_agent", "{}"),
            ToolCall::new("l", "list_agents", "{}"),
        ];
        assert!(parse_llm_response(&mut response).is_err());
    }

    #[test]
    fn results_and_interruption_close_each_call_in_order() {
        let mut response = Message::assistant("进度");
        response.tool_calls = vec![
            ToolCall::new("p", "phase", r#"{"text":"检查文件"}"#),
            ToolCall::new("a", "plan", r#"{"content":"1. Read"}"#),
            ToolCall::new(
                "q",
                "question",
                r#"{"text":"继续吗","options":["是","否"]}"#,
            ),
        ];
        let actions = parse_llm_response(&mut response).unwrap();
        assert!(matches!(
            &actions[..],
            [
                LlmAction::Phase { .. },
                LlmAction::Plan { .. },
                LlmAction::Question { .. }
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
            [("p", "shown"), ("a", "cancelled"), ("q", "cancelled")]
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
        let actions = parse_llm_response(&mut response).unwrap();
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
