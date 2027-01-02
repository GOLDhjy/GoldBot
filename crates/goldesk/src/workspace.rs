//! 工作区、偏好持久化、会话列表刷新防重入与导航历史状态机。
//! 将与 GPUI 渲染解耦的纯状态编排从顶层 `Goldesk` 和 `navigation.rs` 中收敛至此，便于独立单测。

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc::Sender,
};

use goldbot_core::{McpPolicy, SessionInfo};

use crate::{
    navigation::sync::ConversationSync,
    preferences::{Preferences, Project},
};

/// 工作区与会话列表状态控制器。
pub(crate) struct WorkspaceState {
    pub prefs: Preferences,
    pub mcp: McpPolicy,
    save: Option<Sender<Preferences>>,
    preferences_saved: Option<async_channel::Receiver<()>>,
    pub sync: ConversationSync,
    pub sessions: Vec<SessionInfo>,
    pub refreshing: bool,
    pub refresh_again: bool,
    pub loading: bool,
    pub collapsed: HashSet<PathBuf>,
    pub shown: HashMap<PathBuf, usize>,
    pub back: Vec<String>,
    pub forward: Vec<String>,
}

impl WorkspaceState {
    pub(crate) fn new(
        prefs: Preferences,
        mcp: McpPolicy,
        save: Sender<Preferences>,
        preferences_saved: Option<async_channel::Receiver<()>>,
    ) -> Self {
        Self {
            prefs,
            mcp,
            save: Some(save),
            preferences_saved,
            sync: ConversationSync::default(),
            sessions: Vec::new(),
            refreshing: false,
            refresh_again: false,
            loading: false,
            collapsed: HashSet::new(),
            shown: HashMap::new(),
            back: Vec::new(),
            forward: Vec::new(),
        }
    }

    /// 退出窗口时关闭偏好写入通道并返回落盘完成信号。
    pub(crate) fn finish_saving(&mut self) -> Option<async_channel::Receiver<()>> {
        self.save.take();
        self.preferences_saved.take()
    }

    /// 异步发送最新偏好快照给串行写入线程。
    pub(crate) fn save_preferences(&self) {
        if let Some(save) = &self.save {
            let _ = save.send(self.prefs.clone());
        }
    }

    /// 请求开始一次会话列表刷新；若正在刷新则登记重入标记并返回 `false`。
    pub(crate) fn begin_refresh(&mut self) -> bool {
        if self.refreshing {
            self.refresh_again = true;
            return false;
        }
        self.refreshing = true;
        true
    }

    /// 结束一次会话列表刷新，返回是否需要立即再次刷新。
    pub(crate) fn finish_refresh(&mut self) -> bool {
        self.refreshing = false;
        std::mem::take(&mut self.refresh_again)
    }

    /// 应用最新拉取到的跨工作区会话列表：
    /// 1. 返回此前在列表中、但本次已消失（可能被其他窗口归档/删除）的会话 ID 列表；
    /// 2. 登记新发现的历史项目路径并在变化时持久化偏好；
    /// 3. 按置顶优先排序并更新本地缓存。
    pub(crate) fn apply_sessions(
        &mut self,
        data_dir: &Path,
        mut sessions: Vec<SessionInfo>,
    ) -> Vec<String> {
        let listed: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let disappeared = self
            .sessions
            .iter()
            .filter(|old| !listed.contains(old.id.as_str()))
            .map(|old| old.id.clone())
            .collect();
        if self
            .prefs
            .include_history_projects(data_dir, sessions.iter().map(|s| s.cwd.as_path()))
        {
            self.save_preferences();
        }
        sessions.sort_by_key(|item| !self.prefs.pinned.contains(&item.id));
        self.sessions = sessions;
        disappeared
    }

    /// 切换活动会话时展开其所属项目组，并按需压入后退导航栈。
    pub(crate) fn record_selection(
        &mut self,
        cwd: &Path,
        previous: Option<String>,
        next_id: &str,
        record: bool,
    ) {
        self.collapsed.remove(self.prefs.project_root(cwd));
        if record
            && let Some(previous) = previous
            && previous != next_id
        {
            self.back.push(previous);
            self.forward.clear();
        }
    }

    /// 在后退/前进栈中寻找下一个仍然存活的会话 ID，并维护另一侧导航栈。
    pub(crate) fn pop_travel<F>(
        &mut self,
        forward: bool,
        current: Option<&str>,
        mut exists: F,
    ) -> Option<String>
    where
        F: FnMut(&str) -> bool,
    {
        let (from, to) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        while let Some(id) = from.pop() {
            if exists(&id) {
                if let Some(active) = current {
                    to.push(active.to_owned());
                }
                return Some(id);
            }
        }
        None
    }

    /// 清理导航历史中对该会话的引用，并在归档/删除时同步移出会话列表与置顶集合。
    pub(crate) fn forget_session(&mut self, id: &str, remove_saved: bool) {
        self.back.retain(|item| item != id);
        self.forward.retain(|item| item != id);
        if remove_saved {
            self.sessions.retain(|item| item.id != id);
            if self.prefs.pinned.remove(id) {
                self.save_preferences();
            }
        }
    }

