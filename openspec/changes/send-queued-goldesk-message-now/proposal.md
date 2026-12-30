# Proposal

## Why

排队时用户可能想提前补充当前任务。现在只能重新输入，排队的原文还会在下一轮重复发送。

## What Changes

- 每条排队消息右侧提供「立即发送」箭头，将该条作为当前轮次的补充，保留其余队列顺序。
- 等待安全点时标明正在发送，未受理时保留原文。保护草稿、附件、焦点、现有单按钮与快捷键。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `goldesk-message-queue` 增加按条立即发送及与自动出队互斥的行为。沿用已实施的 `simplify-goldesk-running-actions` 对输入栏的修改。

## Impact

Core 的会话队列、插话回执、Goldesk 队列面板、测试和桌面说明。沿用文本队列事件，无新依赖或会话存储变更。
