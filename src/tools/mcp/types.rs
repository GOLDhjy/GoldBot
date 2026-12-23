use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    path::PathBuf,
};

use serde_json::Value;

use super::protocol::RemoteMcpSession;

#[derive(Debug, Clone, Default)]
pub struct McpRegistry {
    pub(super) servers: BTreeMap<String, ServerSpec>,
    pub(super) tools: BTreeMap<String, McpToolSpec>,
    pub(super) failed: Vec<String>,
}

pub struct McpStartupStatus {
    pub ok: Vec<(String, usize)>,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct McpToolSpec {
    pub action_name: String,
    pub server_name: String,
    pub tool_name: String,
    pub description: String,
    pub read_only_hint: bool,
    pub destructive_hint: Option<bool>,
    pub input_schema: Value,
}

#[derive(Debug, Clone)]
pub struct McpCallResult {
    pub exit_code: i32,
    pub output: String,
}

#[derive(Debug, Clone)]
pub(crate) struct LocalServerSpec {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: HashMap<String, String>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) transport: Option<String>,
}

#[derive(Clone)]
pub(crate) struct RemoteServerSpec {
    pub(super) url: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) session: Option<RemoteMcpSession>,
}

impl RemoteServerSpec {
    pub(crate) fn new(url: String, headers: HashMap<String, String>) -> Self {
        Self {
            url,
            headers,
            session: None,
        }
    }
}

impl fmt::Debug for RemoteServerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 服务地址、认证头和服务端分配的会话 ID 都可能包含密钥。
        f.debug_struct("RemoteServerSpec").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ServerSpec {
    Local(LocalServerSpec),
    Remote(RemoteServerSpec),
}

#[derive(Debug, Clone)]
pub(super) struct DiscoveredTool {
    pub(super) tool_name: String,
    pub(super) description: String,
    pub(super) input_schema: Value,
    pub(super) read_only_hint: bool,
    pub(super) destructive_hint: Option<bool>,
}
