# GoldBot

[简体中文](README.md) · [Quick start](#quick-start) · [Download a release](https://github.com/GOLDhjy/GoldBot/releases) · [Goldesk](docs/goldesk.md) · [Sessions](docs/session.md) · [Developer guide](AGENTS.md)

GoldBot is a cross-platform coding assistant written in Rust. Work in Goldesk or the terminal, run a single task from a script, or continue the same conversation in an editor through ACP. GoldBot can explore a project, edit files, run commands and checks, and delegate independent tasks to subagents.

## Shared architecture

**One agent core, multiple interfaces, one session store.** After finishing an edit in the terminal, you can close GoldBot, open the same session in your editor and ask for tests. Each process resumes the last committed turn by session ID.

```mermaid
flowchart TD
    T["Terminal TUI / single task -p"] --> C
    D["Goldesk · GPUI Kit desktop"] --> C
    W["Web (planned)"] -.-> G["Local web service (planned)"]
    G -.->|"Rust direct"| C
    I["Third-party editor"] --> A["goldbot-acp / goldbot acp · ACP v1 adapter"]
    A --> C
    subgraph Core["goldbot-core · UI-free and ACP-free core library"]
        C["CoreEngine / SessionHandle · CoreEvent / HistoryItem / SessionPolicy"] --> R
        P["HostProfile · interaction and execution policy"] --> R["AgentRuntime / AgentState"]
        R --> E["Models, approvals, safety, tools, MCP, checks and subagents"]
        R -->|"Start turns, record results, commit snapshots"| S["SessionManager / Session"]
    end
    S --> F[("Shared data directory · snapshots, metadata index, locks and project memory")]
```

Solid lines show existing integrations. [Goldesk](crates/goldesk/) links to [goldbot-core](crates/goldbot-core/) in process. Third-party editors use ACP. The dashed lines show the planned local web service.

- **To resume**, use the same workspace and data directory (`~/.goldbot` by default, configurable with `GOLDBOT_MEMORY_DIR`). [Session](crates/goldbot-core/src/session/) keeps visible history separate from the next model request. Replay never runs tools. Wait for active writes to finish and reopen a session if another process has updated it.
- **To run a turn**, the [terminal](crates/goldbot-cli/src/ui/), the [ACP adapter](crates/goldbot-acp/src/), and [Goldesk](crates/goldesk/) all connect through [CoreEngine](crates/goldbot-core/src/core/) / `SessionHandle`, backed internally by [AgentRuntime](crates/goldbot-core/src/agent/runtime.rs). Each open receives a fresh [SessionPolicy](crates/goldbot-core/src/core/policy.rs) (mapped internally to [HostProfile](crates/goldbot-core/src/agent/profile.rs)). Approval choices, grants for additional directories and running jobs stay with the original process.
- **Completion** follows a successful [turn commit](crates/goldbot-core/src/agent/turn.rs). Text can stream earlier. If saving fails, the terminal marks the reply as unsaved and restores the last committed context. Check any files already changed in the workspace separately.
- **To add a feature**, put execution rules and [shared session operations](crates/goldbot-core/src/agent/operations.rs) in the core. Keep interaction and rendering in the UI and protocol translation in ACP. Use session APIs instead of reading session files directly or rebuilding model requests from displayed text. See the [developer guide](AGENTS.md), [integration notes](docs/session.md), and [core architecture](docs/core-architecture.md).

## Quick start

The terminal app `goldbot` and desktop app `goldesk` install and update together. The online commands below target the latest public release. Older releases contain only the terminal client.

**Windows x64 offline installation**  Choose one download.

- **Setup wizard**  Double-click the file ending in `-Setup.exe`. Choose the installation folder and desktop and Start menu shortcuts. You can launch Goldesk on the last page. Setup installs for the current user. Uninstalling from Windows Settings keeps your configuration and sessions.
- **ZIP**  Extract the archive and double-click `goldesk.exe` to run it directly. To install, open PowerShell in the extracted folder and run `.\install.ps1`. Add `-NoShortcut` to skip both desktop and Start menu shortcuts.

Both installers default to `%USERPROFILE%\.goldbot\bin` and update your user PATH. Older releases may only offer a ZIP. For an offline installation on macOS or Linux, run `bash ./install.sh` in the extracted folder.

**macOS (Apple Silicon) / Linux (x86_64)**

```bash
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash
```

**Windows PowerShell**

```powershell
irm "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1" | iex
```

**Build from source** with Rust 1.100.0 or later. The repository root is a virtual workspace. By default, `cargo run` launches Goldesk. The `goldbot-cli` package builds the `GoldBot` terminal executable. The `goldbot-acp` package can run independently.

```bash
cargo run -- --project .
cargo run -p goldbot-cli
cargo build --locked --release --workspace
```

The release binaries appear together in `target/release`. The Windows names end in `.exe`. Use `goldbot update` to check for updates.

**Desktop**  Run `goldbot gui` from a trusted project, or launch Goldesk directly and select a directory. In the Chinese interface, choose 设置 → 模型与凭据 to configure a provider and API key. The terminal and desktop share these settings. The conversation menu lets you copy a terminal command for resuming a saved session.

**Terminal**

1. Run `goldbot` in a trusted project directory. On first launch, GoldBot creates an `.env` template in `~/.goldbot/`.
2. Add at least one model provider’s API key, save the file and restart GoldBot. For DeepSeek, uncomment `DEEPSEEK_API_KEY` and enter your key. See the [configuration template](.env.example) for GLM, Kimi, MiMo and MiniMax.
3. Press `Shift+Tab` to switch to `plan` and ask “Read the README, identify the entry point and explain how to run the tests.” Switch to `agent` when you’re ready to edit files.

> **Goldesk preselects Full access and asks for confirmation on first use.** Full access lets Goldesk read and write files inside and outside the workspace and run commands under your OS account, and is intended for trusted tasks only. If declined, it defaults to approval mode and will not prompt automatically again. You can change the default permission and per-session permission memory in Settings → General (设置 → 通用). See [desktop permissions](docs/goldesk.md#文件访问与审批).
>
> The TUI, single-task runs and ACP retain their existing file boundaries and default to Yolo. Command safety checks and file version checks still apply.

### MiMo and per-model settings

MiMo defaults to `mimo-v2.6-pro`. The other presets are `mimo-v2.6-flash` and `mimo-v2.6-pro-ultraspeed` (requires access). All three support images and a 1M context window. The [Chat Completions API](https://mimo.mi.com/docs/zh-CN/api/chat/openai-api-post) supports thinking on or off. To enable thinking for new sessions, set `MIMO_EFFORT=on` in `~/.goldbot/.env`. Update or remove an old `MIMO_MODEL` pin and switch existing sessions in the model picker.

Goldesk, the terminal `/model` picker and ACP share the [offline catalog](docs/model-catalog.md) bundled with GoldBot. Legacy `models-dev.json` caches are ignored. To keep using an ID that appeared only in the old cache, enter and save it in Goldesk **Models & Credentials** or configure it locally. MiMo also accepts `MIMO_MODELS=Team/Chat,Team/Fast`.

Unknown IDs default to a 128,000-token window and text input. To add a model or override its capabilities, use its full ID in `models.toml` in the data directory and restart. The example below assumes a gateway that supports graded reasoning.

```toml
["mimo/Team/Chat"]
thinking = "graded"
context_window_tokens = 128000  # total input and output
max_input_tokens = 100000       # only if there is a separate input limit
max_output_tokens = 32000       # maximum per response
images = true
```

| `thinking` | Available settings |
| --- | --- |
| `server` | Omit thinking and effort parameters |
| `toggle` | off / on |
| `graded` | off / low / medium / high |
| `effort` | low / high / max |
| `effort_with_off` | off / low / high / max |

The switch uses `thinking.type`. Enabled strength levels also send `reasoning_effort`. Per-model context budgets override provider defaults. Global `GOLDBOT_CONTEXT_WINDOW_TOKENS` and `GOLDBOT_IMAGE_MODELS` take precedence.

**Generic OpenAI-compatible providers** Declare any OpenAI Chat Completions endpoint in the same `models.toml` with `[providers.<name>]`. Its models then appear in the Goldesk model menu, the ACP model list and via `LLM_PROVIDER=<lowercase name>`, using the same protocol implementation as the built-in providers; keys are still read from `.env` or the environment. Fields are strict: an unknown key rejects the whole `models.toml` and keeps the previous catalog.

```toml
[providers."my-gateway"]
base_url = "https://gateway.example.com/v1"   # base address, without /chat/completions
api_key_env = "MY_GATEWAY_API_KEY"            # variable holding the key in .env
models = ["gpt-4.1", "claude-sonnet-4"]       # listed in this order
context_window_tokens = 200000               # shared by every model
default_model = "claude-sonnet-4"             # optional, defaults to the first entry
thinking = "effort"                           # optional, defaults to server; same values as above

["my-gateway/gpt-4.1"]                        # per-model overrides still work
thinking = "toggle"
images = true
```

Names may contain letters, digits, `-` and `_` only and must not collide with a built-in provider (case-insensitive). For generic providers, `images` is off by default and has to be enabled per model.

## Terminal controls and cross-client sessions

| Action | Command or key |
| --- | --- |
| Run one turn, print the result and exit | `goldbot -p "Summarize the project structure"` |
| Switch modes | `Shift+Tab` cycles through Agent, Yolo and Plan. `-y` explicitly enables Yolo |
| Show help or the current session ID | `/help`, `/status` |
| Select a model or thinking level | `/model`. Press `Tab` to toggle thinking or local previews |
| Paste a screenshot | `F4` reads the clipboard image. `Ctrl+V` prefers text and may be intercepted by the terminal |
| Pick a file, command or skill | Type `@` or `/` in an empty input field |
| Interrupt a task or quit | `Esc`, `Ctrl+C` |
| Expand completed task details or inspect subagents | `Ctrl+D`, `Ctrl+G` |
| Start, reopen or delete a session | `/new`, `/Session`, `/delete-session` |
| Pin, archive or restore a session | Hover over a saved conversation in the Goldesk sidebar to pin or archive it. Open 已归档 at the bottom of the sidebar to restore it |
| Compact or clear model context while keeping history | `/compact`, `/clear` |
| View or disable project memory | `/memory` to view, `/nomemory` to disable for the whole project. Legacy `-M` does not enable access |

**Queue a follow-up**  Press Enter during a task to queue a message in the current terminal. After the task finishes and saves successfully, GoldBot handles follow-ups in order. If the turn needs an answer, is cancelled, fails, cannot be saved or reaches the 128-request limit, the terminal lists unsent messages for you to resubmit. After interrupting a task, wait for running tools to exit before continuing.

**Send a screenshot**  Check image support with `/status`. Take a screenshot and press `F4` at an idle prompt. Once `[图片]` appears, add a question or press Enter to send the image on its own. Press Backspace immediately after the marker to remove the image. GoldBot encodes clipboard images as PNG. See [Attachments and models](#attachments-and-models) for size limits. `@` references file paths only. Queued messages, interjections and new input via `-p` accept text only.

Point the terminal, desktop and editor at **the same workspace and data directory** to continue a conversation. List sessions first, then replace `SESSION_ID` with the ID you want.

```bash
goldbot --list-sessions
goldbot gui --session SESSION_ID
goldbot --session SESSION_ID
goldbot --session SESSION_ID -p "Continue the previous analysis"
```

In the editor, find the same ID with `session/list` and open it with `session/load`. Each session runs one turn at a time. Reopening restores the model, thinking level and any unanswered question. Agent and Plan keep their modes. Yolo reopens in Agent mode. Remembered approvals, denials and undo history do not carry over. If you switch providers, subsequent requests send the current context to the new provider.

**Data and privacy**  Set `GOLDBOT_MEMORY_DIR` to override the default data directory, `~/.goldbot/`. Project notes live in `memory/<project-key>/MEMORY.md`. Goldesk supports [saving notes from messages, jumping back to their source, replacing and invalidating entries](docs/goldesk.md#保存核对与更新项目记忆). Project memory is off by default; once enabled for a project in Goldesk Settings → Project Memory, the main model can use `memory_search`, `memory_add`, `memory_update` and `memory_invalidate` according to session mode, and all entry points retrieve entries via [pinned budgets and local relevance search](docs/session.md#项目记忆的范围和存储). Plaintext JSON files in `sessions/` can contain original images, unsaved editor text, tool arguments and file diffs. This history may remain after you compact the context or archive a session.

## ACP

Installed builds start the ACP process through the compatibility command `goldbot acp`: `%USERPROFILE%\.goldbot\bin\goldbot.exe` on Windows and `~/.local/bin/goldbot` on macOS / Linux, both added to PATH by the installer. It waits for JSON-RPC requests on standard input. Release bundles contain only `goldbot` and `goldesk`, not a standalone `goldbot-acp`; that executable is produced only when building from source (`cargo run -p goldbot-acp`, or run `target/release/goldbot-acp.exe` directly with an empty argument list `[]`). Both entry points use the same protocol implementation.

The [ACP v1](https://agentclientprotocol.com/protocol/v1/overview) examples below use the default install locations. Merge the relevant example into your existing settings and replace `<user>` with your user name, or with your chosen directory if you customized the install location; run `where.exe goldbot` on Windows or `which goldbot` elsewhere to confirm the path. GoldBot reads API keys from local environment variables or the `.env` file in its data directory.

**[Zed](https://zed.dev/docs/ai/external-agents#custom-agents)**  Add a custom agent under External Agents.

```json
{
  "agent_servers": {
    "GoldBot": { "type": "custom", "command": "C:/Users/<user>/.goldbot/bin/goldbot.exe", "args": ["acp"] }
  }
}
```

**[JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html)**  Add a custom agent in AI Chat and edit `~/.jetbrains/acp.json`.

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "GoldBot": { "command": "C:/Users/<user>/.goldbot/bin/goldbot.exe", "args": ["acp"] }
  }
}
```

On macOS / Linux, point `command` at `/Users/<user>/.local/bin/goldbot` or `/home/<user>/.local/bin/goldbot`. If you build from source, you can also point it at `target/release/goldbot-acp` (`goldbot-acp.exe` on Windows) with `args` set to `[]`.

- Clients can set the model, thinking level and mode (`yolo`, `agent`, `plan`) per session. Use `session/load` to replay history. If the client has a cached transcript, use `session/resume` to skip replay.
- Choose `plan` for read-only analysis. Choose `agent` to review file edits, shell commands, web searches, memory writes and MCP calls. Switching to `yolo` preserves remembered denials for the current session. Custom project checks still require separate approval.
- If the client supports file reads and writes, GoldBot can read and edit unsaved buffers. The editor handles undo. Search and project checks use files on disk, so save your changes first.
- If the client advertises `terminal`, approved commands and checks run in the editor’s terminal. Otherwise they run locally. Cancellation attempts to stop execution, but changes already made may remain. If the outcome of a client write or command is unclear, GoldBot will not retry it locally.
- **Subagents follow the session mode.** In both the terminal and ACP, `plan` limits subagents to reading files, searching, finding paths and loading skills. In `agent` and `yolo`, they can also edit files, run shell commands and search the web. ACP asks the client for permission in `agent` mode. The parent and its subagents share remembered decisions for the session. The TUI prompts for commands that need confirmation under local rules. Non-interactive runs skip those commands.
- Each agent tracks its own file versions. Assign different files to parallel workers when possible. If another agent or the user changes a file, the agent must read it again before editing. Clients that support `subagents` can show tool calls, result summaries and context usage for each child session.
- Within the same open session, related follow-ups can resume the original dynamic subagent, continuing with its messages, tool results or compaction summary. DAG task-graph nodes are released once the graph finishes. The Goldesk sidebar lets you inspect and copy each member's latest reply, while [continuation scope and retention limits](docs/session.md#模式与审批) are managed uniformly by the core.

### Attachments and models

You can send text, resource links, embedded text and images. GoldBot does not download links automatically. Embedded text resources have a combined limit of 256 KiB per turn, including URIs, MIME types and text.

Attach up to 4 PNG, JPEG or WebP images per turn. After Base64 decoding, each file can be up to 4 MiB and the total up to 8 MiB. The longest side is limited to 8192 pixels and the decoder can allocate up to 64 MiB. While images remain in context, you can select only vision models. Audio and embedded binary resources are unsupported.

The default vision models are `deepseek/deepseek-flash`, `glm/glm-5.4`, `kimi/kimi-k2.5`, `kimi/kimi-for-coding` and all three MiMo V2.6 presets. Set `GOLDBOT_IMAGE_MODELS` to a comma-separated list of model IDs to replace these defaults. An empty value disables images. Custom gateways must accept inline images via `image_url`.

## File edits and verification

- The model can mix available tools in one response, such as `read`, `search` and two `shell` calls. GoldBot handles each call in order, checking permissions and recording the result before starting the next call.
- GoldBot reads files before overwriting them and rechecks the version before writing. If a conflict occurs, inspect the file and read it again. In the terminal, `/undo` reverts only the current task’s built-in `write` and `update` edits. Use it before starting the next task. Shell and MCP changes are outside its scope.
- **Model-led checks.** In executable modes, both the parent agent and subagents share a single prompt instruction: “After making code changes, run necessary tests based on what actually changed.” Ordinary Q&A requires no test note. You can request specific checks or ask the model to skip tests. Core adds no checks or repair loop based on project type, including Rust.
- **Project verification.** To keep a fixed set of checks, list them in a nonempty `commands` array in `.goldbot/verify.toml` at the workspace root. Only when this file is absent does Core read a dedicated `goldbot-verify` fence in the root `AGENTS.md`. Core runs the commands in order before delivering the main answer if the task changed files. Set `max_repairs` to 0–5 to limit repair attempts after a failure (default 2). Set `enabled = false` to disable these rules.
- Enable project verification only in trusted workspaces. Project commands need separate approval even with `-y` or permission for the same shell command. Plan mode never runs commands. In `-p` mode, failed or incomplete project verification returns a nonzero exit code.

## Extensions

| Feature | Usage |
| --- | --- |
| Command templates | Put `Review error handling in $ARGUMENTS` in `commands/review.md` under the data directory. Run `/review src/agent`. |
| Skills | Define a skill in `skills/<name>/SKILL.md` under the data directory. List skills with `/skills`. |
| MCP | In Goldesk, use `/mcp` for a read-only view of the current session's server status. Open Settings → MCP servers to manage the project's `mcp_servers.json` and search the current session's servers and tools. In the terminal, configure local or remote servers in `~/.goldbot/mcp_servers.json` and list them with `/mcp`. ACP connects only to client-supplied stdio and Streamable HTTP servers. |
| Subagents | Run independent tasks in parallel with `spawn_agent`. Use `sub_agent` to schedule tasks with dependencies as a directed acyclic graph (DAG). `GOLDBOT_MAX_PARALLEL_AGENTS` defaults to 8 and accepts values from 1 to 32. |
| Waiting for workers | The parent can answer or ask questions while dynamic workers run. Results automatically wake a resting parent. Optional `wait_agent` calls wake on input or results and share a 60-second budget per batch. |
| File search | `glob` finds files by name and `search` searches text. Each call has a 30-second budget, adjustable with `GOLDBOT_SEARCH_TIMEOUT`. Set `path` directly to search a build output or Unreal Engine asset directory that is skipped by default. |
