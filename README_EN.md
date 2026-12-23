# GoldBot - AI Terminal Automation Agent

A cross-platform TUI Agent built with Rust that automatically plans and executes shell commands via LLM to complete tasks.

[简体中文版](README.md)

## Features

- **ReAct Loop**: Think → Act → Observe → Think again — supports shell / plan / question / web_search / MCP actions
- **Three-Level Safety**: Safe/Confirm/Block, heredoc content is never misidentified
- **File Diff**: Automatically compares file content before/after command execution, line-numbered red/green highlighting
- **Real-time TUI**: Streamed thinking process, collapsed by default after completion
- **Native Deep Thinking**: Tab key toggles API-level `reasoning_content` stream
- **Auto Context Compaction**: Summarizes old messages when threshold is reached
- **Persistent Memory**: Short-term (daily) + long-term (auto-extracted preferences), injected into every request
- **MCP Tools**: Auto-discover and expose MCP tools as `mcp_<server>_<tool>`
- **Web Search** with DeepSeek returns live web sources and snippets
- **Skills System**: Auto-discovers skills from `~/.goldbot/skills/` and injects them into the system prompt
- **@ File Attachment**: Type `@` in the input box to search and attach files — they are sent with the message to the LLM
- **Slash Commands**: Type `/` to open the picker for built-in and user-defined commands
- **GE Golden Experience**: Multi-model collaboration (Claude executes → Codex optimizes → GoldBot validates), auto git commit
- **Cross-Platform**: macOS/Linux (bash) / Windows (PowerShell)

## Installation

### macOS / Linux

```bash
# One-line install (recommended)
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash

# Install from source
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash -s -- --source
```

### Windows (PowerShell)

```powershell
irm "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1" | iex
```

### Manual Download

- macOS Intel: `goldbot-v*-macos-x86_64.tar.gz`
- macOS Apple Silicon: `goldbot-v*-macos-aarch64.tar.gz`
- Linux x86_64: `goldbot-v*-linux-x86_64.tar.gz`
- Windows x86_64: `goldbot-v*-windows-x86_64.zip`

### Build from Source

```bash
cargo install --git https://github.com/GOLDhjy/GoldBot.git
```

## Usage

```bash
goldbot
```

### CLI Arguments

| Flag | Description |
|---|---|
| `acp` | Run as an [ACP Agent](#acp) over standard input and output |
| `-p <message>` / `--prompt <message>` | Send an initial chat message on startup without manual input |
| `-y` / `--yes` | Start in Yolo mode and auto-run all Confirm-level commands (Block-level commands are still rejected) |

```bash
# Send a message on startup (Confirm commands still require approval)
goldbot -p "clean up large files in the current directory"

# Interactive mode with Yolo mode for Confirm commands
goldbot -y

# Fully automated: auto-send message + Yolo mode command execution
goldbot -p "clean up large files in the current directory" -y
```

### ACP

GoldBot implements [Agent Client Protocol v1](https://agentclientprotocol.com/protocol/v1/overview) for clients that launch a local agent over stdio. The client starts `goldbot acp` and manages the process. Standard output carries only JSON-RPC messages. Running the command directly in a terminal waits for protocol input.

1. Run `cargo build --release --locked` in this repository. Replace `command` below with the absolute path to `target/release/GoldBot.exe` on Windows or `target/release/GoldBot` on macOS and Linux.
2. Configure your model and credentials in `~/.goldbot/.env` or the GoldBot process environment. If `GOLDBOT_MEMORY_DIR` is set, GoldBot reads `.env` from that directory. Keep credentials out of the repository. The editor's model settings do not automatically apply to GoldBot.
3. Merge GoldBot into your client's existing `agent_servers` and select it in the chat panel. Try “Read the README and summarize this project” in Plan mode.

#### [Zed](https://zed.dev/docs/ai/external-agents#custom-agents)

Open Agent Settings → External Agents → Add Custom Agent and add the following entry.

```json
{
  "agent_servers": {
    "GoldBot": {
      "type": "custom",
      "command": "/path/to/GoldBot/target/release/GoldBot",
      "args": ["acp"]
    }
  }
}
```

#### [JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html)

Choose Add Custom Agent in AI Chat to edit `~/.jetbrains/acp.json`.

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "GoldBot": {
      "command": "/path/to/GoldBot/target/release/GoldBot",
      "args": ["acp"]
    }
  }
}
```

#### Per-session models and thinking levels

Clients that support [ACP session configuration](https://agentclientprotocol.com/protocol/v1/session-config-options) can select a model, thinking level and mode (`agent` or `plan`) independently for each session. Changes apply to the next model call, including later steps of the same turn and subagent calls. Requests already in flight keep their settings. GoldBot restores saved selections on load and uses local defaults for older sessions.

| Model | Available `thought_level` values | ACP default |
|---|---|---|
| DeepSeek | `off`, `low`, `high`, `max` | `DEEPSEEK_EFFORT`, defaults to `high` |
| GLM | `low`, `high`, `max` | `BIGMODEL_EFFORT`, defaults to `high` |
| MiMo, standard Kimi endpoint | `off`, `on` | `off` |
| MiniMax, Kimi Coding endpoint | Option omitted | Provider controlled |

To preview settings, call `session/options` with an absolute `cwd` and, for an existing session, its `sessionId`. Both `session/new` and `session/load` return `configOptions`. To set initial values, pass the model first and then the thinking level in `configOptions`, for example `[{"configId":"model","value":"deepseek/deepseek-v4-pro"},{"configId":"thought_level","value":"max"}]`.

For an open session, send the following requests in order, substituting the actual session ID and a model ID from the available options. Refresh the UI with the full `configOptions` list in each response. GoldBot keeps the current thinking level when supported and otherwise uses the new model's default.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"model","value":"deepseek/deepseek-v4-pro"}}
{"jsonrpc":"2.0","id":2,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"thought_level","value":"max"}}
```

