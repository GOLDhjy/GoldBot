//! 各代理独立记录自己读取或写入的文件版本，共享单轮撤销记录。

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result, anyhow, ensure};

use super::atomic_file;

pub(crate) enum Edit<'a> {
    Write(&'a str),
    Update {
        first: usize,
        last: usize,
        text: &'a str,
    },
}

impl Edit<'_> {
    fn render(&self, before: Option<&str>) -> Result<Arc<str>> {
        Ok(match self {
            Self::Write(text) => (*text).into(),
            Self::Update { first, last, text } => {
                let raw = before.context("文件不存在，无法更新")?;
                replace_lines(raw, *first, *last, text)?.into()
            }
        })
    }
}

#[derive(Clone)]
pub(crate) struct Change {
    pub(crate) before: Option<Arc<str>>,
    pub(crate) after: Arc<str>,
}

type Changes = BTreeMap<PathBuf, Change>;

#[derive(Default, Clone)]
pub(crate) struct FileEdits {
    versions: HashMap<PathBuf, Arc<str>>,
    history: Arc<Mutex<Changes>>,
}

impl FileEdits {
    pub(crate) fn fork(&self) -> Self {
        Self {
            history: Arc::clone(&self.history),
            ..Self::default()
        }
    }

    fn changes(&self) -> Result<MutexGuard<'_, Changes>> {
        self.history
            .lock()
            .map_err(|_| anyhow!("本轮文件修改记录不可用"))
    }

    pub(crate) fn read(
        &mut self,
        path: &Path,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<String> {
        let path = std::path::absolute(path)?;
        let raw: Arc<str> = fs::read_to_string(&path)
            .inspect_err(|err| {
                // 只有显式读取确认文件不存在后，才允许再次新建。
                if err.kind() == ErrorKind::NotFound {
                    self.versions.remove(&path);
                }
            })
            .context("无法读取 UTF-8 文件")?
            .into();
        let body = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let total = body.lines().count();
        let start = offset.unwrap_or(1).saturating_sub(1).min(total);
        let end = start.saturating_add(limit.unwrap_or(total)).min(total);
        let width = total.to_string().len();
        let mut result = String::new();
        for (i, line) in body.lines().enumerate().take(end).skip(start) {
            result.push_str(&format!("{:>width$}: {line}\n", i + 1));
        }
        if total == 0 {
            result.push_str("(empty file)\n");
        } else if start == end {
            return Ok("(empty range)\n".to_string());
        }
        if end < total {
            result.push_str(&format!(
                "... ({} more lines, use offset and limit to read further)\n",
                total - end
            ));
        }
        self.versions.insert(path, raw);
        Ok(result)
    }

    /// 审批预览使用与实际写入相同的版本和行替换规则，不推进版本。
    pub(crate) fn preview(&self, path: &Path, edit: Edit<'_>) -> Result<Change> {
        let path = std::path::absolute(path)?;
        let before = self.versions.get(&path).cloned();
        if let Some(original) = &before {
            check_current(&path, original)?;
        } else {
            ensure!(
                !path.try_exists()?,
                "覆盖已有文件前请先用 read 读取当前版本"
            );
        }
        let after = edit.render(before.as_deref())?;
        Ok(Change { before, after })
    }

    pub(crate) fn apply(&mut self, path: &Path, edit: Edit<'_>) -> Result<Option<Change>> {
        let path = std::path::absolute(path)?;
        let before = self.versions.get(&path).cloned();
        // 同一任务的发布和撤销串行化；最终写入前仍要核对外部进程的修改。
        let mut changes = self.changes()?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(meta.is_file(), "仅允许修改普通文件，不能替换符号链接或目录");
                ensure!(before.is_some(), "覆盖已有文件前请先用 read 读取当前版本");
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                ensure!(before.is_none(), "文件已被删除，请重新 read 确认");
            }
            Err(e) => return Err(e.into()),
        }
        let after = edit.render(before.as_deref())?;
        if before.as_ref() == Some(&after) {
            check_current(&path, &after)?;
            return Ok(None);
        }

        atomic_file::replace(&path, before.as_deref(), &after)?;
        let change = Change { before, after };
        // 若用户在两次写入之间自行编辑，撤销只能回到用户最后编辑的版本。
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        let mut cumulative = change.clone();
        if let Some(previous) = changes.get(&key)
            && change.before.as_ref() == Some(&previous.after)
        {
            cumulative.before = previous.before.clone();
        }
        if cumulative.before.as_ref() == Some(&cumulative.after) {
            changes.remove(&key);
        } else {
            changes.insert(key, cumulative);
        }
        drop(changes);
        // 只记住本代理成功写入的内容，避免把并发修改误认成自己的版本。
        self.versions.insert(path, Arc::clone(&change.after));
        Ok(Some(change))
    }

    pub(crate) fn undo_preview(&self) -> Result<Vec<(PathBuf, bool)>> {
        Ok(self
            .changes()?
            .iter()
            .map(|(path, change)| (path.clone(), change.before.is_none()))
            .collect())
    }

    pub(crate) fn undo(&mut self) -> Result<usize> {
        self.versions.clear();
        let mut changes = self.changes()?;
        // 先检查整批，避免已知冲突造成部分撤销。发布时再次检查。
        for (path, change) in changes.iter() {
            check_current(path, &change.after)?;
        }
        let mut count = 0;
        while let Some(entry) = changes.first_entry() {
            let path = entry.key();
            let change = entry.get();
            let restored = if let Some(before) = &change.before {
                atomic_file::replace(path, Some(&change.after), before)
            } else {
                check_current(path, &change.after).and_then(|_| Ok(fs::remove_file(path)?))
            };
            restored
                .with_context(|| format!("已撤销 {count} 个文件，无法撤销 {}", path.display()))?;
            entry.remove();
            count += 1;
        }
        Ok(count)
    }
}

