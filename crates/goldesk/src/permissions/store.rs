//! 只有本机交互桌面读取此文件。共享会话、旧自动批准和工作现场都不是授权来源。
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use goldbot_core::{OpenSessionRequest, types::AssistMode};
use serde::{Deserialize, Serialize};

use crate::preferences::save_json;

const FILE: &str = "goldesk-permissions.json";
const LOCK: &str = "goldesk-permissions.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Consent {
    Pending,
    Declined,
    Confirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "AssistMode", rename_all = "snake_case")]
enum Mode {
    Plan,
    Off,
    Yolo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Selection {
    cwd: PathBuf,
    id: String,
    directories: Vec<PathBuf>,
    #[serde(with = "Mode")]
    mode: AssistMode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Policy {
    consent: Consent,
    #[serde(with = "Mode")]
    pub default: AssistMode,
    pub remember: bool,
    selections: Vec<Selection>,
}

// 并行启动子进程时，fork 到 exec 之间可能仍有同一打开文件的副本。
// 必须在临界区结束时主动解锁，不能等最后一份描述符关闭。
struct PolicyLock(File);

impl Drop for PolicyLock {
    fn drop(&mut self) {
        if let Err(err) = self.0.unlock() {
            eprintln!("Goldesk 未能释放本机权限文件锁: {err}");
        }
    }
}

// 在核心核对会话版本时继续持有本机文件锁，失败可撤回刚写入的授权。
pub(super) struct Update {
    _lock: PolicyLock,
    base: PathBuf,
    previous: Policy,
    pub next: Policy,
}

impl Update {
    pub fn rollback(self) -> io::Result<Policy> {
        save_json(&self.base, FILE, &self.previous)?;
        Ok(self.previous)
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            consent: Consent::Pending,
            default: AssistMode::Yolo,
            remember: true,
            selections: Vec::new(),
        }
    }
}

impl Policy {
    pub fn load(base: &Path) -> io::Result<Self> {
        // 另一窗口可能尚在等待核心确认版本，此时不得读取可能被回滚的许可。
        let _guard = match File::open(base.join(LOCK)) {
            Ok(file) => {
                file.try_lock_shared().map_err(io::Error::from)?;
                Some(PolicyLock(file))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Self::read(base)
    }

    fn read(base: &Path) -> io::Result<Self> {
        match fs::read(base.join(FILE)) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    // 独立于普通偏好的合并写入，避免其他窗口的旧快照覆盖刚刚撤回的许可。
    pub fn update(base: &Path, edit: impl FnOnce(&mut Self)) -> io::Result<Self> {
        Ok(Self::stage(base, edit)?.next)
    }

    pub(super) fn stage(base: &Path, edit: impl FnOnce(&mut Self)) -> io::Result<Update> {
        fs::create_dir_all(base)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(base.join(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        let lock = PolicyLock(lock);
        let previous = Self::read(base)?;
        let mut next = previous.clone();
        edit(&mut next);
        save_json(base, FILE, &next)?;
        Ok(Update {
            _lock: lock,
            base: base.to_owned(),
            previous,
            next,
        })
    }

    pub fn pending(&self) -> bool {
        self.consent == Consent::Pending
    }

    pub fn confirmed(&self) -> bool {
        self.consent == Consent::Confirmed
    }

    pub fn set_default(&mut self, mode: AssistMode) {
        if mode == AssistMode::Yolo {
            self.consent = Consent::Confirmed;
        } else if self.pending() {
            self.consent = Consent::Declined;
        }
        self.default = mode;
    }

    pub fn set_remember(&mut self, enabled: bool) {
        self.remember = enabled;
        if !enabled {
            self.selections.retain(|s| s.mode != AssistMode::Yolo);
        }
    }

    pub fn forget(&mut self, cwd: &Path, id: &str) {
        self.selections.retain(|s| s.cwd != cwd || s.id != id);
    }

    pub fn has_choice(&self, cwd: &Path, id: &str) -> bool {
        self.selections.iter().any(|s| s.cwd == cwd && s.id == id)
    }

    pub fn select(
        &mut self,
        cwd: &Path,
        id: &str,
        dirs: &[PathBuf],
        mode: AssistMode,
        confirm: bool,
    ) {
        if mode == AssistMode::Yolo {
            if !self.remember {
                return;
            }
            if confirm {
                // 确认单个会话时，偏好文件可能刚被删除。不能借此同意全局预选项。
                if self.pending() {
                    self.default = AssistMode::Off;
                }
                self.consent = Consent::Confirmed;
            }
            if !self.confirmed() {
                return;
            }
        }
        // 保留显式降权，避免关闭记忆后自动改成完全访问。
        self.forget(cwd, id);
        self.selections.push(Selection {
            cwd: cwd.to_owned(),
            id: id.to_owned(),
            directories: dirs.to_vec(),
            mode,
        });
    }

    pub fn effective(&self, cwd: &Path, id: Option<&str>, dirs: &[PathBuf]) -> AssistMode {
        let selection = self
            .selections
            .iter()
            .find(|s| s.cwd == cwd && Some(s.id.as_str()) == id);
        let mode = match selection {
            Some(s) if s.mode == AssistMode::Yolo && (!self.remember || s.directories != dirs) => {
                AssistMode::Off
            }
            Some(s) => s.mode,
            None => self.default,
        };
        if mode == AssistMode::Yolo && !self.confirmed() {
            AssistMode::Off
        } else {
            mode
        }
    }

    // 只构造本机交互请求，不接收或放宽外部宿主策略。核心在取得最新快照后再保留计划模式。
    pub fn request(&self, cwd: &Path, id: Option<&str>, dirs: &[PathBuf]) -> OpenSessionRequest {
        let mode = self.effective(cwd, id, dirs);
        let mut req = OpenSessionRequest::desktop_interactive(cwd)
            .with_additional_directories(dirs.to_vec())
            .with_settings_override(Arc::new(move |settings| {
                if settings.mode != AssistMode::Plan {
                    settings.mode = mode;
                }
            }));
        req.policy.reset_yolo_on_open = mode != AssistMode::Yolo;
        req
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goldbot_core::types::AssistMode::{Off, Plan, Yolo};

    #[test]
    fn duplicated_descriptor_does_not_extend_a_permission_transaction() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let staged = Policy::stage(&base, |p| p.set_default(Yolo)).unwrap();
        let inherited = staged._lock.0.try_clone().unwrap();
        assert_eq!(
            Policy::load(&base).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            Policy::update(&base, |_| {}).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(staged.rollback().unwrap().pending());
        assert!(Policy::load(&base).unwrap().pending());
        Policy::update(&base, |p| p.set_default(Plan)).unwrap();
        assert_eq!(Policy::load(&base).unwrap().default, Plan);
        drop(inherited);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn consent_is_local_and_revocation_survives_reopening() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let a = base.join("a");
        let b = base.join("b");
        let mode = |p: &Policy| p.effective(&a, Some("id"), &[]);
        let change = |edit: fn(&mut Policy)| Policy::update(&base, edit).unwrap();
        let p = Policy::load(&base).unwrap();
        assert!(p.pending() && p.remember && p.default == Yolo);
        assert_eq!(mode(&p), Off);
        assert_eq!(p.effective(&a, None, &[]), Off);
        fs::create_dir_all(base.join("session-modes")).unwrap();
        fs::write(base.join("session-modes/id.json"), "{}").unwrap();
        change(|p| p.set_default(Off));
        let p = Policy::load(&base).unwrap();
        assert!(!p.pending() && !p.confirmed());
        assert_eq!(mode(&p), Off);
        let p = change(|p| p.set_default(Yolo));
        assert_eq!(mode(&p), Yolo);
        assert_eq!(p.effective(&a, None, &[]), Yolo);
        let p = Policy::update(&base, |p| p.select(&a, "id", &[], Off, false)).unwrap();
        assert_eq!(mode(&p), Off);
        assert_eq!(p.effective(&b, Some("id"), &[]), Yolo);
        assert_eq!(p.effective(&a, Some("other"), &[]), Yolo);
        assert_eq!(mode(&change(|p| p.set_remember(false))), Off);
        change(|p| p.set_remember(true));
        change(|p| p.set_default(Off));
        let p = Policy::update(&base, |p| p.select(&a, "id", &[], Yolo, false)).unwrap();
        assert_eq!(mode(&p), Yolo);
        assert_eq!(p.effective(&a, Some("id"), &[b]), Off);
        change(|p| p.set_remember(false));
        assert_eq!(mode(&change(|p| p.set_remember(true))), Off);
        Policy::update(&base, |p| p.select(&a, "id", &[], Plan, false)).unwrap();
        assert_eq!(mode(&change(|p| p.set_default(Yolo))), Plan);
        let staged = Policy::stage(&base, |p| p.select(&a, "id", &[], Yolo, false)).unwrap();
        assert!(Policy::load(&base).is_err());
        assert!(Policy::update(&base, |p| p.set_remember(false)).is_err());
        assert_eq!(mode(&staged.rollback().unwrap()), Plan);
        assert_eq!(mode(&Policy::load(&base).unwrap()), Plan);
        fs::remove_file(base.join(FILE)).unwrap();
        let p = Policy::update(&base, |p| p.select(&a, "id", &[], Yolo, true)).unwrap();
        assert_eq!(mode(&p), Yolo);
        assert_eq!(p.effective(&a, Some("other"), &[]), Off);
        fs::write(base.join(FILE), "broken").unwrap();
        assert!(Policy::load(&base).is_err());
        assert!(Policy::update(&base, |p| p.set_default(Yolo)).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