The model list uses providers with locally configured keys. Manage credentials, endpoints and global defaults locally and restart the agent after changing them. Session choices leave `.env` untouched. If a saved model or key is no longer available, open the session and select another model to continue.

#### Sessions and permissions

- GoldBot supports text, resource links, streamed replies, plans, tool status, file diffs and cancellation. Links are references and are never downloaded automatically. File tools use on-disk content, so save editor buffers before asking GoldBot to read them.
- Plan mode allows read-only analysis. In Agent mode, file edits, shell commands, project checks, web searches, memory writes and MCP tool calls each require approval. Blocked commands remain unavailable. Subagents can only perform read-only analysis.
- The client supplies an absolute workspace path as `cwd`. Native file tools stay within that workspace. Review commands and MCP servers carefully because they run with your local user permissions. GoldBot starts only client-supplied stdio MCP servers for tool discovery when opening a session. Use absolute executable paths.
- Sessions run independently with one active turn per session. Clients can list, load and close sessions. Closing keeps history and loading never reruns tools. History is stored as plain JSON under `~/.goldbot/acp/sessions/` or `$GOLDBOT_MEMORY_DIR/acp/sessions/`. Protect these files as they may contain prompts, tool inputs and outputs, and file diffs.

### Keyboard Shortcuts

| Key | Context | Action |
|---|---|---|
| `Ctrl+C` | Anywhere | Exit |
| `Ctrl+D` | After task completes | Collapse/expand details |
| `Tab` | Outside menu | Toggle deep thinking ON/OFF |
| `Shift+Tab` | Outside menu | Cycle assist mode (agent / Yolo / plan) |
| `@` | Empty input box | Open file attachment picker |
| `/` | Empty input box | Open slash command picker |
| `↑/↓` | Menu / picker mode | Move selection |
| `Enter` / `Tab` | Picker mode | Confirm selection |
| Type any char | Question menu | Enter free-text input mode |
| `Esc` | Input focused | Unfocus / cancel picker / return to menu |

### Confirmation Menu (risky commands)

Shown when a Confirm-level command is about to run:

1. Execute
2. Skip
3. Abort
4. Note — add an instruction before retrying

### Question Menu (LLM asks user)

Shown when the LLM uses the `question` tool. Options are decided by the LLM. The last option is typically `✏ Custom input` — select it or just start typing to enter free-text mode.

### Automatic verification and repair

Before delivering a result, GoldBot runs `cargo fmt --check`, `cargo check`, then `cargo test` if the workspace root contains `Cargo.toml` and the task changed any `*.rs`, `Cargo.toml`, `Cargo.lock`, `.cargo/config`, `.cargo/config.toml`, `rust-toolchain`, or `rust-toolchain.toml` file. Checks stop at the first failure. The agent uses the log to fix the problem, then restarts the checks from the beginning. After two unsuccessful repair attempts by default, the final answer opens with the failure details. Plan mode skips verification.

