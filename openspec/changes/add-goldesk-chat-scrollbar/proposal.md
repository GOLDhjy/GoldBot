## Why

Goldesk 只提供滚轮和回到底部按钮。长对话中用户很难判断所在位置，也无法快速拖到开头查看历史。

## What Changes

- 聊天内容超过一屏时，在消息区右缘常显半透明滑块，悬停时加宽并加深，在浅色、深色下均可辨认。
- 支持快速拖到首尾，保留滚轮、回底、流式跟随和各会话的阅读位置。
- 在窗口改宽、工具折叠及长历史首次打开时维持虚拟列表的按需测量。

## Capabilities

### New Capabilities

- `goldesk-chat-scrollbar` 定义消息区滑块的显示、拖动和跟随行为。

### Modified Capabilities

无。

## Impact

仅影响 Goldesk 聊天区和相关 GUI 测试。沿用现有 GPUI Kit 依赖和会话状态，无需更改核心、存储或配置。
