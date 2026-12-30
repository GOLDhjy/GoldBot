# Design

## Context

普通聊天、查找高亮和历史回放经过相同的 Markdown 视图。其自定义回调接管 GPUI 默认点击行为，当前只放行网页。Goldesk 已支持在后台查找 VS Code 或 `GOLDESK_EDITOR`，并在顶部显示错误。

## Goals / Non-Goals

只在用户点击时访问本地文件系统。保持 Markdown 标签、查找偏移与复制原文一致，不扩展模型权限、相对路径、裸文本识别或自定义协议。

## Decisions

- [Codex TUI 的链接解析](https://github.com/openai/codex/blob/main/codex-rs/tui/src/markdown_render/local_links.rs)区分本地目标与网页，提取行列。[其文件动作](https://github.com/openai/codex/blob/main/codex-rs/tui/src/sidebar_file.rs)为文档选择默认应用，为 exe 选择定位。这些是开源 TUI 依据。Goldesk 使用已有外部编辑器处理源码，按 [VS Code 的 --goto 约定](https://code.visualstudio.com/docs/configure/command-line)定位，其他自定义编辑器保留路径参数。
- 在统一的聊天点击回调中以实际地址为准，解析位置后只解码一次。后台检查本机路径与文件类型，再将动作交给平台。测试可在系统调用前记录动作。
- 仅对常见文档和媒体启用系统关联，其他未知文件默认定位。Windows 使用可反馈错误的文件管理器选择操作。拒绝远程路径、特殊设备和数据流，避免通过命令解释器打开。

## Risks / Trade-offs

- 扩展名不能证明文件可信。按允许列表分派，遇到文件系统重定向时保守处理。
- GPUI 的系统打开接口不返回结果。Windows 需保留原生 API 的失败信息，其他平台复用 GPUI 并报告可检测的错误。