For other languages, define commands in `.goldbot/verify.toml` at the workspace root. Custom commands replace the built-in checks and run whenever GoldBot detects file changes in the workspace during the task.

```toml
commands = ["npm run lint", "npm test"]
max_repairs = 2
```

- You can also put the same TOML in a fenced code block labeled `goldbot-verify` in the root `AGENTS.md`. GoldBot loads settings at task start. If `.goldbot/verify.toml` exists, it takes precedence and the two sources are never merged.
- Set `max_repairs` from 0 to 5. Use 0 for a single check run or `enabled = false` to disable verification. Each command times out after 120 seconds by default. Set `GOLDBOT_CMD_TIMEOUT` to change this limit.
- **Use verification only in trusted projects.** Builds and tests can execute project code. Interactive sessions ask for approval before each custom command. Automatic approval requires an explicit `-y` flag and active Yolo mode. Blocked commands are always rejected. Headless sessions skip checks that require confirmation and report why.
- With `-p`, a failed or incomplete check returns a nonzero exit code. Disabled or inapplicable checks leave the exit code unchanged.
- Shell, MCP and subagent changes are detected by file size and modification time. Each snapshot covers up to 20,000 files and excludes the root `.git` and `target` directories.

## @ File Attachment

Type `@` in an empty input box to open the file picker:

- Continue typing to filter by filename (case-insensitive)
- `↑/↓` to navigate, `Enter` or `Tab` to attach the selected file
- `Esc` or backspace over `@` to cancel
- Multiple files can be attached; each appears as `@path/to/file` in the input
- On submit, absolute paths are appended to the message so the LLM can reference them

Search covers the current workspace, automatically skipping `.git`, `target`, `node_modules`, etc.

## File edits and undo

Each agent must use `read` before replacing an existing file with `write` or editing lines with `update`. If the content changes, the agent must read it again. GoldBot writes a temporary file in the same directory before replacing the original. Creating a file requires hard-link support to prevent overwriting a concurrent creation.

GoldBot rejects truncated replies and incomplete edit arguments and retries up to twice in a row. Only a complete, explicitly empty body can clear a file or delete lines.

After the task finishes, use `/undo` before starting another task. Review the files to restore or remove, press Down and Enter to confirm, or Esc to cancel. Undo stops if the files have changed. It covers the current task's native `write` and `update` edits by the main agent and subagents. Shell, MCP and external changes are outside its scope. Starting a task, clearing or switching sessions, or exiting clears the in-memory history.

## Slash Commands

Type `/` in an empty input box to open the command picker. Type to filter, `↑/↓` to navigate, `Enter` to run.

### Built-in Commands

| Command | Description |
|---|---|
| `/help` | Show keyboard shortcuts and available commands |
| `/clear` | Clear conversation history and start fresh |
| `/compact` | Immediately truncate context, keeping the last 18 messages |
| `/undo` | Preview and undo the current task's native file edits |
| `/memory` | View current long-term and short-term memory |
| `/thinking` | Toggle native Thinking mode (same as Tab) |
| `/model` | Select the LLM backend, model, and supported thinking effort |
| `/skills` | List all discovered Skills |
| `/mcp` | List all registered MCP tools and their status |
| `/status` | Show workspace, model, Thinking state, and other config |

### User-Defined Commands

Create a command file at `~/.goldbot/command/<name>/COMMAND.md`:

```markdown
---
name: my-cmd
description: What this command does
---

Template content — placed into the input box for editing before submit
```

The directory name must match the `name` field. Only letters, digits, and hyphens are allowed in `name`.

## GE Golden Experience

GE (Golden Experience) is a continuous supervisor mode for development tasks. The execution pipeline is fixed: **Claude executes → Codex checks/optimizes → GoldBot read-only validates**. A git commit is created automatically after each todo passes validation.

### Commands

| Command | Description |
|---|---|
| `GE <goal>` | Enter GE mode; triggers 3-question bootstrap if no `CONSENSUS.md` |
| `GE` | Enter GE mode; loads existing `CONSENSUS.md` directly |
| `GE replan` | Regenerate todo plan from current consensus |
| `GE exit` | Leave GE mode |

### Interview Phase

When entering GE mode for the first time (no `CONSENSUS.md`), GoldBot runs a structured interview:

