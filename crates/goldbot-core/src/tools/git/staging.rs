//! 变更列表按同一份快照操作，批量写入前先核对全部目标。

use std::{
    collections::BTreeSet,
    io::{Seek, Write},
};

use super::{Context, Path, Result, Status, ensure, run_with_input, status, transfer};

fn version(s: &Status, name: &str) -> Result<Option<transfer::Version>> {
    let path = transfer::file_path(&s.root, name)?;
    ensure!(path.starts_with(&s.cwd), "文件超出项目范围");
    transfer::version(&path)
}

/// 仅供本地审查面板使用。冲突、链接、子仓库与不可读文件仍显示在列表中。
pub fn review_status(cwd: &Path) -> Result<Status> {
    let mut s = status(cwd)?;
    // 文件与目录互换时，即使是字面路径也可能递归匹配另一组中的子项。
    let parents: BTreeSet<_> = s
        .changes
        .iter()
        .flat_map(|c| Path::new(&c.path).ancestors().skip(1))
        .collect();
    for file in &s.changes {
        if file.kind != 'U'
            && !parents.contains(Path::new(&file.path))
            && !s.versions.contains_key(&file.path)
            && let Ok(v) = version(&s, &file.path)
        {
            s.versions.insert(file.path.clone(), v);
        }
    }
    Ok(s)
}

impl Status {
    /// 行号由当前快照确定，同一路径的两个分组有不同的行号。
    pub fn can_toggle(&self, row: usize) -> bool {
        self.changes
            .get(row)
            .is_some_and(|c| c.kind != 'U' && self.versions.contains_key(&c.path))
    }

    /// 工作区行执行暂存，已暂存行只重置索引。禁止跨组、空集合和过期快照。
    pub fn toggle_staging(&self, rows: &[usize]) -> Result<()> {
        let first = rows
            .first()
            .and_then(|i| self.changes.get(*i))
            .context("请选择文件")?;
        let now = status(&self.cwd)?;
        ensure!(
            now.root == self.root
                && now.cwd == self.cwd
                && now.branch == self.branch
                && now.head == self.head
                && now.index == self.index
                && now.changes == self.changes,
            "仓库或变更列表已变化，请重新选择"
        );
        // 通过匿名文件传入 NUL 分隔的字面路径，避免命令行长度限制和特殊字符转义。
        let mut paths = tempfile::tempfile()?;
        for &i in rows {
            ensure!(self.can_toggle(i), "存在无法操作的文件，请重新选择");
            let file = &self.changes[i];
            ensure!(file.staged == first.staged, "请选择同一组中的文件");
            ensure!(
                version(self, &file.path)? == self.versions[&file.path],
                "文件已变化，请重新选择"
            );
            paths.write_all(file.path.as_bytes())?;
            paths.write_all(&[0])?;
        }
        paths.rewind()?;
        let mut args = if first.staged {
            vec!["reset", "--quiet"]
        } else {
            vec!["add"]
        };
        args.extend(["--pathspec-from-file=-", "--pathspec-file-nul"]);
        run_with_input(&self.root, &args, paths.into())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::tools::git::{run, tests::Repo, text};

    fn row(s: &Status, path: &str, staged: bool) -> usize {
        s.changes
            .iter()
            .position(|c| c.path == path && c.staged == staged)
            .unwrap()
    }

    #[test]
    fn literal_batch_in_subdirectory_keeps_partial_and_unselected_changes() {
        let repo = Repo::new();
        let root = &repo.0;
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        for name in ["sub/-中文 [1]", "sub/-中文 1", "sub/b", "outside"] {
            fs::write(root.join(name), "base").unwrap();
        }
        let s = review_status(&sub).unwrap();
        let selected = [row(&s, "sub/-中文 [1]", false), row(&s, "sub/b", false)];
        s.toggle_staging(&selected).unwrap();
        assert_eq!(
            text(root, &["ls-files", "-z"]).unwrap(),
            "sub/-中文 [1]\0sub/b\0"
        );
        let s = review_status(&sub).unwrap();
        s.toggle_staging(&[row(&s, "sub/b", true)]).unwrap();
        assert_eq!(fs::read(sub.join("b")).unwrap(), b"base");
        status(root).unwrap().commit("initial").unwrap();
        let path = sub.join("-中文 [1]");
        fs::write(&path, "index").unwrap();
        run(root, &["add", "--", "sub/-中文 [1]", "sub/b"]).unwrap();
        fs::write(&path, "working").unwrap();
        let s = review_status(&sub).unwrap();
        let staged = row(&s, "sub/-中文 [1]", true);
        let working = row(&s, "sub/-中文 [1]", false);
        assert!(s.toggle_staging(&[staged, working]).is_err());
        assert_eq!(text(root, &["show", ":sub/-中文 [1]"]).unwrap(), "index");
        s.toggle_staging(&[staged, row(&s, "sub/b", true)]).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"working");
        assert_eq!(fs::read(sub.join("b")).unwrap(), b"base");
        assert_eq!(text(root, &["show", ":sub/-中文 [1]"]).unwrap(), "base");
        assert!(!status(root).unwrap().can_commit());
    }

