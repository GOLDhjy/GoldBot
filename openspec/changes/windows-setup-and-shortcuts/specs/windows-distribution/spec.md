## ADDED Requirements

### Requirement: Windows 双发行包

Windows 发布 MUST 提供现有 x86_64 ZIP 和同版本的离线 Setup.exe，并为两者提供 SHA-256 校验值。

#### Scenario: 使用任一安装入口

- **WHEN** 用户下载 ZIP 或 Setup
- **THEN** 两者包含匹配版本的 goldbot.exe 和 goldesk.exe，ZIP 保持原命名、根目录和安装脚本，可继续供更新使用

### Requirement: 当前用户安装与快捷方式

向导 MUST 支持中文分步操作、选择目录与快捷方式、查看进度和完成后启动 Goldesk。默认安装 MUST 在当前用户的桌面和开始菜单创建指向安装目录中 goldesk.exe 的快捷方式。

#### Scenario: 选择或跳过快捷方式

- **WHEN** 用户取消勾选某一快捷方式，或脚本指定 -NoShortcut 或 -ShortcutDir
- **THEN** 向导遵循勾选项，脚本分别跳过全部或只写入指定目录，重合路径不重复创建

### Requirement: 兼容升级和保留数据的卸载

安装程序 MUST 识别已有受管安装，保留原更新标记，不覆盖未受管的便携副本，并提供系统卸载入口。

#### Scenario: 安装后更新与卸载

- **WHEN** 用户升级已有安装并从 Windows 卸载
- **THEN** 更新后两程序仍可运行，卸载仅移除受管程序和本安装创建的系统集成，保留其他文件、会话和用户配置
