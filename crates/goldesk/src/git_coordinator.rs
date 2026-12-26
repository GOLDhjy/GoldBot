//! 跨会话 Git 写锁协调器。集中管理正在执行分支切换、新建分支、推送或工作树回带时的
//! 受保护根目录，防止同仓库其他会话或子目录在写操作期间并发发起冲突修改。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

/// 跨会话 Git 写互斥协调器（按发起会话 ID 记录正在持有的 Git 根目录集合）。
#[derive(Default, Debug)]
pub(crate) struct GitCoordinator {
    active: HashMap<String, Vec<PathBuf>>,
}

/// 判断一次针对 `scope` 根目录的 Git 写操作是否会影响目标路径 `path`。
/// 子目录通常与上级项目共用仓库文件，但嵌套的工作树拥有独立检出根目录（`root`）；
/// 当目标路径的 Git 根目录信息尚未就绪（`root == None`）时，保守保留保护。
pub(crate) fn affects(scope: &Path, path: &Path, root: Option<&Path>) -> bool {
    path.starts_with(scope) && root.is_none_or(|root| scope.starts_with(root))
}

/// 判断一组 Git 写根目录是否覆盖指定路径（结合其已知检出根目录）。
pub(crate) fn related(roots: &[PathBuf], path: &Path, root: Option<&Path>) -> bool {
    roots.iter().any(|scope| affects(scope, path, root))
}

impl GitCoordinator {
    /// 目标路径（及其已知检出根目录）当前是否正受某次 Git 写操作保护。
    pub(crate) fn is_writing(&self, path: &Path, root: Option<&Path>) -> bool {
        self.active
            .values()
            .any(|scopes| related(scopes, path, root))
    }

    /// 检查拟写入的根目录集合是否与当前已持有的任意 Git 写锁重叠。
    pub(crate) fn has_conflict(&self, roots: &[PathBuf]) -> bool {
        self.active
            .values()
            .any(|scopes| scopes.iter().any(|scope| roots.contains(scope)))
    }

    /// 登记一次由 `owner_id` 发起的 Git 写操作所覆盖的根目录集合。
    pub(crate) fn begin_write(&mut self, owner_id: String, roots: Vec<PathBuf>) {
        self.active.insert(owner_id, roots);
    }

    /// 结束并释放 `owner_id` 持有的 Git 写锁，返回此前受保护的根目录集合。
    pub(crate) fn end_write(&mut self, owner_id: &str) -> Vec<PathBuf> {
        self.active.remove(owner_id).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn affects_protects_subdirs_and_unloaded_paths_but_skips_nested_worktree() {
        let repo = Path::new("/workspace/repo");
        let subdir = Path::new("/workspace/repo/crates/app");
        let nested_wt = Path::new("/workspace/repo/.worktrees/feature");
        let sibling = Path::new("/workspace/other");

        assert!(affects(repo, repo, Some(repo)));
        assert!(affects(repo, subdir, Some(repo)));
        assert!(!affects(repo, sibling, Some(sibling)));

        // 嵌套工作树有独立检出根目录，不应被主仓库写锁误伤。
        assert!(!affects(repo, nested_wt, Some(nested_wt)));
        // 嵌套工作树 Git 信息尚未加载时，保守保护。
        assert!(affects(repo, nested_wt, None));
    }

    #[test]
    fn coordinator_tracks_single_and_handoff_locks_and_releases_cleanly() {
        let mut coord = GitCoordinator::default();
        let main_root = PathBuf::from("/workspace/repo");
        let wt_root = PathBuf::from("/workspace/worktrees/wt1");
        let other_root = PathBuf::from("/workspace/other");

        assert!(!coord.is_writing(&main_root, Some(&main_root)));
        assert!(!coord.has_conflict(std::slice::from_ref(&main_root)));

        // Handoff 同时锁住工作树和主项目。
        coord.begin_write("s1".into(), vec![wt_root.clone(), main_root.clone()]);
        assert!(coord.is_writing(&wt_root, Some(&wt_root)));
        assert!(coord.is_writing(&main_root.join("src"), Some(&main_root)));
        assert!(!coord.is_writing(&other_root, Some(&other_root)));

        assert!(coord.has_conflict(std::slice::from_ref(&main_root)));
        assert!(coord.has_conflict(std::slice::from_ref(&wt_root)));
        assert!(!coord.has_conflict(std::slice::from_ref(&other_root)));

        // 不相关仓库允许并发持有写锁。
        coord.begin_write("s2".into(), vec![other_root.clone()]);
        assert!(coord.is_writing(&other_root, Some(&other_root)));

        // 释放 s1 后主项目与工作树解除阻塞，但 s2 仍受保护。
        let released = coord.end_write("s1");
        assert_eq!(released, vec![wt_root.clone(), main_root.clone()]);
        assert!(!coord.is_writing(&main_root, Some(&main_root)));
        assert!(!coord.is_writing(&wt_root, Some(&wt_root)));
        assert!(coord.is_writing(&other_root, Some(&other_root)));
    }
}
