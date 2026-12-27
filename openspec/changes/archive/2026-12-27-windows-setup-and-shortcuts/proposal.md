## Why

Windows 用户下载 ZIP 后需要自行选择直接运行还是执行脚本安装。希望有能双击使用的中文安装向导，并在安装后从桌面或开始菜单启动 Goldesk。

## What Changes

- 在现有 x64 ZIP 之外发布独立、完整的 Windows Setup，提供目录选择、快捷方式、安装进度、完成启动和当前用户卸载。
- ZIP 安装脚本默认创建两处快捷方式，保留跳过和自定义目录参数。向导兼容脚本安装和原地更新。
- 打包并隔离验证两个发行包，校验清单覆盖两者。保留现有会话、配置、项目数据和未安装的便携副本。

## Capabilities

### New Capabilities

- `windows-distribution` 覆盖 Windows 双产物、受管安装生命周期和用户快捷方式。

### Modified Capabilities

无。

## Impact

涉及 Windows 安装及打包脚本、发布工作流、安装文档和隔离测试。构建向导使用 NSIS，用户无需安装打包工具。维持现有 ZIP 命名与更新接口，GUI 更新代码由独立变更负责。
