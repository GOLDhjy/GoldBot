//! 清理历史版本遗留的自动批准记录文件。
//! 重开会话不再恢复旧版 `session-modes/<id>.json` 或 `goldesk-modes/<id>.json`，
//! 仅在删除会话时回收对应残留文件。

use std::{
    fs, io,
    path::{Path, PathBuf},
};

const MODES_DIR: &str = "session-modes";
const LEGACY_MODES_DIR: &str = "goldesk-modes";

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

/// 删除指定会话遗留的自动批准记录文件（同时清理 `session-modes` 与旧 `goldesk-modes` 目录）。
pub(crate) fn forget(base: &Path, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Ok(());
    }
    let primary = remove_if_exists(&mode_path(base, id));
    let legacy = remove_if_exists(&legacy_mode_path(base, id));
    primary.and(legacy)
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
    fn forget_removes_current_and_legacy_mode_files_and_ignores_invalid_ids() {
        let base = temp_base("cleanup");
        let id = "1111-2222";
        let current = mode_path(&base, id);
        let legacy = legacy_mode_path(&base, id);
        let escaped = base.join("escape.json");
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&current, br#"{"cwd":"x","additional_directories":[]}"#).unwrap();
        fs::write(&legacy, br#"{"cwd":"x","additional_directories":[]}"#).unwrap();
        fs::write(&escaped, b"keep").unwrap();

        forget(&base, id).unwrap();
        assert!(!current.exists());
        assert!(!legacy.exists());
        // 再次调用保持幂等。
        forget(&base, id).unwrap();

        // 含路径穿越字符的无效 ID 不得触发目录外删除。
        forget(&base, "../escape").unwrap();
        assert!(escaped.is_file());

        fs::remove_dir_all(base).unwrap();
    }
}
