## Why

Goldesk 已能点击回答，但中止任务后上一题草稿仍出现在下一题，容易误发。键盘用户无法直接确认回答，聊天也要重新打开才显示问答。

## What Changes

- 提问卡片支持键盘选项导航、确认和中文自填，保留鼠标直接作答和跳过。
- 按会话和问题隔离输入，结束请求后释放焦点和草稿。
- 实时显示已提交的问题和答案，并通过本地模型验证继续执行及取消。

## Capabilities

### New Capabilities

- `goldesk-question` 规定桌面端的单题交互、提交反馈和请求生命周期。

### Modified Capabilities

无。

## Impact

仅涉及 Goldesk 和桌面回归测试。沿用 question 协议、核心会话历史及 CLI、ACP 行为，无新增依赖或数据迁移。
