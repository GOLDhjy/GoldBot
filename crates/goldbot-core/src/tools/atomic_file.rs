use std::{
    fs::{self, File, Permissions},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result, bail, ensure};

use crate::paths::sha256;

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub(crate) enum ReplaceError {
    Changed,
    Other,
}

/// 先在同一目录写完并同步数据，再替换原文件。没有预期原文时只允许新建。
pub(crate) fn replace(path: &Path, expected: Option<&str>, content: &str) -> Result<()> {
    write_atomic(path, expected, content, Target::General)
}

/// 原生编辑和撤销持有已核准的规范路径。创建临时文件和发布之前都要复核。
pub(crate) fn replace_checked(path: &Path, expected: Option<&str>, content: &str) -> Result<()> {
    write_atomic(path, expected, content, Target::Approved)
}

/// 按 SHA-256 指纹核对后原子替换，避免长期在内存中持有整份大文件副本，并准确区分并发写冲突。
pub(crate) fn replace_by_hash(
    path: &Path,
    expected_hash: [u8; 32],
    content: &str,
    private: bool,
) -> std::result::Result<(), ReplaceError> {
    let permissions = writable_permissions(path).map_err(|_| ReplaceError::Other)?;
    let (mut temp, mut file) = create_temp(path, private).map_err(|_| ReplaceError::Other)?;
    file.write_all(content.as_bytes())
        .map_err(|_| ReplaceError::Other)?;
    file.set_permissions(permissions.clone())
        .map_err(|_| ReplaceError::Other)?;
    file.sync_all().map_err(|_| ReplaceError::Other)?;
    drop(file);

    let current_perms = writable_permissions(path).map_err(|_| ReplaceError::Other)?;
    if current_perms != permissions {
        return Err(ReplaceError::Changed);
    }
    let current = fs::read(path).map_err(|_| ReplaceError::Other)?;
    if sha256(&current) != expected_hash {
        return Err(ReplaceError::Changed);
    }
    fs::rename(&temp.path, path).map_err(|_| ReplaceError::Other)?;
    temp.renamed = true;
    Ok(())
}

/// 原子私有覆盖写入：在同一目录以私有权限写完并 `sync_all`，再原子替换目标文件。
pub fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    write_overwrite_io(path, content, true)
}

/// 原子覆盖写入（用于可重建的元数据侧车或记忆文件），先落临时文件并 `sync_all` 再重命名。
pub(crate) fn write_overwrite(path: &Path, content: &str, private: bool) -> Result<()> {
    write_overwrite_io(path, content.as_bytes(), private).context("原子覆盖写入目标文件失败")
}

fn write_overwrite_io(path: &Path, content: &[u8], private: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "无法确定目标文件的父目录"))?;
    fs::create_dir_all(parent)?;
    let (mut temp, mut file) = create_temp_io(path, private)?;
    file.write_all(content)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp.path, path)?;
    temp.renamed = true;
    Ok(())
}

/// 新会话历史可能包含聊天原文和文件差异，在 Unix 上只允许本人读取。
pub(crate) fn create_private(path: &Path, content: &str) -> Result<()> {
    write_atomic(path, None, content, Target::Private)
}

/// 本机配置可以包含密钥。写入时复核读到的版本，并强制使用私有文件权限。
pub(crate) fn replace_private(path: &Path, expected: Option<&str>, content: &str) -> Result<()> {
    write_atomic(path, expected, content, Target::Private)
}

enum Target {
    General,
    Private,
    Approved,
}

fn write_atomic(path: &Path, expected: Option<&str>, content: &str, target: Target) -> Result<()> {
    let parent = path.parent().context("无法确定目标文件的父目录")?;
    let private = matches!(target, Target::Private);
    let check = || -> Result<()> {
        if matches!(target, Target::Approved) {
            let resolved = path
                .to_str()
                .and_then(|p| super::resolve_unrestricted(parent, p));
            ensure!(
                resolved.as_deref() == Some(path),
                "写入目标路径已变化，请重新 read"
            );
        }
        Ok(())
    };
    check()?;
    let permissions = expected.map(|_| writable_permissions(path)).transpose()?;
    if expected.is_none() {
        fs::create_dir_all(parent).context("无法创建目标文件的父目录")?;
        check()?;
    }

    let (mut temp, mut file) = create_temp(path, private || permissions.is_some())?;
    file.write_all(content.as_bytes())
        .context("写入临时文件失败")?;
    if !private && let Some(original) = &permissions {
        file.set_permissions(original.clone())
            .context("无法保留原文件权限")?;
    }
    file.sync_all().context("同步临时文件失败")?;
    drop(file);

    check()?;
    if let Some(original) = expected {
        ensure!(
            Some(writable_permissions(path)?) == permissions,
            "目标文件权限已变化，请重新 read"
        );
        let current = fs::read(path).context("无法复核原文件内容，请重新 read")?;
        ensure!(
            current == original.as_bytes(),
            "目标文件已变化，请重新 read"
        );
        fs::rename(&temp.path, path).context("替换原文件失败")?;
        temp.renamed = true;
    } else {
        // 让文件系统在创建目录项时检查重名，避免覆盖并发创建的文件。
        // exFAT / FAT32 / 部分 SMB 或挂载卷不支持硬链接时，回退到同样具备独占语义的 create_new。
        match fs::hard_link(&temp.path, path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => bail!("目标已存在，请重新 read"),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::Unsupported | ErrorKind::PermissionDenied
                ) =>
            {
                let mut options = File::options();
                options.write(true).create_new(true);
                if private {
                    #[cfg(unix)]
                    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                }
                let mut target = match options.open(path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        bail!("目标已存在，请重新 read")
                    }
                    Err(e) => return Err(e).context("无法创建新文件，请检查目录权限"),
                };
                target
                    .write_all(content.as_bytes())
                    .context("写入新文件失败")?;
                target.sync_all().context("同步新文件失败")?;
            }
            Err(err) => return Err(err).context("无法创建新文件，请检查目录权限及硬链接支持"),
        }
    }
    Ok(())
}

