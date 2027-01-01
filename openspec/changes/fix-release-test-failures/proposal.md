# Proposal

## Why

v1.3.7 三个平台在工作区测试阶段共报告五项失败。需要区分实际持久化风险、跨平台按键含义和测试清理时序，并保留每项原有断言。

## What Changes

- 针对取消结算、多写者竞争和权限锁生命周期建立可重复的回归，修正已证实的存储问题。
- 用平台原生全选键检查多字节记忆文本，确保异步现场写入结束后才清理测试目录。
- 用未占用的新补丁版本运行现有打包流程，保留原标签。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

无。沿用 token-usage、goldesk-file-permissions、project-memory 和工作现场恢复的既有约束。

## Impact

涉及 goldbot-core 用量日志、Goldesk 本机权限与桌面回归测试、工作区版本与打包文档。不改变数据格式、权限默认值、公开接口或发布矩阵。
