# goldesk-chat-file-links Specification

## Purpose

让 Goldesk 用户从助手消息中直接查看本地文档、定位源码或找到构建产物，同时阻止消息里的链接触发程序执行、命令解释或远程文件访问。

## Requirements

### Requirement: 聊天链接导航

Goldesk SHALL 在用户点击聊天 Markdown 链接时按实际目标处理本地绝对路径和本机文件 URI，保留 HTTP 和 HTTPS 的浏览器行为。

#### Scenario: 文档和目录

- **WHEN** 用户点击指向已有文档、图片或目录的本机绝对路径或 `file:///` 链接，路径含中文、空格或百分号编码
- **THEN** 打开相应文档、图片或文件夹，按 UTF-8 解码一次，保留字面加号

#### Scenario: 源码定位

- **WHEN** 用户点击源码链接，如 `/E:/项目/main.rs:64:2` 或 `file:///E:/项目/main.rs#L64C2`
- **THEN** 使用已有编辑器打开该文件，在 VS Code 中定位到第 64 行第 2 列

#### Scenario: 网页

- **WHEN** 用户点击 HTTP 或 HTTPS 链接
- **THEN** 将原网页地址交给浏览器

### Requirement: 本地打开边界

Goldesk SHALL 仅处理明确允许的本地目标，避免把聊天链接作为程序或命令执行，拒绝或失败时向用户显示提示。

#### Scenario: 定位程序

- **WHEN** 用户点击指向 `goldesk.exe`、脚本、快捷方式或未识别类型的链接，包括标签伪装为文档或带行号的链接
- **THEN** 在文件管理器中选中该文件，不执行目标

#### Scenario: 拒绝与失败

- **WHEN** 地址指向远程文件、其他协议、无效路径、缺失目标或打开操作返回错误
- **THEN** 显示相应提示，不回退到执行链接
