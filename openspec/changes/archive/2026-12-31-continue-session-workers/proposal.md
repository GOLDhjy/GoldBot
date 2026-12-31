## Why

日常问答不需要测试清单。独立子智能体已有轮内续派，但下一轮丢失证据，侧栏的过程记录也容易淹没最新答复。

## What Changes

- 先将共享通用测试提示改成一句，保留显式项目验证审批。
- 在主聊天和侧栏区分任务图和子智能体，侧栏只展示每位成员最新派发的公开过程和可复制答复。
- 仅同一打开会话的动态成员可跨轮复用，保持隔离、工具配对和实际用量归属。

## Capabilities

### New Capabilities

- `session-workers`：动态成员的生命周期、派发及公开回放。

### Modified Capabilities

## Impact

调整 Core 提示、子任务和公开事件，Goldesk 视图与跨端测试。同步修订尚未归档的 use-model-led-verification 规范，不改变队列或专用验证规则。
