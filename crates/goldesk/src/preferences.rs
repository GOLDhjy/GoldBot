//! 本机桌面偏好。运行中的会话、单次审批、消息与输入不写入此文件。
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    sync::mpsc::{Sender, channel},
};

use goldbot_core::{SessionHandle, types::AssistMode};
use serde::{Deserialize, Serialize};

// 每条会话单独保存。其他窗口保存主题等偏好时，不能把已撤销的自动批准写回来。
#[derive(Deserialize, Serialize)]
pub(crate) struct AutoApproval {
    cwd: PathBuf,
    additional_directories: Vec<PathBuf>,
}

impl AutoApproval {
    pub fn save(base: &Path, handle: &SessionHandle, mode: AssistMode) -> std::io::Result<()> {
        // 写入只使用核心句柄中已经验证的会话 ID。其他两种模式由共享会话保存。
        if mode != AssistMode::Yolo {
            return Self::forget(base, handle);
        }
        let scope = Self {
            cwd: handle.cwd().to_owned(),
            additional_directories: handle.snapshot().additional_directories,
        };
        save_json(
            &base.join("goldesk-modes"),
            &format!("{}.json", handle.id()),
            &scope,
        )
    }

    pub fn forget(base: &Path, handle: &SessionHandle) -> std::io::Result<()> {
        let path = base
            .join("goldesk-modes")
            .join(format!("{}.json", handle.id()));
        match fs::remove_file(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn matches(base: &Path, id: &str, cwd: &Path, sources: &[PathBuf]) -> bool {
        if !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return false;
        }
        let path = base.join("goldesk-modes").join(format!("{id}.json"));
        // 路径只用于核对范围，绝不从偏好中恢复目录授权。
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .is_some_and(|saved| saved.cwd == cwd && saved.additional_directories == sources)
    }
}

/// 以主目录的规范路径为键。源文件夹是本机桌面配置，不随共享会话保存。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Project {
    pub name: String,
    pub additional_directories: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    // 最近打开的项目仅用于启动时恢复，不能用它决定侧栏顺序。
    pub projects: Vec<PathBuf>,
    // 新建时插到最前，之后只有手动拖动才改变已有项目的相对位置。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_order: Vec<PathBuf>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub project_settings: BTreeMap<PathBuf, Project>,
    // 共享历史会重新发现旧工作区。按完整路径记住用户明确移除的项目。
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub removed_projects: std::collections::BTreeSet<PathBuf>,
    // 桌面端按名称记录不启动的服务，不写入项目或用户的 MCP 配置。
    #[serde(skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub disabled_mcp_servers: std::collections::BTreeSet<String>,
    pub pinned: std::collections::HashSet<String>,
    pub dark: Option<bool>,
    pub hide_sidebar: bool,
    pub disable_update_checks: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_width: Option<u32>,
    // 未设置时按仓库选择位置。自定义目录直接存放所有项目的新工作树。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_dir: Option<PathBuf>,
    // 仅供桌面导航归组。会话和源文件夹授权始终使用实际工作区。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub worktree_projects: BTreeMap<PathBuf, PathBuf>,
    pub text_size: Option<u8>,
    pub ctrl_enter: bool,
}

