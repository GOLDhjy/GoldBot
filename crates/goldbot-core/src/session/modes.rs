//! 按会话 ID 持久化的自动批准（Yolo）目录范围记录，供跨端共享并在删会话时自动清理。
//! 存储路径统一使用中立目录 `session-modes/<id>.json`，同时向后兼容读取与清理旧目录 `goldesk-modes/<id>.json`。

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{tools::atomic_file, types::AssistMode};

const MODES_DIR: &str = "session-modes";
const LEGACY_MODES_DIR: &str = "goldesk-modes";

/// 单条会话手动启用的自动批准范围（工作区 + 附加目录）。
/// 仅用于重开时核对范围，绝不从该记录反向授予目录权限。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SessionAutoApproval {
    pub cwd: PathBuf,
    #[serde(default)]
    pub additional_directories: Vec<PathBuf>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn mode_path(base: &Path, id: &str) -> PathBuf {
    base.join(MODES_DIR).join(format!("{id}.json"))
}

fn legacy_mode_path(base: &Path, id: &str) -> PathBuf {
    base.join(LEGACY_MODES_DIR).join(format!("{id}.json"))
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

impl SessionAutoApproval {
    /// 保存会话的自动批准范围；若切换到非 `Yolo` 模式，则自动清除已有记录（含旧路径）。
    /// 写入新路径成功后会清理对应的旧 `goldesk-modes/<id>.json` 文件，完成平滑迁移。
    pub fn save(
        base: &Path,
        id: &str,
        mode: AssistMode,
        cwd: &Path,
        additional_directories: &[PathBuf],
    ) -> io::Result<()> {
        if !valid_id(id) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "无效的会话 ID"));
        }
        if mode != AssistMode::Yolo {
            return Self::forget(base, id);
        }
        let scope = Self {
            cwd: cwd.to_owned(),
            additional_directories: additional_directories.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&scope)?;
        atomic_file::write_private_file(&mode_path(base, id), &bytes)?;
        let _ = remove_if_exists(&legacy_mode_path(base, id));
        Ok(())
    }

    /// 删除指定会话的自动批准记录（同时清理新路径与旧 `goldesk-modes` 路径）。
    pub fn forget(base: &Path, id: &str) -> io::Result<()> {
        if !valid_id(id) {
            return Ok(());
        }
        let primary = remove_if_exists(&mode_path(base, id));
        let legacy = remove_if_exists(&legacy_mode_path(base, id));
        primary.and(legacy)
    }

    /// 读取指定会话的自动批准范围。
    /// 优先读取 `session-modes/<id>.json`；仅当新文件不存在时才回退读取旧 `goldesk-modes/<id>.json`。
    /// 若新文件已存在但损坏，直接返回 `None`（fail-closed），不回退旧文件。
    pub fn load(base: &Path, id: &str) -> Option<Self> {
        if !valid_id(id) {
            return None;
        }
        let primary = mode_path(base, id);
        let bytes = match fs::read(&primary) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::read(legacy_mode_path(base, id)).ok()?
            }
            Err(_) => return None,
        };
        serde_json::from_slice::<Self>(&bytes).ok()
    }

    /// 判断指定会话是否存在且严格匹配给定的工作区与附加目录范围。
    pub fn matches(base: &Path, id: &str, cwd: &Path, additional_directories: &[PathBuf]) -> bool {
        Self::load(base, id).is_some_and(|saved| {
            saved.cwd == cwd && saved.additional_directories == additional_directories
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "goldbot-session-modes-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_load_matches_and_rejects_mismatched_scope_or_invalid_id() {
        let base = temp_base("basic");
        let cwd = base.join("project");
        let sources = vec![base.join("shared")];

        SessionAutoApproval::save(&base, "abcd-1234", AssistMode::Yolo, &cwd, &sources).unwrap();
        assert!(mode_path(&base, "abcd-1234").is_file());
        assert!(SessionAutoApproval::matches(
            &base,
            "abcd-1234",
            &cwd,
            &sources
        ));
        assert!(!SessionAutoApproval::matches(
            &base,
            "dcba-1234",
            &cwd,
            &sources
        ));
        assert!(!SessionAutoApproval::matches(
            &base,
            "abcd-1234",
            &base,
            &sources
        ));
        assert!(!SessionAutoApproval::matches(&base, "abcd-1234", &cwd, &[]));
        assert!(!SessionAutoApproval::matches(
            &base,
            "abcd-1234",
            &cwd,
            &[base.join("other")]
        ));
        assert!(!SessionAutoApproval::matches(
            &base,
            "../escape",
            &cwd,
            &sources
        ));
        assert!(
            SessionAutoApproval::save(&base, "../escape", AssistMode::Yolo, &cwd, &sources)
                .is_err()
        );

        // 切换到非 Yolo 模式时自动清除记录。
        SessionAutoApproval::save(&base, "abcd-1234", AssistMode::Off, &cwd, &sources).unwrap();
        assert!(!mode_path(&base, "abcd-1234").exists());
        assert!(!SessionAutoApproval::matches(
            &base,
            "abcd-1234",
            &cwd,
            &sources
        ));

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn reads_legacy_goldesk_modes_and_migrates_on_save() {
        let base = temp_base("legacy");
        let cwd = base.join("project");
        let sources = vec![base.join("extra")];
        let legacy = legacy_mode_path(&base, "1111-2222");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let payload = serde_json::to_vec_pretty(&SessionAutoApproval {
            cwd: cwd.clone(),
            additional_directories: sources.clone(),
        })
        .unwrap();
        fs::write(&legacy, payload).unwrap();

        // 尚未迁移时可以平滑回退读取旧路径。
        assert!(SessionAutoApproval::matches(
            &base,
            "1111-2222",
            &cwd,
            &sources
        ));

        // 写入新路径时自动迁移并清理旧文件。
        SessionAutoApproval::save(&base, "1111-2222", AssistMode::Yolo, &cwd, &sources).unwrap();
        assert!(mode_path(&base, "1111-2222").is_file());
        assert!(!legacy.exists());
        assert!(SessionAutoApproval::matches(
            &base,
            "1111-2222",
            &cwd,
            &sources
        ));

        // 若新文件损坏但旧文件存在，仍严格 fail-closed，不回退旧权限。
        fs::write(
            &legacy,
            serde_json::to_vec(&SessionAutoApproval {
                cwd: cwd.clone(),
                additional_directories: sources.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        fs::write(mode_path(&base, "1111-2222"), b"{").unwrap();
        assert!(!SessionAutoApproval::matches(
            &base,
            "1111-2222",
            &cwd,
            &sources
        ));

        // forget 同时清理新旧文件。
        SessionAutoApproval::forget(&base, "1111-2222").unwrap();
        assert!(!mode_path(&base, "1111-2222").exists());
        assert!(!legacy.exists());

        fs::remove_dir_all(base).unwrap();
    }
}
