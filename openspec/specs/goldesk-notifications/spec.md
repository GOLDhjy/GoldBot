# goldesk-notifications Specification

## Purpose
定义 Goldesk 在窗口失焦或最小化时按总开关和分类开关发送 Windows 后台原生系统通知、隐藏敏感正文并去重以及点击通知安全激活原窗口定位会话的行为。

## Requirements
### Requirement: 后台原生通知
Goldesk SHALL 在 Windows 失焦或最小化时按总开关和审批、提问、完成、失败分类发送系统通知。

#### Scenario: 去重与隐私
- **WHEN** 收到实时请求和轮次结果
- **THEN** 同一请求或轮次结果只提醒一次，不包含命令、路径和正文，流式、取消、历史与焦点变化不提醒

#### Scenario: 不支持或关闭
- **WHEN** 系统、平台或本机偏好不允许通知
- **THEN** 保持 Activity 和会话可用，不修改系统通知配置

### Requirement: 点击定位
系统通知 SHALL 只用于恢复原窗口并定位会话。

#### Scenario: 激活与过期
- **WHEN** 点击通知
- **THEN** 仅有效目标可导航，不执行任何审批或回答，过期通知不误跳

