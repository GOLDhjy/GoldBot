# GoldBot 开发指南

**一套 Agent 核心，多种交互入口，统一会话存储。** 目标是终端完成任务并提交后，用户可以关闭终端，在另一个入口按同一会话 ID 继续工作。参见 [README](README.md#共享架构)、[会话与 GUI 接入](docs/session.md) 和 [核心库分层与 GPUI 接口设计](docs/core-architecture.md)。

```mermaid
flowchart TD
    T["TUI / 单次任务"] --> C
    D["Goldesk · GPUI Kit 桌面端"] --> C
    W["Web（规划）"] -.-> G["本地 Web 服务（规划）"]
    G -.->|"Rust 直连"| C
    I["第三方编辑器"] --> A["goldbot-acp / goldbot acp"]
    A --> C
    subgraph Core["crates/goldbot-core"]
        C["CoreEngine / SessionHandle · SessionPolicy"] --> R
        P["HostProfile · 交互方式与执行策略"] --> R["AgentRuntime / AgentState"]
        R --> E["模型、审批、安全、工具、MCP、验证与子代理"]
        R -->|"开始轮次、记录回执、提交快照"| S["SessionManager / Session"]
    end
    S --> F[("共享会话存储与项目记忆")]
```

实线为现有实现，虚线为未来接入方向。各入口可独立启动。跨端续聊只依赖已提交的会话，无需常驻 Agent、跨进程共享内存或实时接管运行中的任务。

## 代码分工

| 改动 | 入口 |
| --- | --- |
| 终端启动、按键、渲染 | `crates/goldbot-cli/src/main.rs` 的 `App` 和 `crates/goldbot-cli/src/ui/` 的 `Screen` |
| 协议、能力协商、宿主请求 | `crates/goldbot-acp/src/`，标准输出只传 JSON-RPC |
| 桌面窗口、会话切换、消息、输入与审查 | `crates/goldesk/src/`，参见 [桌面架构](docs/goldesk.md) |
| 统一异步门面（TUI / ACP / Goldesk） | `crates/goldbot-core/src/core/` 的 `CoreEngine`、`SessionHandle`、`EventReceiver`、`CoreEvent`、`HistoryItem`、`SessionPolicy` |
| 宿主能力与执行策略 | `crates/goldbot-core/src/agent/profile.rs` 的 `HostProfile` |
| 清空上下文、压缩、撤销、排队与思考等级 | `crates/goldbot-core/src/agent/operations.rs` 中的 `AgentState` 方法 |
| 执行状态、轮次与调度 | `crates/goldbot-core/src/agent/state.rs`、`turn.rs`、`runtime.rs` |
| ReAct、工具分派、审批 | `crates/goldbot-core/src/agent/` 下的 `engine.rs`、`executor.rs`、`dispatch.rs`、`approval.rs` |
| 模型、压缩、子代理、验证 | `crates/goldbot-core/src/agent/` 下的 `LLMProvider/`、`context.rs`、`sub_agent/`、`dag.rs`、`verification/` |
| 会话与锁、项目记忆、工具 | `crates/goldbot-core/src/session/`、`memory/`、`tools/` |

## 架构约束

- 执行规则改在核心，界面负责输入、展示与授权交互，ACP 只做协议适配。终端（TUI / `-p`）、GPUI Kit 桌面客户端 `goldesk` 与规划中的 Rust 本地 Web 服务均经 `CoreEngine / SessionHandle` 直接链接 `goldbot-core`，第三方编辑器通过 `goldbot-acp` 或兼容命令 `goldbot acp`（内部同样经 `CoreEngine`）接入。不要为新入口复制执行循环、拼接模型上下文或直接操作会话文件。
- 换端时使用相同工作区、数据目录和会话 ID。由 `SessionManager` 打开已提交的版本，再创建新的 `AgentState`。写入忙时等待或返回占用，版本过期时重新打开，禁止覆盖新版本。
- 所有入口通过 `SessionPolicy`（`terminal_local` / `headless` / `interactive_local` / `desktop_interactive` / `unattended_readonly` / `acp_hosted`）与 `OpenSessionRequest` 选择预设，核心将其转换为内部 `HostProfile` 与 `ExecutionPolicy`。`ExecutionPolicy` 显式声明项目范围、文件边界（`restrict_files` / `file_boundary`）、命令单次授权（`one_time_command_approval`）、计划模式禁用命令与撤销（`plan_blocks_shell_and_undo`）、`ApprovalPolicy`、模型选择和 MCP 配置。`ClientRun` 只存异步宿主的轮内数据，禁止根据它是否存在授予权限。
- UI 通过 `SessionSnapshot` 与 `CoreEvent` 读取状态，所有写操作经 `CoreEngine / SessionHandle` 进入核心（思考等级经 `toggle_thinking` / `set_thought_level` 修改，切换会话由 `CoreEngine` 打开或新建并关闭旧句柄；核心内部在 `clear_context` 时经 `AgentState::replace_session` 重置运行态）。清空当前上下文保留本次授权，重新打开时重建权限。附加目录、审批记忆、MCP 实例、撤销栈和后台任务不得跨端恢复。
- 核心库位于 `crates/goldbot-core`，编译期不依赖 `App`、`Screen`、`crossterm`、`gpui` 或 ACP SDK，内部模块（`agent` / `memory` / `session` / `tools`）收窄为 `pub(crate)`。TUI（`App` 持有 `CoreEngine` + `SessionHandle` + `EventReceiver`，不直接接触或 `Deref` 到 `AgentState`）、ACP 与 GPUI Kit 桌面客户端 `goldesk` 统一通过 `CoreEngine` / `SessionHandle` 接入，由核心内部的 `SessionActor` 驱动 `AgentRuntime`（参见 [docs/core-architecture.md](docs/core-architecture.md)）。
- 用 `TurnInput::new` 校验输入。新任务、跨轮补答和插话在核心内部共用 `begin_turn`，并在 `AgentRuntime::advance` 检查每轮 128 步上限。活动轮次内的回答或插话不重置预算。各入口经 `SessionHandle::submit_turn` / `interject_input`（终端另通过 `enqueue_followup` 排队追问）驱动 `SessionActor` 调用 `AgentRuntime::run_turn_with_interjections`，会话占用时返回忙碌。
- 先回收工具和子任务，再由 `finish_turn` 提交并释放写锁。只有成功提交 `completed` 才报告完成或启动下一条追问。待答、取消、失败或超限时退回未发送的消息。撤销和独立压缩通过 `commit_context` 提交，保留待答状态。
- 统一使用 `AgentEvent`。工具回执通过 `task_event` 交给 `Session::tool_result` 配对并限制回放文本长度。可回放的 `HistoryEvent` 与模型上下文分开保存。回放不得重跑工具。临时预览、原始推理、审批选择和密钥不进入可见历史。
- 动态子代理和 DAG 节点都跟随当前会话模式。`plan` 只读，`agent` 和 `yolo` 的编辑、Shell 和联网搜索还须遵守宿主策略。子代理不能再委派、切换模式或自行批准。TUI 复用命令确认菜单，非交互入口拒绝需要确认的命令。
- ACP 主、子代理共用 `approval.rs` 的审批规则和会话记忆。子任务通过 `Manager` 交回待审操作，沿用子任务调用 ID。主循环串行复核权限、路径、缓冲区和磁盘版本并执行写入。各代理独立记录读取版本，共享本轮撤销和编辑器写入状态。宿主写入或命令执行结果不明时禁止在本机重试。
- Goldesk 交互会话使用 `desktop_interactive` 预设。本机默认权限预选完全访问，首次持久启用须确认风险，拒绝后需要审批。重开保留计划和明确降权，本机独立选择优先于默认值。不得从共享历史或旧自动批准记录授权，不恢复目录许可。计划模式允许内外文件只读，需要审批模式按实际目标授予本次或会话目录权限。计划模式禁用命令。需要审批时每条 Shell 和项目验证命令独立申请仅本次许可，展示完整命令、工作目录与当前账户可访问项目外文件的风险。拒绝文件访问后本轮模型不能自动改走 Shell。
- 终端、单次任务和 ACP 新会话默认 `yolo`，显式选择优先。自动批准仍受本会话已记住的拒绝、命令拦截和文件版本检查约束。自定义验证单独授权。重开时保留 `agent` 和 `plan`，`yolo` 恢复为 `agent`，清空审批记忆。

## 开发与验证

- Rust 2024，默认 `rustfmt`，中文注释，短函数签名尽量单行。按标准库、外部 crate、仓库模块分组导入。共享类型放 `crates/goldbot-core/src/types.rs`，按需公开。
- 沿用模块的错误类型，用 `?` 传播错误，在边界补充上下文并隐藏敏感输入。Tokio 任务应可取消、可回收，阻塞操作移出异步执行线程。
- 单元测试就近放在 `#[cfg(test)]` 模块，隔离临时目录。核心用无界面宿主测试，独立 ACP 进程测试放在 `crates/goldbot-acp/tests/`，跨端测试复用 `crates/goldbot-cli/tests/acp.rs` 和 `crates/goldbot-cli/tests/acp/`，覆盖成功、拒绝、取消和回放。修改跨端规则时补充 `crates/goldbot-cli/tests/acp/parity.rs`，核对共同输入、工具回执、终态与重开后的授权差异。

```bash
cargo fmt --all --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets --all-features
```

根目录是虚拟工作区，使用 Rust 1.100.0 或更新版本。`cargo run` 启动 Goldesk，`cargo run -- --project .` 打开当前项目。`cargo run -p goldbot-cli` 启动 TUI，`cargo run -p goldbot-acp` 启动独立协议进程。`cargo run -p goldbot-cli -- acp` 保留兼容入口，两者共用 `goldbot_acp::run_stdio`。用 `cargo test --locked -p goldbot-cli --test acp` 或 `cargo test --locked -p goldbot-core session::` 做定向回归。

提交前运行 `cargo fmt --all`，遵循 Conventional Commits。PR 说明动机、验证结果和配置影响，TUI 渲染改动附截图或 GIF。不要提交 `target/`、密钥或运行时数据。