fn writable_permissions(path: &Path) -> Result<Permissions> {
    let metadata = fs::symlink_metadata(path).context("无法确认目标文件是否存在，请重新 read")?;
    ensure!(
        metadata.is_file(),
        "目标必须是普通文件，不能是符号链接，请重新 read"
    );
    let permissions = metadata.permissions();
    ensure!(!permissions.readonly(), "目标文件只读，无法替换");
    Ok(permissions)
}

struct TempPath {
    path: PathBuf,
    renamed: bool,
}

impl Drop for TempPath {
    fn drop(&mut self) {
        // 只清理自己持有的临时路径，重命名后该路径可能已被其他进程复用。
        if !self.renamed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_temp(target: &Path, private: bool) -> Result<(TempPath, File)> {
    create_temp_io(target, private).context("无法创建临时文件")
}

fn create_temp_io(target: &Path, private: bool) -> io::Result<(TempPath, File)> {
    let mut options = File::options();
    options.write(true).create_new(true);
    if private {
        // 创建私有文件或覆盖原文件时，限制临时文件的可见范围。
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    for _ in 0..128 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!(".goldbot-{}-{id}.tmp", std::process::id());
        if target
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        let path = target.with_file_name(name);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        return Ok((
            TempPath {
                path,
                renamed: false,
            },
            file,
        ));
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "临时文件名冲突，请稍后重试",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("goldbot-atomic-{}-{id}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_parent_directories_without_overwriting_a_new_file() {
        let root = test_dir();
        let dir = root.join("nested");
        let file = dir.join("new.txt");
        replace(&file, None, "第一版\r\n").unwrap();
        assert!(replace(&file, None, "第二版").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "第一版\r\n");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_one_concurrent_create_succeeds() {
        let dir = test_dir();
        let file = dir.join("concurrent.txt");
        let gate = std::sync::Barrier::new(2);
        let create = |text: &str| {
            gate.wait();
            replace(&file, None, text).is_ok()
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| create("first"));
            let second = create("second");
            (first.join().unwrap(), second)
        });
        assert_ne!(first, second);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if first { "first" } else { "second" }
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replaces_matching_content_and_preserves_permissions() {
        let dir = test_dir();
        let file = dir.join("existing.txt");
        fs::write(&file, "before").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, Permissions::from_mode(0o750)).unwrap();
        }
        let original = fs::metadata(&file).unwrap().permissions();
        replace(&file, Some("before"), "after").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "after");
        assert_eq!(fs::metadata(&file).unwrap().permissions(), original);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_missing_or_changed_target_and_cleans_up_temp_file() {
        let dir = test_dir();
        let file = dir.join("conflict.txt");
        assert!(replace(&file, Some(""), "new").is_err());
        assert!(!file.exists());
        fs::write(&file, "external").unwrap();
        assert!(replace(&file, Some("previous"), "new").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "external");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_readonly_and_non_regular_targets() {
        let dir = test_dir();
        let file = dir.join("readonly.txt");
        fs::write(&file, "old").unwrap();
        let original = fs::metadata(&file).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&file, readonly).unwrap();
        assert!(replace(&file, Some("old"), "new").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "old");
        fs::set_permissions(&file, original).unwrap();
        assert!(replace(&dir, Some(""), "new").is_err());
        #[cfg(unix)]
        {
            let link = dir.join("symlink");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(replace(&link, Some("old"), "new").is_err());
            assert!(link.is_symlink());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_private_file_creates_parents_overwrites_and_leaves_no_temp_files() {
        let root = test_dir();
        let dir = root.join("nested");
        let file = dir.join("prefs.json");
        write_private_file(&file, b"{\"v\":1}").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{\"v\":1}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        write_private_file(&file, b"{\"v\":2}").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{\"v\":2}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
