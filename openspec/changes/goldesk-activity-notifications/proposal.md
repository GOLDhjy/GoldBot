## Why

多个项目的对话可并行执行。用户目前需要逐个进入会话确认请求，窗口失焦时也容易错过结果。

## What Changes

- 增加 Activity 导航、需关注计数、跨项目活动列表、内联审批与问答。
- 按真实可见性标记已读。Windows 后台按事件类别发送简短通知，点击回到原窗口和会话。
- 桌面偏好增加通知总开关和分类开关，提供隔离验证记录。

## Capabilities

### New Capabilities

- `goldesk-activity` 汇总当前窗口会话并安全处理具体请求。
- `goldesk-notifications` 在后台提醒并定位相应会话。

### Modified Capabilities

无。

## Impact

变更集中在 Goldesk 的事件消费、交互卡、导航、设置和 Windows 平台适配。沿用 Core 的会话和权限协议。
