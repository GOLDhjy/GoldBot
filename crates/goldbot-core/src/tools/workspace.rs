use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::session::{self, SessionError};

/// 当前宿主授予文件工具的附加根。只在本次打开会话期间生效，不写入会话记录。
#[derive(Clone, Debug, Default)]
pub struct AdditionalDirectories(Arc<[PathBuf]>);

impl AdditionalDirectories {
    pub fn new(cwd: &Path, paths: &[PathBuf]) -> session::Result<Self> {
        let mut roots = Vec::new();
        for path in paths {
            let root = session::workspace(path).map_err(|_| {
                SessionError::Invalid("additionalDirectories 必须是已存在的绝对目录")
            })?;
            if root.to_str().is_none() {
                return Err(SessionError::Invalid("附加目录路径无效"));
            }
            if root != cwd && !roots.contains(&root) {
                roots.push(root);
            }
        }
        Ok(Self(roots.into()))
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.0
    }

    /// 只检查已经规范化的真实目标。审批使用同一份解析结果展示和判断范围。
    pub(crate) fn contains(&self, cwd: &Path, resolved: &Path) -> bool {
        resolved.starts_with(cwd) || self.0.iter().any(|root| resolved.starts_with(root))
    }

    /// 所有相对路径只相对主目录解析。使用真实路径判断归属，不能靠名称前缀或链接越界。
    pub fn resolve(&self, cwd: &Path, input: &str) -> Option<PathBuf> {
        let resolved = resolve_normalized_path(cwd, input)?;
        self.contains(cwd, &resolved).then_some(resolved)
    }
}

/// 规范化路径并拒绝设备、管道或失效符号链接，但不限制必须位于当前工作区内。
pub(crate) fn resolve_unrestricted(cwd: &Path, input: &str) -> Option<PathBuf> {
    resolve_normalized_path(cwd, input)
}

fn resolve_normalized_path(cwd: &Path, input: &str) -> Option<PathBuf> {
    if input.is_empty() || input.chars().any(char::is_control) {
        return None;
    }
    #[cfg(windows)]
    if !regular_path(Path::new(input)) {
        return None;
    }
    let path = cwd.join(input);
    let mut parent = path.as_path();
    let mut tail = Vec::new();
    // 新文件向上检查到第一个已存在的目录。失效链接也算存在，规范化失败时拒绝。
    loop {
        match parent.symlink_metadata() {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tail.push(parent.file_name()?);
                parent = parent.parent()?;
            }
            Err(_) => return None,
        }
    }
    let mut resolved = parent.canonicalize().ok()?;
    #[cfg(windows)]
    if !regular_path(&resolved) {
        return None;
    }
    // 不允许把设备、管道或套接字当作文件打开，防止阻塞整个会话。
    if !(resolved.is_dir() || (tail.is_empty() && resolved.is_file())) {
        return None;
    }
    resolved.extend(tail.into_iter().rev());
    Some(resolved)
}

/// 拒绝依赖进程盘符当前目录的路径、设备命名空间、备用数据流及显示歧义。
#[cfg(windows)]
fn regular_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    path.components().all(|part| match part {
        Component::Prefix(p) => {
            path.is_absolute()
                && matches!(
                    p.kind(),
                    Prefix::Disk(_)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                )
        }
        Component::Normal(name) => {
            let Some(name) = name.to_str() else {
                return false;
            };
            let stem = name
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            !name.contains([':', '/'])
                && !name.ends_with([' ', '.'])
                && !matches!(
                    stem.as_str(),
                    "NUL" | "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX"
                )
                && !stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
        }
        _ => true,
    })
}

/// 配置、项目指令和子代理模板的信任范围仍限于原目录。
pub(crate) fn workspace_path(root: &Path, input: &str) -> Option<PathBuf> {
    AdditionalDirectories::default().resolve(root, input)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use anyhow::Result;

    use super::*;
    use crate::tools::{
        atomic_file,
        file_edits::{Edit, FileEdits},
        glob::glob_files,
        search::search_files,
        walk::FileWalk,
    };

    #[test]
    fn existing_and_new_targets_use_real_component_boundaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let cwd = base.join("work");
        let root = base.join("附加");
        let other = base.join("附加-private");
        for dir in [&cwd, &root, &other] {
            fs::create_dir(dir)?;
            fs::write(dir.join("SKILL.md"), "示例")?;
        }
        let dirs = AdditionalDirectories::new(&cwd, std::slice::from_ref(&root))?;
        assert_eq!(dirs.resolve(&cwd, "SKILL.md"), Some(cwd.join("SKILL.md")));
        assert_eq!(
            dirs.resolve(&cwd, "../附加/./SKILL.md"),
            Some(root.join("SKILL.md"))
        );
        let outside = other.join("nested/new.txt");
        let resolved = resolve_unrestricted(&cwd, "../附加-private/nested/new.txt");
        assert_eq!(resolved.as_ref(), Some(&outside));
        assert!(!dirs.contains(&cwd, &outside));
        assert!(dirs.resolve(&cwd, outside.to_str().unwrap()).is_none());
        assert!(resolve_unrestricted(&cwd, "SKILL.md/child").is_none());
        assert!(!outside.parent().unwrap().exists());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn rejects_device_names_drive_relative_paths_and_alternate_streams() {
        for path in [
            r"\\.\pipe\unsafe",
            r"C:relative",
            "file:stream",
            "NUL.txt",
            "COM1",
            "x. ",
        ] {
            assert!(!regular_path(Path::new(path)), "{path}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn redirected_directory_cannot_retarget_search_publish_or_undo() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let cwd = base.join("work");
        let slot = cwd.join("slot");
        let outside = base.join("outside");
        fs::create_dir_all(&slot)?;
        fs::create_dir(&outside)?;
        let mut files = FileEdits::default();
        let target = slot.join("SKILL.md");
        files.apply(&target, Edit::Write("同名同内容"))?;
        fs::write(outside.join("SKILL.md"), "同名同内容")?;
        let roots = AdditionalDirectories::default();
        let pending = FileWalk::new(&slot, None)?.within(&cwd, &roots);
        fs::rename(&slot, base.join("original"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &slot)?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            // 创建 NTFS 目录联接不需要管理员权限。命令只有固定相对路径，工作目录是隔离夹具。
            let output = std::process::Command::new("powershell.exe")
                .current_dir(temp.path())
                .creation_flags(0x08000000)
                .args(["-NoProfile", "-NonInteractive", "-Command",
                    "New-Item -ItemType Junction -Path work/slot -Target (Get-Item outside).FullName -ErrorAction Stop"])
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            resolve_unrestricted(&cwd, "slot/new/file.txt"),
            Some(outside.join("new/file.txt"))
        );
        assert!(roots.resolve(&cwd, "slot/SKILL.md").is_none());
        assert!(glob_files("*.md", pending).is_err());
        let walk = || FileWalk::new(&cwd, None).map(|w| w.within(&cwd, &roots));
        assert_eq!(glob_files("*.md", walk()?)?.match_count, 0);
        assert_eq!(search_files("同名", walk()?)?.match_count, 0);
        assert!(atomic_file::replace_checked(&slot.join("new/file.txt"), None, "不可写").is_err());
        assert!(atomic_file::replace_checked(&target, Some("同名同内容"), "不可写").is_err());
        assert!(files.undo().is_err());
        assert_eq!(fs::read_to_string(outside.join("SKILL.md"))?, "同名同内容");
        assert!(!outside.join("new").exists());
        Ok(())
    }
}
