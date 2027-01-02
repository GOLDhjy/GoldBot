# GoldBot 开发指南

**一套 Agent 核心，多种交互入口，统一会话存储。** TUI、单次任务、ACP 以及 GPUI 桌面客户端 `goldesk` 共用 `crates/goldbot-core`，执行规则改在核心，界面负责输入与展示，ACP 只做协议适配。参见 [README](README.md#共享架构)、[AGENTS.md](AGENTS.md)、[会话与 GUI 接入](docs/session.md) 和 [核心库分层设计](docs/core-architecture.md)。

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

- 核心库位于 `crates/goldbot-core`，不依赖 `App`、`Screen`、`crossterm`、`gpui` 或 ACP SDK，内部模块（`agent` / `memory` / `session` / `tools`）收窄为 `pub(crate)`。TUI（`App` 持有 `CoreEngine` + `SessionHandle` + `EventReceiver`，不直接接触或 `Deref` 到 `AgentState`）、ACP（`goldbot-acp` / `goldbot acp`）与 GPUI 桌面端 `goldesk` 统一通过 `CoreEngine` / `SessionHandle` 接入，由核心内部的 `SessionActor` 驱动 `AgentRuntime`。不要为新入口复制执行循环、拼接上下文或直接操作会话文件。
- 入口通过 `SessionPolicy`（`terminal_local` / `headless` / `interactive_local` / `desktop_interactive` / `unattended_readonly` / `acp_hosted`）与 `OpenSessionRequest` 选择预设，核心将其转换为内部 `HostProfile` 与 `ExecutionPolicy`；`ExecutionPolicy` 限制项目范围、文件边界、审批策略、模型选择和 MCP 配置；`ClientRun` 仅存异步宿主轮内数据，禁止据此授予权限。
- 用 `TurnInput::new` 校验输入，新任务、跨轮补答与追问共用 `begin_turn`，在 `advance` 检查每轮 128 步上限。先回收工具和子任务，再由 `finish_turn` 提交并释放写锁；仅成功提交 `completed` 才报告完成或继续下一条排队追问。撤销与独立压缩经 `commit_context` 提交并保留待答状态。
- 换端使用相同工作区、数据目录和会话 ID，经 `SessionManager` 打开已提交版本再重建 `AgentState`；写入忙时等待或返回占用，版本过期必须重开，禁止覆盖新版本。附加目录、审批记忆、MCP 实例、撤销栈和后台任务不跨端恢复。
- 统一使用 `AgentEvent`。可回放的 `HistoryEvent` 与模型上下文分开保存，回放不得重跑工具；临时预览、原始推理、审批选择和密钥不进入可见历史。
- 动态子代理和 DAG 节点都跟随当前会话模式（`plan` 只读，`agent`/`yolo` 的编辑、Shell 与联网搜索受宿主策略限制），不得再委派、切模式或自批。ACP 主、子代理共用 `approval.rs` 规则与会话记忆，经主循环串行复核并写入；各代理独立跟踪读取版本。宿主写入或命令结果不明时禁止在本机重试。
- Goldesk 交互会话使用 `desktop_interactive` 预设。本机默认权限预选完全访问，首次持久启用须确认风险，拒绝后需要审批。重开保留计划和明确降权，本机独立选择优先于默认值。不得从共享历史或旧自动批准记录授权，不恢复目录许可。计划模式允许内外文件只读，需要审批模式按实际目标授予本次或会话目录权限。计划模式禁用命令。需要审批时每条 Shell 和项目验证命令独立申请仅本次许可，展示完整命令、工作目录与当前账户可访问项目外文件的风险。拒绝文件访问后本轮模型不能自动改走 Shell。
- 终端、单次任务和 ACP 新会话默认 `yolo`（显式选择优先），自动批准仍受本会话已记住的拒绝、命令拦截和文件版本检查约束；自定义验证单独授权。重开时保留 `agent`/`plan`，`yolo` 恢复为 `agent` 并清空审批记忆。

## 开发与验证

- Rust 2024，默认 `rustfmt`，中文注释，短函数签名尽量单行。按标准库、外部 crate、仓库模块分组导入。共享类型放 `crates/goldbot-core/src/types.rs`，按需公开。
- 沿用模块的错误类型，用 `?` 传播错误，在边界补充上下文并隐藏敏感输入。Tokio 任务应可取消、可回收，阻塞操作移出异步执行线程。
- 单元测试就近放在 `#[cfg(test)]` 模块，隔离临时目录。核心用无界面宿主测试，独立 ACP 进程测试放在 `crates/goldbot-acp/tests/`，跨端测试复用 `crates/goldbot-cli/tests/acp.rs`、`crates/goldbot-cli/tests/acp/` 与 `crates/goldbot-cli/tests/acp/parity.rs`，覆盖成功、拒绝、取消、回放及重开后的授权差异。

```bash
cargo fmt --all --check
cargo check --locked --workspace --all-targets
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets --all-features
```

根目录是虚拟工作区，使用 Rust 1.100.0 或更新版本。`cargo run` 启动 Goldesk，`cargo run -- --project .` 打开当前项目。`cargo run -p goldbot-cli` 启动 TUI，`cargo run -p goldbot-acp` 启动独立协议进程。`cargo run -p goldbot-cli -- acp` 保留兼容入口，两者共用 `goldbot_acp::run_stdio`。用 `cargo test --locked -p goldbot-cli --test acp` 或 `cargo test --locked -p goldbot-core session::` 做定向回归。

提交前运行 `cargo fmt --all`，遵循 Conventional Commits。PR 说明动机、验证结果和配置影响，TUI 渲染改动附截图或 GIF。不要提交 `target/`、密钥或运行时数据。
