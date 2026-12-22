pub(crate) mod atomic_file;
pub mod command;
pub(crate) mod file_edits;
pub mod glob;
pub mod mcp;
pub mod safety;
pub mod search;
pub mod shell;
pub mod skills;
pub mod web_search;

use std::path::{Path, PathBuf};

/// 校验外部会话的文件工具目标。新文件向上检查到第一个已存在的目录，
/// 避免符号链接、失效链接或尚未创建的中间目录把写入引向工作区外。
pub(crate) fn workspace_path(root: &Path, input: &str) -> Option<PathBuf> {
    let path = root.join(input);
    let mut parent = path.as_path();
    let mut tail = Vec::new();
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
    // 不允许把设备、管道或套接字当作文件打开，防止阻塞整个会话。
    if !resolved.starts_with(root)
        || !(resolved.is_dir() || (tail.is_empty() && resolved.is_file()))
    {
        return None;
    }
    resolved.extend(tail.into_iter().rev());
    Some(resolved)
}

/// Returns the current user's home directory in a cross-platform way.
/// - Unix/macOS: `$HOME`
/// - Windows: `$USERPROFILE`, then `$HOMEDRIVE$HOMEPATH`
pub fn home_dir() -> Option<PathBuf> {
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
