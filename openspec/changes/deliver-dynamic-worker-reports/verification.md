# 动态子智能体交付验证

在 Windows 的独立工作树中使用 Rust 1.100.0 验证，基线包含本地 master 的 `4cd9d3b`（Goldesk 聊天末尾的实时进度）。模型使用本机回环 HTTP 服务，界面使用 GPUI 测试窗口，未操作用户窗口或访问线上模型。

## 复现关键时序

以下两个命令分别连续执行五次，五个 Core 用例和一个 Goldesk 用例每次均通过。测试用消息通道控制何时释放 HTTP 回复，以实际事件判定先后顺序。

```powershell
cargo +1.100.0 test --locked -p goldbot-core --test core_engine worker_reports
cargo +1.100.0 test --locked -p goldesk immediate_guidance_during_worker_wait
```

| 覆盖 | 断言 |
| --- | --- |
| 普通插话和排队后立即发送 | 主模型提前退出等待并答复，休息时再次插话可看到流式前半段。放行成员后，无需用户输入即可触发后续请求。历史只含一轮，三段答复各出现一次。 |
| 主模型忙时两位成员先后结束 | 成功和失败均保留，正在生成的主请求正常完成。工具调用与回执配齐后合并交付，下一步没有重复报告。 |
| 续派竞态 | 首次报告尚未交付时拒绝覆盖。收到报告后可用原上下文续派，成员标识相同，派发序号从 1 增至 2。 |
| 休息中停止与多会话并行 | 甲停止后不重启，乙正常唤醒。甲的新轮次没有旧报告。 |
| 提问和子任务审批重叠 | 拒绝写入后成员继续并返回，问题仍等待用户决定。用户答复和报告在正确的工具回执后送达。 |
| Goldesk 窗口 | Alt+Enter 排入两条，点击第二条的立即发送，再按 Enter 插话。收到两次答复后，末尾仍只有一处可见的成员进度。成员报告引发主模型汇报，提交后才处理第一条排队消息。 |

终端与 ACP 在 `crates/goldbot-cli/tests/acp/parity.rs` 另测无显式等待、两位成员分次唤醒和跨端回放。现有显式等待、单停、审批、任务图和跨轮上下文测试一并执行。

## 工作区检查

- `cargo +1.100.0 fmt --all --check` 和 `cargo +1.100.0 check --locked --workspace --all-targets` 通过。
- `cargo +1.100.0 test --locked --workspace --no-fail-fast` 通过。按各测试目标统计，排除子进程重复打印的结果，共 **1029 通过，0 失败，12 忽略**。忽略项为两个子进程夹具入口和十个需要原生桌面的用例。
- `cargo +1.100.0 clippy --locked --workspace --all-targets --all-features` 成功。仍有既有的 Core 17 处和 CLI 1 处警告。
- `openspec validate deliver-dynamic-worker-reports --strict` 和 `openspec validate --all --strict` 通过，全量 19 项。

## 行为边界

阶段答复保留本轮执行权、上下文及请求预算，完成收尾和队列出队仍以成功提交为准。显式等待沿用同批最多 60 秒的限制。主模型休息时不轮询，新的报告、插话或停止会推进事件循环。等待中的审批、提问和不可拆分的工具批次仍需先处理。关闭会话、整轮停止或转跨轮待答会回收后台工作。非交互 `-p` 仍在结束时统一打印结果。