    #[test]
    fn conflict_is_not_resolved_by_staging_a_neighbor() {
        let repo = Repo::new();
        let root = &repo.0;
        let write = |value| {
            fs::write(root.join("shared"), value).unwrap();
            run(root, &["add", "shared"]).unwrap();
            run(root, &["commit", "-m", value]).unwrap();
        };
        write("base");
        run(root, &["checkout", "-qb", "left"]).unwrap();
        write("left");
        run(root, &["checkout", "-qb", "right", "HEAD~1"]).unwrap();
        write("right");
        assert!(run(root, &["merge", "left"]).is_err());
        fs::write(root.join("other"), "ok").unwrap();
        let conflicts = run(root, &["ls-files", "-u"]).unwrap();
        assert!(!conflicts.is_empty());
        let s = review_status(root).unwrap();
        let conflict = row(&s, "shared", false);
        let other = row(&s, "other", false);
        assert!(!s.can_toggle(conflict));
        assert!(s.toggle_staging(&[other, conflict]).is_err());
        s.toggle_staging(&[other]).unwrap();
        assert_eq!(run(root, &["ls-files", "-u"]).unwrap(), conflicts);
        assert!(!status(root).unwrap().can_commit());
    }

    #[test]
    fn directory_replacement_cannot_reset_hidden_descendants() {
        let repo = Repo::new();
        let root = &repo.0;
        let dir = root.join("dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("hidden"), "old").unwrap();
        run(root, &["add", "dir/hidden"]).unwrap();
        status(root).unwrap().commit("base").unwrap();
        fs::remove_file(dir.join("hidden")).unwrap();
        fs::remove_dir(&dir).unwrap();
        fs::write(&dir, "new").unwrap();
        run(root, &["add", "dir"]).unwrap();
        let s = review_status(root).unwrap();
        assert!(!s.can_toggle(row(&s, "dir", true)));
        assert!(s.toggle_staging(&[row(&s, "dir", true)]).is_err());
        assert_eq!(text(root, &["ls-files"]).unwrap(), "dir\n");
    }

    #[test]
    fn stale_or_unsafe_target_rejects_entire_batch() {
        let repo = Repo::new();
        let root = &repo.0;
        fs::write(root.join("a"), "one").unwrap();
        fs::write(root.join("b"), "two").unwrap();
        let s = review_status(root).unwrap();
        assert!(s.toggle_staging(&[]).is_err());
        assert!(s.toggle_staging(&[0, 99]).is_err());
        fs::write(root.join("b"), "new").unwrap();
        assert!(s.toggle_staging(&[0, 1]).is_err());
        assert!(!status(root).unwrap().can_commit());
        let s = review_status(root).unwrap();
        run(root, &["add", "b"]).unwrap();
        assert!(s.toggle_staging(&[0]).is_err());
        assert_eq!(text(root, &["ls-files"]).unwrap(), "b\n");
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        run(&nested, &["init", "--quiet"]).unwrap();
        let s = review_status(root).unwrap();
        let other = s
            .changes
            .iter()
            .position(|c| c.path.starts_with("nested"))
            .unwrap();
        assert!(!s.can_toggle(other));
        assert!(s.toggle_staging(&[row(&s, "a", false), other]).is_err());
        assert_eq!(text(root, &["ls-files"]).unwrap(), "b\n");
    }
}
