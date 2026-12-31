## Why

运行中并列的文字操作挤占输入框底栏，窄窗还会单独占一行。右下角应在有稿时发送补充内容，在空稿时停止。

## What Changes

- 用同一位置的一个圆形按钮展示当前操作，移除两个文字按钮及占位。
- 保留发送键偏好、Alt+Enter 排队、Esc 停止、附件校验和退回消息取回。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `goldesk-message-queue` 调整运行中的主按钮与停止方式。

## Impact

仅涉及 Goldesk 输入区、相关测试和使用说明。Core 与会话协议保持不变。
