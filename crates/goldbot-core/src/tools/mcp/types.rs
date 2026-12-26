use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use serde_json::Value;

use super::protocol::RemoteMcpSession;

#[derive(Debug, Clone, Default)]
pub struct McpRegistry {
    pub(super) servers: BTreeMap<String, ServerSpec>,
    pub(super) tools: BTreeMap<String, McpToolSpec>,
    pub(super) failed: Vec<String>,
    pub(super) startup_ms: BTreeMap<String, u64>,
    pub(super) disabled_names: Arc<BTreeSet<String>>,
    /// 已排除的条目仅保留名称和是否远程，不能用于请求或发现。
    pub(super) disabled: BTreeMap<String, bool>,
    pub(super) project: BTreeSet<String>,
    pub(super) builtin: BTreeSet<String>,
    /// 仅在服务配置或发现结果变化时失效，避免每次轮询都复制工具清单。
    pub(super) status: OnceLock<McpStartupStatus>,
}

#[derive(Debug, Clone)]
pub struct McpStartupStatus {
    pub ok: Vec<(String, usize)>,
    pub failed: Vec<String>,
    pub(crate) tools: Arc<BTreeMap<String, Vec<String>>>,
    pub(crate) remote: Arc<BTreeSet<String>>,
    pub(crate) disabled: Arc<BTreeSet<String>>,
    pub(crate) project: Arc<BTreeSet<String>>,
    pub(crate) builtin: Arc<BTreeSet<String>>,
    pub startup_ms: Arc<BTreeMap<String, u64>>,
    pub tool_tokens: Arc<BTreeMap<String, usize>>,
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
pub struct LocalServerSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub transport: Option<String>,
}

#[derive(Clone)]
pub struct RemoteServerSpec {
    pub(super) url: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) session: Option<RemoteMcpSession>,
}

impl RemoteServerSpec {
    pub fn new(url: String, headers: HashMap<String, String>) -> Self {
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
pub enum ServerSpec {
    Local(LocalServerSpec),
    Remote(RemoteServerSpec),
}

/// 项目工作区内发现、尚未获得本机信任授权的 MCP 服务集合。
#[derive(Debug, Clone)]
pub struct ProjectMcpBundle {
    pub workspace: PathBuf,
    pub fingerprint: String,
    pub servers: BTreeMap<String, ServerSpec>,
    pub config_paths: Vec<PathBuf>,
    pub(super) managed: BTreeSet<String>,
}

/// 单个 MCP 服务在工具发现阶段失败的结构化告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpDiscoveryWarning {
    pub server: String,
    pub message: String,
}

impl McpDiscoveryWarning {
    #[cfg(test)]
    pub fn as_str(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for McpDiscoveryWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone)]
pub(super) struct DiscoveredTool {
    pub(super) tool_name: String,
    pub(super) description: String,
    pub(super) input_schema: Value,
    pub(super) read_only_hint: bool,
    pub(super) destructive_hint: Option<bool>,
}
