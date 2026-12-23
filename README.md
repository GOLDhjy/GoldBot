# GoldBot - AI 终端自动化助手

[![GitHub Release](https://img.shields.io/github/v/release/GOLDhjy/GoldBot?display_name=tag&style=flat-square)](https://github.com/GOLDhjy/GoldBot/releases) [![GitHub Actions](https://img.shields.io/github/actions/workflow/status/GOLDhjy/GoldBot/release.yml?style=flat-square)](https://github.com/GOLDhjy/GoldBot/actions/workflows/release.yml) [![GitHub Stars](https://img.shields.io/github/stars/GOLDhjy/GoldBot?style=flat-square)](https://github.com/GOLDhjy/GoldBot/stargazers) [![License](https://img.shields.io/github/license/GOLDhjy/GoldBot?style=flat-square)](https://github.com/GOLDhjy/GoldBot/blob/main/LICENSE)

一个基于 Rust 开发的跨平台 TUI Agent，通过 LLM 自动规划和执行 Shell 命令来完成任务。

[English Version](README_EN.md)

## 特性

- ReAct 循环：思考-执行-观察-再思考，支持 shell / plan / question / web_search / MCP / SubAgent 多种动作
- SubAgent 子代理：DAG 任务图调度，拓扑排序自动并行/串行，依赖节点输出自动合并，支持 role 角色预设（search/coding/analysis/writer/reviewer）
- 三级安全控制：Safe/Confirm/Block，heredoc 内容不误判
- 文件变更 diff：命令执行后自动对比前后内容，行号级红绿高亮显示
- 实时 TUI：流式显示思考过程，完成后默认折叠
- 原生 LLM 深度思考：Tab 键切换，控制 API 层 `reasoning_content` 流
- 上下文自动压缩：消息超阈值时自动摘要并截断，防止 token 膨胀
- 持久化记忆：短期按日期存储，长期自动提取偏好，每次请求随 System Prompt 发送
- MCP 工具接入：启动时自动发现并映射为 `mcp_<server>_<tool>`
- 联网搜索：内置 DeepSeek 服务端搜索，可检索网页并获取来源链接和摘要
- Skills 系统：启动时自动发现 `~/.goldbot/skills/` 下的技能，注入系统提示词
- **@ 文件附加**：输入框中键入 `@` 实时搜索文件，选中后自动附加到消息发送给 LLM
- **Slash 命令**：`/` 打开命令选择器，支持内置命令和用户自定义扩展
- GE 监督模式：多模型协作（Claude 执行 → Codex 优化 → GoldBot 验收），自动 git commit
- 跨平台：macOS/Linux (bash) / Windows (PowerShell)

## 安装

### macOS / Linux

```bash
# 一行安装（推荐）
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash

# 从源码安装
curl -fsSL https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh | bash -s -- --source
```

### Windows（PowerShell）

```powershell
irm "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1" | iex
```

### 手动下载

- macOS Intel: `goldbot-v*-macos-x86_64.tar.gz`
- macOS Apple Silicon: `goldbot-v*-macos-aarch64.tar.gz`
- Linux x86_64: `goldbot-v*-linux-x86_64.tar.gz`
- Windows x86_64: `goldbot-v*-windows-x86_64.zip`

### 从源码编译

```bash
cargo install --git https://github.com/GOLDhjy/GoldBot.git
```

## 更新

```bash
goldbot update
```

自动检查并下载最新版本：已是最新则跳过，否则按平台执行官方安装脚本（覆盖安装到默认目录）。

也可以手动重跑安装命令（macOS/Linux 用 `curl ... | bash`，Windows 用 `irm ... | iex`，见上文"安装"），或通过 Homebrew 更新：`brew upgrade goldbot`。

## 使用方法

```bash
goldbot
```

### 命令行参数

| 参数 | 说明 |
|---|---|
| `update` | 自更新子命令：检查最新版本并按平台执行官方安装脚本，完成后退出 |
| `acp` | 作为 [ACP Agent](#acp) 通过标准输入输出与编辑器通信 |
| `-p <消息>` / `--prompt <消息>` | 启动时直接发送一条聊天消息，无需手动输入 |
| `-y` / `--yes` | 启动时进入 Yolo 模式，自动执行所有 Confirm 级命令（Block 级命令仍会被拦截） |
| `-M` / `--memory` | 启用记忆注入（默认不注入历史记忆） |

```bash
# 启动后自动发送消息（仍需手动确认 risky 命令）
goldbot -p "整理当前目录的大文件"

# 交互模式，并进入 Yolo 模式自动执行所有 Confirm 命令
goldbot -y

# 完全自动化：自动发消息 + Yolo 模式执行命令
goldbot -p "整理当前目录的大文件" -y
```

### ACP

GoldBot 支持 [Agent Client Protocol v1](https://agentclientprotocol.com/protocol/v1/overview)。任何能启动本地 stdio Agent 的 ACP 客户端都可以尝试接入。客户端启动 `goldbot acp` 并管理进程，标准输出仅传输 JSON-RPC 消息。直接在终端运行会等待协议输入。

1. 在仓库中运行 `cargo build --release --locked`。将下方的 `command` 改为生成的可执行文件的绝对路径，Windows 使用 `target/release/GoldBot.exe`，macOS 和 Linux 使用 `target/release/GoldBot`。
2. 在 `~/.goldbot/.env` 或 GoldBot 进程的环境变量中配置模型和密钥。设置过 `GOLDBOT_MEMORY_DIR` 时从该目录读取 `.env`。不要将密钥写入仓库。编辑器自己的模型配置不会自动传给 GoldBot。
3. 将 GoldBot 合并到客户端已有的 `agent_servers` 中，然后在对话面板选择 GoldBot。第一次可在 Plan 模式下试发“阅读 README，概括这个项目”。

#### [Zed](https://zed.dev/docs/ai/external-agents#custom-agents)

在 Agent Settings → External Agents → Add Custom Agent 打开的设置中添加以下配置。

```json
{
  "agent_servers": {
    "GoldBot": {
      "type": "custom",
      "command": "E:/GoldBot/target/release/GoldBot.exe",
      "args": ["acp"]
    }
  }
}
```

#### [JetBrains AI Assistant](https://www.jetbrains.com/help/ai-assistant/acp.html)

在 AI Chat 中选择 Add Custom Agent，编辑 `~/.jetbrains/acp.json`。

```json
{
  "default_mcp_settings": {},
  "agent_servers": {
    "GoldBot": {
      "command": "E:/GoldBot/target/release/GoldBot.exe",
      "args": ["acp"]
    }
  }
}
```

#### 按会话切换模型和思考等级

在支持 [ACP 会话配置](https://agentclientprotocol.com/protocol/v1/session-config-options) 的客户端中，可单独设置每个会话的模型、思考等级和工作模式（`agent` 或 `plan`）。切换从下一次模型调用开始生效，包括同一轮里的后续调用和子代理。已发出的请求继续使用原设置。选择随会话保存，重新加载时恢复，旧版会话使用本机默认值。

| 模型 | 可选的 `thought_level` | ACP 默认值 |
|---|---|---|
| DeepSeek | `off`、`low`、`high`、`max` | `DEEPSEEK_EFFORT`，缺省为 `high` |
| GLM | `low`、`high`、`max` | `BIGMODEL_EFFORT`，缺省为 `high` |
| MiMo、Kimi 通用端点 | `off`、`on` | `off` |
| MiniMax、Kimi Coding 端点 | 不显示此选项 | 由服务决定 |

客户端可用 `session/options` 预览配置，传入绝对路径 `cwd`，查看历史会话时再带上 `sessionId`。`session/new` 和 `session/load` 也会返回 `configOptions`。如需指定初始值，按模型、思考等级的顺序传入 `configOptions`，例如 `[{"configId":"model","value":"deepseek/deepseek-v4-pro"},{"configId":"thought_level","value":"max"}]`。

会话进行中可依次发送以下两条 JSON-RPC 请求。用实际的会话 ID 替换 `SESSION_ID`，模型 ID 从返回的选项里取。每次用响应中的完整 `configOptions` 刷新界面。切换模型时保留兼容的思考等级，否则采用新模型的默认值。

```jsonl
{"jsonrpc":"2.0","id":1,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"model","value":"deepseek/deepseek-v4-pro"}}
{"jsonrpc":"2.0","id":2,"method":"session/set_config_option","params":{"sessionId":"SESSION_ID","configId":"thought_level","value":"max"}}
```

可选模型来自本机已配置密钥的供应商。密钥、服务地址和全局默认值仍在本机管理，修改后请重启 Agent。会话切换不会改写 `.env`。若历史模型已移除或缺少密钥，可打开历史并选择其他模型后继续。

#### 会话与权限

- 支持文本、资源链接、流式回复、待办计划、工具状态、文件差异和取消。资源链接作为引用传给模型，不会自动下载。文件工具直接访问磁盘，编辑器中未保存的内容不会自动同步。
- Plan 模式仅允许只读分析。Agent 模式下，写文件、Shell、项目验证、联网搜索、写记忆和调用 MCP 工具都需逐次授权。被安全策略禁止的命令仍会拦截。子任务仅可执行只读分析。
- 工作区由客户端提供的绝对路径 `cwd` 指定。原生文件工具受工作区限制。授权的命令及 MCP 进程拥有本机用户的权限，请检查操作内容。只启动客户端明确传入的 stdio MCP 服务，服务命令需要绝对路径，建立会话时会启动服务发现工具。
- 不同会话可并行，同一会话一次执行一轮对话。客户端可列出、加载和关闭会话。关闭后保留历史，恢复时不会重跑工具。历史以明文 JSON 保存到 `~/.goldbot/acp/sessions/`（或 `$GOLDBOT_MEMORY_DIR/acp/sessions/`），可能包含提示词、工具输入输出及文件差异，请妥善保管。

### 按键

| 按键 | 场景 | 说明 |
|---|---|---|
| `Ctrl+C` | 任意 | 退出 |
| `Ctrl+D` | 任务完成后 | 折叠/展开详情 |
| `Tab` | 非菜单模式 | 切换深度思考 ON/OFF |
| `Shift+Tab` | 非菜单模式 | 循环切换协助模式（agent / Yolo / plan） |
| `@` | 输入框为空时 | 打开文件搜索选择器 |
| `/` | 输入框为空时 | 打开 slash 命令选择器 |
| `↑/↓` | 菜单/选择器模式 | 移动选项 |
| `Enter` / `Tab` | 选择器模式 | 确认选中项 |
| 直接输入字符 | question 菜单 | 进入自定义输入模式 |
| `Esc` | 输入中 | 失焦 / 取消选择器 / 返回菜单 |

### 确认菜单（risky 命令）

执行 Confirm 级命令时弹出：

1. Execute - 执行
2. Skip - 跳过
3. Abort - 终止
4. Note - 添加补充指令

### Question 菜单（LLM 提问）

LLM 使用 `question` 工具时弹出，选项由 LLM 决定。最后一项通常为 `✏ 我来说...`，选中或直接输入字符可进入自由文本模式。

### 文件写入与撤销

主代理和子代理使用 `write` 覆盖已有文件或用 `update` 替换行之前，都要先用 `read` 读取该文件。若内容有变化，GoldBot 会保留磁盘上的内容，要求代理重新读取。写入时先在同目录写完临时文件再替换原文件。新建文件要求文件系统支持硬链接，以避免覆盖同时创建的文件。

模型回复被截断、写入参数缺失或标签未闭合时，GoldBot 不执行这次调用，最多连续重试两次。只有完整的空正文才表示清空文件或删除指定行。

任务结束后，在下一轮任务开始前输入 `/undo`，查看要恢复和删除的文件。按 ↓ 选择「确认撤销」，再按 Enter 执行，Esc 取消。若检查到文件后来被改动，撤销会停止。撤销记录只保存在当前进程的内存中，切换会话、清空会话或开始新任务会重置记录。撤销仅覆盖本轮原生 `write` 和 `update` 的改动，不涵盖 Shell、MCP 和外部程序的写入。

### 自动验证与修复

主任务交付前，若工作区根目录有 `Cargo.toml`，且本轮改动涉及 `*.rs`、`Cargo.toml`、`Cargo.lock`、`.cargo/config`、`.cargo/config.toml`、`rust-toolchain` 或 `rust-toolchain.toml`，GoldBot 会依次运行 `cargo fmt --check`、`cargo check` 和 `cargo test`。任一检查失败时，GoldBot 会暂停后续检查，让 Agent 根据日志修复，再从第一项重新检查。默认最多修复 2 次，仍未通过时会在答复开头说明失败原因。Plan 模式不运行检查。

其他语言也可以在工作区根目录的 `.goldbot/verify.toml` 中指定命令。自定义命令替换内置检查，本轮检测到工作区文件变更就会触发。

```toml
commands = ["npm run lint", "npm test"]
max_repairs = 2
```

- 也可以把相同的 TOML 写入根目录 `AGENTS.md` 中标记为 `goldbot-verify` 的代码块。任务开始时读取配置，优先使用 `.goldbot/verify.toml`，两处配置不合并。
- `max_repairs` 可设为 0 到 5，设为 0 时只检查一次。用 `enabled = false` 关闭验证。每条命令默认超时 120 秒，可用 `GOLDBOT_CMD_TIMEOUT` 调整。
- **仅在可信项目中启用验证**，构建和测试都可能执行项目代码。交互模式逐条确认自定义命令。只有显式传入 `-y` 并处于 Yolo 模式时才会自动批准，安全策略拦截的命令始终禁止执行。无交互模式下，GoldBot 会跳过需要确认的检查并说明原因。
- 使用 `-p` 时，触发的检查失败或未完成会返回非零退出码。关闭验证或未触发检查不影响退出码。
- Shell、MCP 和子代理通过文件大小和修改时间识别变更。每次快照最多覆盖 20,000 个文件，跳过根目录下的 `.git` 和 `target`。

## @ 文件附加

在输入框为空时键入 `@`，弹出文件搜索面板：

- 继续输入字符实时过滤文件名（大小写不敏感）
- `↑/↓` 选择候选，`Enter` 或 `Tab` 确认附加
- `Esc` 或退格删除 `@` 取消选择器
- 可附加多个文件，选中后以 `@path/to/file` 形式嵌入输入框
- 提交时自动将文件绝对路径追加到消息，LLM 可据此读取文件内容

搜索范围为当前 workspace，自动跳过 `.git`、`target`、`node_modules` 等目录。

## Slash 命令

在输入框为空时键入 `/`，弹出命令选择器，输入字符实时过滤，`↑/↓` 导航，`Enter` 执行。

### 内置命令

| 命令 | 说明 |
|---|---|
| `/help` | 显示键位绑定和可用命令列表 |
| `/clear` | 清除会话历史，重新开始对话 |
| `/compact` | 立即截断上下文，保留最近 18 条消息 |
| `/undo` | 预览并确认撤销本轮原生文件工具的修改 |
| `/memory` | 查看当前长期和短期记忆内容 |
| `/thinking` | 切换原生 Thinking 模式（同 Tab 键） |
| `/model` | 选择 LLM 后端、模型及支持的思考强度 |
| `/skills` | 列出所有已发现的 Skill |
| `/mcp` | 列出所有已注册的 MCP 工具及状态 |
| `/status` | 显示 workspace、模型、Thinking 状态等配置摘要 |

### 用户自定义命令

在 `~/.goldbot/command/<name>/COMMAND.md` 创建命令文件：

```markdown
---
name: my-cmd
description: 命令说明
---

模板内容，选中后填入输入框供用户编辑后提交
```

目录名必须与 `name` 字段一致，`name` 只允许字母、数字和连字符。

## GE 黄金体验

GE（黄金体验）是面向开发任务的持续监督模式，执行链路固定为：**Claude 执行 → Codex 检查优化 → GoldBot 只读验收**，每个 Todo 验收通过后自动创建 git commit。

### 触发方式

| 命令 | 说明 |
|---|---|
| `GE <任务描述>` | 进入 GE 模式，无 `CONSENSUS.md` 时触发三问 |
| `GE` | 进入 GE 模式，已有 `CONSENSUS.md` 时直接加载 |
| `GE replan` | 基于当前共识重新生成 Todo 计划 |
| `GE exit` | 退出 GE 模式 |

### Interview 阶段

首次进入或无 `CONSENSUS.md` 时，依次询问三个问题：

1. **Purpose** - 本次开发的核心目标
2. **Rules** - 开发规范、技术栈、测试要求等
3. **Scope** - 任务边界，明确做什么/不做什么

完成后自动生成项目根目录的 `CONSENSUS.md`。

### Todo 计划

共识确立后，LLM 生成 8-12 个细粒度步骤，每步状态为 Pending → Running → Done，在 TUI 侧边栏实时显示。

### 审计日志

所有 GE 操作追加记录到项目根目录 `GE_LOG.jsonl`，自动 commit 时排除该文件。

## MCP 接入

配置文件默认路径：`~/.goldbot/mcp_servers.json`，格式与 OpenCode 兼容，可直接复用已有配置。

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

也可通过环境变量 `GOLDBOT_MCP_SERVERS` 临时覆盖（JSON 字符串，格式同上）。

启动时自动执行 `tools/list` 发现工具，并在系统提示词中暴露为 `mcp_<server>_<tool>`。

### 配置字段

| 字段 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `type` | 否 | `local` | 目前仅支持 `local`（stdio） |
| `command` | 是 | — | 启动命令及参数数组 |
| `env` | 否 | `{}` | 传给 server 的环境变量 |
| `cwd` | 否 | 当前目录 | server 工作目录 |
| `enabled` | 否 | `true` | `false` 时跳过 |

### 常见问题

- `Failed to load MCP tools...`：确认 `command` 数组中的命令本地可执行，且 server 支持 stdio MCP
- `unknown MCP tool`：重启并检查 `enabled` 及依赖安装
- 传参报错：`<arguments>` 必须是 JSON 对象，不能是数组或纯文本

## Skills

在 `~/.goldbot/skills/<name>/SKILL.md` 创建技能文件，启动时自动发现并注入系统提示词。

```markdown
---
name: pdf
description: 整理和处理 PDF 文件
---

# 技能内容（自由格式 Markdown）
```

也可以直接让 GoldBot 帮你创建，或自动从 Claude / Codex 获取：

```
帮我创建一个 skill，用于整理 PDF 文件
```

## 环境变量

配置文件统一放在 `~/.goldbot/.env`，首次启动若不存在会自动从模板创建。

| 变量 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `BIGMODEL_API_KEY` | 否 | — | BigModel API 密钥 |
| `KIMI_API_KEY` | 否 | — | Kimi API 密钥 |
| `DEEPSEEK_API_KEY` | 否 | — | DeepSeek 对话和内置 `web_search` 所用的 API 密钥 |
| `MIMO_API_KEY` | 否 | — | Xiaomi MiMo API 密钥 |
| `MINIMAX_API_KEY` | 否 | — | MiniMax API 密钥 |
| `LLM_PROVIDER` | 否 | 自动检测 | 显式指定 `glm`、`kimi`、`mimo`、`deepseek`、`minimax` |
| `BIGMODEL_CODING_BASE_URL` | 否 | `https://open.bigmodel.cn/api/coding/paas/v4` | GLM Coding API 基础 URL，未设置时默认走 coding 端点 |
| `BIGMODEL_MODEL` | 否 | `glm-5` | 模型名称，默认预设为 `glm-5`、`glm-5.1`、`glm-5.2`、`glm-5v-turbo` |
| `KIMI_BASE_URL` | 否 | `https://api.kimi.com/coding/v1` 或 `https://api.moonshot.cn/v1` | Kimi API 基础 URL |
| `KIMI_MODEL` | 否 | `kimi-for-coding` 或 `kimi-k2.5` | Kimi 模型名称 |
| `DEEPSEEK_BASE_URL` | 否 | `https://api.deepseek.com` | DeepSeek 对话和联网搜索的 API 基础 URL |
| `DEEPSEEK_MODEL` | 否 | `deepseek-flash` | DeepSeek API 模型名称：`deepseek-flash`、`deepseek-v4-pro`；旧配置 `deepseek-v4-flash` 自动映射为 `deepseek-flash` |
| `DEEPSEEK_EFFORT` | 否 | 官方默认 `high` | 思考强度：`low`、`high`、`max`；Tab 可切换思考模式 |
| `DEEPSEEK_CONTEXT_WINDOW_TOKENS` | 否 | `1000000` | DeepSeek 上下文预算估算值 |
| `MIMO_BASE_URL` | 否 | `https://api.xiaomimimo.com/v1` | Xiaomi MiMo 普通 chat API 基础 URL |
| `MIMO_MODEL` | 否 | `mimo-v2.5-pro` | Xiaomi MiMo 模型名称，支持 `mimo-v2.5-pro`、`mimo-v2-pro`、`mimo-v2-flash`、`mimo-v2-omni` |
| `MIMO_CONTEXT_WINDOW_TOKENS` | 否 | 按模型估算 | MiMo 上下文预算估算值，`mimo-v2.5-pro` 默认为 `1000000`，其他预设默认为 `256000` |
| `MINIMAX_BASE_URL` | 否 | `https://api.minimaxi.com/v1` | MiniMax API 基础 URL |
| `MINIMAX_MODEL` | 否 | `MiniMax-M2.5` | MiniMax 模型名称 |
| `GOLDBOT_TASK` | 否 | — | 启动时直接执行的任务 |
| `GOLDBOT_MCP_SERVERS` | 否 | — | MCP 配置 JSON（覆盖文件） |
| `GOLDBOT_MCP_SERVERS_FILE` | 否 | `~/.goldbot/mcp_servers.json` | MCP 配置文件路径 |
| `HTTP_PROXY` | 否 | — | HTTP 代理 |
| `API_TIMEOUT_MS` | 否 | 联网搜索为 `60000` | 请求超时（毫秒） |

在 `~/.goldbot/.env` 中配置 `DEEPSEEK_API_KEY` 即可使用内置联网搜索。搜索固定使用 `deepseek-flash`，可以搭配任意对话模型使用。使用自定义 `DEEPSEEK_BASE_URL` 时，服务端需要支持 `deepseek_web_search`。DeepSeek 免收服务端搜索费，模型 Token 按量计费。 [DeepSeek 联网工具文档](https://api-docs.deepseek.com/zh-cn/guides/web_tools/)

### 使用 DeepSeek V4.1 Flash

2026 年 10 月 17 日更新的 **DeepSeek-V4.1-Flash-1017** 使用官方 API 名称 `deepseek-flash`，该名称会跟随官方最新 Flash 版本更新，详见 [DeepSeek 更新记录](https://api-docs.deepseek.com/updates/)。在 `~/.goldbot/.env` 中设置：

```dotenv
LLM_PROVIDER=deepseek
DEEPSEEK_API_KEY=your_deepseek_api_key_here
DEEPSEEK_MODEL=deepseek-flash
DEEPSEEK_EFFORT=high
```

启动后也可以打开 `/model` → `DeepSeek`，菜单仅显示 `DeepSeek-V4.1-Flash` 和 `DeepSeek-V4-Pro`，分别使用 API 名称 `deepseek-flash` 和 `deepseek-v4-pro`。选择模型后再选择思考强度；Tab 切换思考模式。旧配置 `deepseek-v4-flash` 自动映射为 `deepseek-flash`，不再作为独立菜单项显示。

未指定 `LLM_PROVIDER` 时优先检测 Kimi；没有 Kimi key 时，若设置了 `BIGMODEL_API_KEY` 则使用 GLM，否则依次检测 DeepSeek、MiniMax、Mimo。配置多个 key 时，建议显式设置 `LLM_PROVIDER=deepseek`。

## 技术细节

### ReAct 流程

```text
用户输入 → start_task() → LLM 调用 → process_llm_result()

├─ shell    → execute_command()
  │     ├─ Safe    → 直接执行，捕获前后文件内容生成 diff
  │     ├─ Confirm → 弹出确认菜单
  │     └─ Block   → 显示被拦截命令，返回错误给 LLM
  ├─ SubAgent  → DAG 调度器
  │     ├─ 拓扑排序 → 自动并行/串行
  │     ├─ 依赖合并 → InputMerge (Concat/Structured)
  │     └─ 输出汇总 → OutputMerge (All/First/Concat)
  ├─ web_search → DeepSeek → 返回网页来源和摘要继续循环
  ├─ plan       → 渲染 markdown 计划
  ├─ question   → 显示选项菜单，等待用户回答
  ├─ mcp_*      → 调用对应 MCP server
  └─ final      → 保存记忆 → 折叠显示 → 结束
```

### 安全评估

```text
Block:   sudo, format, diskpart, fork bomb (:(){:|:&};:)
Confirm: rm, mv, cp, git commit/push/reset, curl, wget, sed -i, > file
Safe:    ls, cat, grep, git status/log/diff, heredoc 只读, 其他只读操作
```

heredoc 内容不参与评估，仅外层命令生效。

### 记忆机制

**短期记忆**
- 路径：`~/.goldbot/memory/YYYY-MM-DD.md`
- 格式：每日 Markdown 日志，记录任务与输出摘要
- 清理：启动时自动删除 **15 天前**的文件

**长期记忆**
- 路径：`~/.goldbot/MEMORY.md`
- 格式：偏好与规则列表，单条不超过 120 字符
- 提取：任务完成后检测"记忆意图"关键词（记住/默认/以后/always/prefer...）自动提取
- 晋升：14 天内重复出现 **3 次以上**的短期任务自动晋升为长期记忆

**注入机制**
- 时机：启动时注入一次
- 内容：**仅长期记忆**（全量注入，无条数限制）
- 位置：Assistant Message（非 System Prompt）

**上下文压缩**
- 触发：剩余 token 低于动态阈值时自动触发
- 保留：首选最近 **18 条**消息，最低保留 6 条
- 摘要：历史对话压缩为单条 User Message

### TUI 渲染分区

终端屏幕分为两个独立区域：

```
┌─────────────────────────────────────┐
│  滚动区（Scrollback Zone）           │ ← emit_live_event() 在此追加输出
│  已打印内容不可修改                   │   保存在 screen.task_rendered 供重绘
│                                     │
│  ⏺ shell  ls -la                   │
│  ⏺ read   src/main.rs              │
│  ...                                │
├─────────────────────────────────────┤ ← clear_managed() 从此行向下清空
│  管理区（Managed Area）              │ ← 每次 refresh() 完整重绘
│                                     │
│  [Todo 进度面板]         (可选)      │
│  [@ / /model 选择器]    (可选)      │
│  [Live DAG 树形]         (可选)     │ ← screen.dag_tree: Option<String>
│  ⣟ Thinking... (3s • esc to stop)  │ ← screen.status / screen.status_right
│  ❯ 用户输入                          │ ← screen.input
│    → mode: agent (shift+tab)        │ ← hint 行
└─────────────────────────────────────┘
```

**核心规则**：需要原地实时更新的内容必须放在管理区；滚动区的内容一旦打印就无法修改。

| API | 说明 |
|---|---|
| `emit_live_event(screen, &ev)` | 把事件打印到滚动区，追加到 `task_rendered`，然后重绘管理区 |
| `screen.refresh()` | `clear_managed()` + `draw_managed()`，重绘整个管理区 |
| `screen.refresh_status_only()` | 仅原地覆写状态行（spinner 跳帧专用，避免闪烁） |
| `screen.dag_tree: Option<String>` | SubAgent DAG 执行期间的实时树形；节点完成时更新，DAG 结束后清空 |
### 技术栈

- Rust 2024 Edition
- Tokio（异步运行时）
- crossterm（TUI）
- reqwest（HTTP）
- similar（diff 计算）
- serde / serde_json（序列化）
- toml（配置解析）
- regex（正则匹配）
- anyhow（错误处理）
- chrono（日期时间）
- dotenvy（环境变量）
- arboard（剪贴板）
- unicode-width（Unicode 宽度计算）
 - ignore（文件忽略规则）

## SubAgent 子代理

SubAgent 是独立的 ReAct 循环，由 MainAgent 编排，负责实际执行工作。

### DAG 调度机制

- **拓扑排序自动分层**：根据 `depends_on` 依赖关系自动构建执行层级
- **同层节点并行执行**：无依赖的节点同时启动，提升效率
- **跨层节点串行执行**：有依赖的节点按顺序执行
- **依赖输出自动传递**：上游节点的输出自动合并传递给下游

### 角色预设（role）

| 角色 | 别名 | 职责 | 可用工具 |
|---|---|---|---|
| search | researcher | 信息检索与研究 | shell, read, search, web_search, final |
| coding | code, dev | 代码编写与调试 | shell, read, write, update, search, final |
| analysis | analyst | 数据分析与报告 | shell, read, search, final |
| writer | writing | 文案与文档 | shell, read, write, search, final |
| reviewer | review, critic | 质量审查 | shell, read, search, final |
| docs | doc, readme | 项目文档维护 | read, write, update, search, final |

### 输入合并（input_merge）

- `concat`（默认）：纯文本拼接
- `structured`：JSON 结构化，保留来源信息

### 输出汇总（output_merge）

- `all`（默认）：返回所有输出节点的完整 JSON
- `first`：竞争模式，仅返回最先完成的节点
- `concat`：文本拼接

### 支持的工具

`shell`, `read`, `write`, `update`, `search`, `web_search`, `final`

> 注意：SubAgent 不支持 MCP、skill、嵌套 sub_agent

### 配置参数

| 参数 | 默认值 | 说明 |
|---|---|---|
| max_steps | 30 | 最大步数 |
| timeout | 600s | 超时时间 |

### JSON 配置示例

```json
{
  "nodes": [
    {"id": "search", "task": "搜索 Rust 异步最佳实践", "role": "search"},
    {"id": "analyze", "task": "分析结果", "role": "analysis", "depends_on": ["search"]},
    {"id": "code", "task": "编写示例代码", "role": "coding", "depends_on": ["analyze"]},
    {"id": "review", "task": "审查代码", "role": "reviewer", "depends_on": ["code"]}
  ],
  "output_nodes": ["review"],
  "output_merge": "all"
}
```

### 架构图

```
MainAgent (编排：意图理解 → 任务拆解 → DAG 分发 → 结果审查)
    │
    ▼
DAG Scheduler (拓扑排序 → 分层并行 → 输入合并 → 输出汇总)
    │
    ▼
SubAgent Workers (独立 ReAct 循环：LLM → 工具执行 → ... → Final)
```
