# Proposal

## Why

上下文圆环只有总量，用户难以核对工具、图片和输出空间的影响。相同的文件片段多次进入模型请求时，现有自动压缩会直接请求摘要。

## What Changes

- 核心用统一的请求估算生成互斥分项和可用预算，Goldesk 悬停圆环时显示数字与安全摘要。
- 主、子代理达到压缩条件时优先精简有可靠替代证据的旧读取结果，重新检查压力后再决定是否摘要。
- 保留工具配对和用户可回放历史，维持项目记忆开关、权限与实际用量统计边界。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `context-compaction` 增加上下文分项和安全的低成本精简规则。

## Impact

涉及 goldbot-core 的请求、上下文预算、压缩和快照，Goldesk 圆环及回归测试。不引入服务、新依赖或额外模型请求。
