# GoldBot Core 分层与多端接口设计（面向 GPUI / TUI / ACP）

本文档定义 `goldbot-core` 的 crate 边界、内部分层、面向 GPUI 原生桌面客户端的异步接口模型，以及从当前单包结构平滑演进的四阶段落地路线。

相关文档：[README](../README.md#共享架构) · [会话核心](session.md) · [开发指南](../AGENTS.md)

---

## 1. 架构目标与顶层拓扑

**一套纯 Rust 的 Agent 核心库（`goldbot-core`），多种宿主入口，统一会话存储。**

- **自研桌面端（GPUI）与自研本地 Web 服务（Rust）**：直接链接 `goldbot-core`，零子进程与 JSON-RPC 编解码损耗，直接消费强类型领域事件并完整复用全部会话操作。
- **终端（TUI / `-p`）**：链接 `goldbot-core`，负责终端输入、渲染和命令交互。
- **第三方编辑器（Zed / JetBrains 等）**：通过 `goldbot acp` 协议适配层接入，仅承担 ACP v1 JSON-RPC 翻译与能力桥接。
- **跨端无常驻续聊**：所有入口共用 `~/.goldbot`（或 `GOLDBOT_MEMORY_DIR`）下的会话存储，以已提交的轮次（Turn）为续聊边界，不依赖常驻后台进程或跨进程共享内存。

```mermaid
flowchart TD
    G["goldesk (GPUI · 规划)"] --> RT
    T["goldbot-cli (TUI / -p)"] --> RT
    A["goldbot-acp (编辑器 ACP v1)"] --> RT

    subgraph Core["crates/goldbot-core (零 UI / 零 ACP SDK 依赖)"]
        RT["5. runtime · CoreEngine / SessionActor / SessionHandle / Subagent / DAG"]
        LLM["4. llm · Provider / Catalog / Credentials / Compactor / Retry"]
        POL["3. policy & tools · SessionPolicy / ApprovalEngine / Safety / McpPool / Bridges"]
        ST["2. store · SessionStore (索引 + Blob + 锁) / ProjectMemory"]
        DM["1. model · 强类型领域模型 (HistoryItem / CoreEvent / TurnInput / Settings)"]
        RT --> LLM
        RT --> POL
        RT --> ST
        LLM --> DM
        POL --> DM
        ST --> DM
    end
```

---

## 2. Cargo Workspace 与依赖边界

```text
GoldBot/
├── Cargo.toml                  # workspace + 根二进制包 GoldBot（保持发布产物名兼容）
├── crates/
│   ├── goldbot-core/           # 纯核心库：不依赖 gpui / crossterm / agent-client-protocol / arboard
│   ├── goldbot-acp/            # （演进期拆出）ACP v1 协议适配器
│   └── goldesk/                # （后续新建）GPUI 桌面客户端
└── src/                        # CLI / TUI / ACP 入口（依赖 goldbot-core）
```

### 硬性依赖约束
- `goldbot-core` **禁止依赖** `gpui`、`crossterm`、`agent-client-protocol`、`arboard`、`clipboard-win` 等任何前端或协议 SDK。
- 核心层**禁止反向引用**二进制入口（`src/main.rs`、`src/ui/`、`src/acp/`）。
- 前端**禁止通过 `DerefMut` 直接改写核心状态**，也禁止跳过 `SessionManager` / `Session` 直接读写会话文件。

---

## 3. `goldbot-core` 五层职责

| 层级 | 模块职责 | 关键设计原则 |
| --- | --- | --- |
| **1. `model`** | `SessionId`、`SessionSettings`、`AssistMode`、`TurnInput`、`HistoryItem`、`ToolRecord`、`CoreEvent`、`SessionSnapshot`、`CoreError` | 纯领域模型，不夹带 TUI 专属展示事件，不绑定 ACP v1 弱类型 `Map<String, Value>`。 |
| **2. `store`** | `SessionStore`（跨进程 `.lock`、乐观版本校验、原子落盘）、`ProjectMemory` | 所有磁盘 IO / `fsync` 统一走 `spawn_blocking`；逐步拆分会话元数据索引与图片 Blob；项目记忆路径使用稳定哈希（替代不稳定的 `DefaultHasher`）。 |
| **3. `policy & tools`** | 正交的 `SessionPolicy`、统一 `ApprovalEngine`、`SafetyChecker`、`McpPool`、`FileSystemBridge`、`TerminalBridge`、`Verification` | 交互方式与执行策略彻底解耦；TUI / GPUI / ACP 共用同一套审批引擎与复核逻辑；stdio MCP 演进为会话级常驻连接池并要求不可信项目显式确认。 |
| **4. `llm`** | `LlmProvider`、`ModelCatalog`、`CredentialStore`、`ContextCompactor`、`VisionValidator`、`RetryPolicy` | 凭据显式管理，移除运行期 `unsafe { std::env::set_var }`；错误重试改用结构化错误分类，不依赖错误文案子串匹配。 |
| **5. `runtime`** | `CoreEngine`、`SessionActor`、`SessionHandle`、`TurnEngine`、`ToolBatchRunner`、`SubagentManager`、`DagScheduler` | 全程 `tokio::select!` 事件驱动，淘汰 10ms `sleep` 忙轮询与同步 `poll/advance` 双轨；压缩与工具执行均可取消且不冻结宿主线程。 |

---

## 4. 面向 GPUI 的核心接口模型（目标态）

GPUI 桌面端运行在自己的前台/后台执行器上（非 Tokio reactor），且多标签页/流式渲染期间必须支持无阻塞交互（点审批、切模式、取消、排队追问）。因此 `goldbot-core` 采用 **内部 Tokio Actor + 运行时无关 Channel（命令下行 + 强类型事件上行）**：

### 4.1 引擎入口：`CoreEngine`

- 进程级可 `Clone` 句柄，内部持有共享的 Tokio Runtime Handle、HTTP 连接池、`SessionManager` 与 `ModelCatalog`。
- GPUI 可在任意线程安全调用，无需外部处于 Tokio 上下文：
  - 会话目录：`list_sessions(filter, page)`、`inspect_session(cwd, id)`、`rename_session(id, title)`、`delete_session(id)`
  - 打开会话：`create_session(OpenSessionRequest)` / `open_session(id, OpenSessionRequest)`，返回 `OpenedSession { handle, snapshot, events }`
  - 目录与凭据：`catalog()`、`update_api_key(provider, key)`

### 4.2 正交策略与能力桥接：`OpenSessionRequest`

- **`SessionPolicy`** 替代紧耦合的 `HostProfile`，将执行策略拆为正交配置项：
  - `project_scope`: `GitRoot | WorkspaceOnly`
  - `restrict_files`: `bool`（结合 `additional_directories`）
  - `approval`: 统一 `ApprovalPolicy`（控制 `plan` / `agent` / `yolo` 与自定义验证授权）
  - `mcp`: `LocalWithConsent | HostProvided(Vec<McpServerConfig>) | Disabled`
  - `allow_model_mode_change` / `allow_worker_model_override` / `use_memory_by_default` / `eager_persist`
  - 预设：`SessionPolicy::desktop_local()`、`terminal_local(explicit_yes)`、`headless(explicit_yes)`、`acp_hosted(servers)`
- **`HostBridges`**（全部可选，默认使用本机磁盘与本机终端）：
  - `fs: Option<Arc<dyn FileSystemBridge>>`（ACP 注入编辑器缓冲区读写；GPUI 初期用本机实现，后续可无缝插拔内嵌编辑器）
  - `terminal: Option<Arc<dyn TerminalBridge>>`（ACP 注入编辑器终端；GPUI 初期用本机流式命令执行器，后续可插拔内嵌 PTY）

### 4.3 非阻塞控制句柄：`SessionHandle`

- 可 `Clone`、跨线程安全，前端通过命令通道与 `SessionActor` 通信，通过只读 `snapshot()` 零锁读取实时状态：
  - **执行控制**：`submit_turn(TurnInput)`、`enqueue_followup(String)`、`interject(String)`、`cancel_turn()`
  - **交互回包（按请求 ID 非阻塞响应）**：`respond_approval(ApprovalId, ApprovalDecision)`、`respond_question(QuestionId, QuestionReply)`、`respond_mcp_consent(ConsentId, bool)`
  - **会话操作**：`set_mode`、`set_model`、`set_thought_level`、`set_use_memory`、`set_title`、`compact()`、`clear_context()`、`undo_preview()`、`undo()`、`close()`

### 4.4 强类型事件流：`CoreEvent` 与 `HistoryItem`

- **`CoreEvent`** 通过运行时无关异步通道（如 `async-channel`）推送给宿主：
  - 生命周期：`TurnStarted`、`TurnFinished { status, usage }`
  - 实时流式预览（不落盘）：`TextDelta`、`ThoughtDelta`、`ThoughtSummary`、`ToolOutputChunk`
  - 可回放领域事件：`HistoryAppended(HistoryItem)`、`ToolUpdated`、`PlanUpdated`、`SubagentUpdated`
  - 挂起决策请求：`ApprovalRequested`、`QuestionRequested`、`McpConsentRequested`、`RequestCancelled`
  - 状态通知：`SettingsChanged`、`ContextUsage`、`CompactionState`、`QueueChanged`、`McpStatusChanged`、`Notice`
- **`HistoryItem`**（强类型持久化与回放模型）：
  - `User { parts }`（文本 / 图片 Blob 引用 / 资源链接 / 内嵌文本）
  - `Assistant { text }`
  - `ToolCall(ToolRecord)`（强类型 `ToolKind` / `ToolInput` / `ToolOutput`，直接携带 `FileDiff` 与命令计时）
  - `Plan(Vec<TodoItem>)`、`Subagent(SubagentRecord)`、`Compaction`、`ContextCleared`
  - 存储升级时保持对 `FORMAT_VERSION = 1` 旧会话 JSON 的只读兼容与无损导入。

### 4.5 GPUI 接入约定

- 全局初始化一次 `CoreEngine` 并注册为 `gpui::Global`。
- 每个聊天标签页 / 分屏持有一个 `Entity<SessionView>`，在 `cx.spawn` 中消费 `events.recv().await` 并批量 `try_recv()` 合并同帧高频 `TextDelta` 后调用 `cx.notify()`。
- 审批卡片、提问表单、MCP 确认均作为非阻塞 UI 状态渲染；用户点击按钮后异步调用 `handle.respond_*`，不阻塞主线程。
- 窗口或标签页关闭前调用 `handle.close().await`，确保回收子代理与后台工具并释放 `.lock`。

---

## 5. 四阶段平滑演进路线

1. **阶段 1：收口核心边界与 Workspace 拆分**
   - 清理核心对 `src/main.rs` 的反向依赖，消除 `assist_mode` 影子状态误读，收口 UI 对 `AgentState` 的非法直改（移除 `App: DerefMut`）。
   - 将核心模块迁入 `crates/goldbot-core`，以编译期依赖隔离验证核心完全脱离 `crossterm` 与 ACP SDK。
2. **阶段 2：统一 Actor 运行时与审批引擎**
   - 在 `goldbot-core` 内引入 `CoreEngine`、`SessionActor`、`SessionHandle`、`CoreEvent` 与正交 `SessionPolicy`。
   - 将运行时改造为 `tokio::select!` 事件驱动（移除 10ms 忙轮询与内联阻塞压缩），将 TUI / `-p` / ACP 统一到同一套 `ApprovalEngine`。
3. **阶段 3：领域历史强类型化、安全加固与存储升级**
   - `HistoryItem` 脱离 ACP wire JSON（保留 v1 读取兼容）；拆分会话索引与图片 Blob；存储 IO 全面下沉 `spawn_blocking`。
   - 加固 `safety.rs`、stdio MCP 会话级常驻连接池与项目 MCP 确认、结构化 LLM 流重试、稳定项目记忆哈希。
4. **阶段 4：ACP 协议加固与桌面端命名定案**
   - 补齐 ACP 协议生命周期加固（握手前门控、`routes.loading` RAII 清理、`session/list` 游标分页、stdio EOF 优雅排空与收尾落盘）及回归测试；将后续 GPUI 桌面客户端定名为 `goldesk`（`crates/goldesk`，暂不搭建原型，待前端阶段直接基于 `CoreEngine` / `SessionHandle` 启动开发）。
