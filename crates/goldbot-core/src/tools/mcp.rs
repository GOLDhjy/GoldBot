mod config;
mod discovery;
pub(crate) fn valid_config(text: &str) -> bool {
    config::parse_server_entries(text).is_ok()
}
mod executor;
mod protocol;
mod registry;
#[cfg(test)]
mod tests;
mod types;
mod util;

use self::config::JsonConfigKind;
pub use self::config::{CodexServerInfo, create_mcp_server};
pub(crate) use self::config::{codex_server_info, validate_env_names};
pub(crate) use self::discovery::Discovery;
pub use self::registry::trust_project_mcp;
pub use self::types::{LocalServerSpec, ProjectMcpBundle, RemoteServerSpec, ServerSpec};
#[allow(unused_imports)]
pub use self::types::{
    McpCallResult, McpDiscoveryWarning, McpRegistry, McpStartupStatus, McpToolSpec,
};

const ENV_MCP_SERVERS: &str = "GOLDBOT_MCP_SERVERS";
const ENV_MCP_SERVERS_FILE: &str = "GOLDBOT_MCP_SERVERS_FILE";
const ENV_MCP_DISCOVERY_TIMEOUT_MS: &str = "GOLDBOT_MCP_DISCOVERY_TIMEOUT_MS";
const DEFAULT_MCP_SERVERS_FILENAME: &str = "mcp_servers.json";
const DEFAULT_MCP_DISCOVERY_TIMEOUT_MS: u64 = 3000;

// 按优先级读取全局配置，只有 MCP 专用文件允许在顶层直接列出服务。
const GLOBAL_MCP_CONFIG_FILES: &[(&str, JsonConfigKind)] = &[
    (".goldbot/mcp_servers.json", JsonConfigKind::Dedicated),
    (".kiro/settings/mcp.json", JsonConfigKind::Dedicated),
    (".config/opencode/opencode.json", JsonConfigKind::Settings),
    (".gemini/settings.json", JsonConfigKind::Settings),
    (
        ".claude/claude_desktop_config.json",
        JsonConfigKind::Settings,
    ),
];

// Global TOML config files relative to $HOME (each parsed separately).
pub(crate) const CODEX_CONFIG_FILE: &str = ".codex/config.toml";
const GLOBAL_TOML_CONFIG_FILES: &[&str] = &[CODEX_CONFIG_FILE];

// Project-local MCP config files (searched from cwd up to git root).
const LOCAL_MCP_CONFIG_FILES: &[&str] =
    &[".kiro/settings/mcp.json", "mcp.json", "mcp_servers.json"];
// Keep this aligned with https://modelcontextprotocol.io/specification/versioning
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_OUTPUT_CHARS: usize = 12_000;
const MAX_MCP_TOOLS: usize = 64;
