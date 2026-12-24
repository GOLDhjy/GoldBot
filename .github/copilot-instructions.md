# GoldBot — Copilot Instructions

GoldBot is a cross-platform Rust coding assistant with **one shared Agent core, multiple entrypoints (TUI, `-p` headless, ACP v1), and one unified session store**. See [README.md](../README.md#共享架构), [AGENTS.md](../AGENTS.md), and [docs/session.md](../docs/session.md) for the authoritative architecture guide.

## Build, Test & Lint

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo test --locked
cargo clippy --locked --all-targets --all-features
```

Run targeted suites during iteration:

```bash
cargo run                                    # launch TUI
cargo run -- acp                             # launch ACP v1 stdio process
cargo test --locked session::                # session core & concurrency tests
cargo test --locked --test acp               # cross-client & ACP integration tests
```

## Architecture & Module Map

Execution rules live in the core; frontends handle input, rendering, and authorization prompts; ACP only translates protocol messages. Never duplicate the execution loop, rebuild model context from display text, or manipulate session files outside `SessionManager` / `Session`.

| Area | Location |
| --- | --- |
| Terminal startup, key handling, rendering | `src/main.rs` (`App`) and `src/ui/` (`Screen`, `events.rs`, `session.rs`, `input/`) |
| ACP v1 protocol, capability negotiation, host requests | `src/acp/` (stdout is strictly JSON-RPC) |
| Host capabilities & execution policy | `src/agent/profile.rs` (`HostProfile`, `ExecutionPolicy`) |
| Shared session operations (clear, compact, undo, queue, thinking) | `src/agent/operations.rs` |
| Execution state, turn lifecycle & dual-drive runtime | `src/agent/state.rs` (`AgentState`), `turn.rs`, `runtime.rs` (`AgentRuntime`) |
| ReAct loop, tool protocol, batching, dispatch & approval | `src/agent/` (`engine.rs`, `protocol.rs`, `react.rs`, `batch.rs`, `executor.rs`, `dispatch.rs`, `approval.rs`) |
| LLM providers, vision, compaction, subagents, verification | `src/agent/` (`LLMProvider/`, `context.rs`, `sub_agent/`, `dag.rs`, `verification/`) |
| Unified sessions, locking, project memory, tools | `src/session/`, `src/memory/project.rs`, `src/tools/` |

### Execution & Session Model

- **Dual-drive core**: TUI drives `AgentRuntime` via `poll` and `advance`; async hosts (ACP and in-process hosts) implement `Host` and `Reviewer` and call `AgentRuntime::run_turn`. Core modules must not depend on `App`, `Screen`, `crossterm`, or the ACP SDK.
- **Turn lifecycle**: Validate user input with `TurnInput::new`, acquire the session write lock in `begin_turn`, enforce the 128-step main-agent budget in `advance`, drain running tools and subagents before `finish_turn`, and release the write lock only after committing.
- **Native tool calling & sequential batches**: Models invoke tools via structured JSON function calling (`src/agent/protocol.rs`, `src/agent/react.rs`). A single response may mix multiple tools; the core validates the whole batch first (retrying malformed arguments and logging metadata to `tool_retries.jsonl`), then checks permissions and executes items strictly in order. If `write` or `update` fails or is denied, remaining `write`/`update` calls in that batch are skipped.
- **Separate replay history and model context**: `HistoryEvent` (display replay) and `SessionContext` (next LLM request + pending question) are stored separately in `~/.goldbot/sessions/<uuid>.json` (protected by `.lock` and optimistic version checks). Replay never re-runs tools.
- **Modes & approvals**: New sessions default to `yolo` unless explicitly set; reopening preserves `agent` and `plan`, resets `yolo` to `agent`, and clears session approval memory. `plan` is read-only. Custom verification requires separate authorization. Additional directories, approval memory, MCP instances, undo stack, and background tasks never transfer across sessions/reopens.
- **Subagents & DAG**: Both dynamic subagents (`spawn_agent`) and DAG nodes (`sub_agent`) follow the current session mode (`plan` read-only; `agent`/`yolo` allow edits, shell, and web search). Subagents cannot delegate further, switch modes, or self-approve. Each agent tracks its own read file versions; ACP routes subagent approvals and writes serially through the main loop via `Manager`.

### Providers, Memory, MCP & Safety

- **Providers** (`src/agent/LLMProvider/`): `glm.rs` (`glm-5.4`), `kimi.rs`, `mimo.rs` (`mimo-v2.5-pro` default), `deepseek.rs` (`deepseek-flash` default), `minimax.rs` (`MiniMax-M2.5` default), plus `vision.rs` for image validation and model allowlist (`GOLDBOT_IMAGE_MODELS`).
- **Project memory** (`src/memory/project.rs`): Workspace-scoped long-term notes persisted at `<data_dir>/memory/<project-key>/MEMORY.md` (default `<data_dir>` is `~/.goldbot`, overridable via `GOLDBOT_MEMORY_DIR`).
- **Safety** (`src/tools/safety.rs`): Shell commands are classified into `Block`, `Confirm`, or `Safe`. `Block` commands are always rejected, including in `yolo` mode.
- **MCP** (`src/tools/mcp/`): Supports local stdio and remote Streamable HTTP servers. Local TUI reads `~/.goldbot/mcp_servers.json` (plus discovered configs); ACP connects only to client-provided servers.

## Key Conventions

- **Rust 2024**, default `rustfmt`, Chinese comments, keep short function signatures on one line where practical.
- Group imports in order: `std`, external crates, `crate::` modules. Place shared cross-module types in `src/types.rs`.
- Propagate errors with `?`, add boundary context without leaking secrets/tokens, keep Tokio tasks cancellable/drainable, and offload blocking work from async executor threads.
- Keep unit tests in nearby `#[cfg(test)]` modules using isolated temp directories. Cover cross-client behavior (success, denial, cancel, replay, reopen parity) in `tests/acp.rs`, `tests/acp/`, and `tests/acp/parity.rs`.
- Follow Conventional Commits (`feat:`, `fix:`, `refactor:`, `docs:`, `chore:`). Never commit `target/`, API keys, or runtime data.
