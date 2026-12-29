## Why

长会话里，用户需要快速找回某段回答或一条工具回执。现有 Ctrl+K 仅筛选项目与会话，手动滚动还容易错过折叠内容。

## What Changes

- 在当前聊天用 Ctrl+F 打开查找框，显示高亮、序号、总数和无结果提示，支持循环前后跳转。
- 按可回看的正文查找并展开相关过程和工具详情，隔离草稿、隐藏信息与其他会话。
- 在流式更新中保持阅读位置，复用现有虚拟列表和回底操作。

## Capabilities

### New Capabilities

- `goldesk-find-in-chat` 规定当前聊天的查找范围、导航、焦点与更新行为。

### Modified Capabilities

无。

## Impact

仅影响 Goldesk 聊天界面、快捷键与测试。沿用现有历史投影及 GPUI Kit，无需修改核心、持久化格式、配置或协议。
