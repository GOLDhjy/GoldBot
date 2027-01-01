# Tasks

## 1. 核心 Git 操作

- [x] 1.1 实现带范围和版本检查的批量索引操作，以临时仓库验证部分暂存、特殊路径、过期状态和越界拒绝。

## 2. 变更列表

- [x] 2.1 实现组按钮、行按钮、同组多选与刷新反馈，更新使用文档，以选择测试和 GPUI 事件验证作用范围。

## 3. 差异预览

- [x] 3.1 实现带行号的紧凑差异与非文本提示，更新文档，以多块正文、分页、评论和复制测试验证原始补丁保留。

## 4. 集成验证

- [x] 4.1 运行格式检查、编译、相关核心与桌面回归及 OpenSpec 严格校验，记录结果。

## 验证记录

- Windows、Rust 1.100.0、Git 2.53.0。通过 `cargo fmt --all --check`、`cargo check --locked --workspace --all-targets` 和 OpenSpec 严格校验。
- `cargo test --locked -p goldbot-core --lib tools::git::` 通过 32 项，写入仅在临时仓库中进行。
- `cargo test --locked -p goldesk` 首轮 252 项通过，12 项忽略，会话记忆用例 `memory_returns_to_exact_renamed_source_while_other_chat_runs` 的草稿断言失败。单独重跑通过，追加 `-- --test-threads=4` 全套重跑 253 项通过、12 项忽略。UI 验证使用 GPUI 内存窗口，未进行原生窗口目视检查。
- `cargo clippy --locked -p goldbot-core -p goldesk --all-targets --all-features` 成功，未改动文件仍有警告。
