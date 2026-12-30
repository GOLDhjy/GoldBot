//! 从当前会话打开外部编辑器，查找和启动都放在后台。
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use goldbot_core::paths::display_path;

const NOT_FOUND: &str =
    "找不到 VS Code。请安装 VS Code 或把 GOLDESK_EDITOR 设为编辑器可执行文件的绝对路径。";

pub(crate) enum Target<'a> {
    Project(&'a Path),
    Source(&'a Path, Option<(u32, u32)>),
}

pub(crate) fn open_editor(target: Target<'_>) -> Result<(), String> {
    let custom = std::env::var_os("GOLDESK_EDITOR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let is_custom = custom.is_some();
    let editor = custom.or_else(default_editor).ok_or(NOT_FOUND)?;
    let mut child = editor_command(&editor, target)?.spawn().map_err(|err| {
        if is_custom {
            format!("无法启动 GOLDESK_EDITOR 指定的编辑器：{err}")
        } else if err.kind() == std::io::ErrorKind::NotFound {
            NOT_FOUND.to_owned()
        } else {
            format!("无法启动 VS Code：{err}")
        }
    })?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn editor_command(editor: &Path, target: Target<'_>) -> Result<Command, String> {
    let mut cmd = Command::new(editor);
    match target {
        Target::Project(dir) => cmd.arg(display_path(dir)),
        Target::Source(path, position) => {
            // Windows 会自动用 cmd.exe 解释批处理参数，禁止让聊天链接走这条路径。
            #[cfg(windows)]
            if !editor
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            {
                return Err("请将 GOLDESK_EDITOR 设为编辑器 .exe 文件的绝对路径。".into());
            }
            if let Some((line, column)) = position
                && editor
                    .file_stem()
                    .is_some_and(|name| name.eq_ignore_ascii_case("code"))
            {
                cmd.arg("--goto")
                    .arg(format!("{}:{line}:{column}", path.display()))
            } else {
                cmd.arg(path)
            }
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    Ok(cmd)
}

#[cfg(not(windows))]
fn default_editor() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    return Some("/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code".into());
    #[cfg(not(target_os = "macos"))]
    Some("code".into())
}

#[cfg(windows)]
fn default_editor() -> Option<PathBuf> {
    use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

    const APP_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\App Paths\Code.exe";
    let registered = [CURRENT_USER, LOCAL_MACHINE]
        .into_iter()
        .filter_map(|root| {
            let value = root.open(APP_PATH).ok()?.get_string("").ok()?;
            Some(PathBuf::from(value.trim().trim_matches('"')))
        });
    let standard = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .flat_map(|base| {
            [
                base.join("Programs/Microsoft VS Code/Code.exe"),
                base.join("Microsoft VS Code/Code.exe"),
            ]
        });
    registered
        .chain(standard)
        .find(|p| p.is_absolute() && p.is_file())
        .or_else(|| vscode_on_path(&std::env::var_os("PATH")?))
}

#[cfg(windows)]
fn vscode_on_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path).filter(|dir| dir.is_absolute()) {
        let exe = dir.join("Code.exe");
        if exe.is_file() {
            return Some(exe);
        }
        // VS Code 通常只把 bin 加入 PATH。直接运行主程序，避免批处理解释项目路径。
        if dir
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("bin"))
            && dir.join("code.cmd").is_file()
            && let Some(root) = dir.parent()
        {
            let exe = root.join("Code.exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use std::{env, fs};

    use super::*;

    #[test]
    fn finds_vscode_from_bin_without_executing_the_batch_file() {
        let root = env::temp_dir().join(format!("Goldesk 编辑器 {}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let bin = root.join("bin");
        let exe = root.join("Code.exe");
        fs::create_dir(&bin).unwrap();
        let path = env::join_paths([Path::new("."), Path::new(""), &bin]).unwrap();
        fs::write(bin.join("code.cmd"), "").unwrap();
        assert_eq!(vscode_on_path(&path), None);
        fs::write(&exe, "").unwrap();
        assert_eq!(vscode_on_path(&path), Some(exe.clone()));
        assert_eq!(vscode_on_path(root.as_os_str()), Some(exe));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn passes_the_workspace_as_one_windows_path() {
        let exe = Path::new(r"E:\Microsoft VS Code\Code.exe");
        let cmd = editor_command(exe, Target::Project(Path::new(r"\\?\G:\项目 A & B"))).unwrap();
        assert_eq!(cmd.get_program(), exe);
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), [r"G:\项目 A & B"]);
    }

    #[test]
    fn goto_is_one_argument_and_custom_editors_keep_the_original_path() {
        let path = Path::new(r"E:\项目 A & B\main.rs");
        let target = || Target::Source(path, Some((64, 2)));
        let code = editor_command(Path::new("Code.exe"), target()).unwrap();
        assert_eq!(
            code.get_args().collect::<Vec<_>>(),
            ["--goto", r"E:\项目 A & B\main.rs:64:2"]
        );
        let other = editor_command(Path::new("custom.exe"), target()).unwrap();
        assert_eq!(other.get_args().collect::<Vec<_>>(), [path.as_os_str()]);
        assert!(editor_command(Path::new("code.cmd"), target()).is_err());
    }
}
