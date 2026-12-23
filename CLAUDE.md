# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```bash
# Build (debug)
cargo build

# Build (release)
cargo build --release

# Run
cargo run

# Run with predefined task
GOLDBOT_TASK="整理当前目录的大文件" cargo run

# Run tests
cargo test

# Run a single test
cargo test <test_name>

# Check without building
cargo check

# Lint
cargo clippy
```

## Architecture

GoldBot is a **cross-platform TUI agent** built with Rust that uses LLMs to automate shell command execution. It features a ReAct (Reasoning-Acting) loop, streaming responses with native thinking support, MCP (Model Context Protocol) integration, and a GE (Golden Experience) supervision mode for structured development workflows.

### Execution Flow

`main.rs` owns the main event loop. The `App` struct holds all runtime state including message history, MCP registry, skills, and todo items. The loop processes:

1. **LLM streaming responses** via `LlmWorkerEvent` channels (separate `Delta` and `ThinkingDelta` streams)
2. **Keyboard/paste input** via `handle_key` and `handle_paste`
3. **MCP discovery** refreshes the available function schemas asynchronously
4. **GE mode events** via `drain_ge_events`

When a task starts (`start_task` in `agent/executor.rs`):
1. `maybe_flush_and_compact_before_call()` - summarizes older messages when the context budget runs low
2. The provider separates `content`, reasoning fields and indexed `tool_calls` in the stream.
3. `process_llm_result()` parses response via `parse_llm_response()` from `agent/react.rs`
4. The executor handles validated calls in order and returns `tool` messages. A text-only reply completes the task.
5. For shell commands: `assess_command()` classifies as Safe/Confirm/Block

### Module Map

| Module | Purpose |
|---|---|
| `src/main.rs` | Entry point, event loop, `App` struct, async LLM worker spawning |
| `src/types.rs` | `Event`, `LlmAction`, `TodoItem`, `Mode`, `TodoStatus`, GE-related enums |
| `src/agent/react.rs` | System prompts, batch validation and tool result pairing |
| `src/agent/protocol.rs` | Native function declarations and JSON argument validation |
| `src/agent/executor.rs` | Core step lifecycle: `start_task`, `process_llm_result`, command execution, context compaction |
| `src/agent/LLMProvider/mod.rs` | `Message` type, HTTP client with proxy support, `chat_stream_with()` for streaming API calls |
| `src/tools/shell.rs` | Command execution (bash on Unix, PowerShell on Windows), command classification (Read/Write/Update/Search/Bash) |
| `src/tools/safety.rs` | `assess_command()` - three-tier risk: Block (dangerous), Confirm (destructive), Safe (read-only) |
| `src/tools/mcp.rs` | MCP server discovery (stdio), tool registration, execution, `model_tools()` |
| `src/tools/web_search.rs` | DeepSeek integration for internet search |
| `src/tools/skills.rs` | Skill discovery from `~/.goldbot/skills/*/SKILL.md` |
| `src/paths.rs` | Shared data directory and display paths |
| `src/session/` | Shared TUI, CLI and ACP session lifecycle, settings, history, context and storage |
| `src/agent/turn.rs` | Shared turn submission, pending questions and completion |
| `src/memory/project.rs` | Workspace-specific project notes and retrieval |
| `src/ui/screen.rs` | TUI rendering, event emission, status bar |
| `src/ui/format.rs` | Markdown rendering, event formatting |
| `src/ui/input.rs` | Keyboard and paste handling |
| `src/ui/ge.rs` | GE mode-specific UI rendering |
| `src/consensus/engine.rs` | GE mode state management, interview flow (Purpose/Rules/Scope) |
| `src/consensus/evaluate.rs` | Multi-model evaluation (Claude → Codex → GoldBot review) |
| `src/consensus/external.rs` | External LLM API calls for GE workflow |
| `src/consensus/model.rs` | `Consensus`, `AuditEvent` data structures |
| `src/consensus/audit.rs` | JSONL audit logging to `GE_LOG.jsonl` |

### LLM Response Format

The Chat Completions request carries `tools` separately from the system prompt. A typical assistant message looks like this.

```json
{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"glob","arguments":"{\"pattern\":\"**/*.rs\"}"}}]}
```

Parse only `tool_calls[].function.arguments` as tool inputs. Keep the original calls and append one `role: "tool"` response per `tool_call_id`, including denials and interruptions. Validate a full batch before dispatch. Any blocking call must be last. Treat assistant text as progress alongside calls or as the final answer when no calls are present. Keep private reasoning out of saved sessions.

### Memory System

- Use `SessionManager` and `Session` for every conversation. See [the shared session guide](docs/session.md).
- Save visible history and model context separately in `sessions/<uuid>.json` under the GoldBot data directory.
- Project notes live in `memory/<project-key>/MEMORY.md`. When enabled, the terminal includes up to five relevant notes in a new task.
- Preserve complete call/result batches when summarizing older messages. Keep the original transcript for replay.

### GE (Golden Experience) Mode

Supervision mode for structured development:

1. **Interview** (if no `CONSENSUS.md`): Three questions (Purpose/Rules/Scope)
2. **Todo Planning**: LLM generates 8-12 granular steps
3. **Execution**: Claude executes → Codex optimizes → GoldBot reviews
4. **Auto-commit**: Git commits after each Todo (excludes `GE_LOG.jsonl`)
5. **Audit log**: All operations logged to `GE_LOG.jsonl`

Trigger with `GE` prefix in input.

### Keybindings

| Key | Action |
|---|---|
| `Ctrl+C` | Quit |
| `Ctrl+D` | Toggle detail/collapsed view |
| `Tab` | Toggle native thinking ON/OFF |
| `↑` / `↓` | Navigate menus |
| `Enter` | Confirm selection |
| Type characters | Enter custom input in question menu |
| `Esc` | Exit input mode |

### Environment Variables

| Variable | Required | Default | Purpose |
|---|---|---|
| `BIGMODEL_API_KEY` | Yes | — | GLM API key |
| `BIGMODEL_CODING_BASE_URL` | No | `https://open.bigmodel.cn/api/coding/paas/v4` | GLM coding endpoint |
| `BIGMODEL_MODEL` | No | `glm-5` | Model name. Supports `glm-5`, `glm-5.1`, `glm-5.2`, and `glm-5v-turbo` |
| `DEEPSEEK_API_KEY` | No | — | DeepSeek API key for chat and web search |
| `GOLDBOT_TASK` | No | — | Predefined task on startup |
| `GOLDBOT_MCP_SERVERS` | No | — | MCP config JSON |
| `GOLDBOT_MCP_SERVERS_FILE` | No | `~/.goldbot/mcp_servers.json` | MCP config path |
| `HTTP_PROXY` | No | — | HTTP proxy |
| `API_TIMEOUT_MS` | No | — | Request timeout |

Config stored at `~/.goldbot/.env` (auto-created from template on first run).

## 代码排版规则

- 不要把函数竖着写，比如。除非名字特别长
  pub fn build_sub_agent_prompt(
    custom_prompt: Option<&str>,
    role: Option<&BuiltinRole>,
    base_prompt: &str,
