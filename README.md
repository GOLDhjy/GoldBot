# GoldBot

[English](README_EN.md) · [快速开始](#快速开始) · [下载发行版](https://github.com/GOLDhjy/GoldBot/releases) · [会话与 GUI 接入](docs/session.md) · [开发指南](AGENTS.md)

GoldBot 是用 Rust 编写的跨平台编程助手。你可以在终端交互、从脚本执行单次任务，或通过 ACP 在编辑器中继续同一段对话。它能阅读项目、修改文件、执行命令、运行验证，并将独立任务分给子代理。

## 共享架构

**TUI 直接驱动 Agent 核心，独立 GUI 和 IDE 通过 ACP 接入同一套核心。** 模型调用、工具执行、权限检查和会话管理都在核心实现。

```text
  TUI / 单次任务                      后续 GUI / IDE
         │                                   │
         │                              ACP 适配层
         │                                   │
         └─────────────────┬─────────────────┘
                           │
                     AgentRuntime
                      AgentState
                      AgentEvent
                           │
         ┌─────────────────┼─────────────────┐
         │                 │                 │
      Session         ReAct 引擎        工具执行器
         │                 │                 │
     历史存储          模型调用     文件 / Shell / MCP
```

[AgentRuntime](src/agent/runtime.rs) 推进每一轮任务，[AgentState](src/agent/state.rs) 保存当前会话的执行状态。核心通过 [AgentEvent](src/types.rs) 把进度、工具状态和结果传回各端。

- [TUI](src/ui/) 通过 `poll` 和 `advance` 推进任务，处理按键并渲染事件。
- [ACP 适配层](src/acp/) 协商客户端能力，将请求转换为 `run_turn` 的输入，并把核心事件转换为协议通知。独立 GUI 和 IDE 启动 `goldbot acp` 即可接入。
- [Session](src/session/) 分开保存可回放的历史和下一轮模型上下文。换端续聊时，客户端可以回放工具结果，无需重新执行工具。

新增能力时，先在 [ReAct 引擎](src/agent/engine.rs) 或[工具执行器](src/agent/executor.rs)等核心模块实现，再由各端展示。GUI 可参考 [ACP 接入](docs/session.md#acp-接入)，仓库内的 Rust GUI 也可直接实现 [`Host` 和 `Reviewer`](docs/session.md#同进程接入)。

## 快速开始

**macOS / Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash
```

**Windows PowerShell**

```powershell
irm "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1" | iex
```

也可以在仓库根目录执行 `cargo build --release --locked`。源码构建产物为 `target/release/GoldBot`，Windows 下为 `GoldBot.exe`。安装脚本提供的命令为 `goldbot`，可用 `goldbot update` 更新。

1. 在可信项目目录运行 `goldbot`。首次启动会在 `~/.goldbot/` 创建 `.env` 模板。
2. 编辑该文件，填写至少一个模型密钥，保存后重启。例如使用 DeepSeek 时，取消 `DEEPSEEK_API_KEY` 所在行的注释并填入密钥。GLM、Kimi、MiMo 和 MiniMax 的配置见[配置模板](.env.example)。
3. 按 `Shift+Tab` 切到 `plan`，输入“阅读 README，说明项目入口和测试方法”。需要修改文件时再切换到 `agent`。

> **新会话默认使用 Yolo。** 终端、单次任务和 ACP 客户端未指定模式时，GoldBot 会自动批准文件读写、Shell 命令、MCP 调用、联网搜索和记忆写入。仅在可信项目中使用。命令拦截和文件版本检查始终生效。

## 终端与跨端续聊

| 操作 | 命令或按键 |
| --- | --- |
| 执行一轮，输出结果后退出 | `goldbot -p "概括项目结构"` |
| 切换工作模式 | `Shift+Tab` 在 Agent、Yolo、Plan 间切换。`-y` 显式启用 Yolo |
| 查看帮助、当前会话 ID | `/help`、`/status` |
| 切换模型与思考等级 | `/model`，`Tab` 切换思考或本地预览 |
| 选择文件、命令或技能 | 在空输入框键入 `@` 或 `/` |
| 中断任务、退出程序 | `Esc`、`Ctrl+C` |
| 展开已完成任务的详情、查看子代理 | `Ctrl+D`、`Ctrl+G` |
| 新建、恢复、归档会话 | `/new`、`/Session`、`/delete-session` |
| 压缩或清空模型上下文，保留回放历史 | `/compact`、`/clear` |
| 查看项目记忆、切换记忆注入 | `/memory`、`/nomemory`，启动时用 `-M` 启用注入 |

终端和编辑器指向**同一工作区和数据目录**即可续聊。先列出会话，再将 `SESSION_ID` 换成实际 ID。

```bash
goldbot --list-sessions
goldbot --session SESSION_ID
goldbot --session SESSION_ID -p "继续上次的分析"
```

在编辑器中用 `session/list` 找到同一个 ID，再用 `session/load` 打开。同一会话一次只能执行一轮。重开时保留模型、思考等级和待答问题。Agent 和 Plan 保持原模式，Yolo 恢复为 Agent。审批记忆和撤销记录不会随会话转移。切换供应商后，后续请求会把当前上下文发送给新供应商。

**数据与隐私**　`GOLDBOT_MEMORY_DIR` 可替换默认数据目录 `~/.goldbot/`。项目记忆保存在 `memory/<项目键>/MEMORY.md`。`sessions/` 下的明文 JSON 可能包含原图、未保存的编辑器内容、工具参数和文件差异。压缩上下文或归档会话后，这些历史仍可能保留。

## ACP

编辑器通过 [ACP v1](https://agentclientprotocol.com/protocol/v1/overview) 启动 `goldbot acp`。将对应配置合并到已有设置，把 `command` 换成可执行文件的绝对路径。GoldBot 从本机环境变量或数据目录的 `.env` 读取模型密钥。

**[Zed](https://zed.dev/docs/ai/external-agents#custom-agents)** 在 External Agents 中添加自定义 Agent。

```json
{
  "agent_servers": {
    "GoldBot": { "type": "custom", "command": "E:/GoldBot/target/release/GoldBot.exe", "args": ["acp"] }
  }
}
```

**[JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html)** 在 AI Chat 中添加自定义 Agent，编辑 `~/.jetbrains/acp.json`。

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "GoldBot": { "command": "E:/GoldBot/target/release/GoldBot.exe", "args": ["acp"] }
  }
}
```

- 客户端可按会话设置模型、思考等级和模式（`yolo`、`agent`、`plan`）。`session/load` 会回放历史，已有缓存时用 `session/resume` 直接续聊。
- 只读分析选 `plan`。希望在修改文件、执行命令、联网搜索、写记忆或调用 MCP 前确认，选 `agent`。切换到 `yolo` 后，本会话记住的拒绝仍然有效，自定义项目验证仍需单独授权。
- 客户端声明文件读写能力后，GoldBot 可读取和修改未保存的缓冲区。编辑器负责撤销。搜索和项目验证以磁盘为准，请先保存改动。
- 声明 `terminal` 后，获批的命令和验证在编辑器终端运行，否则在本机执行。取消会尝试停止执行，已经生效的操作可能保留。宿主写入或命令执行结果不明时，GoldBot 不会在本机重复执行。
- ACP 子代理仅做只读分析。支持 `subagents` 的客户端可按子会话查看工具、结果摘要和上下文用量。

### 附件与模型

可发送文本、资源链接、内嵌文本和图片。链接不会自动下载。每轮内嵌文本资源的 URI、MIME 类型和正文合计最多 256 KiB。

图片支持 PNG、JPEG、WebP，每轮最多 4 张，单张最多 4 MiB，合计最多 8 MiB，最长边 8192 像素，解码分配上限 64 MiB。大小按 Base64 解码后的文件计算。当前上下文含图时，只能选择支持图片的模型。音频和内嵌二进制资源暂不支持。

默认视觉模型为 `deepseek/deepseek-flash`、`glm/glm-5.4`、`kimi/kimi-k2.5` 和 `kimi/kimi-for-coding`。可用 `GOLDBOT_IMAGE_MODELS` 指定逗号分隔的模型 ID 替换列表，设为空值可禁用。自定义网关需支持 `image_url` 内联图片。

## 文件修改与验证

- 覆盖文件前先读取，写入前复核版本。发生冲突时先检查文件并重新读取。终端 `/undo` 仅撤销当前任务的原生 `write` 和 `update` 改动，须在下一任务开始前使用。Shell 和 MCP 修改不在撤销范围内。
- Rust 项目改动源码、依赖或构建配置后，默认依次执行 `cargo fmt --check`、`cargo check` 和 `cargo test`，失败时最多自动修复两次。Plan 模式不执行验证。`-p` 模式下，已触发的验证失败或未完成会返回非零退出码。
- 在工作区的 `.goldbot/verify.toml` 设置 `commands` 和 `max_repairs` 可覆盖默认检查。该文件优先于 `AGENTS.md` 的 `goldbot-verify` 配置块。仅在可信项目中使用。终端自动批准自定义验证和保存 MCP 配置需要显式传入 `-y` 且处于 Yolo 模式。

## 扩展

| 功能 | 用法 |
| --- | --- |
| 命令模板 | 在数据目录的 `commands/review.md` 写入 `检查 $ARGUMENTS 的错误处理`，用 `/review src/agent` 调用。 |
| Skills | 在数据目录的 `skills/<名称>/SKILL.md` 定义技能，用 `/skills` 查看。 |
| MCP | 终端可在 `~/.goldbot/mcp_servers.json` 配置本地或远程服务，用 `/mcp` 查看。ACP 仅连接客户端传入的 stdio 和 Streamable HTTP 服务。 |
| 子代理 | 独立任务用 `spawn_agent` 并行委派，有依赖的任务用 `sub_agent` 按 DAG 调度。`GOLDBOT_MAX_PARALLEL_AGENTS` 默认值为 8，范围为 1–32。 |