1. **Purpose** — the core goal of this development session
2. **Rules** — coding standards, tech stack, testing requirements, etc.
3. **Scope** — task boundaries: what's in and what's out

`CONSENSUS.md` is generated automatically in the project root upon completion.

### Todo Plan

After consensus is established, the LLM generates 8–12 fine-grained steps. Each step progresses Pending → Running → Done, shown in real-time in the TUI sidebar.

### Audit Log

All GE operations are appended to `GE_LOG.jsonl` in the project root. This file is automatically excluded from git commits.

## MCP Integration

Default config path: `~/.goldbot/mcp_servers.json` — compatible with OpenCode config format.

```json
{
  "mcp": {
    "context7": {
      "type": "local",
      "command": ["npx", "-y", "@upstash/context7-mcp"],
      "enabled": true
    }
  }
}
```

You can also override with the `GOLDBOT_MCP_SERVERS` environment variable (same JSON format).

On startup, GoldBot runs `tools/list` to discover tools and exposes them as `mcp_<server>_<tool>`.

### Config Fields

| Field | Required | Default | Description |
|---|---|---|---|
| `type` | No | `local` | Only `local` (stdio) is supported |
| `command` | Yes | — | Command and arguments array |
| `env` | No | `{}` | Environment variables for the server |
| `cwd` | No | current dir | Working directory for the server |
| `enabled` | No | `true` | Set to `false` to skip |

### Troubleshooting

- `Failed to load MCP tools...`: verify the command array runs locally and the server supports stdio MCP
- `unknown MCP tool`: restart and check `enabled` and dependency installation
- Argument errors: `<arguments>` must be a JSON object, not an array or plain text

## Skills

Create skill files at `~/.goldbot/skills/<name>/SKILL.md`. They are auto-discovered at startup and injected into the system prompt. You can also ask GoldBot to create one, or have it fetched automatically from Claude / Codex:

```
Help me create a skill for organizing PDF files
```

```markdown
---
name: pdf
description: Organize and process PDF files
---

# Skill content (free-form Markdown)
```

## Environment Variables

Config is stored at `~/.goldbot/.env` — auto-created from template on first run.

| Variable | Required | Default | Description |
|---|---|---|---|
| `BIGMODEL_API_KEY` | No | — | BigModel API key; configure at least one provider key |
| `DEEPSEEK_API_KEY` | No | — | DeepSeek API key for chat and the built-in `web_search` tool |
| `LLM_PROVIDER` | No | Auto-detected | Explicit provider: `glm`, `kimi`, `mimo`, `deepseek`, or `minimax` |
| `DEEPSEEK_BASE_URL` | No | `https://api.deepseek.com` | DeepSeek API base URL for chat and web search |
| `DEEPSEEK_MODEL` | No | `deepseek-flash` | API model name: `deepseek-flash` or `deepseek-v4-pro`; legacy `deepseek-v4-flash` configurations automatically map to `deepseek-flash` |
| `DEEPSEEK_EFFORT` | No | API default `high` | Thinking effort: `low`, `high`, or `max`; Tab toggles thinking mode |
| `DEEPSEEK_CONTEXT_WINDOW_TOKENS` | No | `1000000` | Estimated DeepSeek context budget |
| `BIGMODEL_CODING_BASE_URL` | No | `https://open.bigmodel.cn/api/coding/paas/v4` | GLM Coding API base URL |
| `BIGMODEL_MODEL` | No | `glm-5` | Model name. Supports `glm-5`, `glm-5.1`, `glm-5.2`, and `glm-5v-turbo` |
| `GOLDBOT_TASK` | No | — | Task to run immediately on startup |
| `GOLDBOT_MCP_SERVERS` | No | — | MCP config JSON (overrides file) |
| `GOLDBOT_MCP_SERVERS_FILE` | No | `~/.goldbot/mcp_servers.json` | MCP config file path |
| `HTTP_PROXY` | No | — | HTTP proxy |
| `API_TIMEOUT_MS` | No | `60000` for web search | Request timeout in milliseconds |