impl Preferences {
    pub fn project_root<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.worktree_projects
            .get(path)
            .map_or(path, PathBuf::as_path)
    }

    pub fn visible_project_root<'a>(&'a self, path: &'a Path) -> Option<&'a Path> {
        let root = self.project_root(path);
        // 旧版允许单独移除工作树。保持隐藏，直至用户明确恢复它。
        (!self.removed_projects.contains(path) && !self.removed_projects.contains(root))
            .then_some(root)
    }

    pub fn project_name(&self, path: &Path) -> String {
        self.project_settings
            .get(path)
            .map(|project| project.name.clone())
            .unwrap_or_else(|| {
                path.file_name()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
    }

    pub fn additional_directories(&self, path: &Path) -> &[PathBuf] {
        self.project_settings
            .get(path)
            .map(|project| project.additional_directories.as_slice())
            .unwrap_or_default()
    }

    pub fn font(&self) -> f32 {
        self.text_size.unwrap_or(15).clamp(13, 19) as f32
    }

    pub fn load(base: &Path) -> Self {
        let mut prefs: Self = fs::read(base.join("goldesk.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        prefs.recover_legacy_worktrees(base);
        // 旧版未记录项目创建时间，在首次打开会话改变最近列表前保留原顺序。
        prefs.include_projects(std::iter::empty());
        prefs
    }

    // 旧版在数据目录下创建工作树，注销后可能只剩项目列表。只恢复可唯一匹配的导航关系。
    fn recover_legacy_worktrees(&mut self, base: &Path) {
        use goldbot_core::paths::display_path;

        let parent = display_path(base).join("worktrees");
        let paths: HashSet<_> = self
            .projects
            .iter()
            .chain(&self.project_order)
            .chain(self.project_settings.keys())
            .collect();
        for &tree in &paths {
            if self.worktree_projects.contains_key(tree)
                || display_path(tree).parent() != Some(parent.as_path())
            {
                continue;
            }
            let Some((name, suffix)) = tree
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.rsplit_once('-'))
            else {
                continue;
            };
            if suffix.len() != 8 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let mut roots = paths.iter().copied().filter(|path| {
                path.file_name().is_some_and(|n| n == name)
                    && !display_path(path).starts_with(&parent)
                    && !self.worktree_projects.contains_key(*path)
            });
            if let Some(root) = roots.next()
                && roots.next().is_none()
            {
                self.worktree_projects.insert(tree.clone(), root.clone());
            }
        }
    }

    // 最近访问取首次出现的位置，手动排序优先保留主项目原来的位置。
    fn merge_worktree_entries(&mut self) -> bool {
        if self.worktree_projects.is_empty()
            || !self
                .projects
                .iter()
                .chain(&self.project_order)
                .any(|key| self.worktree_projects.contains_key(key))
        {
            return false;
        }
        let mut recent = HashSet::new();
        self.projects.retain_mut(|path| {
            if let Some(root) = self.worktree_projects.get(path) {
                path.clone_from(root);
            }
            !self.removed_projects.contains(path) && recent.insert(path.clone())
        });
        let mut ordered: HashSet<_> = self.project_order.iter().cloned().collect();
        self.project_order.retain_mut(|path| {
            let Some(root) = self.worktree_projects.get(path) else {
                return true;
            };
            if !ordered.insert(root.clone()) {
                return false;
            }
            path.clone_from(root);
            true
        });
        true
    }

    pub fn include_projects<'a>(&mut self, history: impl Iterator<Item = &'a Path>) -> bool {
        let merged = self.merge_worktree_entries();
        let mut known: HashSet<_> = self.project_order.iter().map(PathBuf::as_path).collect();
        let missing: Vec<_> = self
            .projects
            .iter()
            .chain(self.project_settings.keys())
            .map(|path| self.project_root(path))
            .chain(history.map(|path| self.project_root(path)))
            .filter(|path| known.insert(*path))
            .map(Path::to_owned)
            .collect();
        let changed = merged || !missing.is_empty();
        self.project_order.extend(missing);
        changed
    }

    pub fn include_history_projects<'a>(
        &mut self,
        base: &Path,
        history: impl Iterator<Item = &'a Path>,
    ) -> bool {
        if !self.include_projects(history) {
            return false;
        }
        // 先收齐本次历史中的所有目录再匹配，避免先遇到的同名项目被误认作唯一的主项目。
        self.recover_legacy_worktrees(base);
        self.merge_worktree_entries();
        true
    }

    pub fn remember(&mut self, path: &Path) {
        self.removed_projects.remove(path);
        let root = self.project_root(path).to_owned();
        self.removed_projects.remove(&root);
        if !self.project_order.contains(&root) {
            self.project_order.insert(0, root.clone());
        }
        self.projects.retain(|p| p != &root && p != path);
        self.projects.insert(0, root);
        self.projects.truncate(32);
    }

    pub fn move_project(&mut self, source: &Path, target: &Path) -> bool {
        let index = |path: &Path| self.project_order.iter().position(|p| p == path);
        let (Some(from), Some(to)) = (index(source), index(target)) else {
            return false;
        };
        if from == to {
            return false;
        }
        // 移到目标原来的位置。向上拖放到目标前，向下拖放到目标后。
        let path = self.project_order.remove(from);
        self.project_order.insert(to, path);
        true
    }

    pub fn remove_project(&mut self, path: &Path) {
        let root = self.project_root(path).to_owned();
        self.projects.retain(|p| p != &root);
        self.removed_projects.insert(root);
    }

    /// 单个写入线程串行合并窗口事件，避免晚完成的旧偏好覆盖新值。
    pub fn writer(dir: PathBuf) -> (Sender<Self>, async_channel::Receiver<()>) {
        let (tx, rx) = channel::<Self>();
        let (done, finished) = async_channel::bounded(1);
        std::thread::spawn(move || {
            while let Ok(mut prefs) = rx.recv() {
                if let Some(latest) = rx.try_iter().last() {
                    prefs = latest;
                }
                if let Err(err) = prefs.save(&dir) {
                    eprintln!("保存 Goldesk 偏好失败: {err}");
                }
            }
            let _ = done.send_blocking(());
        });
        (tx, finished)
    }

    fn save(&self, dir: &Path) -> std::io::Result<()> {
        save_json(dir, "goldesk.json", self)
    }
}