fn check_current(path: &Path, expected: &str) -> Result<()> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("无法检查文件 {}", path.display()))?;
    ensure!(
        meta.is_file() && !meta.permissions().readonly() && fs::read_to_string(path)? == expected,
        "{} 已变化或不可写，已保留磁盘内容，请重新 read",
        path.display()
    );
    Ok(())
}

fn replace_lines(raw: &str, first: usize, last: usize, text: &str) -> Result<String> {
    let body = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let lines: Vec<_> = body.split_inclusive('\n').collect();
    ensure!(
        first > 0 && first <= last && last <= lines.len(),
        "行号范围 {first}-{last} 无效（共 {} 行），请重新 read",
        lines.len()
    );
    // 只替换选中范围，保留 BOM、未选中区域的混合换行及末行换行状态。
    let start = raw.len() - body.len()
        + lines[..first - 1]
            .iter()
            .map(|line| line.len())
            .sum::<usize>();
    let end = start
        + lines[first - 1..last]
            .iter()
            .map(|line| line.len())
            .sum::<usize>();
    let newline = if lines[first - 1].ends_with("\r\n")
        || (!lines[first - 1].ends_with('\n') && body.contains("\r\n"))
    {
        "\r\n"
    } else {
        "\n"
    };
    let mut result = raw[..start].to_string();
    if !text.is_empty() {
        let normalized = text.replace("\r\n", "\n");
        let replacement = normalized.strip_suffix('\n').unwrap_or(&normalized);
        result.push_str(&replacement.replace('\n', newline));
        if lines[last - 1].ends_with('\n') {
            result.push_str(newline);
        }
    }
    result.push_str(&raw[end..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("goldbot-edits-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn update_preserves_unaffected_bytes_and_handles_explicit_deletions() {
        let raw = "\u{feff}甲\r\n乙\r\n丙\n丁";
        assert_eq!(
            replace_lines(raw, 1, 2, "a\nb").unwrap(),
            "\u{feff}a\r\nb\r\n丙\n丁"
        );
        assert_eq!(
            replace_lines(raw, 2, 2, "").unwrap(),
            "\u{feff}甲\r\n丙\n丁"
        );
        assert_eq!(replace_lines("a\nb", 2, 2, "c").unwrap(), "a\nc");
        assert_eq!(replace_lines("a\r\n", 1, 1, "").unwrap(), "");
        assert!(replace_lines(raw, 1, usize::MAX, "x").is_err());
        assert!(replace_lines(raw, 0, 1, "x").is_err());
    }

    #[test]
    fn consecutive_updates_use_the_last_written_version_and_undo_together() {
        let root = workspace();
        let path = root.join("file.txt");
        fs::write(&path, "a\nb\n").unwrap();
        let mut edits = FileEdits::default();
        edits.read(&path, Some(1), Some(2)).unwrap();
        for (line, text) in [(2, "B"), (1, "A")] {
            let edit = Edit::Update {
                first: line,
                last: line,
                text,
            };
            edits.apply(&path, edit).unwrap().unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "A\nB\n");
        assert_eq!(edits.undo().unwrap(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\n");
        assert!(edits.apply(&path, Edit::Write("unread")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn new_files_keep_their_version_across_no_op_edits() {
        let root = workspace();
        let path = root.join("new.txt");
        let mut edits = FileEdits::default();
        edits.apply(&path, Edit::Write("a")).unwrap();
        assert!(edits.apply(&path, Edit::Write("a")).unwrap().is_none());
        let preview = edits.preview(&path, Edit::Write("b")).unwrap();
        assert_eq!(preview.before.as_deref(), Some("a"));
        fs::write(&path, "external").unwrap();
        assert!(edits.apply(&path, Edit::Write("b")).is_err());
        assert!(edits.preview(&path, Edit::Write("b")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_ranges_neither_grant_nor_discard_a_known_version() {
        let root = workspace();
        let path = root.join("file.txt");
        fs::write(&path, "a").unwrap();
        let mut edits = FileEdits::default();
        edits.read(&path, Some(2), None).unwrap();
        assert!(edits.apply(&path, Edit::Write("unread")).is_err());
        edits.read(&path, None, None).unwrap();
        edits.read(&path, Some(2), None).unwrap();
        edits.apply(&path, Edit::Write("b")).unwrap();
        fs::write(&path, "external").unwrap();
        edits.read(&path, Some(2), None).unwrap();
        assert!(edits.apply(&path, Edit::Write("stale")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_read_never_overwrites_or_recreates_a_user_file() {
        let root = workspace();
        let path = root.join("original.txt");
        let mut edits = FileEdits::default();
        fs::write(&path, "a\nb").unwrap();
        assert!(edits.apply(&path, Edit::Write("")).is_err());
        edits.read(&path, Some(2), Some(1)).unwrap();
        fs::write(&path, "a\nc").unwrap();
        let edit = Edit::Update {
            first: 2,
            last: 2,
            text: "",
        };
        assert!(edits.apply(&path, edit).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nc");
        edits.read(&path, None, None).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(edits.apply(&path, Edit::Write("x")).is_err());
        assert!(edits.apply(&path, Edit::Write("retry")).is_err());
        assert!(!path.exists());
        assert_eq!(edits.undo().unwrap(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn agents_keep_independent_reads_and_share_a_single_undo() {
        let root = workspace();
        let path = root.join("file.txt");
        let new = root.join("new.txt");
        let mut main = FileEdits::default();
        fs::write(&path, "用户的未提交内容").unwrap();
        main.read(&path, None, None).unwrap();
        let mut child = main.fork();
        assert!(child.apply(&path, Edit::Write("unread")).is_err());
        child.read(&path, None, None).unwrap();
        child.apply(&path, Edit::Write("first")).unwrap();
        assert!(main.apply(&path, Edit::Write("stale")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        main.read(&path, None, None).unwrap();
        main.apply(&path, Edit::Write("second")).unwrap();
        child.apply(&new, Edit::Write("created")).unwrap();
        assert_eq!(main.undo_preview().unwrap().len(), 2);
        assert_eq!(main.undo().unwrap(), 2);
        assert!(!new.exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "用户的未提交内容");
        assert!(child.undo_preview().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn undo_checks_every_file_before_changing_anything() {
        let root = workspace();
        let a = root.join("a");
        let b = root.join("b");
        let mut edits = FileEdits::default();
        edits.apply(&a, Edit::Write("keep")).unwrap();
        edits.apply(&b, Edit::Write("created")).unwrap();
        fs::write(&b, "external").unwrap();
        assert!(edits.undo().is_err());
        assert_eq!(fs::read_to_string(&a).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&b).unwrap(), "external");
        edits.read(&b, None, None).unwrap();
        edits.apply(&b, Edit::Write("latest")).unwrap();
        assert_eq!(edits.undo().unwrap(), 2);
        assert_eq!(fs::read_to_string(&b).unwrap(), "external");
        assert!(!a.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reverting_to_the_read_version_leaves_nothing_to_undo() {
        let root = workspace();
        let path = root.join("a");
        fs::write(&path, "original").unwrap();
        let mut edits = FileEdits::default();
        for text in ["edited", "original"] {
            edits.read(&path, None, None).unwrap();
            edits.apply(&path, Edit::Write(text)).unwrap();
        }
        assert!(edits.undo_preview().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
