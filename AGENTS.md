# GoldBot 开发指南

TUI、单次任务和 ACP 共用一套 Agent 核心。**执行规则改在核心，界面负责输入和展示，ACP 只做协议适配。** 参见 [README](README.md#共享架构) 和 [会话与 GUI 接入](docs/session.md)。

## 代码分工

| 改动 | 入口 |
| --- | --- |
| 终端启动、按键、渲染 | `src/main.rs` 的 `App` 和 `src/ui/` 的 `Screen` |
| 协议、能力协商、宿主请求 | `src/acp/`，标准输出只传 JSON-RPC |
| 执行状态、轮次与调度 | `src/agent/state.rs`、`turn.rs`、`runtime.rs` |
| ReAct、工具分派、审批 | `src/agent/` 下的 `engine.rs`、`executor.rs`、`dispatch.rs`、`approval.rs` |
| 模型、压缩、子代理、验证 | `src/agent/` 下的 `LLMProvider/`、`context.rs`、`sub_agent/`、`dag.rs`、`verification/` |
| 会话与锁、项目记忆、工具 | `src/session/`、`src/memory/`、`src/tools/` |

## 架构约束

- 核心不依赖 `App`、`Screen`、`crossterm` 或 ACP SDK。TUI 用 `poll` 和 `advance` 驱动 `AgentRuntime`。异步宿主实现 `Host` 和 `Reviewer`，调用 `AgentRuntime::run_turn`。独立 GUI 走 `goldbot acp`。
- 用 `TurnInput::new` 校验输入，`AgentState` 隔离会话执行状态，`SessionManager` 和 `Session` 管理会话。取消后等工具和子任务退出再释放写锁。
- 统一使用 `AgentEvent`。可回放事件写入 `HistoryEvent`，与模型上下文分开保存。回放不得重跑工具。临时预览、原始推理、审批选择和密钥不进入可见历史。
- 主代理和子代理共用工具核心。审批后复核权限、路径和文件版本。宿主写入或命令执行结果不明时禁止在本机重试。
- 新会话默认 `yolo`，显式选择优先。自动批准仍受本会话已记住的拒绝、命令拦截和 ACP 子代理只读限制约束。自定义验证单独授权。重开时保留 `agent` 和 `plan`，`yolo` 恢复为 `agent`，清空审批记忆。

## 开发与验证

- Rust 2024，默认 `rustfmt`，中文注释，短函数签名尽量单行。按标准库、外部 crate、仓库模块分组导入。共享类型放 `src/types.rs`，按需公开。
- 沿用模块的错误类型，用 `?` 传播错误，在边界补充上下文并隐藏敏感输入。Tokio 任务应可取消、可回收，阻塞操作移出异步执行线程。
- 单元测试就近放在 `#[cfg(test)]` 模块，隔离临时目录。核心用无界面宿主测试，跨端测试复用 `tests/acp.rs` 和 `tests/acp/`，覆盖成功、拒绝、取消和回放。

```bash
cargo fmt --check
cargo check --locked --all-targets
cargo test --locked
cargo clippy --locked --all-targets --all-features
```

`cargo run` 启动 TUI，`cargo run -- acp` 启动协议进程。用 `cargo test --locked --test acp` 或 `cargo test --locked session::` 做定向回归。

提交前运行 `cargo fmt`，遵循 Conventional Commits。PR 说明动机、验证结果和配置影响，TUI 渲染改动附截图或 GIF。不要提交 `target/`、密钥或运行时数据。