    /// 记住项目路径与可选配置，展开侧栏并持久化偏好。
    pub(crate) fn remember_project(&mut self, path: &Path, project: Option<Project>) {
        if let Some(project) = project {
            self.prefs.project_settings.insert(path.to_owned(), project);
        }
        self.prefs.remember(path);
        self.collapsed.remove(self.prefs.project_root(path));
        self.save_preferences();
    }

    /// 登记已有工作树到主项目的归组关系。
    pub(crate) fn register_worktree(&mut self, path: &Path, home: &Path) {
        if path != home
            && !self.prefs.project_settings.contains_key(path)
            && !self.prefs.worktree_projects.contains_key(path)
        {
            self.prefs
                .worktree_projects
                .insert(path.to_owned(), home.to_owned());
            self.prefs.include_projects(std::iter::empty());
        }
    }

    /// 切换指定会话的置顶状态并保存偏好。
    pub(crate) fn toggle_pin(&mut self, id: &str) {
        if !self.prefs.pinned.remove(id) {
            self.prefs.pinned.insert(id.to_owned());
        }
        self.save_preferences();
    }

    /// 切换侧边栏显示状态并保存偏好。
    pub(crate) fn toggle_sidebar(&mut self) {
        self.prefs.hide_sidebar = !self.prefs.hide_sidebar;
        self.save_preferences();
    }

    /// 按当前打开的会话目录与已知会话列表，按用户排序返回侧栏可见项目根目录。
    pub(crate) fn visible_projects<'a, I>(&'a self, live_cwds: I) -> Vec<&'a Path>
    where
        I: IntoIterator<Item = &'a Path>,
    {
        // 排序记录不决定可见性。已移除的项目和不再有会话的历史目录仍按原规则隐藏。
        let mut visible: HashSet<&Path> = self
            .prefs
            .projects
            .iter()
            .map(PathBuf::as_path)
            .chain(self.prefs.project_settings.keys().map(PathBuf::as_path))
            .chain(self.sessions.iter().map(|s| s.cwd.as_path()))
            .chain(live_cwds)
            .filter_map(|path| self.prefs.visible_project_root(path))
            .collect();
        self.prefs
            .project_order
            .iter()
            .map(PathBuf::as_path)
            .filter(|path| visible.remove(*path))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    fn session(id: &str, cwd: &Path) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "version": 1,
            "id": id,
            "cwd": cwd,
            "title": format!("title-{id}"),
            "updated_at": "2026-01-01T00:00:00Z",
            "mode": "agent",
            "model": "deepseek/deepseek-chat",
            "archived": false
        }))
        .unwrap()
    }

    #[test]
    fn refresh_coalesces_concurrent_requests() {
        let (tx, _rx) = channel();
        let mut ws = WorkspaceState::new(Preferences::default(), McpPolicy::Disabled, tx, None);
        assert!(ws.begin_refresh());
        assert!(!ws.begin_refresh());
        assert!(ws.refresh_again);
        assert!(ws.finish_refresh());
        assert!(!ws.refreshing);
        assert!(!ws.refresh_again);

        assert!(ws.begin_refresh());
        assert!(!ws.finish_refresh());
    }

    #[test]
    fn apply_sessions_detects_disappeared_ids_and_sorts_pinned_first() {
        let (tx, rx) = channel();
        let mut prefs = Preferences::default();
        prefs.pinned.insert("s2".into());
        let mut ws = WorkspaceState::new(prefs, McpPolicy::Disabled, tx, None);
        let base = Path::new("/data");
        let p1 = Path::new("/work/p1");
        let p2 = Path::new("/work/p2");

        let disappeared = ws.apply_sessions(base, vec![session("s1", p1), session("s2", p2)]);
        assert!(disappeared.is_empty());
        assert_eq!(
            ws.sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["s2", "s1"]
        );
        // 新项目被纳入历史项目并触发了一次偏好保存。
        assert!(rx.try_recv().is_ok());

        let disappeared = ws.apply_sessions(base, vec![session("s2", p2)]);
        assert_eq!(disappeared, vec!["s1"]);
    }

    #[test]
    fn navigation_history_and_forget_session_stay_consistent() {
        let (tx, _rx) = channel();
        let mut ws = WorkspaceState::new(Preferences::default(), McpPolicy::Disabled, tx, None);
        let root = PathBuf::from("/work/repo");
        ws.collapsed.insert(root.clone());

        ws.record_selection(&root, None, "a", true);
        assert!(!ws.collapsed.contains(&root));
        ws.record_selection(&root, Some("a".into()), "b", true);
        ws.record_selection(&root, Some("b".into()), "c", true);
        assert_eq!(ws.back, vec!["a", "b"]);
        assert!(ws.forward.is_empty());

        // "b" 已关闭时自动跳过并回到 "a"。
        let target = ws.pop_travel(false, Some("c"), |id| id == "a" || id == "c");
        assert_eq!(target.as_deref(), Some("a"));
        assert_eq!(ws.forward, vec!["c"]);
        assert!(ws.back.is_empty());

        // 忘记 "c" 时同步清理前进栈、会话列表与置顶。
        ws.sessions.push(session("c", &root));
        ws.prefs.pinned.insert("c".into());
        ws.forget_session("c", true);
        assert!(ws.forward.is_empty());
        assert!(ws.sessions.is_empty());
        assert!(!ws.prefs.pinned.contains("c"));
    }
}
