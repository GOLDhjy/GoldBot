mod config;
mod discovery;
mod executor;
mod protocol;
mod registry;
#[cfg(test)]
mod tests;
mod types;
mod util;

pub use self::config::create_mcp_server;
pub use self::registry::trust_project_mcp;
pub use self::types::{LocalServerSpec, ProjectMcpBundle, RemoteServerSpec, ServerSpec};
#[allow(unused_imports)]
pub use self::types::{McpCallResult, McpRegistry, McpStartupStatus, McpToolSpec};

const ENV_MCP_SERVERS: &str = "GOLDBOT_MCP_SERVERS";
const ENV_MCP_SERVERS_FILE: &str = "GOLDBOT_MCP_SERVERS_FILE";
const ENV_MCP_DISCOVERY_TIMEOUT_MS: &str = "GOLDBOT_MCP_DISCOVERY_TIMEOUT_MS";
const DEFAULT_MCP_SERVERS_FILENAME: &str = "mcp_servers.json";
const DEFAULT_MCP_DISCOVERY_TIMEOUT_MS: u64 = 3000;

// Global MCP config files relative to $HOME. GoldBot's own file is checked first.
const GLOBAL_MCP_CONFIG_FILES: &[&str] = &[
    ".goldbot/mcp_servers.json",
    ".kiro/settings/mcp.json",
    ".config/opencode/opencode.json",
    ".gemini/settings.json",
    ".claude/claude_desktop_config.json",
];

// Global TOML config files relative to $HOME (each parsed separately).
const GLOBAL_TOML_CONFIG_FILES: &[&str] = &[".codex/config.toml"];

// Project-local MCP config files (searched from cwd up to git root).
const LOCAL_MCP_CONFIG_FILES: &[&str] =
    &[".kiro/settings/mcp.json", "mcp.json", "mcp_servers.json"];
// Keep this aligned with https://modelcontextprotocol.io/specification/versioning
const MCP_PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_OUTPUT_CHARS: usize = 12_000;
const MAX_MCP_TOOLS: usize = 64;
