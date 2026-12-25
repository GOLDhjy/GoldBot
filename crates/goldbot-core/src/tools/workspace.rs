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

    /// 所有相对路径只相对主目录解析。使用真实路径判断归属，不能靠名称前缀或链接越界。
    pub fn resolve(&self, cwd: &Path, input: &str) -> Option<PathBuf> {
        let resolved = resolve_normalized_path(cwd, input)?;
        if !resolved.starts_with(cwd) && !self.0.iter().any(|root| resolved.starts_with(root)) {
            return None;
        }
        Some(resolved)
    }
}

/// 规范化路径并拒绝设备、管道或失效符号链接，但不限制必须位于当前工作区内。
pub(crate) fn resolve_unrestricted(cwd: &Path, input: &str) -> Option<PathBuf> {
    resolve_normalized_path(cwd, input)
}

fn resolve_normalized_path(cwd: &Path, input: &str) -> Option<PathBuf> {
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
    // 不允许把设备、管道或套接字当作文件打开，防止阻塞整个会话。
    if !(resolved.is_dir() || (tail.is_empty() && resolved.is_file())) {
        return None;
    }
    resolved.extend(tail.into_iter().rev());
    Some(resolved)
}

/// 配置、项目指令和子代理模板的信任范围仍限于原目录。
pub(crate) fn workspace_path(root: &Path, input: &str) -> Option<PathBuf> {
    AdditionalDirectories::default().resolve(root, input)
}
