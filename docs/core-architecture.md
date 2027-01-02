# GoldBot Core 分层与多端接口设计（面向 GPUI / TUI / ACP）

本文档说明 `goldbot-core` 的 crate 边界、**当前已实现状态**与**后续演进目标**。

相关文档：[README](../README.md#共享架构) · [会话核心](session.md) · [开发指南](../AGENTS.md)

---

## 1. 架构拓扑（实线为现状，虚线为规划）

**一套纯 Rust 的 Agent 核心库（`goldbot-core`），多种宿主入口，统一会话存储。**

- **第三方编辑器（`goldbot-acp` 或 `goldbot acp`，已接入 `CoreEngine`）**：`crates/goldbot-acp/src/` 已通过 `CoreEngine::with_runtime` + `SessionPolicy::acp_hosted` + `HostBridges` 驱动核心，仅负责 ACP v1 JSON-RPC 翻译与能力桥接。
- **终端（TUI / `-p`，已接入 `CoreEngine`）**：`crates/goldbot-cli/src/main.rs` 的 `App` 持有 `CoreEngine`、`SessionHandle`、`EventReceiver` 与 `SessionSnapshot`，通过 `CoreEngine::with_runtime` + `OpenSessionRequest::terminal`（对应 `SessionPolicy::terminal_local` / `headless`）驱动核心，与 ACP、Goldesk 走同一异步事件驱动路径；`crates/goldbot-cli/src/ui/` 仅负责终端输入、菜单与事件渲染。
- **[Goldesk 桌面端](goldesk.md)** 在 GPUI Kit 窗口中持有一个 `CoreEngine`。每个打开的会话各有一份 `SessionHandle`、事件接收任务和界面状态。后续本地 Web 服务也可复用同一接口。
- **跨端无常驻续聊**：所有入口共用 `~/.goldbot`（或 `GOLDBOT_MEMORY_DIR`）下的会话存储，以已提交的轮次（Turn）为续聊边界。

```mermaid
flowchart TD
    G["Goldesk · GPUI Kit 桌面端"] --> C
    W["本地 Web 服务（规划）"] -.-> C
    A["goldbot-acp / goldbot acp"] --> C
    T["TUI / -p"] --> C

    subgraph Core["crates/goldbot-core（零 UI / 零 ACP SDK 依赖）"]
        C["core 门面 · CoreEngine / SessionHandle / CoreEvent / HistoryItem / SessionPolicy"] --> R
        R["agent 运行时 · AgentRuntime / AgentState / Approval / Subagent / DAG / Verification"]
        L["agent::provider · LlmBackend / credentials / context"]
        TL["tools · safety / file_edits / shell / terminal / mcp / workspace"]
        ST["session & memory · SessionManager / Session / SessionStore / ProjectStore"]
        R --> L
        R --> TL
        R --> ST
    end
```

---

## 2. Cargo Workspace 与依赖边界

```text
GoldBot/
├── Cargo.toml                  # 虚拟工作区，默认成员为 goldesk
└── crates/
    ├── goldesk/                # GPUI Kit 桌面客户端
    ├── goldbot-cli/            # TUI、单次任务与 goldbot acp 兼容入口
    ├── goldbot-acp/            # ACP v1 协议库与独立标准输入输出程序
    ├── goldbot-core/           # 各入口共享的 Agent 核心
    └── goldbot-updater/        # 更新库
```

`goldbot-acp` 通过 `goldbot-core` 运行会话，不依赖 CLI、桌面端或更新库。独立程序和 `goldbot acp` 都在当前进程内调用 `goldbot_acp::run_stdio`，共同维护握手、审批、取消和断开连接后的回收逻辑。CLI 发行文件可单独处理 ACP 请求。

### 硬性依赖约束（已通过编译期落地）
- `goldbot-core` **禁止依赖** `gpui`、`crossterm`、`agent-client-protocol`、`arboard`、`clipboard-win` 等任何前端或协议 SDK。
- 核心层**禁止反向引用**二进制入口（`crates/goldbot-cli/src/main.rs`、`crates/goldbot-cli/src/ui/`、`crates/goldbot-acp/src/`）。
- `goldbot-core` 内部实现模块（`agent` / `memory` / `session` / `tools`）均为 `pub(crate)`；`App` 与其他前端仅持有 `CoreEngine` / `SessionHandle`（不直接接触 `AgentState`，也不存在 `Deref` / `DerefMut` 透出），不得绕过核心门面与 `SessionManager` / `Session` 直接读写会话文件。

---

## 3. 现状与目标演进对照表

| 关注领域 | 当前已实现（现状） | 后续演进（目标规划） |
| --- | --- | --- |
| **核心门面 (`core/`)** | `CoreEngine`、`PreparedSession`、`SessionHandle`、`EventReceiver`、`CoreEvent`、`HistoryItem`、`SessionPolicy`、`ApprovalPolicy`、`McpPolicy`、`HostBridges`；TUI、ACP 与 GPUI 桌面端均已统一接入，内部实现模块（`agent` / `memory` / `session` / `tools`）收窄为 `pub(crate)`。 | 按需补充更细粒度的事件与跨端能力。 |
| **策略与审批 (`agent/profile.rs`, `approval.rs`)** | `ExecutionPolicy` 与 `SessionPolicy` 显式携带 `ApprovalPolicy`（`HOSTED_STRICT` / `LOCAL_SHELL_CONFIRM`）、`restrict_files`、`project_scope` 与 `non_interactive`；非限制模式下写前仍做路径规范化与防漂移复核。 | 在 `goldesk` 中开放可视化的分类审批配置。 |
| **历史与存储 (`session/`, `core/history.rs`)** | 磁盘存储当前版本为 `FORMAT_VERSION = 1`（SHA-256 哈希版本、`.lock` 跨进程锁、元数据侧车索引、原子替换）；`HistoryItem` 在读取/推送边界解析 `HistoryEvent` 提供强类型视图；稳定项目记忆哈希。 | 如升级 `FORMAT_VERSION = 2`，拆分图片 Blob 存储与原生强类型持久化，同时保持 v1 只读导入兼容；进一步将核心轮内磁盘 IO 全面移至 `spawn_blocking`。 |
| **凭据与重试 (`credentials.rs`, `agent/engine.rs`, `agent/LLMProvider/error.rs`)** | 线程安全进程内凭据覆盖表 + `.env` 无 `unsafe` 加载（`CoreConfig::load_dot_env`）+ `CoreEngine::update_api_key`，全仓生产代码已清零运行期 `unsafe { std::env::set_var }`。HTTP 与传输错误在 provider 边界一次分类为 `LlmError`（凭据缺失 / 凭据被拒 / 未知模型 / 限流含 `Retry-After` 与 request id / 额度耗尽 / 上下文超限 / 传输 / 空回复 / 其余 HTTP 含脱敏有界摘录 / 流读取失败 / 不完整回复），`engine.rs` 只按 `LlmError::is_retryable()` 决定传输层重试并遵守 `Retry-After`，纠错重试只读 `incomplete_reason()` 返回的固定原因；已无字符串反解析。`AgentEvent::Failed` → `CoreEvent::Failed` 保留原字符串文案并透传 `Option<LlmError>`，`goldesk` 按错误变体区分需用户处理与瞬时可重试级别并展示 `retry_after` / `request_id`。 | 按需补充更多诊断与快捷修复入口。 |
| **模型目录 (`agent/LLMProvider/catalog.rs`, `builtin.rs`)** | 核心按供应商和完整模型 ID 解析随版本编译的 JSON，支持显式别名、手动 ID 与本地能力配置。 | [参数来源与维护](model-catalog.md) |
| **模型接入 (`agent/LLMProvider/spec.rs`, `request.rs`, `response.rs`)** | 供应商事实收口为单一 `ProviderSpec`（id、显示名、key / base_url 环境变量名、默认地址、默认模型、预设、思考默认、回放策略、协议）与函数指针；`Provider` 枚举到 spec 只有一处映射，`LlmBackend` 不再按供应商 `match`。请求构建按 `ReasoningReplay` 策略回放 `reasoning_content`，响应解析按 `WireProtocol` 分发（当前唯一实现 `OpenAiChatCompletions`，`read_response` 与 `chat_with` 已留出分发点）。通用 OpenAI 兼容供应商由 `models.toml` 的 `[providers.<名称>]` 声明，名称驻留后与内置供应商走同一路径。 | 新增 Anthropic Messages / OpenAI Responses / Gemini 协议时只需在 `WireProtocol` 增加变体并在两个分发点各加一个分支。 |
| **Shell 与 MCP (`tools/safety.rs`, `tools/mcp/`)** | `safety.rs` 覆盖命令替换、分组、Shell/PowerShell 包装与缩写、脚本文件/解释器与常见 Windows 写命令；MCP 严格按会话 `cwd` 发现，项目内 MCP 需显式信任确认（SHA-256 指纹）；本地 stdio 发现与调用均具备超时、取消与进程组/线程回收。 | stdio MCP 演进为会话级常驻连接池（复用进程与握手）。 |
| **运行时 (`agent/runtime.rs`, `core/handle.rs`)** | TUI、ACP 与 GPUI 桌面端均运行在统一的 `CoreEngine / SessionHandle` 异步事件驱动运行时之上；`SessionActor` 监听 `events_tx.closed()` 与最后句柄 `Drop` 防锁泄漏，原子维护运行态/取消/追问队列，并即时同步设置与 MCP 发现。 | 持续精简历史测试用的轮询路径，保持单一执行内核。 |

---

## 4. `goldbot-core` 当前公开接口（实际代码为准）

### 4.1 引擎入口：`CoreEngine`（`crates/goldbot-core/src/core/mod.rs`）

- 进程级可 `Clone` 句柄，内部持有 Tokio Runtime Handle、HTTP 连接池、活动会话表与 `SessionManager`；支持 `CoreEngine::start`（自建后台 Tokio 运行时，默认自动从 `<data_dir>/.env` 线程安全加载配置与密钥，供 GPUI 等非 Tokio 执行器调用）和 `CoreEngine::with_runtime`（复用已有运行时，TUI 与 ACP 正在使用）。
- 已提供方法：
  - 桌面会话发现、监听与归档：`list_conversations()`、`watch_conversations()`（返回 `ConversationWatcher` 订阅共享会话目录的系统变更通知）、`archive_session(id)`（归档空闲会话并关闭本进程对应句柄）、`list_archived_sessions()`、`restore_session(id)`。
  - 目录、查询与维护：`data_dir()`、`runtime()`、`token_usage()`、`without_user_mcp()`、`with_disabled_mcp_servers(names)`、`catalog()`（含每个模型的 `required_key_name` 与 `deprecated` / `is_deprecated()`，TUI 与 Goldesk 选择器对已废弃模型只标注不隐藏）、`list_sessions(filter, page)`、`read_saved_history(cwd, id)`（只读回放已保存历史，不要求工作区仍存在且不建句柄）、`inspect_session(cwd, id)`、`inspect_session_settings(cwd, id)`、`rename_session(id, title)`、`rename_session_if_unchanged(id, expected_title, title)`（标题并发冲突返回 `SessionError::Stale`）、`delete_session(id)`（已打开的同进程会话会自动路由，避免活动标签页变 `Stale`）。
  - 凭据与配置：`update_api_key(key_name, key_value)`（原子写入 `.env` 并写入进程内凭据表，自动通知活动会话刷新内置 MCP 凭据）、`provider_settings()`、`save_provider(...)`、`project_configuration(cwd)`。
  - 会话生命周期：`create_session(OpenSessionRequest)`、`open_session(id, OpenSessionRequest)`（同进程重复打开同一会话 ID 返回 `SessionError::Busy`）、两阶段接口 `prepare_open_session` + `activate_prepared`，以及应用退出前的 `shutdown().await`（并行取消并等待全部活动标签页落盘释放 `.lock`）。

### 4.2 策略与桥接：`SessionPolicy` 与 `HostBridges`（`crates/goldbot-core/src/core/policy.rs`）

- **`SessionPolicy`** 预设：
  - `SessionPolicy::interactive_local()`：`GitRoot` + `restrict_files: true` + `ApprovalPolicy::HOSTED_STRICT` + `McpPolicy::Local`（项目内未信任 MCP 触发 `McpConsentRequested`）。
  - `SessionPolicy::desktop_interactive()` 在严格交互基线上启用四项正交策略。包括 `file_boundary = FileBoundaryPolicy::ModeManagedExternal`（按模式管理工作区外文件并由主循环签发 `FilePermit` 绑定真实路径、操作与设置版本）、`plan_blocks_shell_and_undo = true`（计划模式禁用命令与 `/undo`）、`one_time_command_approval = true`（需要审批时仅接受具体命令的单次许可并绑定工作目录、用途与设置版本，拒文件后本轮禁 Shell）与 `reset_yolo_on_open = true`（新建与重开均过滤旧 Yolo）。仅 Goldesk 本机交互入口根据已确认的默认权限或当前项目下的会话选择设置打开请求，允许完全访问时才关闭本次请求的重置标志，保留计划模式。通用交互、ACP、终端与自动化不读取桌面授权。
  - `SessionPolicy::unattended_readonly()`：`WorkspaceOnly` + `restrict_files: true` + `ApprovalPolicy::HOSTED_STRICT` + `McpPolicy::Disabled` + `non_interactive: true` + `allow_worker_model_override: false` + `suggest_followup: false`（供桌面端定时自动化等无人值守只读任务使用）。
  - `SessionPolicy::terminal_local(explicit_yes)`：`GitRoot` + `restrict_files: false` + `ApprovalPolicy::LOCAL_SHELL_CONFIRM` + `McpPolicy::Local`。
  - `SessionPolicy::acp_hosted(servers)`：`WorkspaceOnly` + `restrict_files: true` + `ApprovalPolicy::HOSTED_STRICT` + `McpPolicy::HostProvided(servers)` + `eager_persist: true`（`crates/goldbot-acp/src/` 唯一策略来源）。
  - `SessionPolicy::headless(explicit_yes)`：`GitRoot` + `restrict_files: false` + `ApprovalPolicy::LOCAL_SHELL_CONFIRM` + `non_interactive: true`。
- **`HostBridges`**：支持静态注入 `fs` / `terminal`，也支持按会话 ID 延迟构造 `with_session_fs` / `with_session_terminal`（ACP 用于绑定新生成的 `SessionId`）。

### 4.3 非阻塞控制句柄：`SessionHandle`（`crates/goldbot-core/src/core/handle.rs`）

- 只读、探测与历史：`id()`、`cwd()`、`snapshot()`、`subscribe_snapshot()`、`same_handle(&other)`、`has_external_changes()`、`context_summary_preview()`、`model_retry()`、`history()`、`raw_history()`
- 轮次控制与恢复包括 `submit_turn(TurnInput)`、`submit_turn_with_recovery(TurnInput)`、`submit_text(text)`、`retry_model(ModelRetry)`、`interject_input(TurnInput)`、`interject(text)`、`enqueue_followup(text)`、`send_queued_now(&QueuedMessage)` 和 `cancel_turn()`。从当前快照的 `queued_followups` 选择条目，立即发送复用本轮插话通道。请求入通道后由 Core 确认受理或退回，换轮后旧操作失效。只展示文本的宿主仍可使用 `queued_messages` 和 `QueueChanged`。
- `interject_input` 在当前轮次接收有序的文字和附件，纯文本也可以使用 `interject`。接收后按顺序推送 `HistoryAppended`。等待期间宿主应继续消费事件和处理审批。轮次先结束时返回错误，未接收的内容不会转入下一轮。
- 交互回包：`respond_approval(ApprovalId, ApprovalDecision)`、`respond_question(QuestionId, QuestionReply)`、`respond_mcp_consent(McpConsentId, approved, remember)`
- 会话配置与维护：`set_mode`、`set_model`、`select_catalog_model(model_id, thought_level)`、`set_thought_level`、`toggle_thinking`、`set_option`、`set_title`、`set_use_memory`（用户明确切换当前项目的持久开关）、`refresh_memory`（同步外部变更）、`compact()`、`compact_for_recovery()`、`clear_context()`、`undo_preview()`、`undo()`、`archive()`、`delete()`、`close()`
- 生命周期保障：最后一个 `SessionHandle` 释放或 `EventReceiver` 关闭时，Actor 自动取消活动轮次、提交中断状态并释放 `.lock`。

### 4.4 强类型事件流：`CoreEvent`、`ContextUsage` 与 `HistoryItem`（`core/events.rs`, `core/history.rs`）

- **`CoreEvent`**：
  - 生命周期由 `TurnStarted { input: Vec<HistoryItem> }`（手动提交与排队追问自动出队）、`TurnFinished { status, duration_ms, final_reply }` 和 `Failed { message, llm_error }` 表示。成功完成的任务把整轮用时同步写入 `TurnHistory.duration_ms`，旧历史缺少该值时返回 `None`。
  - 仅成功提交的完成事件可携带 `final_reply`，内容是本轮最终模型答复的完整原文，剔除工具前言和核心附加的验证报告。它只供实时展示，不能据此重复追加聊天消息或恢复通知。
  - 实时流式：`ModelStarted`、`ModelProgress`、`Status`、`ThoughtSummary`、`ShellOutput`、`WorkerProgress`（助手流式正文块统一经由 `HistoryAppended(HistoryItem::AssistantText { text })` 推送，与回放共享同一模型）
  - 可回放领域事件：`HistoryAppended(HistoryItem)`
  - 交互请求：`ApprovalRequested`、`ApprovalCancelled`、`QuestionRequested`、`QuestionCancelled`、`McpConsentRequested`
  - 状态同步：`ContextUsage(ContextUsage)`、`SettingsChanged`、`TitleChanged`（含首轮自动标题）、`AgentsChanged`、`FollowUpSuggestion`、`QueueChanged`、`QueuedMessagesReturned`、`McpStatusChanged`、`TodosChanged`、`Notice`
- **`ContextUsage` 与 `ContextBreakdown`**：`ContextUsage` 提供 `used`、`size`、`left`（兼容未扣预留字段）、`should_compact`、`breakdown: ContextBreakdown`、`last_request: Option<ContextBreakdown>`、`reserved`、`input_limit`、`available`、`fallback_window`、`output_known`；`ContextBreakdown` 将输入估算互斥拆分为 `system`、`conversation`、`summaries`、`tool_definitions`、`tool_calls`、`tool_results`、`attachments`、`overhead` 并提供 `total()`。
- **`HistoryItem`**：强类型枚举（`UserText` / `UserImage` / `UserResource` / `UserEmbeddedResource` / `AssistantText` / `ToolCall(ToolCallRecord)` / `ToolUpdate(ToolUpdateRecord)` / `Todo` / `Compaction` / `Worker` / `WorkerDetail` / `ContextCleared`），当前由 `FORMAT_VERSION = 1` 的 `HistoryEvent` 无损转换（反序列化兼容旧历史中的 `plan` 记录）；`ImageInput` 提供 `from_bytes` / `from_rgba` / `mime_type` / `decode_bytes`，`EmbeddedText` 提供 `new` / `uri` / `text` / `mime_type`。

### 4.5 GPUI (`goldesk`) 接入约定

- 进程启动一次 `CoreEngine::start(CoreConfig::default())`，由 `Goldesk` 根视图持有。窗口关闭前等待 `engine.shutdown().await` 完成。
- 每个会话标签页在 `cx.spawn` 中消费 `events.recv().await` 并用 `try_recv()` 批量合并同帧高频 `HistoryAppended(HistoryItem::AssistantText { .. })` 后调用 `cx.notify()`。
- 审批卡片、提问表单与项目 MCP 信任卡片均以非阻塞状态渲染，用户点击后调用 `handle.respond_*`。
- 关闭或重新加载先等待 `handle.close().await`，用户输入、审查视图与人工终端在同一窗口重新加载时保留。若句柄或接收端意外丢失，核心会取消任务并释放写锁。
- `CoreEngine::provider_settings` 列出目录中的全部供应商（`editable` 区分内置与 `models.toml` 声明），`save_provider` 只保存内置供应商。`project_configuration` 负责项目 MCP、技能与记忆。用户主动发起的 Git 操作使用 `tools::git`，独立于模型工具清单。

### 4.6 模型接入层：`LlmBackend` 与目录叠加（`agent/LLMProvider/`）

- 对外缝隙只有 `LlmBackend::chat_with`、`session_models()`、`context_window_tokens()`、`max_output_tokens()`、`supports_images()`、`thought_levels()`、`is_deprecated()`。ReAct 循环、重试、压缩和各宿主都在这一层之上，不直接碰 HTTP。
- `models.json` 提供预设、兼容 ID、限制和图片能力。启动只加载数据目录下的 `models.toml`，不访问远程目录或旧缓存。窗口优先级从高到低依次为全局环境变量、模型级配置、供应商环境变量、内置模型或通用供应商声明、128,000 回退。
- [模型预算与维护](model-catalog.md)记录各模型的窗口、独立输入限制、输出上限及默认请求预算。历史恢复和子代理覆盖沿用同一模型解析路径。

### 4.7 协议与供应商解耦：`WireProtocol` 与 `ProviderSpec`（`agent/LLMProvider/spec.rs`）

- `ProviderSpec` 是一家供应商的唯一事实来源：`id`、`key_env`、`base_url_env`、`model_env`、`effort_env`、`context_window_env`、默认地址、预设、`default_thinking`、`reasoning_replay`、`protocol`，以及默认模型、会话预设、模型归一化、`GenerationParams`、额外请求头等函数指针。五个内置模块（`glm.rs` 等）各自提供 `spec()`，只保留 `GenerationParams` 构建与端点 / 目录事实。
- `Provider` 枚举到 spec 的映射只在 `Provider::spec()` 一处。`LlmBackend`、`request.rs`、`response.rs`、`vision.rs`、`catalog.rs` 均通过 spec 读取差异，不再按供应商 `match`。
- 请求构建（`ApiRequest::new`）按 `reasoning_replay` 决定 `reasoning_content` 回放：`Originating` 只回放给原供应商、`AllAssistant` 要求所有助手消息带字段（DeepSeek）、`ToolCalls` 要求工具调用消息带字段（MiMo）。`chat_with` 按 `protocol` 选择端点与请求体，`read_response` 按 `protocol` 选择解析器；新增协议只需在 `WireProtocol` 增加变体并在两处分发点各加一个分支。
- 通用 OpenAI 兼容供应商：`models.toml` 的 `[providers.<名称>]`（`base_url`、`api_key_env`、`models`、`context_window_tokens` 必填；`default_model`、`thinking` 可选，`deny_unknown_fields`）。`parse_models_toml` 先解析全部内容，`prepare_custom_providers` 校验并构造，`validate_profile_providers` 允许模型条目引用刚声明的名称，最后才 `install_custom_providers`；任一步失败都不改动进程内目录。名称驻留为 `&'static str`，因此 `backend_label()`、`ModelEntry.provider`、`ProviderSettings.name` 的签名不变，宿主无需改动。
- 通用供应商的思考参数由协议层按声明的模式生成（`request.rs` 中 `is_custom()` 分支），自身 `GenerationParams` 只含模型 ID，避免把 toggle 档位误发为 `reasoning_effort`。`CoreEngine::provider_settings()` 以 `editable == false` 列出它们，终端的后端与模型选择器只经该接口和 `catalog()` 枚举，因此通用供应商可直接选中；Goldesk 设置页对不可编辑者只渲染只读卡片，`save_provider` 拒绝并指向 `models.toml`。

### 4.8 结构化模型错误：`LlmError`（`agent/LLMProvider/error.rs`）

- 非 2xx 响应不再只留状态码：`response::read_error` 最多读取 8 KiB 响应体，提取 `error.message` / `message` 与 `error.code`，去掉本次请求的密钥、Bearer 令牌、`sk-` 前缀与常见密钥字段后压缩为不超过 2 KiB 的摘录；`request_id` 取 `x-request-id` / `request-id` / `x-ms-request-id` / `trace-id`，`retry_after` 解析 `Retry-After` 的秒数或 HTTP 日期并封顶 60 s。
- 分类依据状态 + 措辞：401 → `InvalidCredential`；403 默认仍是可重试的瞬时拦截（见 `8f4f80c` 的说明：国内网关 / 鉴权服务短暂抖动），只有响应体明确含 `invalid api key` / `authentication failed` / `permission denied` / `密钥` 等措辞时才归为 `InvalidCredential`，`Forbidden` 这类 reason phrase 不足以判定；429 → `RateLimited`（可重试，遵守 `Retry-After`），但带 `insufficient_quota` 错误码的除外；402 或非 4xx 的 `quota` / `billing` / `余额不足` 措辞 → `QuotaExhausted`；413 或 `context length exceeded` 类措辞 → `ContextWindowExceeded`；4xx + `model not found` → `UnknownModel`；5xx / 408 / 其余 → `Http { status }`。
- 两层重试语义不变：`ModelRequest::send` 只在尚未流出内容时按 `LlmError::is_retryable()` 重试（限流、5xx、408、非鉴权的 403、传输错误、首块前的流读取失败），等待时长取本地指数退避与 `Retry-After` 的较大值；`ReactEngine::advance` 对 `incomplete_reason()` 返回固定原因的情形走纠错重试并按原有规则降级为非流式，`RETRY_INSTRUCTION` 与参数校验路径未改。
- 原 `IncompleteResponse` 已并入 `LlmError::Incomplete`；"缺少回复" / "缺少正文或工具调用" 为 `EmptyResponse`，流分片读取失败为 `StreamRead`。`pub(crate) fn incomplete_reason` 仍供引擎使用，实现改为 downcast `LlmError`。宿主可通过 `error.downcast_ref::<LlmError>()` 读取变体与字段。

### 4.9 本地 Token 用量

`CoreEngine::token_usage().await` 返回所在数据目录的 `UsageReport`。同目录的终端、ACP、桌面和自动化共享记录。查询不需要会话句柄，不打开旧会话，不使用上下文估计。桌面以 `project_key` 将已知的规范工作区路径映射到项目名。主目录不同的工作树分开统计。

- **请求边界**　聊天、工作线程及模型压缩通过 `LlmBackend::chat_with`，内置联网搜索单独发送请求。两处都在构建成功后、调用 HTTP 客户端前创建 `usage::Attempt`，绑定本次实际发出的服务商和模型标识。每次重试有新的 UUID。普通工具、纯本地退化摘要、回放和预检不会生成记录。外部工具内部的模型请求以及网关内部重试不可观测。
- **协议**　`agent/LLMProvider/receipt.rs` 解析 Chat Completions 回执，优先使用整数 `total_tokens`，否则仅在 `prompt_tokens` 与 `completion_tokens` 同时存在时相加。缓存和推理子项不再叠加。仅对已知的 DeepSeek 和 OpenAI 官方兼容地址发送流式 `stream_options.include_usage`。流内累计帧要等明确结束，独立用量尾帧或带用量的结束帧可在流中断前确认。收到新终值时覆盖，守卫析构时只结算一次。校验失败或取消不撤销已收回执。无可信终值时 `missing` 加一。非 2xx 只检查 8 KiB 摘录内的完整 JSON，错误结束帧后最多再等 100 ms 接收尾帧。
- **落盘**　`usage/store.rs` 按引擎懒启动后台写线程，分片为 `<data_dir>/usage/YYYY-MM.jsonl`。每行仅有随机请求 ID、结束时的本地日期、工作区摘要、模型标识和可空的总量。无需会话 ID、原始路径、消息、服务地址或密钥。跨进程按文件加锁，坏尾行与后续记录隔离，读时按 UUID 去重。正常调用 `CoreEngine::shutdown` 等待取消结算并排空写入。强制终止可能丢失未写入的记录。读写故障、冲突或损坏置 `degraded`，可写时另留 `incomplete` 标记，无法写盘时仅能在当前进程提示。
- **汇总**　`usage/report.rs` 按当地自然日计算，历史记录不随时区回拨重排。最近 365 天向前补齐起始日所在的周和月，当前周和月截到今天。按日、工作区、模型分别返回已知总量、已报告次数及缺报次数，未覆盖的日期没有数据。查询按日期和分片的大小、修改时间刷新缓存。记录保留在本机，查询只读取对应月份。
