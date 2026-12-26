//! 跨平台官方安装脚本调用封装（供 CLI `goldbot update` 复用）。
use std::{
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};

use crate::{INSTALL_PS1_URL, INSTALL_SH_URL, lock};

/// 构造各平台的官方更新脚本命令：
/// Windows 用 PowerShell 执行 install.ps1，其余平台用 bash 执行 install.sh。
pub fn build_update_command(windows: bool) -> (String, Vec<String>) {
    if windows {
        (
            "powershell".to_string(),
            vec![
                "-NoProfile".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-Command".to_string(),
                format!("irm '{INSTALL_PS1_URL}' | iex"),
            ],
        )
    } else {
        (
            "bash".to_string(),
            vec![
                "-c".to_string(),
                format!("curl -fsSL {INSTALL_SH_URL} | bash"),
            ],
        )
    }
}

/// 按当前可执行文件位置识别由官方安装脚本管理的目录环境变量，确保原地更新。
pub fn detect_install_env(
    exe: &Path,
    is_windows: bool,
    is_unix: bool,
) -> Result<Option<(&'static str, PathBuf)>> {
    let Some(dir) = exe.parent() else {
        return Ok(None);
    };
    if is_windows && lock::has_install_lock(dir) {
        return Ok(Some(("GOLDBOT_INSTALL_DIR", display_path(dir))));
    }
    if is_unix && exe.file_name().is_some_and(|s| s == "goldbot") && dir.join("goldesk").is_file() {
        ensure!(
            !dir.iter().any(|part| part == "Cellar"),
            "请通过 brew upgrade goldbot 更新 Homebrew 安装"
        );
        return Ok(Some(("INSTALL_BIN_DIR", dir.to_path_buf())));
    }
    Ok(None)
}

/// 清理旧备份并执行当前平台的官方更新脚本。
pub fn run_installer_script() -> Result<()> {
    lock::cleanup_stale_backups();
    let (program, args) = build_update_command(cfg!(windows));
    let mut command = Command::new(&program);
    if let Ok(exe) = std::env::current_exe()
        && let Some((key, value)) = detect_install_env(&exe, cfg!(windows), cfg!(unix))?
    {
        command.env(key, value);
    }
    let status = command
        .args(&args)
        .status()
        .with_context(|| format!("无法启动更新命令 {program}"))?;
    if !status.success() {
        bail!(
            "更新脚本执行失败（退出码 {:?}），可稍后重试或参考 README 手动更新。",
            status.code()
        );
    }
    // 旧进程仍在运行时备份文件可能删不掉，留待下次启动清理。
    lock::cleanup_stale_backups();
    Ok(())
}

fn display_path(path: &Path) -> PathBuf {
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
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn windows_update_command_uses_powershell() {
        let (program, args) = build_update_command(true);
        assert_eq!(program, "powershell");
        assert!(args.contains(&"-Command".to_string()));
        let script = args.last().unwrap();
        assert!(script.contains("irm"));
        assert!(script.contains(&format!("'{INSTALL_PS1_URL}'")));
        assert!(script.contains("iex"));
    }

    #[test]
    fn unix_update_command_uses_bash_curl() {
        let (program, args) = build_update_command(false);
        assert_eq!(program, "bash");
        assert_eq!(args[0], "-c");
        let script = &args[1];
        assert!(script.contains("curl -fsSL"));
        assert!(script.contains(INSTALL_SH_URL));
        assert!(script.contains("| bash"));
    }

    #[test]
    fn detect_install_env_respects_lock_and_homebrew_cellar() {
        let tmp = tempfile::tempdir().unwrap();
        let win_dir = tmp.path().join("win");
        fs::create_dir(&win_dir).unwrap();
        let win_exe = win_dir.join("goldbot.exe");
        fs::write(&win_exe, b"exe").unwrap();
        assert_eq!(detect_install_env(&win_exe, true, false).unwrap(), None);
        fs::write(win_dir.join(lock::INSTALL_LOCK_FILE), b"lock").unwrap();
        let detected = detect_install_env(&win_exe, true, false).unwrap().unwrap();
        assert_eq!(detected.0, "GOLDBOT_INSTALL_DIR");
        assert_eq!(detected.1, display_path(&win_dir));

        let unix_dir = tmp.path().join("unix");
        fs::create_dir(&unix_dir).unwrap();
        let unix_exe = unix_dir.join("goldbot");
        fs::write(&unix_exe, b"cli").unwrap();
        assert_eq!(detect_install_env(&unix_exe, false, true).unwrap(), None);
        fs::write(unix_dir.join("goldesk"), b"gui").unwrap();
        let detected = detect_install_env(&unix_exe, false, true).unwrap().unwrap();
        assert_eq!(detected.0, "INSTALL_BIN_DIR");
        assert_eq!(detected.1, unix_dir);

        let cellar_dir = tmp.path().join("Cellar").join("goldbot").join("bin");
        fs::create_dir_all(&cellar_dir).unwrap();
        let cellar_exe = cellar_dir.join("goldbot");
        fs::write(&cellar_exe, b"cli").unwrap();
        fs::write(cellar_dir.join("goldesk"), b"gui").unwrap();
        assert!(detect_install_env(&cellar_exe, false, true).is_err());
    }
}
