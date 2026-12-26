//! GoldBot 与 Goldesk 共享的无 UI 自动更新引擎。
//! 统一仓库配置、GitHub Release 查询、Semver 校验、校验和与安全解包、
//! `.goldbot-install.lock` 锁协议、`.old` 过期备份清理及 Windows 双程序原子替换。

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod install;
pub mod lock;
pub mod release;
pub mod script;

pub const GITHUB_REPO: &str = "GOLDhjy/GoldBot";
pub const INSTALL_PS1_URL: &str =
    "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.ps1";
pub const INSTALL_SH_URL: &str =
    "https://raw.githubusercontent.com/GOLDhjy/GoldBot/master/scripts/install.sh";

pub const CLI_EXE: &str = "goldbot.exe";
pub const GUI_EXE: &str = "goldesk.exe";
pub const WINDOWS_FILES: [&str; 2] = [CLI_EXE, GUI_EXE];
