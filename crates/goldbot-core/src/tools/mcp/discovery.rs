use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    ENV_MCP_DISCOVERY_TIMEOUT_MS,
    protocol::{RemoteMcpSession, StdioMcpSession, extract_jsonrpc_error},
    types::{DiscoveredTool, LocalServerSpec, RemoteServerSpec, ServerSpec},
};

pub(super) fn list_tools_for_server(
    spec: &ServerSpec,
    timeout: Duration,
) -> Result<Vec<DiscoveredTool>> {
    match spec {
        ServerSpec::Local(spec) => list_tools_with_timeout(spec, timeout),
        ServerSpec::Remote(spec) => list_tools_remote(spec, timeout),
    }
}

pub(super) fn parse_discovered_tools_response(response: &Value) -> Result<Vec<DiscoveredTool>> {
    if let Some(msg) = extract_jsonrpc_error(response) {
        bail!("tools/list error: {msg}");
    }

    let tools = response
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .context("tools/list missing `result.tools` array")?;

    let mut discovered = Vec::new();
    for item in tools {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.trim().is_empty() {
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let input_schema = item
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({"type":"object"}));
        let destructive_hint = item
            .pointer("/annotations/destructiveHint")
            .or_else(|| item.pointer("/annotations/destructive_hint"))
            .and_then(Value::as_bool);
        let read_only_hint = destructive_hint != Some(true)
            && item
                .pointer("/annotations/readOnlyHint")
                .and_then(Value::as_bool)
                .or_else(|| {
                    item.pointer("/annotations/read_only_hint")
                        .and_then(Value::as_bool)
                })
                .unwrap_or(false);

        discovered.push(DiscoveredTool {
            tool_name: name.to_string(),
            description,
            input_schema,
            read_only_hint,
            destructive_hint,
        });
    }

    Ok(discovered)
}

pub(super) fn list_tools_with_timeout(
    spec: &LocalServerSpec,
    timeout: Duration,
) -> Result<Vec<DiscoveredTool>> {
    let response =
        StdioMcpSession::blocking_request_with_cancel(spec, "tools/list", json!({}), timeout, None)
            .map_err(|err| {
                if err.to_string().contains("timed out") {
                    anyhow::anyhow!(
                        "discovery timed out after {}ms (set {} to increase)",
                        timeout.as_millis(),
                        ENV_MCP_DISCOVERY_TIMEOUT_MS
                    )
                } else {
                    err
                }
            })?;
    parse_discovered_tools_response(&response)
}

pub(super) fn list_tools_remote(
    spec: &RemoteServerSpec,
    timeout: Duration,
) -> Result<Vec<DiscoveredTool>> {
    let response =
        RemoteMcpSession::blocking_request(spec, "tools/list", json!({}), timeout, None)?;
    parse_discovered_tools_response(&response)
}
