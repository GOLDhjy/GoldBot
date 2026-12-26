## Why

Windows 用户在 Goldesk 中无法获知新版本。下载、退出、替换两个入口再重开项目容易漏掉其中一步，也可能误更新同一台机器上的另一份副本。

## What Changes

- Goldesk 启动时后台检查正式版，允许在设置中关闭或手动触发检查。
- 可更新时在左下角显示下载图标，一次点击完成验证、安全退出、原地替换和重启。
- 忙碌时保护未提交工作，更新失败时给出可重试提示并尽可能恢复旧程序。

## Capabilities

### New Capabilities

- `goldesk-one-click-update` 为 Windows x86_64 安装版和便携版提供桌面更新。

### Modified Capabilities

无。

## Impact

涉及 Goldesk 的窗口、偏好、网络与 Windows 文件操作、测试及独立说明。沿用 GitHub Releases 的 ZIP 和 SHA256SUMS.txt，不改变 CLI、核心会话格式、安装登记、快捷方式或发布流程。
