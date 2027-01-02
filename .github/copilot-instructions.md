# GoldBot — Copilot Instructions

GoldBot is a cross-platform Rust coding assistant with **one shared Agent core (`crates/goldbot-core`), multiple entrypoints (TUI, `-p` headless, ACP v1, and the GPUI desktop client `goldesk`), and one unified session store**. See [README.md](../README.md#共享架构), [AGENTS.md](../AGENTS.md), [docs/session.md](../docs/session.md), and [docs/core-architecture.md](../docs/core-architecture.md) for the authoritative architecture guide.

## Build, Test & Lint

```bash
cargo fmt --all --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets --all-features
```

Run targeted suites during iteration:

```bash
cargo run                                          # launch Goldesk
cargo run -p goldbot-cli                           # launch TUI
cargo run -p goldbot-acp                           # standalone ACP v1 stdio process
cargo run -p goldbot-cli -- acp                    # compatibility entry point
cargo test --locked -p goldbot-acp                 # protocol and standalone process tests
cargo test --locked -p goldbot-core session::      # session core & concurrency tests
cargo test --locked -p goldbot-cli --test acp      # cross-client & ACP integration tests
```

## Architecture & Module Map

Execution rules live in the core; frontends handle input, rendering, and authorization prompts; ACP only translates protocol messages. Never duplicate the execution loop, rebuild model context from display text, or manipulate session files outside `SessionManager` / `Session`.

| Area | Location |
| --- | --- |
| Terminal startup, key handling, rendering | `crates/goldbot-cli/src/main.rs` (`App`) and `crates/goldbot-cli/src/ui/` (`Screen`, `events.rs`, `session.rs`, `input/`) |
| ACP v1 protocol, capability negotiation, host requests | `crates/goldbot-acp/src/` (stdout is strictly JSON-RPC) |
| Desktop window, session switching, messages, input & review | `crates/goldesk/src/` (GPUI Kit desktop client; see [docs/goldesk.md](../docs/goldesk.md)) |
| Release self-update library | `crates/goldbot-updater/src/` |
| Unified runtime-agnostic async facade (TUI, ACP, `goldesk`) | `crates/goldbot-core/src/core/` (`CoreEngine`, `SessionHandle`, `EventReceiver`, `CoreEvent`, `HistoryItem`, `SessionPolicy`) |
| Host capabilities & execution policy | `crates/goldbot-core/src/agent/profile.rs` (`HostProfile`, `ExecutionPolicy`) |
| Shared session operations (clear, compact, undo, queue, thinking) | `crates/goldbot-core/src/agent/operations.rs` |
| Execution state, turn lifecycle & internal runtime | `crates/goldbot-core/src/agent/state.rs` (`AgentState`), `turn.rs`, `runtime.rs` (`AgentRuntime`) |
| ReAct loop, tool protocol, batching, dispatch & approval | `crates/goldbot-core/src/agent/` (`engine.rs`, `protocol.rs`, `react.rs`, `batch.rs`, `executor.rs`, `dispatch.rs`, `approval.rs`) |
| LLM providers, vision, compaction, subagents, verification | `crates/goldbot-core/src/agent/` (`LLMProvider/`, `context.rs`, `sub_agent/`, `dag.rs`, `verification/`) |
| Unified sessions, locking, project memory, tools | `crates/goldbot-core/src/session/`, `memory/`, `tools/` |

### Execution & Session Model

- **Unified async facade**: TUI (`App` holds `CoreEngine`, `SessionHandle`, and `EventReceiver`, with no direct `AgentState` access or `Deref`), ACP (`goldbot-acp` / `goldbot acp`), and the GPUI desktop client `goldesk` all connect through `CoreEngine` / `SessionHandle`, backed internally by `SessionActor` and `AgentRuntime`. Core internal modules (`agent`, `memory`, `session`, `tools`) are `pub(crate)` and must not depend on `App`, `Screen`, `crossterm`, `gpui`, or the ACP SDK.
- **Turn lifecycle**: Validate user input with `TurnInput::new`, acquire the session write lock in `begin_turn`, enforce the 128-step main-agent budget in `advance`, drain running tools and subagents before `finish_turn`, and release the write lock only after committing.
- **Native tool calling & sequential batches**: Models invoke tools via structured JSON function calling (`crates/goldbot-core/src/agent/protocol.rs`, `crates/goldbot-core/src/agent/react.rs`). A single response may mix multiple tools; the core validates the whole batch first (retrying malformed arguments and logging metadata to `tool_retries.jsonl`), then checks permissions and executes items strictly in order. If `write` or `update` fails or is denied, remaining `write`/`update` calls in that batch are skipped.
- **Separate replay history and model context**: `HistoryEvent` (display replay) and `SessionContext` (next LLM request + pending question) are stored separately in `~/.goldbot/sessions/<uuid>.json` (protected by `.lock` and optimistic version checks). Replay never re-runs tools.
- **Modes & approvals**: Entry points select a `SessionPolicy` preset (`terminal_local`, `headless`, `interactive_local`, `desktop_interactive`, `unattended_readonly`, `acp_hosted`). Goldesk interactive sessions use `desktop_interactive`: local default permission preselects Full access (requiring first-time risk confirmation; declining falls back to approval mode), reopening preserves `plan` and explicit downgrades without restoring authorization from shared history or legacy auto-approve records, `plan` permits read-only inside/outside the workspace while blocking shell and `/undo`, and approval mode grants per-call or per-session directory access for external files while requiring one-time per-command approval for shell and project verification (blocking shell fallback after file denial). Terminal, `-p`, and ACP new sessions default to `yolo` unless explicitly set; reopening preserves `agent` and `plan`, resets `yolo` to `agent`, and clears session approval memory. Custom verification always requires separate authorization. Additional directories, approval memory, MCP instances, undo stack, and background tasks never transfer across sessions/reopens.
- **Subagents & DAG**: Both dynamic subagents (`spawn_agent`) and DAG nodes (`sub_agent`) follow the current session mode (`plan` read-only; `agent`/`yolo` allow edits, shell, and web search). Subagents cannot delegate further, switch modes, or self-approve. Each agent tracks its own read file versions; ACP routes subagent approvals and writes serially through the main loop via `Manager`.

### Providers, Memory, MCP & Safety

- **Providers** (`crates/goldbot-core/src/agent/LLMProvider/`): `glm.rs` (`glm-5.4`), `kimi.rs`, `mimo.rs` (`mimo-v2.6-pro` default), `deepseek.rs` (`deepseek-flash` default), `minimax.rs` (`MiniMax-M2.5` default), `catalog.rs` for model profiles and discovery, plus `vision.rs` for image validation and model allowlist (`GOLDBOT_IMAGE_MODELS`).
- **Project memory** (`crates/goldbot-core/src/memory/`): Off by default and gated by an explicit per-project user toggle at `<data_dir>/memory/<project-key>/access` (shared across Goldesk, TUI, `-p`, and ACP; legacy `-M` does not grant access). Workspace-scoped long-term notes live in `<data_dir>/memory/<project-key>/MEMORY.md` (default `<data_dir>` is `~/.goldbot`, overridable via `GOLDBOT_MEMORY_DIR`). When enabled, the main model (never subagents/DAG) receives four dedicated tools (`memory_search`, `memory_add`, `memory_update`, `memory_invalidate`; read-only `memory_search` in `plan` mode) and per-request retrieval combining pinned budgets with local BM25 relevance search.
- **Safety** (`crates/goldbot-core/src/tools/safety.rs`): Shell commands are classified into `Block`, `Confirm`, or `Safe`. `Block` commands are always rejected, including in `yolo` mode.
- **MCP** (`crates/goldbot-core/src/tools/mcp/`): Supports local stdio and remote Streamable HTTP servers. Local TUI reads `~/.goldbot/mcp_servers.json` (plus discovered configs); ACP connects only to client-provided servers.

## Key Conventions

- **Rust 2024**, default `rustfmt`, Chinese comments, keep short function signatures on one line where practical.
- Group imports in order: `std`, external crates, `crate::` modules. Place shared cross-module types in `crates/goldbot-core/src/types.rs`.
- Propagate errors with `?`, add boundary context without leaking secrets/tokens, keep Tokio tasks cancellable/drainable, and offload blocking work from async executor threads.
- Keep unit tests in nearby `#[cfg(test)]` modules using isolated temp directories. Cover cross-client behavior (success, denial, cancel, replay, reopen parity) in `crates/goldbot-cli/tests/acp.rs`, `crates/goldbot-cli/tests/acp/`, and `crates/goldbot-cli/tests/acp/parity.rs`.
- Follow Conventional Commits (`feat:`, `fix:`, `refactor:`, `docs:`, `chore:`). Never commit `target/`, API keys, or runtime data.
