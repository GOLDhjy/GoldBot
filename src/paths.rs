//! 各子系统共用的数据目录与展示路径。工作区始终由当前会话提供。

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// 只固定程序启动目录，配置值仍然可以由启动时加载的 .env 覆盖。
/// 终端切换工作目录后，相对的配置目录、会话、项目记忆和日志仍指向同一位置。
pub(crate) fn data_dir() -> PathBuf {
    static LAUNCH_DIR: OnceLock<PathBuf> = OnceLock::new();
    let launch = LAUNCH_DIR.get_or_init(|| std::env::current_dir().unwrap_or_default());
    let base = std::env::var_os("GOLDBOT_MEMORY_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().unwrap_or_default().join(".goldbot"));
    launch.join(base)
}

/// 先检查 HOME，再使用 Windows 用户配置目录。
pub(crate) fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        return Some(PathBuf::from(home));
    }
    if cfg!(target_os = "windows") {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }
        if let (Some(drive), Some(path)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            let mut p = PathBuf::from(drive);
            p.push(path);
            return Some(p);
        }
    }
    None
}

/// 保留文件操作的规范路径，只转换终端和编辑器展示的 Windows 路径。
pub(crate) fn display_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(drive) = text.strip_prefix(r"\\?\")
            && drive.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(drive);
        }
    }
    path.to_owned()
}
