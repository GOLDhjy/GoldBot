//! 由主循环签发的单次命令与外部文件能力凭据。
//! 本模块仅依赖底层路径、安全评估与共享类型，不依赖审批编排、工具分派或子代理。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use tokio::sync::watch;

use crate::{
    tools::safety::{RiskLevel, assess_command_in},
    types::{AssistMode, ExternalFileOp, LlmAction, SessionSettings},
};

/// 不可克隆。由本次审批生成并移交唯一的命令执行者，不能缓存为目录或会话权限。
pub(super) struct CommandPermit {
    command: String,
    cwd: PathBuf,
    verification: bool,
    once: bool,
    settings: watch::Receiver<SessionSettings>,
}

impl CommandPermit {
    pub(super) fn new(
        command: String,
        cwd: PathBuf,
        verification: bool,
        once: bool,
        settings: watch::Receiver<SessionSettings>,
    ) -> Self {
        Self {
            command,
            cwd,
            verification,
            once,
            settings,
        }
    }

    pub(super) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(super) fn is_once(&self) -> bool {
        self.once
    }

    pub(super) fn settings(&self) -> &watch::Receiver<SessionSettings> {
        &self.settings
    }

    pub(super) fn check(&self, cwd: &Path, command: &str, verification: bool) -> Result<()> {
        let mode = if self.once {
            AssistMode::Off
        } else {
            AssistMode::Yolo
        };
        ensure!(
            !self.settings.has_changed().unwrap_or(true) && self.settings.borrow().mode == mode,
            "会话设置已改变，命令授权已失效"
        );
        ensure!(
            self.command == command && self.verification == verification,
            "授权命令或用途不匹配"
        );
        ensure!(
            self.cwd == cwd
                && cwd.is_dir()
                && cwd.canonicalize().is_ok_and(|path| path == self.cwd),
            "命令工作目录已变化，未执行命令"
        );
        let (risk, reason) = assess_command_in(cwd, command);
        ensure!(risk != RiskLevel::Block, reason);
        Ok(())
    }
}

/// 仅由主循环生成。审批与执行都绑定规范目标，并复查用户原始路径，防止联接漂移。
pub(super) struct FilePermit {
    requested: String,
    before: TargetVersion,
    target: PathBuf,
    operation: ExternalFileOp,
    settings: watch::Receiver<SessionSettings>,
    write: bool,
}

#[derive(PartialEq, Eq)]
enum TargetVersion {
    Missing,
    Directory,
    File {
        len: u64,
        modified: std::time::SystemTime,
    },
}

impl FilePermit {
    pub(super) fn capture(
        requested: String,
        target: PathBuf,
        operation: ExternalFileOp,
        settings: watch::Receiver<SessionSettings>,
    ) -> Result<Self> {
        Ok(Self {
            before: Self::metadata(&target)?,
            requested,
            target,
            operation,
            settings,
            write: operation.is_write(),
        })
    }

    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn operation(&self) -> ExternalFileOp {
        self.operation
    }

    pub(super) fn is_write(&self) -> bool {
        self.write
    }

    pub(super) fn settings(&self) -> &watch::Receiver<SessionSettings> {
        &self.settings
    }

    fn metadata(path: &Path) -> Result<TargetVersion> {
        match path.metadata() {
            Ok(info) if info.is_dir() => Ok(TargetVersion::Directory),
            Ok(info) if info.is_file() => Ok(TargetVersion::File {
                len: info.len(),
                modified: info.modified().context("不能检查文件修改时间")?,
            }),
            Ok(_) => bail!("仅允许访问普通文件和目录"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TargetVersion::Missing),
            Err(e) => Err(e).context("不能检查文件属性"),
        }
    }

    pub(super) fn check(&self, cwd: &Path, target: &Path) -> Result<()> {
        ensure!(
            !self.settings.has_changed().unwrap_or(true),
            "会话设置已改变，文件授权已失效"
        );
        ensure!(
            target == self.target
                && Self::metadata(target)? == self.before
                && !(self.write && cwd.join(&self.requested).is_symlink())
                && crate::tools::resolve_unrestricted(cwd, &self.requested).as_deref()
                    == Some(target)
                && target
                    .to_str()
                    .and_then(|p| crate::tools::resolve_unrestricted(cwd, p))
                    .as_deref()
                    == Some(target),
            "授权期间目标路径已变化，已取消操作，请重新核对路径"
        );
        Ok(())
    }

    pub(super) fn resolve(&self, cwd: &Path, action: &LlmAction, path: &str) -> Result<PathBuf> {
        ensure!(
            action.file_operation() == Some(self.operation),
            "授权操作不匹配"
        );
        self.check(cwd, Path::new(path))?;
        Ok(self.target.clone())
    }

    pub(super) fn grant_directory(&self) -> Result<PathBuf> {
        // 不存在的搜索目标不能把一次失败请求扩大为父目录授权。
        ensure!(
            self.before != TargetVersion::Missing || self.operation == ExternalFileOp::Write,
            "外部目标不存在，无法读取或修改"
        );
        if self.before == TargetVersion::Directory {
            ensure!(!self.write, "不能把目录作为文件修改");
            Ok(self.target.clone())
        } else {
            Ok(self
                .target
                .parent()
                .context("没有有效的授权目录")?
                .to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_command_permit_cannot_change_command_purpose_directory_or_mode() -> Result<()> {
        let root = tempfile::tempdir()?;
        let base = root.path().canonicalize()?;
        let cwd = base.join("项目");
        std::fs::create_dir(&cwd)?;
        let (settings, version) = watch::channel(SessionSettings {
            mode: AssistMode::Off,
            ..SessionSettings::defaults()
        });
        let command = "echo tested";
        let permit = CommandPermit::new(command.into(), cwd.clone(), false, true, version);
        permit.check(&cwd, command, false)?;
        assert!(permit.check(&cwd, "echo changed", false).is_err());
        assert!(permit.check(&cwd, command, true).is_err());
        assert!(permit.check(&base, command, false).is_err());
        let moved = base.join("已移动");
        std::fs::rename(&cwd, &moved)?;
        assert!(permit.check(&cwd, command, false).is_err());
        std::fs::rename(&moved, &cwd)?;
        settings.send_modify(|s| s.mode = AssistMode::Yolo);
        settings.send_modify(|s| s.mode = AssistMode::Off);
        assert!(permit.check(&cwd, command, false).is_err());
        Ok(())
    }
}
