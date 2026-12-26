//! 统一的安装锁协议与 `.old` 过期备份清理。
use std::{fs, path::Path};

use crate::WINDOWS_FILES;

/// 由安装脚本 / Setup 创建的安装目录独占锁文件，用于区分正式安装目录与便携版目录。
pub const INSTALL_LOCK_FILE: &str = ".goldbot-install.lock";

/// 便携版更新时使用的临时独占锁（退出自动删除，不留下安装标记）。
pub const PORTABLE_LOCK_FILE: &str = ".goldesk-update.lock";

/// 判断目录是否由正式安装脚本/安装器管理（存在 `.goldbot-install.lock`）。
pub fn has_install_lock(dir: &Path) -> bool {
    dir.join(INSTALL_LOCK_FILE).is_file()
}

/// 尽力删除当前程序旁边遗留的 `.old` 备份（Windows 上运行中的 exe 无法立即删除）。
pub fn cleanup_stale_backups() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    cleanup_stale_backups_for(&exe);
}

/// 清理指定可执行文件所在目录遗留的 `.old` 备份文件。
pub fn cleanup_stale_backups_for(exe: &Path) {
    cleanup_stale_backups_in(exe, cfg!(windows));
}

fn cleanup_stale_backups_in(exe: &Path, is_windows: bool) {
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let _ = fs::remove_file(exe.with_file_name(format!("{name}.old")));
    if is_windows
        && let Some(dir) = exe.parent()
        && has_install_lock(dir)
    {
        for peer in WINDOWS_FILES {
            if dir.join(peer).is_file() {
                let _ = fs::remove_file(dir.join(format!("{peer}.old")));
            }
        }
    }
}

#[cfg(windows)]
mod win {
    use std::{
        fs::{File, OpenOptions},
        os::windows::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
    };

    use anyhow::{Result, ensure};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE,
    };

    use super::{INSTALL_LOCK_FILE, PORTABLE_LOCK_FILE};

    /// 校验路径为普通文件且非重解析点（符号链接/目录联接）。
    pub fn ensure_regular_file(path: &Path) -> Result<()> {
        let metadata = path.symlink_metadata()?;
        ensure!(
            metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "更新路径包含链接或特殊文件"
        );
        Ok(())
    }

    /// 校验目标文件为普通文件且可独占读写（未被其他进程占用）。
    pub fn ensure_writable_exclusive(path: &Path) -> Result<()> {
        ensure_regular_file(path)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(path)?;
        Ok(())
    }

    /// 获取安装目录独占锁：正式安装目录锁定 `.goldbot-install.lock`；
    /// 便携版目录使用 `FILE_FLAG_DELETE_ON_CLOSE` 临时锁 `.goldesk-update.lock`。
    pub fn acquire_install_lock(dir: &Path) -> Result<File> {
        let marker = dir.join(INSTALL_LOCK_FILE);
        let mut options = OpenOptions::new();
        options.read(true).write(true).share_mode(0);
        if marker.try_exists()? {
            ensure_regular_file(&marker)?;
            return Ok(options.open(marker)?);
        }
        // 便携版不能留下安装标记，也不能删除已有的锁文件。
        Ok(options
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(dir.join(PORTABLE_LOCK_FILE))?)
    }
}

#[cfg(windows)]
pub use win::{acquire_install_lock, ensure_regular_file, ensure_writable_exclusive};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_removes_own_old_backup_and_peer_only_when_installed_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("goldbot.exe");
        let gui = dir.path().join("goldesk.exe");
        let cli_old = dir.path().join("goldbot.exe.old");
        let gui_old = dir.path().join("goldesk.exe.old");
        fs::write(&cli, b"cli").unwrap();
        fs::write(&gui, b"gui").unwrap();
        fs::write(&cli_old, b"old cli").unwrap();
        fs::write(&gui_old, b"old gui").unwrap();

        // 无 .goldbot-install.lock 时只删自身 .old，不动旁边的 goldesk.exe.old。
        cleanup_stale_backups_in(&cli, true);
        assert!(!cli_old.exists());
        assert!(gui_old.exists());

        // 存在 .goldbot-install.lock 时，Windows 同步清理旁边的双程序备份。
        fs::write(&cli_old, b"old cli").unwrap();
        fs::write(dir.path().join(INSTALL_LOCK_FILE), b"lock").unwrap();
        assert!(has_install_lock(dir.path()));
        cleanup_stale_backups_in(&cli, true);
        assert!(!cli_old.exists());
        assert!(!gui_old.exists());
    }

    #[cfg(windows)]
    #[test]
    fn install_and_portable_locks_are_exclusive_and_preserve_marker_semantics() {
        let installed = tempfile::tempdir().unwrap();
        let marker = installed.path().join(INSTALL_LOCK_FILE);
        fs::write(&marker, b"lock").unwrap();
        let guard = acquire_install_lock(installed.path()).unwrap();
        assert!(acquire_install_lock(installed.path()).is_err());
        drop(guard);
        assert!(marker.exists());

        let portable = tempfile::tempdir().unwrap();
        let guard = acquire_install_lock(portable.path()).unwrap();
        assert!(acquire_install_lock(portable.path()).is_err());
        drop(guard);
        assert!(!portable.path().join(INSTALL_LOCK_FILE).exists());
        assert!(!portable.path().join(PORTABLE_LOCK_FILE).exists());
    }
}
