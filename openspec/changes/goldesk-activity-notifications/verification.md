# Goldesk Activity 与桌面通知验证

2026-12-29 在 Windows 本地独立工作树验证，使用 Cargo 和 rustc 1.100.0，依赖离线解析。Activity 汇总当前实例已加载的所有项目会话。历史会话重新打开后从核心快照恢复待答与最近失败，历史回放不产生未读或通知。已读状态和通知路由只保存在当前进程。

## 自动化检查

| 命令 | 结果 |
| --- | --- |
| `cargo +1.100.0 fmt --all --check` | 通过 |
| `cargo +1.100.0 check --locked --workspace --all-targets` | 通过 |
| `cargo +1.100.0 test --locked --workspace` | 850 通过，0 失败，3 忽略。Goldesk 134 通过，1 忽略 |
| `cargo +1.100.0 clippy --locked --workspace --all-targets --all-features` | 通过。未改动的 Core 有 17 条警告，CLI 有 1 条，Goldesk 无警告 |
| `openspec validate goldesk-activity-notifications --strict` | 通过 |

工作区默认忽略的三个测试包括两个供集成测试启动的 MCP 子进程入口，以及下面单独运行的 Windows 交互演练。

新增八项常规回归，覆盖以下场景。

- 两个隔离项目并行使用真实 Core 会话句柄，本机回环测试模型返回预设响应。Activity 内批准写入后仅目标项目生成文件，拒绝后文件不存在。原选项与自填校验、草稿隔离、跨轮待答重开后补答均通过。
- GPUI 内存窗口模拟失焦、隐藏、恢复与点击。检查空列表、窄窗口、优先排序、计数、实际查看后清除未读、取消与替换请求、防重复、流式事件、历史、过期通知、删除会话和多轮路由。点击只打开目标会话，审批保持待处理。
- 旧偏好缺少通知字段时默认开启。验证总开关、四类开关的独立筛选和序列化，关闭后继续保留 Activity。

## Windows 实测与模拟边界

原生测试进程使用随机独立应用标识和临时数据目录，创建三个项目、五个合成会话。禁用 MCP，不启动更新器或线上模型。通过正式事件消费入口注入合成事件，在原生 GPUI 窗口中渲染并保存窗口截图。

[浅色 Activity](evidence/light.png) · [深色 Activity](evidence/dark.png) · [模拟激活后恢复原会话](evidence/restored.png)

- **系统投递实测**。最小化后窗口报告 `visible=false`。只查询本次测试标识的 WinRT 通知历史，通知权限为 Enabled，返回四个 ToastGeneric。标题均为 Goldesk，正文分别为“有一项权限请求等待审批”“有一个问题等待回答”“任务已完成”“任务未能完成”。无操作按钮、正文内容、命令、项目、路径或会话标识。退出后核对测试注册项与临时数据目录均已移除。
- **激活事件模拟，窗口恢复实测**。桌面处于锁屏状态，无法人工点击系统横幅。在原生窗口向生产激活处理函数传入该审批通知的实际标签，窗口恢复至 `active=true visible=true`，定位到 Studio 的“优化资源加载策略”，结果为 `simulated=true routed=true pending=1`。GPUI 通知回调另由内存窗口测试模拟。Windows 将实际鼠标点击交给 GPUI 的环节及横幅显示效果尚未人工确认。
- **平台范围**。本次运行的是未打包 Windows 测试程序。GPUI 对具有包身份的应用采用系统身份，对普通安装和便携程序按 Goldesk 应用标识登记显示名。未进行正式安装、便携发行包启动、禁用系统通知或非 Windows 运行测试。未更改系统通知设置。其他平台保留 Activity，不发送系统通知。程序退出后不支持依靠旧通知冷启动或接管会话。

## 复现原生演练

在可交互的 Windows 桌面执行下列命令，等待窗口自动最小化，在 20 秒内点击测试审批通知。

```powershell
cargo +1.100.0 test --locked -p goldesk -- --ignored --exact ui_tests::activity::native::windows_activity --nocapture --test-threads=1
```

要复现此次模拟激活，在该测试进程的环境中指定 `GOLDESK_TEST_SIMULATE_CLICK=1`。该模式还会投递其余三类原生通知。截图写入本工作树的 `target/activity-evidence/`。
