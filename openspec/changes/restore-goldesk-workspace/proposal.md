# Proposal

## Why

Goldesk 重启后只打开最近项目。上次正在看的会话、尚未发送的文字和阅读位置都要由用户重新寻找。

## What Changes

- 未指定目标时默认重开最近的有效项目及会话，支持新对话的本机文字草稿。
- 按项目和会话保存文字与阅读位置，支持贴底和内容锚点，清空与受理发送后不复活。
- 设置中可关闭和清除现场，避免恢复任务、附件、队列和授权。

## Capabilities

### New Capabilities

- `goldesk-workspace-restore` 定义重启时的目标选择、草稿和阅读位置、失效回退及隐私边界。

### Modified Capabilities

无。

## Impact

只改桌面端及相关测试、文档。核心仍负责会话和授权，不更改共享存储格式或其他入口。