Set `DEEPSEEK_API_KEY` in `~/.goldbot/.env` to enable built-in web search. The tool uses `deepseek-flash` with any chat model. If you override `DEEPSEEK_BASE_URL`, the server must support `deepseek_web_search`. DeepSeek charges for model tokens and waives the server-side search fee. [DeepSeek web tools documentation](https://api-docs.deepseek.com/guides/web_tools/)

### Using DeepSeek V4.1 Flash

**DeepSeek-V4.1-Flash-1017**, updated on October 17, 2026, uses the official API model name `deepseek-flash`. This name follows the latest official Flash version; see the [DeepSeek change log](https://api-docs.deepseek.com/updates/). Set the following in `~/.goldbot/.env`:

```dotenv
LLM_PROVIDER=deepseek
DEEPSEEK_API_KEY=your_deepseek_api_key_here
DEEPSEEK_MODEL=deepseek-flash
DEEPSEEK_EFFORT=high
```

After startup, open `/model` → `DeepSeek`. The menu shows only `DeepSeek-V4.1-Flash` and `DeepSeek-V4-Pro`, using the API names `deepseek-flash` and `deepseek-v4-pro`, respectively. Select a model, then choose its thinking effort. Press Tab to toggle thinking mode. Legacy `deepseek-v4-flash` configurations automatically map to `deepseek-flash` and no longer appear as a separate menu option.

Without `LLM_PROVIDER`, detection checks Kimi first. If no Kimi key is present, a configured `BIGMODEL_API_KEY` selects GLM; otherwise, detection checks DeepSeek, MiniMax, then Mimo. Set `LLM_PROVIDER=deepseek` explicitly when multiple keys are configured.

## Technical Details

### ReAct Flow

```text
User input → start_task() → LLM call → process_llm_result()

  ├─ shell      → execute_command()
  │     ├─ Safe    → Execute directly, capture before/after diff
  │     ├─ Confirm → Show confirmation menu
  │     └─ Block   → Show blocked command, return error to LLM
  ├─ web_search → DeepSeek → return web sources and snippets, continue loop
  ├─ plan       → Render markdown plan
  ├─ question   → Show option menu, wait for user answer
  ├─ mcp_*      → Call MCP server
  └─ final      → Save memory → collapse display → done
```

### Safety Assessment

```text
Block:   sudo, format, diskpart, fork bomb (:(){:|:&};:)
Confirm: rm, mv, cp, git commit/push/reset, curl, wget, sed -i, > file
Safe:    ls, cat, grep, git status/log/diff, read-only heredoc, other read-only ops
```

Heredoc body content is never evaluated — only the outer command is assessed.

### Memory

- **Short-term**: `~/.goldbot/memory/YYYY-MM-DD.md` — daily log
- **Long-term**: `~/.goldbot/MEMORY.md` — preferences and rules, auto-deduplicated
- **Injection**: loaded once at startup — last 30 long-term entries + 2 days of short-term memory, embedded into the System Prompt
- **Compaction**: when messages exceed 48, older ones are summarized, keeping the last 18

### Project Structure

```
src/
├── main.rs              # Entry point + event loop + App state
├── types.rs             # Core type definitions
├── agent/
│   ├── react.rs         # System prompt + XML response parsing
│   ├── executor.rs      # start_task → process → execute → finish
│   └── provider.rs      # LLM HTTP + SSE streaming
├── tools/
│   ├── shell.rs         # Command execution, classification, diff capture
│   ├── safety.rs        # Risk assessment (Safe/Confirm/Block)
│   ├── mcp.rs           # MCP server discovery and invocation
│   ├── web_search.rs    # DeepSeek web search
│   ├── skills.rs        # Skills loading
│   └── command.rs       # Slash command definitions and discovery
├── memory/
│   ├── store.rs         # Memory read/write
│   └── compactor.rs     # Context compaction
├── ui/
│   ├── screen.rs        # TUI screen management
│   ├── format.rs        # Event formatting and diff highlighting
│   ├── input.rs         # Keyboard and paste handling
│   └── ge.rs            # GE mode UI
└── consensus/
    ├── engine.rs        # GE engine: state machine, pipeline orchestration
    ├── evaluate.rs      # Validation: execution acceptance, done_when checks
    ├── external.rs      # External LLM interfaces (Claude / Codex)
    ├── subagent.rs      # 3-question generation, todo plan generation
    ├── model.rs         # Data models
    └── audit.rs         # Audit log
```

### Tech Stack

- Rust 2024 Edition
- Tokio (async runtime)
- crossterm (TUI)
- reqwest (HTTP)
- similar (diff computation)

## TODO

- ~~@ file attachment~~
- ~~Slash commands~~
- Syntax highlighting for code in diffs
