# Proposal

## Why

Goldesk 的聊天消息把本地文件渲染成下划线链接，点击时却只处理 HTTP 和 HTTPS。用户看见构建产物链接后无法找到文件，直接把所有链接交给系统又可能启动程序。

## What Changes

- 支持点击指向本机绝对路径和本地 `file:///` 地址的 Markdown 链接，识别中文、空格、转义与源码位置。
- 按目标类型打开目录、文档或编辑器。对程序、脚本、快捷方式和未识别类型只在文件管理器中定位。
- 拒绝远程文件和其他协议，显示无效、缺失与打开失败提示，保留网页链接行为。

## Capabilities

### New Capabilities

- `goldesk-chat-file-links` 定义聊天中本地文件链接的识别、点击行为和安全边界。

### Modified Capabilities

无。

## Impact

仅涉及 Goldesk 的聊天 Markdown 回调、桌面打开操作及测试，复用现有编辑器选择和通知。保持核心、模型输入、会话存储及其他入口不变。
