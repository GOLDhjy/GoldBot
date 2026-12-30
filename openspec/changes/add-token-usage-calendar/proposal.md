# Proposal

## Why

现有上下文圆环描述窗口容量，任务摘要缺少工作线程及压缩等调用，无法还原跨端日用量。用户需要知道每天、每周、每月实际收到的 Token 回执以及哪些调用未报告。

## What Changes

- 在共享核心按模型请求记录用量和缺报，提供本地汇总查询。
- 仅在 Goldesk 设置的「模型与凭据」下方增加「Token 用量」，提供绿色年历和项目、模型明细。
- 保留会话、上下文与协议现状，不从旧对话反推消耗。

## Capabilities

### New Capabilities

- `token-usage` 覆盖按请求计量、持久化、跨端汇总和桌面查询。

### Modified Capabilities

无。

## Impact

涉及 goldbot-core 的请求、搜索、数据目录和公开只读查询，以及 goldesk 的设置和交互测试。无费用估算、云端上报或会话迁移。
