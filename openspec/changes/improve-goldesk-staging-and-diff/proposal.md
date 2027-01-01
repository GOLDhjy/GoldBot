# Proposal

## Why

Goldesk 的变更面板要逐文件打开预览才能暂存，处理多份相关修改时容易漏选。原始 Git 文件头和块头挤占代码预览空间，窄面板尤为明显。

## What Changes

- 工作区和已暂存分组分别支持批量暂存和取消暂存，提供悬停单项按钮、同组多选与明确的筛选范围。
- 核心按明确的路径集合更新索引，检查快照、项目范围与冲突，保留工作区内容和仅提交暂存区的语义。
- 预览显示紧凑行号和分隔，保留原始补丁复制、逐块评论、逐文件操作及非文本差异提示。

## Capabilities

### New Capabilities
- `goldesk-git-review` 管理项目内变更的选择、索引操作及差异阅读体验。

### Modified Capabilities

无。继续遵守 `goldesk-review-comments` 的原始块引用和草稿约束。

## Impact

涉及 goldbot-core 的本地 Git 接口、Goldesk 审查区、临时仓库与 GPUI 回归测试和桌面文档。不调整模型权限、会话格式或依赖。
