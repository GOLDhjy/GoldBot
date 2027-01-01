# GoldBot

[English](README_EN.md) · [快速开始](#快速开始) · [下载发行版](https://github.com/GOLDhjy/GoldBot/releases) · [桌面使用与开发](docs/goldesk.md) · [跨端会话](docs/session.md) · [开发指南](AGENTS.md)

GoldBot 是用 Rust 编写的跨平台编程助手。你可以在 Goldesk 桌面端或终端交互、从脚本执行单次任务，或通过 ACP 在编辑器中继续同一段对话。它能阅读项目、修改文件、执行命令、运行验证，并将独立任务分给子代理。

## 共享架构

**一套 Agent 核心，多种交互入口，统一会话存储。** 例如，在终端完成一次修改后，可以退出进程，在编辑器中选中同一会话，请 GoldBot 接着补测试。各端独立启动，按会话 ID 读取最近一次提交的结果，无需让原进程一直运行。

```mermaid
flowchart TD
    T["终端 TUI / 单次任务 -p"] --> C
    D["Goldesk · GPUI Kit 桌面端"] --> C
    W["Web（规划）"] -.-> G["本地 Web 服务（规划）"]
    G -.->|"Rust 直连"| C
    I["第三方编辑器"] --> A["goldbot-acp / goldbot acp · ACP v1 适配"]
    A --> C
    subgraph Core["goldbot-core · 零 UI / 零 ACP 依赖的核心库"]
        C["CoreEngine / SessionHandle · CoreEvent / HistoryItem / SessionPolicy"] --> R
        P["HostProfile · 交互方式与执行策略"] --> R["AgentRuntime / AgentState"]
        R --> E["模型、审批、安全、工具、MCP、验证与子代理"]
        R -->|"开始轮次、记录回执、提交快照"| S["SessionManager / Session"]
    end
    S --> F[("共享数据目录 · 会话快照、元数据索引、锁与项目记忆")]
```

实线表示已有接入。桌面端 [Goldesk](crates/goldesk/) 在进程内直接使用 [goldbot-core](crates/goldbot-core/)，第三方编辑器走 ACP。虚线表示规划中的本地 Web 服务。

- **续聊**需要相同的工作区和数据目录（默认 `~/.goldbot`，可用 `GOLDBOT_MEMORY_DIR` 指定）。[Session](crates/goldbot-core/src/session/) 分开保存界面回放历史和下一轮模型上下文。回放不会重跑工具。会话正在写入时需等待，旧版本已被其他进程更新时需重新打开。
- **执行**由 [CoreEngine](crates/goldbot-core/src/core/) 统一门面承载，[终端](crates/goldbot-cli/src/ui/)、[ACP](crates/goldbot-acp/src/) 与 [Goldesk](crates/goldesk/) 均通过 `CoreEngine / SessionHandle` 接入，内部由 [AgentRuntime](crates/goldbot-core/src/agent/runtime.rs) 推进。每次打开都按 [SessionPolicy](crates/goldbot-core/src/core/policy.rs)（内部映射为 [HostProfile](crates/goldbot-core/src/agent/profile.rs)）重建宿主能力和权限边界。审批选择、附加目录授权和后台任务不会随对话转移。
- **完成与保存**由[轮次逻辑](crates/goldbot-core/src/agent/turn.rs)统一处理。流式文字可以先显示，提交成功后才报告完成。保存失败时，终端会标明未保存的答复，下一轮从上次成功提交的上下文继续。已经写入工作区的文件仍需单独核对。
- **开发**时把执行规则和[共享会话操作](crates/goldbot-core/src/agent/operations.rs)放在核心，界面负责交互和展示，ACP 负责协议转换。新入口复用现有会话接口，禁止自行读写会话文件或根据屏幕文字重建模型请求。详见[开发约束](AGENTS.md#架构约束)、[接入说明](docs/session.md)与[核心库分层设计](docs/core-architecture.md)。

## 快速开始

终端 `goldbot` 和桌面端 `goldesk` 随同一个发行包安装和更新。下面的在线命令指向最新公开版，旧版仅含终端。

**Windows x64 离线安装**　选择一种即可。

- **安装向导**　双击文件名以 `-Setup.exe` 结尾的安装包，选择目录、桌面和开始菜单快捷方式，安装完成后即可启动 Goldesk。仅为当前用户安装，之后可从 Windows「已安装的应用」卸载，保留配置和会话。
- **ZIP**　解压后直接双击 `goldesk.exe` 可便携运行。需要安装时，在解压目录打开 PowerShell，运行 `.\install.ps1`。默认创建桌面和开始菜单快捷方式，`-NoShortcut` 可跳过两处。

这两种安装方式默认将程序放入 `%USERPROFILE%\.goldbot\bin` 并更新用户 PATH。旧版发布页可能只有 ZIP。macOS / Linux 在解压目录运行 `bash ./install.sh` 即可离线安装。

**macOS（Apple Silicon）/ Linux（x86_64）**

```bash
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash
```

**Windows PowerShell**

```powershell
irm "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1" | iex
```

**从源码构建**　使用 Rust 1.100.0 或更新版本。仓库根目录是虚拟工作区，`cargo run` 默认启动 Goldesk。终端包 `goldbot-cli` 生成 `GoldBot`，协议包 `goldbot-acp` 可独立运行。

```bash
cargo run -- --project .
cargo run -p goldbot-cli
cargo build --locked --release --workspace
```

在 `target/release` 中可找到 `GoldBot`、`goldesk` 和 `goldbot-acp`，Windows 下均带 `.exe` 后缀。运行 `goldbot update` 可检查更新。[桌面指南](docs/goldesk.md)列出了平台依赖、安装包制作和验证步骤。

**从桌面开始**　在可信项目目录执行 `goldbot gui`，也可以直接启动 Goldesk 后选择项目。打开左下角「设置 → 模型与凭据」，选择供应商，填写 API Key 并保存。桌面端与终端共用配置，首条消息完成后可在会话菜单复制续聊命令。

**从终端开始**

1. 在可信项目目录运行 `goldbot`。首次启动会在 `~/.goldbot/` 创建 `.env` 模板。
2. 编辑该文件，填写至少一个模型密钥，保存后重启。例如使用 DeepSeek 时，取消 `DEEPSEEK_API_KEY` 所在行的注释并填入密钥。GLM、Kimi、MiMo 和 MiniMax 的配置见[配置模板](.env.example)。
3. 按 `Shift+Tab` 切到 `plan`，输入“阅读 README，说明项目入口和测试方法”。需要修改文件时再切换到 `agent`。

> **Goldesk 预选「完全访问」，首次启用需确认。** 这允许以当前系统账户直接读写项目内外文件并执行命令，仅适合可信任务。拒绝后默认需要审批，不再自动询问。可在「设置 → 通用」修改默认权限及会话记忆。详见[桌面权限](docs/goldesk.md#文件访问与审批)。
>
> 终端、单次任务和 ACP 保留各自的文件边界，未指定模式时默认 Yolo。命令拦截和文件版本检查始终生效。

### MiMo 和模型能力配置

MiMo 默认使用 `mimo-v2.6-pro`，也可选 `mimo-v2.6-flash` 和需单独开通的 `mimo-v2.6-pro-ultraspeed`。三款都支持图片和 1M 上下文。[小米聊天接口](https://mimo.mi.com/docs/zh-CN/api/chat/openai-api-post)支持关闭思考和深度思考。新会话默认关闭，可在 `~/.goldbot/.env` 设置 `MIMO_EFFORT=on`。若以前指定了已下线的 `MIMO_MODEL`，请更新或删除该行。旧会话要在模型菜单里切换。

Goldesk「设置 → 模型与凭据」、终端 `/model` 和 ACP 共享 GoldBot 随版本内置的[离线目录](docs/model-catalog.md)。目录无需联网，旧版本下载的 `models-dev.json` 不再读取。若曾使用仅在旧缓存中的型号，请在 Goldesk 手动填写模型 ID，点击「保存并设为默认」，或用本机配置添加。MiMo 仍支持 `MIMO_MODELS=Team/Chat,Team/Fast` 批量追加网关 ID。

未识别的模型默认按 128,000 Token 窗口估算，图片默认关闭，未知输出上限不套用同厂其他模型的值。通过 `MIMO_MODELS` 追加的未知 ID 默认由服务端控制思考。确认网关能力后，可在数据目录的 `models.toml` 中按完整 ID 添加或覆盖模型，重启生效。下面的示例适用于**已确认支持分档推理的自定义网关**。

```toml
["mimo/Team/Chat"]
thinking = "graded"
context_window_tokens = 128000  # 输入和输出合计
max_input_tokens = 100000       # 仅当供应商另有独立输入限制时填写
max_output_tokens = 32000       # 单次最大输出
images = true
```

| `thinking` | 可选档位 |
| --- | --- |
| `server` | 由服务端决定，不传思考开关和强度 |
| `toggle` | off / on |
| `graded` | off / low / medium / high |
| `effort` | low / high / max |
| `effort_with_off` | off / low / high / max |

开关使用 `thinking.type`，分档开启时同时发送 `reasoning_effort`。模型级上下文设置优先于厂商配置。全局 `GOLDBOT_CONTEXT_WINDOW_TOKENS` 和 `GOLDBOT_IMAGE_MODELS` 仍有最高优先级。

**通用 OpenAI 兼容供应商**　在同一个 `models.toml` 中用 `[providers.<名称>]` 声明任意 OpenAI Chat Completions 兼容端点。声明后它的模型出现在 Goldesk 模型菜单、ACP 的模型列表和 `LLM_PROVIDER=<小写名称>` 中，走与内置供应商相同的协议实现；密钥仍从 `.env` 或环境变量读取。字段严格，未知键会让整个 `models.toml` 被拒绝并保留上一次目录。

```toml
[providers."my-gateway"]
base_url = "https://gateway.example.com/v1"   # 基础地址，不含 /chat/completions
api_key_env = "MY_GATEWAY_API_KEY"            # 从 .env 读取密钥的变量名
models = ["gpt-4.1", "claude-sonnet-4"]       # 按顺序出现在选择器中
context_window_tokens = 200000               # 所有模型共用的窗口
default_model = "claude-sonnet-4"             # 可选，默认取列表首项
thinking = "effort"                           # 可选，默认 server；取值同上表

["my-gateway/gpt-4.1"]                        # 仍可按模型覆盖
thinking = "toggle"
images = true
```

名称只允许字母、数字、`-` 和 `_`，不能与内置供应商重名（不区分大小写）。通用供应商的 `images` 默认关闭，需在模型条目中显式开启。

## 终端与跨端续聊

| 操作 | 命令或按键 |
| --- | --- |
| 执行一轮，输出结果后退出 | `goldbot -p "概括项目结构"` |
| 切换工作模式 | `Shift+Tab` 在 Agent、Yolo、Plan 间切换。`-y` 显式启用 Yolo |
| 查看帮助、当前会话 ID | `/help`、`/status` |
| 切换模型与思考等级 | `/model`，`Tab` 切换思考或本地预览 |
| 粘贴截图 | `F4` 直接读取剪贴板图片。`Ctrl+V` 优先粘贴文字，终端可能拦截此键 |
| 选择文件、命令或技能 | 在空输入框键入 `@` 或 `/` |
| 中断任务、退出程序 | `Esc`、`Ctrl+C` |
| 展开已完成任务的详情、查看子代理 | `Ctrl+D`、`Ctrl+G` |
| 新建、重新打开、删除会话 | `/new`、`/Session`、`/delete-session` |
| 置顶、归档或恢复会话 | 在 Goldesk 侧栏悬停于会话上，点击图钉或归档图标。从侧栏底部「已归档」恢复 |
| 压缩或清空模型上下文，保留回放历史 | `/compact`、`/clear` |
| 查看或关闭项目记忆 | `/memory` 查看，`/nomemory` 关闭整个项目。旧参数 `-M` 不开启权限 |

**排队与中断**　任务运行中按回车可排队追问。当前任务完成并保存后按顺序处理。如果需要你先回答问题，或任务取消、出错、保存失败、达到每轮 128 次模型调用上限，终端会列出未发送的追问，方便重新提交。排队内容仅保留在本次进程中。中断后请等正在运行的工具退出，再输入补充说明。

**发送截图**　用 `/status` 查看当前模型是否支持图片。截图后在空闲的对话输入框按 `F4`，看到 `[图片]` 后，可以补充问题或直接按回车发送。光标在标记后时按退格键可删除该图。剪贴板图片会转成 PNG，大小限制见[附件与模型](#附件与模型)。`@` 只引用文件路径。排队、插话和 `-p` 的新输入仅接收文字。

终端、桌面端和编辑器指向**同一工作区和数据目录**即可续聊。先列出会话，再将 `SESSION_ID` 换成实际 ID。

```bash
goldbot --list-sessions
goldbot gui --session SESSION_ID
goldbot --session SESSION_ID
goldbot --session SESSION_ID -p "继续上次的分析"
```

在编辑器中用 `session/list` 找到同一个 ID，再用 `session/load` 打开。同一会话一次只能执行一轮。重开时保留模型、思考等级和待答问题。Agent 和 Plan 保持原模式，Yolo 恢复为 Agent。审批记忆和撤销记录不会随会话转移。切换供应商后，后续请求会把当前上下文发送给新供应商。

**数据与隐私**　`GOLDBOT_MEMORY_DIR` 可替换默认数据目录 `~/.goldbot/`。项目记忆保存在 `memory/<项目键>/MEMORY.md`。Goldesk 支持[从消息保存、返回来源、替换和停用记忆](docs/goldesk.md#保存核对与更新项目记忆)。项目记忆默认关闭。在 Goldesk 设置的“项目记忆”中开启后，主模型可以按模式检索、新增、更新和停用约定，各入口按[常驻预算和关联检索](docs/session.md#项目记忆的范围和存储)选取。`sessions/` 下的明文 JSON 可能包含原图、未保存的编辑器内容、工具参数和文件差异。压缩上下文或归档会话后，这些历史仍可能保留。

## ACP

安装版通过兼容入口 `goldbot acp` 启动 ACP 进程：Windows 位于 `%USERPROFILE%\.goldbot\bin\goldbot.exe`，macOS / Linux 位于 `~/.local/bin/goldbot`，安装时已加入 PATH。它会等待标准输入中的 JSON-RPC 请求。发行包只包含 `goldbot` 和 `goldesk`，不提供独立的 `goldbot-acp`；该程序仅在从源码构建时产生（`cargo run -p goldbot-acp`，或直接运行 `target/release/goldbot-acp.exe`，参数列表设为 `[]`）。两个入口共用同一套协议实现。

下面的 [ACP v1](https://agentclientprotocol.com/protocol/v1/overview) 配置示例使用安装版的默认路径。将对应配置合并到已有设置，把 `<用户名>` 换成实际用户名；自定义过安装目录时改为对应路径，可用 `where.exe goldbot`（Windows）或 `which goldbot` 确认。GoldBot 从本机环境变量或数据目录的 `.env` 读取模型密钥。

**[Zed](https://zed.dev/docs/ai/external-agents#custom-agents)** 在 External Agents 中添加自定义 Agent。

```json
{
  "agent_servers": {
    "GoldBot": { "type": "custom", "command": "C:/Users/<用户名>/.goldbot/bin/goldbot.exe", "args": ["acp"] }
  }
}
```

**[JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html)** 在 AI Chat 中添加自定义 Agent，编辑 `~/.jetbrains/acp.json`。

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "GoldBot": { "command": "C:/Users/<用户名>/.goldbot/bin/goldbot.exe", "args": ["acp"] }
  }
}
```

macOS / Linux 把 `command` 换成 `/Users/<用户名>/.local/bin/goldbot` 或 `/home/<用户名>/.local/bin/goldbot`。从源码构建时也可以直接指向 `target/release/goldbot-acp`（Windows 为 `goldbot-acp.exe`），`args` 设为 `[]`。

- 客户端可按会话设置模型、思考等级和模式（`yolo`、`agent`、`plan`）。`session/load` 会回放历史，已有缓存时用 `session/resume` 直接续聊。
- 只读分析选 `plan`。希望在修改文件、执行命令、联网搜索、写记忆或调用 MCP 前确认，选 `agent`。切换到 `yolo` 后，本会话记住的拒绝仍然有效，自定义项目验证仍需单独授权。
- 客户端声明文件读写能力后，GoldBot 可读取和修改未保存的缓冲区。编辑器负责撤销。搜索和项目验证以磁盘为准，请先保存改动。
- 声明 `terminal` 后，获批的命令和验证在编辑器终端运行，否则在本机执行。取消会尝试停止执行，已经生效的操作可能保留。宿主写入或命令执行结果不明时，GoldBot 不会在本机重复执行。
- **子代理跟随会话模式。** 终端和 ACP 的子代理在 `plan` 下只能读文件、搜索、列出路径和加载技能。在 `agent` 和 `yolo` 下还可以写文件、执行 Shell 和联网搜索。ACP 的 `agent` 模式会向客户端申请这些操作的权限，主代理和子代理共用本会话记住的选择。终端沿用本地审批规则，需要确认的命令由 TUI 展示，非交互模式下跳过。
- 主代理和各子代理分别记录自己读到的文件版本。并行修改时尽量分配不同文件。其他代理或用户已改动目标时，当前代理需要重新读取。客户端支持 `subagents` 时，可按子会话查看工具、公开答复和上下文用量。
- 同一打开会话中，相关追问可以交给原动态子智能体，继续使用它的消息、工具回执或压缩摘要。任务图完成后释放节点。Goldesk 侧栏可回看和复制每位成员最新一次的答复，[续派范围与保留条件](docs/session.md#模式与审批)由核心统一管理。

### 附件与模型

可发送文本、资源链接、内嵌文本和图片。链接不会自动下载。每轮内嵌文本资源的 URI、MIME 类型和正文合计最多 256 KiB。

图片支持 PNG、JPEG、WebP，每轮最多 4 张，单张最多 4 MiB，合计最多 8 MiB，最长边 8192 像素，解码分配上限 64 MiB。大小按 Base64 解码后的文件计算。当前上下文含图时，只能选择支持图片的模型。音频和内嵌二进制资源暂不支持。

默认视觉模型为 `deepseek/deepseek-flash`、`glm/glm-5.4`、`kimi/kimi-k2.5`、`kimi/kimi-for-coding` 和三款 MiMo V2.6 预设。可用 `GOLDBOT_IMAGE_MODELS` 指定逗号分隔的模型 ID 替换列表，设为空值可禁用。自定义网关需支持 `image_url` 内联图片。

## 文件修改与验证

- 模型可在一次回复中混用当前可用的工具，例如依次调用 `read`、`search` 和两次 `shell`。GoldBot 按原顺序逐项检查权限、执行并记录结果，收到上一项回执后才处理下一项。
- 覆盖文件前先读取，写入前复核版本。发生冲突时先检查文件并重新读取。终端 `/undo` 仅撤销当前任务的原生 `write` 和 `update` 改动，须在下一任务开始前使用。Shell 和 MCP 修改不在撤销范围内。
- **模型主动检查**。可执行模式下，主代理和子智能体共用一句提示「完成代码修改后，请根据实际改动执行必要的测试。」普通问答无需测试声明。可以要求模型运行指定检查或跳过测试。Core 不按项目类型追加命令，Rust 项目也没有默认检查或修复循环。
- **项目自动验证**。需要保留固定检查时，在工作区根的 `.goldbot/verify.toml` 中用非空字符串数组 `commands` 明确列出命令。仅当该文件不存在时才读取同级 `AGENTS.md` 的 `goldbot-verify` 专用围栏。有改动时，Core 在交付主任务答复前按顺序执行。失败后默认最多修复两次，`max_repairs` 可设为 0–5。用 `enabled = false` 关闭这套规则。
- 仅在可信项目中启用自动验证。项目命令独立审批，普通 Shell 授权和 `-y` 都不能代替。Plan 模式不执行命令。`-p` 下触发的项目验证失败或未完成时会返回非零退出码。详见[会话与审批](docs/session.md#模式与审批)。

## 扩展

| 功能 | 用法 |
| --- | --- |
| 命令模板 | 在数据目录的 `commands/review.md` 写入 `检查 $ARGUMENTS 的错误处理`，用 `/review src/agent` 调用。 |
| Skills | 在数据目录的 `skills/<名称>/SKILL.md` 定义技能，用 `/skills` 查看。 |
| MCP | 桌面 `/mcp` 只读查看当前会话的服务器状态，「设置 → MCP 服务器」可管理项目内的 `mcp_servers.json`，也可搜索当前会话的服务器和工具。终端可在 `~/.goldbot/mcp_servers.json` 配置本地或远程服务，用 `/mcp` 查看。ACP 仅连接客户端传入的 stdio 和 Streamable HTTP 服务。 |
| 子代理 | 独立任务用 `spawn_agent` 并行委派，有依赖的任务用 `sub_agent` 按 DAG 调度。`GOLDBOT_MAX_PARALLEL_AGENTS` 默认值为 8，范围为 1–32。 |
| 子任务等待 | 主代理能边执行边答复或提问。动态子任务结束后自动汇报，主代理休息时也会唤醒。可选的 `wait_agent` 会被插话或结果唤醒，同批默认共享 60 秒。 |
| 文件搜索 | `glob` 查文件名，`search` 查文本。单次默认限时 30 秒，可用 `GOLDBOT_SEARCH_TIMEOUT` 调整。默认跳过常见生成目录和 Unreal Engine 资源目录。需要搜索这些目录时，直接把 `path` 指向目标目录。 |
