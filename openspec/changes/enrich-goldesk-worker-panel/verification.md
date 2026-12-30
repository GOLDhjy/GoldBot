# Goldesk 子任务展示验收

基于本地 master 的 `cec9520`，使用 Rust 1.100.0 和锁定依赖。工作区既有的桌面终端改动和工具链选择均保留在提交之外。没有接入在线模型或打开用户会话。

## 请求与回放

- Core 子代理、DAG 和用量模块 34 项通过。检查了并行上限、未启动即取消、等待多个上游、依赖失败、超时、继续运行、延迟回收、旧版历史、异常退出脱敏和重复帧。
- ACP 用量隔离回环 4 项通过。同批同名任务甲收到 503 回执 9 和重试终值 11，重复尾帧只计一次，继续执行再计 7。乙有一次缺报。重开后新任务复用短编号，独立收到真零。日历含主代理共 363 Token、12 次已报、1 次缺报。另用桌面 Core 会话在静默请求中途取消，核对实时 ID、缺报一次和重开后的相同终态。
- Goldesk 子任务相关测试 13 项通过。覆盖入口和收起、键盘展开、流式更新不抢阅读位置、切换会话、远处任务定位、跨轮重放和缺少终态时显示未知。
- `cargo +1.100.0 fmt --all --check`、`cargo +1.100.0 check --locked --workspace --all-targets`、`cargo +1.100.0 test --locked --workspace`、`cargo +1.100.0 clippy --locked --workspace --all-targets --all-features` 通过。工作区 990 项通过、9 项默认忽略。Clippy 仍有原有的 Core 17 条和 CLI 1 条警告。单项和全部 OpenSpec 严格校验通过。
- 两个默认忽略的 Windows 原生测试另行执行通过。使用独立临时项目、真实 GPUI 渲染与点击。批次和多节点场景注入合成公开事件。集成后增加单节点回环，实际读取临时 SQL 文件再关闭、重开会话。四次本机请求中两次属于该节点，服务未返回用量，侧栏显示缺报两次。未验证真实供应商的计价、网络延迟或其他操作系统。

## 复现

```powershell
cargo +1.100.0 test --locked -p goldbot-core --lib -- agent::sub_agent:: agent::dag:: usage::
cargo +1.100.0 test --locked -p goldbot-core --test core_engine interjection_ends_the_wait_and_lets_the_parent_cancel_a_silent_worker -- --exact
cargo +1.100.0 test --locked -p goldbot-cli --test acp usage::
cargo +1.100.0 test --locked -p goldesk worker
$env:GOLDESK_WORKER_CHAT_SHOTS="$PWD/target/verify-worker-chat"
cargo +1.100.0 test --locked -p goldesk ui_tests::worker_chat::native::windows_worker_chat -- --ignored --exact
cargo +1.100.0 test --locked -p goldesk ui_tests::workers::native::windows_worker_panel -- --ignored --exact
openspec validate enrich-goldesk-worker-panel --strict
openspec validate --all --strict
```

## 原生窗口截图

路径相对仓库根目录。文件由测试生成，保留在本地构建目录。

| 场景 | 文件 |
| --- | --- |
| 单节点回环，重开后收起 | target/verify-worker-chat/single-light.png |
| 单节点回环，定位实际读取步骤与缺报统计 | target/verify-worker-chat/single-linked.png |
| 运行中，聊天折叠 | target/verify-worker-chat/running-light.png |
| 展开任务图，核对等待依赖 | target/verify-worker-chat/expanded-light.png |
| 点击并发导入，定位并展开侧栏 | target/verify-worker-chat/linked-light.png |
| 深色窄窗运行中 | target/verify-worker-chat/expanded-narrow-dark.png |
| 完成后保留展开选择 | target/verify-worker-chat/finished-light.png |
| 超时与跳过，收起时高亮异常 | target/verify-worker-chat/timeout-dark.png |
| 深色窄窗，超时和依赖跳过 | target/verify-worker-chat/timeout-narrow-dark.png |
| 批次和任务图同时活跃 | target/verify-worker-panel/light.png |
| 深色侧栏 | target/verify-worker-panel/dark.png |
| 继续运行、已知用量与缺报、上下文占用 | target/verify-worker-panel/expanded.png |
| 浅色窄窗侧栏 | target/verify-worker-panel/narrow-light.png |
| 深色窄窗侧栏 | target/verify-worker-panel/narrow-dark.png |
| 结束后显示失败、超时、跳过、取消与部分完成 | target/verify-worker-panel/ended.png |
