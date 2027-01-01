use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{
    profile::ExecutionPolicy,
    protocol,
    provider::{Message, Role, ToolCall},
};
use crate::tools::mcp::{McpRegistry, McpToolSpec};
use crate::types::LlmAction;

mod followup;
pub(super) mod prompt;

pub(crate) use followup::{FollowUpFilter, strip_followup};
pub use prompt::find_nearest_agents_md;
pub(crate) use prompt::{
    build_system_prompt, build_workspace_context, session_context, sync_worker_access,
    worker_prompt,
};

/// 内置工具与 MCP 工具走同一个原生接口。保留 MCP 的嵌套参数和必填项。
pub(crate) fn model_tools(
    policy: ExecutionPolicy,
    registry: &McpRegistry,
    read_only: bool,
) -> Vec<Value> {
    let mut tools = protocol::tools(policy, read_only);
    // 计划模式只声明可用工具。对旧响应和未声明调用仍在分派时逐项复核。
    if read_only {
        return tools;
    }
    tools.extend(registry.model_tools().map(McpToolSpec::declaration));
    tools
}

impl McpToolSpec {
    fn declaration(&self) -> Value {
        let access = if self.destructive_hint == Some(true) {
            "potentially destructive"
        } else if self.read_only_hint {
            "read-only"
        } else {
            "read/write"
        };
        let description = format!(
            "MCP ({access}) {} / {}. {}",
            self.server_name, self.tool_name, self.description
        );
        let mut schema = self.input_schema.clone();
        if !schema.is_object() {
            schema = json!({});
        }
        schema["type"] = json!("object");
        if !schema["properties"].is_object() {
            schema["properties"] = json!({});
        }
        protocol::function(&self.action_name, &description, schema)
    }

    /// 和上下文预算使用相同的函数声明和估算器，按服务单独统计。
    pub(crate) fn estimate_tokens(tools: &[&Self]) -> Option<usize> {
        if tools.is_empty() {
            return None;
        }
        let declarations = tools
            .iter()
            .map(|tool| tool.declaration())
            .collect::<Vec<_>>();
        let mut meter = super::context::TokenMeter::default();
        meter.set_tools(&declarations);
        (meter.tool_tokens > 0).then_some(meter.tool_tokens as usize)
    }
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

/// 整批校验参数和 MCP 注册信息，保留模型调用顺序，权限在分派每个动作时复核。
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
        if crate::ToolName::is_memory(&function.name) {
            ensure!(
                main.is_some()
                    && response.memory_epoch.is_some()
                    && function.name != crate::ToolName::MEMORY,
                "未提供该工具"
            );
        }
        let mut action = protocol::parse_call(i + 1, &function.name, &function.arguments)?;
        if let LlmAction::Memory { epoch, operation } = &mut action {
            ensure!(
                !operation.writes() || response.memory_writable,
                "当前请求不允许此操作"
            );
            *epoch = response.memory_epoch;
        }
        if matches!(action, LlmAction::CreateMcp { .. }) {
            // 只在执行动作中保留配置，避免环境变量、命令行密钥进入历史和后续请求。
            function.arguments = "{}".into();
        } else if let LlmAction::Mcp { tool, .. } = &action {
            ensure!(
                main.is_some_and(|mcp| mcp.model_tools().any(|spec| spec.action_name == *tool)),
                "第 {} 个调用的 MCP 工具未注册",
                i + 1
            );
        }
        actions.push(action);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AgentAction;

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
    fn consecutive_file_calls_keep_their_order_and_individual_replies() {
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
        let mut messages = vec![response];
        for id in ["p", "r", "g", "s", "r2"] {
            reply_to_tool(&mut messages, "ok");
            assert_eq!(messages.last().unwrap().tool_call_id.as_deref(), Some(id));
        }
        let mut response = Message::assistant("");
        response.memory_epoch = Some(uuid::Uuid::new_v4());
        response.memory_writable = true;
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"new"}"#),
            ToolCall::new(
                "u",
                "update",
                r#"{"path":"a","edits":[{"oldText":"new","newText":"updated"}]}"#,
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
    fn unregistered_mcp_rejects_the_batch_without_revealing_model_input() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("r", "read", r#"{"path":"private-file"}"#),
            ToolCall::new("m", "mcp_private-name", r#"{"token":"private-key"}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"private-data"}"#),
        ];
        for registry in [Some(&McpRegistry::default()), None] {
            let error = parse_llm_response(&mut response, registry).unwrap_err();
            assert_eq!(error.to_string(), "第 2 个调用的 MCP 工具未注册");
        }
    }

    #[test]
    fn main_and_worker_preserve_mixed_calls_including_consecutive_shell_commands() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            ToolCall::new("g", "glob", r#"{"pattern":"*.rs"}"#),
            ToolCall::new("r", "read", r#"{"path":"a"}"#),
            ToolCall::new("s", "shell", r#"{"command":"pwd"}"#),
            ToolCall::new("s2", "shell", r#"{"command":"echo ok"}"#),
            ToolCall::new("w", "write", r#"{"path":"a","content":"b"}"#),
            ToolCall::new("r2", "read", r#"{"path":"a"}"#),
        ];
        for registry in [Some(&McpRegistry::default()), None] {
            let actions = parse_llm_response(&mut response, registry).unwrap();
            assert!(matches!(
                actions.as_slice(),
                [
                    LlmAction::GlobFiles { .. },
                    LlmAction::ReadFile { .. },
                    LlmAction::Shell { command: first },
                    LlmAction::Shell { command: second },
                    LlmAction::WriteFile { .. },
                    LlmAction::ReadFile { .. },
                ] if first == "pwd" && second == "echo ok"
            ));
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
        response.memory_epoch = Some(uuid::Uuid::new_v4());
        response.memory_writable = true;
        response.tool_calls = vec![
            ToolCall::new("t", "todo", r#"{"items":[]}"#),
            ToolCall::new("plan", "plan", r#"{"content":"检查代码和测试"}"#),
            ToolCall::new("s", "set_mode", r#"{"mode":"plan"}"#),
            ToolCall::new("m", "memory_add", r#"{"note":"项目规则"}"#),
            spawn("a"),
        ];
        assert_eq!(parse_main(&mut response).unwrap().len(), 5);
        response.tool_calls.extend([spawn("b"), spawn("c")]);
        assert_eq!(parse_main(&mut response).unwrap().len(), 7);
    }

    #[test]
    fn mixed_agent_management_calls_still_validate_every_argument() {
        let mut response = Message::assistant("");
        response.tool_calls = vec![
            spawn("a"),
            ToolCall::new("r", "read", r#"{"path":"a"}"#),
            ToolCall::new("p", "plan", r#"{"content":"检查模块"}"#),
            spawn("b"),
            ToolCall::new("w", "wait_agent", "{}"),
            ToolCall::new("l", "list_agents", "{}"),
        ];
        let actions = parse_main(&mut response).unwrap();
        let names = response
            .tool_calls
            .iter()
            .map(|call| call.function.name.as_str());
        assert!(actions.iter().map(LlmAction::tool_name).eq(names));
        response.tool_calls.push(ToolCall::new(
            "bad",
            "spawn_agent",
            r#"{"description":"缺少任务"}"#,
        ));
        let error = parse_main(&mut response).unwrap_err().to_string();
        assert!(error.contains("第 7 个调用") && !error.contains("缺少任务"));
    }

    #[test]
    fn results_and_interruption_close_each_call_in_order() {
        let mut response = Message::assistant("进度");
        response.memory_epoch = Some(uuid::Uuid::new_v4());
        response.memory_writable = true;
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