/// 先写用户私有的临时文件并同步，再替换目标文件。
pub fn save_json(dir: &Path, name: &str, value: &impl Serialize) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    fs::create_dir_all(dir)?;
    let path = dir.join(format!(
        ".{name}-{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    let result = (|| {
        file.write_all(&serde_json::to_vec_pretty(value)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&path, dir.join(name))
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_approval_requires_a_valid_preference_for_the_same_session_and_scope() {
        let base = std::env::temp_dir().join(format!(
            "goldesk-mode-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        let dir = base.join("goldesk-modes");
        let saved = AutoApproval {
            cwd: base.join("project"),
            additional_directories: vec![base.join("shared")],
        };
        let cwd = &saved.cwd;
        let sources = &saved.additional_directories;
        save_json(&dir, "abcd.json", &saved).unwrap();
        assert!(AutoApproval::matches(&base, "abcd", cwd, sources));
        assert!(!AutoApproval::matches(&base, "dcba", cwd, sources));
        assert!(!AutoApproval::matches(&base, "abcd", &base, sources));
        assert!(!AutoApproval::matches(&base, "abcd", cwd, &[]));
        assert!(!AutoApproval::matches(
            &base,
            "abcd",
            cwd,
            &[base.join("other")]
        ));
        fs::write(dir.join("abcd.json"), b"{").unwrap();
        assert!(!AutoApproval::matches(&base, "abcd", cwd, sources));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn legacy_worktree_follows_project_order_but_keeps_its_own_file_scope() {
        let base = std::env::temp_dir().join(".goldbot");
        let root = base.with_file_name("my-project");
        let tree = base.join("worktrees/my-project-e84b0b47");
        let other = base.with_file_name("other");
        let mut prefs: Preferences = serde_json::from_value(serde_json::json!({
            "projects": [&tree, &other, &root],
            "project_order": [&tree, &other, &root],
        }))
        .unwrap();
        prefs.project_settings.insert(
            root.clone(),
            Project {
                name: "原项目".into(),
                additional_directories: vec![other.clone()],
            },
        );
        prefs.recover_legacy_worktrees(&base);
        assert!(prefs.include_projects(std::iter::empty()));
        assert_eq!(prefs.project_root(&tree), root);
        assert_eq!(prefs.projects, [root.as_path(), &other]);
        assert_eq!(prefs.project_order, [other.as_path(), &root]);
        assert!(!prefs.include_projects([tree.as_path()].into_iter()));
        assert!(prefs.additional_directories(&tree).is_empty());
        prefs.remove_project(&root);
        assert!(prefs.visible_project_root(&tree).is_none());
        prefs.remember(&tree);
        assert_eq!(prefs.visible_project_root(&tree), Some(root.as_path()));
        assert_eq!(prefs.project_order, [other, root]);
    }

    #[test]
    fn first_history_refresh_groups_legacy_worktrees_without_moving_projects() {
        let base = std::env::temp_dir().join(".goldbot");
        let root = base.with_file_name("repo");
        let other = base.with_file_name("other");
        let tree = base.join("worktrees/repo-e84b0b47");
        let mut prefs = Preferences::default();
        prefs.remember(&root);
        prefs.remember(&other);
        assert!(prefs.include_history_projects(&base, [tree.as_path()].into_iter()));
        assert_eq!(prefs.visible_project_root(&tree), Some(root.as_path()));
        assert_eq!(prefs.project_order, [other.as_path(), &root]);
        assert!(!prefs.include_history_projects(&base, [root.as_path(), &tree].into_iter()));
        assert_eq!(prefs.projects, [other.as_path(), &root]);

        let mut prefs = Preferences::default();
        let history = [tree.as_path(), &other, &root];
        assert!(prefs.include_history_projects(&base, history.into_iter()));
        assert_eq!(prefs.project_order, [other.as_path(), &root]);
        assert!(prefs.projects.is_empty());

        let mut prefs = Preferences::default();
        let duplicate = base.with_file_name("another").join("repo");
        let history = [tree.as_path(), &root, &duplicate];
        assert!(prefs.include_history_projects(&base, history.into_iter()));
        assert!(prefs.worktree_projects.is_empty());
        assert_eq!(prefs.project_order, history);
    }

    #[test]
    fn legacy_worktree_detection_skips_ambiguous_and_unrelated_directories() {
        let base = std::env::temp_dir().join(".goldbot");
        let mut prefs = Preferences {
            projects: vec![
                base.with_file_name("one").join("repo"),
                base.with_file_name("two").join("repo"),
                base.with_file_name("web"),
                base.join("worktrees/repo-e84b0b47"),
                base.join("worktrees/web-1234567z"),
                base.join("worktrees/web-1234567"),
                base.join("worktrees/nested/web-12345678"),
                base.join("elsewhere/web-12345678"),
                base.join("worktrees/other"),
                base.join("worktrees/other-12345678"),
            ],
            ..Default::default()
        };
        prefs.recover_legacy_worktrees(&base);
        assert!(prefs.worktree_projects.is_empty());
    }

    #[test]
    fn disabled_mcp_servers_default_to_empty_and_round_trip_by_name() {
        let mut prefs: Preferences = serde_json::from_str(r#"{"dark":true}"#).unwrap();
        assert!(prefs.disabled_mcp_servers.is_empty());
        prefs.disabled_mcp_servers.insert("example".into());
        let saved = serde_json::to_vec(&prefs).unwrap();
        let mut loaded: Preferences = serde_json::from_slice(&saved).unwrap();
        assert_eq!(loaded.dark, Some(true));
        assert!(loaded.disabled_mcp_servers.remove("example"));
        assert!(
            serde_json::to_value(&loaded)
                .unwrap()
                .get("disabled_mcp_servers")
                .is_none()
        );
    }

    #[test]
    fn project_removal_survives_reload_and_reopening_only_restores_that_path() {
        let first = Path::new("dev/app");
        let second = Path::new("work/app");
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"projects":["dev/app","work/app"]}"#).unwrap();
        assert!(prefs.removed_projects.is_empty());
        prefs.remove_project(first);
        prefs.remove_project(second);
        let saved = serde_json::to_vec(&prefs).unwrap();
        let mut reloaded: Preferences = serde_json::from_slice(&saved).unwrap();
        assert!(reloaded.projects.is_empty());
        assert_eq!(reloaded.removed_projects.len(), 2);
        reloaded.remember(first);
        assert_eq!(reloaded.projects, [first]);
        assert!(reloaded.removed_projects.contains(second));
        assert!(!reloaded.removed_projects.contains(first));
    }

    #[test]
    fn desktop_project_folders_survive_removal_without_changing_legacy_projects() {
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"projects":["work/app","other/app"]}"#).unwrap();
        let root = Path::new("work/app");
        let other = Path::new("other/app");
        assert_eq!(prefs.project_name(root), "app");
        prefs.project_settings.insert(
            root.into(),
            Project {
                name: "编辑器".into(),
                additional_directories: vec!["shared".into()],
            },
        );
        prefs.remove_project(root);
        let saved = serde_json::to_vec(&prefs).unwrap();
        let mut prefs: Preferences = serde_json::from_slice(&saved).unwrap();
        prefs.remember(root);
        assert_eq!(prefs.project_name(root), "编辑器");
        assert_eq!(prefs.additional_directories(root), [Path::new("shared")]);
        assert_eq!(prefs.project_name(other), "app");
        assert!(prefs.additional_directories(other).is_empty());
    }

    #[test]
    fn legacy_and_discovered_projects_keep_their_order_when_revisited() {
        let a = Path::new("dev/app");
        let b = Path::new("work/app");
        let c = Path::new("archive/app");
        let mut prefs: Preferences =
            serde_json::from_str(r#"{"projects":["dev/app","work/app"]}"#).unwrap();
        assert!(prefs.include_projects(std::iter::empty()));
        prefs.remember(b);
        assert_eq!(prefs.projects, [b, a]);
        assert!(prefs.include_projects([a, c, c].into_iter()));
        assert_eq!(prefs.project_order, [a, b, c]);
        assert!(!prefs.include_projects([c, b, a].into_iter()));
        assert!(!prefs.move_project(b, b));
        assert!(!prefs.move_project(c, Path::new("missing")));
        assert!(prefs.move_project(c, a));
        assert_eq!(prefs.projects, [b, a]);
        prefs.remove_project(a);
        prefs.remember(a);
        prefs.remember(Path::new("new"));
        assert_eq!(prefs.project_order, [Path::new("new"), c, a, b]);
    }

    #[test]
    fn recent_projects_are_distinct_and_limited() {
        let mut prefs = Preferences::default();
        for i in 0..40 {
            prefs.remember(Path::new(&i.to_string()));
        }
        prefs.remember(Path::new("18"));
        assert_eq!(prefs.project_order.len(), 40);
        assert_eq!(prefs.project_order[0], Path::new("39"));
        assert_eq!(prefs.projects.len(), 32);
        assert_eq!(prefs.projects[0], PathBuf::from("18"));
        assert_eq!(
            prefs
                .projects
                .iter()
                .filter(|p| p.as_path() == Path::new("18"))
                .count(),
            1
        );
    }
}
