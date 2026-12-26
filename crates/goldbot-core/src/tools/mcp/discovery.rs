use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::session::TurnCancel;

use super::{
    ENV_MCP_DISCOVERY_TIMEOUT_MS,
    protocol::{RemoteMcpSession, StdioMcpSession, extract_jsonrpc_error},
    types::{
        DiscoveredTool, LocalServerSpec, McpDiscoveryWarning, McpRegistry, RemoteServerSpec,
        ServerSpec,
    },
};

/// 每次切换模型或服务表时取消上一批发现。等待旧任务结束的责任随会话一起转移。
#[derive(Default)]
pub(crate) struct Discovery {
    current: TurnCancel,
    pending: Vec<tokio::sync::oneshot::Receiver<()>>,
}

impl Discovery {
    pub fn token(&self) -> TurnCancel {
        self.current.clone()
    }

    pub fn start(
        &mut self,
        registry: McpRegistry,
        send: impl FnOnce(TurnCancel, (McpRegistry, Vec<McpDiscoveryWarning>)) + Send + 'static,
    ) {
        self.current.cancel();
        self.current = TurnCancel::default();
        self.pending.retain_mut(|rx| {
            matches!(
                rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            )
        });
        let cancel = self.token();
        let (done, finished) = tokio::sync::oneshot::channel();
        self.pending.push(finished);
        std::thread::spawn(move || {
            let result = registry.discover_with_cancel(&cancel);
            if !cancel.is_cancelled() {
                send(cancel, result);
            }
            let _ = done.send(());
        });
    }

    pub async fn shutdown(&mut self) {
        self.current.cancel();
        for done in self.pending.drain(..) {
            let _ = done.await;
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.current.cancel();
    }
}

pub(super) fn list_tools_for_server(
    spec: &ServerSpec,
    timeout: Duration,
    cancel: &TurnCancel,
) -> Result<Vec<DiscoveredTool>> {
    anyhow::ensure!(!cancel.is_cancelled(), "MCP 工具发现已取消");
    match spec {
        ServerSpec::Local(spec) => list_tools_with_timeout(spec, timeout, cancel),
        ServerSpec::Remote(spec) => list_tools_remote(spec, timeout, cancel),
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
    cancel: &TurnCancel,
) -> Result<Vec<DiscoveredTool>> {
    let response = StdioMcpSession::blocking_request_with_cancel(
        spec,
        "tools/list",
        json!({}),
        timeout,
        Some(cancel),
    )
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
    cancel: &TurnCancel,
) -> Result<Vec<DiscoveredTool>> {
    let response =
        RemoteMcpSession::blocking_request(spec, "tools/list", json!({}), timeout, Some(cancel))?;
    parse_discovered_tools_response(&response)
}
