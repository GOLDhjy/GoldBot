# Proposal

## Why

Goldesk 刷新 MiMo 目录受第三方服务可用性影响，各入口看到的能力随缓存而变。当前压缩预留与请求字段分开计算，固定的预留上限可能掩盖不同模型的输出差异。

## What Changes

- 由核心从随版本发布的 JSON 提供五家内置模型及别名、能力和有来源的限制，保留本地配置与手填模型。
- **BREAKING** 移除核心远端目录刷新 API、刷新通知和桌面及终端刷新入口，忽略遗留缓存。
- 主子代理按当前请求的有效输出预算、总窗口及独立输入限制检查自动压缩，保留手动压缩、工具估算、视觉压力与安全余量。

## Capabilities

### New Capabilities

- `model-catalog` 统一离线模型选择和按模型确定请求与压缩预算的规则。

### Modified Capabilities

无。

## Impact

涉及 goldbot-core 供应商、配置门面、请求和上下文预算，Goldesk 设置、TUI 选择器及文档测试。ACP 沿用核心会话接口，已有凭据和历史文件无需迁移。
