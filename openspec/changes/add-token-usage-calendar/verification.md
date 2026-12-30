# Token 用量验收记录

2026-12-30 在 Windows 上使用 Rust 1.100.0 验证。模型请求只连本机回环模拟服务，目录、凭据与会话使用隔离夹具。没有读取用户历史、调用外部模型或使用真实额度。下文的请求对账与视觉截图使用两套独立数据。截图中的演示数字只由测试生成。

## 请求对账

预期值来自本机服务预设回执和各用例显式安排的发送次数。实测值读取 Core 的 `token_usage()`，跨进程测试先关闭写入方，再用新引擎读取同一数据目录。模型和项目分组各自求和，与每日总量核对。用例还按自然周、自然月分别对各日求和，核对 Core 的区间查询。

| 端到端用例 | 输入与独立预期 | 实测 Token | 有终值 | 缺报 |
| --- | --- | ---: | ---: | ---: |
| 终端与 ACP 并发，含独立模型搜索 | 42 + 42 + (11 + 7) + 23 = 125 | 125 | 4 | 0 |
| 压缩中换模 | DeepSeek 4 × 42，GLM 42，共 210 | 210 | 5 | 0 |
| 主代理与 DAG 子任务工具循环 | 两个模型各 2 × 42，共 168 | 168 | 4 | 0 |
| 主、子代理重试 | 6 × 42 + 503 回执 9 = 261，另一次 503 无回执 | 261 | 7 | 1 |
| 流中断后回退到非流式 | 3 × 42 = 126，另两次无终值 | 126 | 3 | 2 |
| 取消、真零、字段不完整 | 确认后取消 17 + 0 = 17，另有未确认取消、单分项、null、畸形各一次 | 17 | 2 | 4 |
| 终端、桌面宿主、ACP 审批与回放 | 7 × 42 = 294，另有取消一次，重开和回放不计 | 294 | 7 | 1 |
| 自动化 | 12 + 8 = 20 | 20 | 1 | 0 |
| 非 Tokio 桌面宿主 | 12 + 8 = 20 | 20 | 1 | 0 |
| **合计** | **42 次请求，已知 1,241** | **1,241** | **34** | **8** |

并发用例按项目拆为 83 和 42，按模型拆为 DeepSeek 60 和 GLM 65。SSE 中间累计值 4、重复的两个空 choices 尾帧 23 最终只计一次 23。搜索中缓存 6、推理 2 已包含在输入输出，不再加算。另测用量目录被同名文件占用，聊天仍能完成，重新查询显示统计受限。此故障场景独立于上表。

相关用例见 [跨端对账](../../../crates/goldbot-cli/tests/acp/usage.rs)、[会话与重试](../../../crates/goldbot-cli/tests/acp/session.rs)、[换模](../../../crates/goldbot-cli/tests/acp/config.rs)、[跨端回放](../../../crates/goldbot-cli/tests/acp/parity.rs)、[Core 宿主](../../../crates/goldbot-core/tests/core_engine.rs)。

## 独立边界验证

- [协议](../../../crates/goldbot-core/src/agent/LLMProvider/mod.rs)的七次失败请求中，429 回执 3、长度限制 5 + 6、正文结构错误 20，合计预期和实测均为 34，另外四次缺报。缺凭据的预检未产生记录。[流解析](../../../crates/goldbot-core/src/agent/LLMProvider/response.rs)还覆盖了累计值后继续输出、异常终止、错误尾帧、无效字段及迟迟不结束的失败流。
- [存储与日期](../../../crates/goldbot-core/src/usage/tests.rs)以 2024-02-29 为年历最左日，日已知 6 且缺报 1 次。图外数据计入 2 月的 3 + 4 + 5 + 6 = 18，跨月周为 5 + 6 + 7 = 18。跨年周为 10 + 11 = 21。模拟结束时钟跨午夜、换时区和夏令时跳时、回拨，按结束时当地日期保存。
- 同一请求 ID 两次写入 45，重启查询仍为 45。截断尾行后再写 17，合计 62 且提示受限。两个写入方同时退出前排空 12 × (3 + 4) = 84，另有取消缺报 1 次。测试同时检查数据目录隔离、刷新可见性和敏感字段排除。
- [GPUI 交互](../../../crates/goldesk/src/ui_tests/usage.rs)检查入口顺序、选择日期、按项目和模型切换、回到今天、保留草稿、增量刷新及故障提示。原生测试在真实 GPUI 窗口中执行悬停、点击、切换主题和缩放，仅保存该窗口的渲染结果。

## 界面证据

[浅色和今日项目](evidence/light.png) · [悬停日期和准确值](evidence/hover.png) · [历史日和模型明细](evidence/selected.png) · [深色](evidence/dark.png) · [620 像素窄窗](evidence/narrow.png)

截图的今日为 12 月 30 日，68,472。本周 12 月 28 至 30 日为 87,320 + 135,610 + 68,472 = 291,402，本月截至当天为 1,079,803。悬停 12 月 8 日显示 52,374，点选后所在周为 160,060，模型明细 30,376 + 14,140 + 7,858 = 52,374。复跑会使用运行当天的本地日期，日历和区间随日期移动。

## 复验命令

```powershell
cargo +1.100.0 test --locked -p goldbot-cli --test acp -- usage:: change_during_compaction terminal_node_model_is_used parent_and_worker_retry interrupted_streams_fall_back desktop_approval_cancel_and_replay --nocapture --test-threads=4
cargo +1.100.0 test --locked -p goldbot-core --test core_engine -- automation_reports_usage non_tokio_gpui_style --nocapture
$env:GOLDESK_USAGE_SHOTS = Join-Path (Get-Location) 'target/token-usage-evidence'
cargo +1.100.0 test --locked -p goldesk -- ui_tests::usage::native::windows_usage_calendar --ignored --exact --test-threads=1
cargo +1.100.0 fmt --all --check
cargo +1.100.0 check --locked --workspace --all-targets
cargo +1.100.0 test --locked --workspace
cargo +1.100.0 clippy --locked --workspace --all-targets --all-features
openspec validate add-token-usage-calendar --strict
openspec validate --all --strict
```

定向跨端 8 项、宿主 2 项和 Windows 截图 1 项均通过。工作区测试通过 975 项，失败 0 项，常规跳过 7 项，含上述已单独运行的原生验证。格式和编译通过，Clippy 退出成功，仍有其他模块原有警告。OpenSpec 变更严格校验及全部 13 项严格校验通过。

## 适用边界

- 只统计此数据目录中启用后 Core 发起的模型请求。不同工作区目录分别归组，模型以实际请求体中的标识为准。网关内部重路由、底层透明重传及外部工具自行调用的模型无法逐次观测。未用线上服务验证各供应商实际返回率。
- 仅对明确支持的流式地址请求 `include_usage`。其他地址仍解析已有回执，不为统计补发请求。非成功 HTTP 响应只接受 8 KiB 内可确认完整的 JSON，失败流对迟到尾帧最多额外等待 100 毫秒。未收到可信终值时只列缺报，已知数可能低于账单。
- 正常退出等待排空。进程被强制终止可能丢失尚未落盘的记录。目录完全不可写时，受限标记本身也可能无法持久化。未覆盖的历史不从上下文、会话或文本长度回填。
