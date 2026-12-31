use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    retrieval::{self, PIN_CHARS, PIN_LIMIT},
    source::MemorySource,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub text: String,
    pub active: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MemorySource>,
}

const RECORD: &str = "<!-- goldbot-memory:v1 ";
impl MemoryEntry {
    fn line(&self) -> Result<String> {
        if self.active && !self.pinned && self.source.is_none() {
            return Ok(format!("- {}", self.text));
        }
        let encoded = serde_json::to_string(self)?.replace('>', "\\u003e");
        Ok(format!("{RECORD}{encoded} -->"))
    }
}

const MAX_MEMORY_NOTE_CHARS: usize = 120;
const MEMORY_SECTION: &str = "## Memories";
/// Maximum number of notes injected per LLM call.
pub(super) const MEMORY_TOP_N: usize = 5;

/// 项目记忆与会话记录独立，供同一项目下的多个会话按需使用。
#[derive(Clone)]
pub struct ProjectStore {
    base: PathBuf,
}

impl ProjectStore {
    pub fn new(data_dir: &Path, workspace: &Path) -> Self {
        let memory = data_dir.join("memory");
        let stable = memory.join(stable_project_key(workspace));
        if stable.join("MEMORY.md").is_file() {
            return Self { base: stable };
        }
        // 兼容旧版本以 DefaultHasher 生成的记忆目录，避免已有项目记忆失联。
        let legacy = memory.join(project_key(workspace));
        if legacy.join("MEMORY.md").is_file() {
            return Self { base: legacy };
        }
        // Windows 旧终端可能以不带扩展前缀的目录生成项目键，优先沿用已有的记忆文件。
        #[cfg(windows)]
        {
            let display = crate::paths::display_path(workspace);
            for candidate in [
                memory.join(stable_project_key(&display)),
                memory.join(project_key(&display)),
            ] {
                if candidate.join("MEMORY.md").is_file() {
                    return Self { base: candidate };
                }
            }
        }
        Self { base: stable }
    }

    // ── Paths ─────────────────────────────────────────────────────────────────

    fn memory_path(&self) -> PathBuf {
        self.base.join("MEMORY.md")
    }

    /// 供本地管理与诊断显示，不向模型提供原始记忆文件路径。
    pub fn memory_path_display(&self) -> String {
        self.memory_path().to_string_lossy().into_owned()
    }

    // ── Long-term memory ──────────────────────────────────────────────────────

    pub fn append_memory(&self, note: &str) -> Result<bool> {
        self.append(note, None)
    }

    pub(crate) fn append(&self, text: &str, source: Option<MemorySource>) -> Result<bool> {
        ensure!(!MemorySource::sensitive(text), "请移除凭据再保存");
        let text = normalize_note(text);
        if text.is_empty() {
            return Ok(false);
        }
        let path = self.memory_path();
        fs::create_dir_all(&self.base)?;
        let _lock = self.write_lock()?;
        let raw = self.read()?;
        let existing = raw
            .as_deref()
            .unwrap_or("# Project Memory\n\n## Memories\n");
        let canonical = canonicalize(&text);
        if entries(existing)?
            .iter()
            .any(|(_, n)| canonicalize(&n.text) == canonical)
        {
            return Ok(false);
        }
        let entry = MemoryEntry {
            text,
            source,
            active: true,
            pinned: false,
        };
        let updated = insert_note_into_section(existing, &entry.line()?);
        crate::tools::atomic_file::replace(&path, raw.as_deref(), &updated)?;
        Ok(true)
    }

    // 同项目的多个窗口、进程和模型工具共用写锁，读取只会看到原子替换前后的整份文件。
    fn write_lock(&self) -> Result<fs::File> {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.base.join("MEMORY.lock"))?;
        lock.try_lock().context("项目记忆正在更新，请重试")?;
        Ok(lock)
    }

    fn read(&self) -> Result<Option<String>> {
        match fs::read_to_string(self.memory_path()) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 管理列表保留已失效条目；检索只使用下方的生效正文。
    pub fn entries(&self) -> Result<Vec<MemoryEntry>> {
        Ok(entries(&self.read()?.unwrap_or_default())?
            .into_iter()
            .map(|(_, n)| n)
            .collect())
    }

    pub fn notes(&self) -> Result<Vec<String>> {
        Ok(self
            .entries()?
            .into_iter()
            .filter(|n| n.active)
            .map(|n| n.text)
            .collect())
    }

    pub fn set_pinned(&self, entry: &MemoryEntry, pinned: bool) -> Result<()> {
        let mut next = entry.clone();
        next.pinned = pinned;
        self.update(&entry.text, Some(entry), Some(next), None)
    }

    /// 显式替换仅在新条目可写且未重复时停用原条目，不继承旧来源或常驻选择。
    pub(crate) fn replace_entry(
        &self,
        entry: &MemoryEntry,
        note: &str,
        source: Option<MemorySource>,
    ) -> Result<()> {
        ensure!(entry.active, "只能替换生效中的记忆");
        ensure!(
            note.chars().count() <= MAX_MEMORY_NOTE_CHARS,
            "新规则最多 120 字"
        );
        ensure!(!MemorySource::sensitive(note), "请移除凭据再保存");
        let text = normalize_note(note);
        ensure!(!text.is_empty(), "请填写新规则");
        let mut previous = entry.clone();
        previous.active = false;
        let next = MemoryEntry {
            text,
            source,
            active: true,
            pinned: false,
        };
        self.update(&entry.text, Some(entry), Some(previous), Some(next))
    }

    pub fn remove_note(&self, note: &str) -> Result<()> {
        self.update(note, None, None, None)
    }

    pub fn remove_entry(&self, entry: &MemoryEntry) -> Result<()> {
        self.update(&entry.text, Some(entry), None, None)
    }

    pub fn set_active(&self, entry: &MemoryEntry, active: bool) -> Result<()> {
        let mut next = entry.clone();
        next.active = active;
        self.update(&entry.text, Some(entry), Some(next), None)
    }

    fn update(
        &self,
        text: &str,
        expected: Option<&MemoryEntry>,
        next: Option<MemoryEntry>,
        add: Option<MemoryEntry>,
    ) -> Result<()> {
        let _lock = self.write_lock()?;
        let raw = fs::read_to_string(self.memory_path())?;
        let rows = entries(&raw)?;
        let &(index, _) = rows
            .iter()
            .find(|(_, n)| n.text == text && expected.is_none_or(|old| old == n))
            .context("记忆已变化，请刷新")?;
        if let Some(entry) = next.as_ref().filter(|e| e.active && e.pinned) {
            let others = rows
                .iter()
                .filter(|(i, n)| *i != index && n.active && n.pinned);
            let chars = others
                .clone()
                .map(|(_, n)| n.text.chars().count())
                .sum::<usize>();
            ensure!(
                others.count() < PIN_LIMIT && chars + entry.text.chars().count() <= PIN_CHARS,
                "最多常驻两条，合计不超过 242 字，请先将其他条目设为关联"
            );
        }
        if let Some(new) = &add {
            let key = canonicalize(&new.text);
            ensure!(
                !rows.iter().any(|(_, n)| canonicalize(&n.text) == key),
                "已存在相同记忆，未替换或恢复"
            );
        }
        let mut updated = String::new();
        for (i, line) in raw.split_inclusive('\n').enumerate() {
            if i != index {
                updated.push_str(line);
            } else if let Some(entry) = &next {
                updated.push_str(&entry.line()?);
                updated.push_str(&line[line.trim_end_matches(['\r', '\n']).len()..]);
            }
        }
        if let Some(new) = add {
            updated = insert_note_into_section(&updated, &new.line()?);
        }
        crate::tools::atomic_file::replace(&self.memory_path(), Some(&raw), &updated)
    }

    /// 有查询时只注入预算内的常驻项和达到门槛的关联项。无查询仅用于终端主动查看。
    pub fn build_memory_message(&self, query: Option<&str>) -> Option<String> {
        let entries = self.entries().ok()?;
        let selected = match query {
            Some(query) => retrieval::select(&entries, query),
            None => entries
                .iter()
                .filter(|e| e.active)
                .rev()
                .take(MEMORY_TOP_N)
                .map(|e| e.text.as_str())
                .collect(),
        };
        if selected.is_empty() {
            return None;
        }
        let lines = selected
            .iter()
            .map(|n| format!("- {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        Some(format!("{MEMORY_HEADER}{lines}"))
    }
}

const MEMORY_HEADER: &str =
    "## Memory\nOn conflict, follow the latest user instruction.\n\n### Project Memory\n";

/// 只识别旧版自动拼入 user 消息的完整块。调用方还会核对可见的用户原文。
pub(crate) fn legacy_prefix_len(content: &str) -> Option<usize> {
    let (notes, input) = content
        .strip_prefix(MEMORY_HEADER)?
        .split_once("\n\n---\n\n")?;
    let count = notes.lines().count();
    ((1..=MEMORY_TOP_N).contains(&count)
        && notes
            .lines()
            .all(|line| line.starts_with("- ") && line.len() > 2)
        && !input.trim().is_empty())
    .then_some(content.len() - input.len())
}

// ── Path helpers ──────────────────────────────────────────────────────────────

/// 跨 Rust 版本与平台稳定的 SHA-256 项目键，供新创建的项目记忆目录使用。
pub(crate) fn stable_project_key(workspace: &Path) -> String {
    let name = workspace
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    let canonical = crate::paths::display_path(workspace);
    let hash = crate::paths::sha256_hex(canonical.to_string_lossy().as_bytes());
    format!("{name}-{}", &hash[..12])
}

/// 兼容旧版 DefaultHasher 项目键，仅用于读取既有记忆目录和旧 Markdown 会话 ID。
pub(crate) fn project_key(workspace: &Path) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let name = workspace
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());

    let mut hasher = DefaultHasher::new();
    workspace.hash(&mut hasher);
    let hash = format!("{:x}", hasher.finish());

    format!("{}-{}", name, &hash[..hash.len().min(8)])
}

// ── File helpers ──────────────────────────────────────────────────────────────

/// 将新笔记插入 `## Memories` 章节末尾（位于后续任意 `## ...` 章节之前），避免落入无关章节被忽略。
fn insert_note_into_section(existing: &str, note: &str) -> String {
    let entry = note.to_owned();
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    if let Some(section_idx) = lines.iter().position(|line| line.trim() == MEMORY_SECTION) {
        let mut insert_at = lines.len();
        for (idx, line) in lines.iter().enumerate().skip(section_idx + 1) {
            if line.trim().starts_with("## ") {
                insert_at = idx;
                break;
            }
        }
        // 在后续章节前的空行之前插入，保持排版整洁。
        while insert_at > section_idx + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }
        lines.insert(insert_at, entry);
        let mut out = lines.join("\n");
        out.push('\n');
        return out;
    }
    let mut out = existing.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    // 没有章节的旧列表继续使用原格式，防止首次追加后隐藏旧条目。
    out.push_str(&entry);
    out.push('\n');
    out
}

/// 同一解析器供管理、去重和请求使用。存在 Memories 章节时绝不回退到其他章节。
fn entries(raw: &str) -> Result<Vec<(usize, MemoryEntry)>> {
    let plain = !raw.lines().any(|line| line.trim() == MEMORY_SECTION);
    let mut in_section = plain;
    let mut notes = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.starts_with("## ") {
            in_section = plain || line == MEMORY_SECTION;
        } else if in_section {
            if let Some(encoded) = line.strip_prefix(RECORD) {
                let error = "项目记忆格式无效，请检查 MEMORY.md";
                let note: MemoryEntry =
                    serde_json::from_str(encoded.strip_suffix(" -->").context(error)?)
                        .map_err(|_| anyhow::anyhow!(error))?;
                ensure!(
                    !note.text.trim().is_empty() && !note.text.contains(['\n', '\r']),
                    error
                );
                notes.push((index, note));
            } else if let Some(text) = line.strip_prefix("- ").map(str::trim)
                && !text.is_empty()
                && (plain || text.chars().count() <= MAX_MEMORY_NOTE_CHARS + 40)
            {
                notes.push((
                    index,
                    MemoryEntry {
                        text: text.into(),
                        source: None,
                        active: true,
                        pinned: false,
                    },
                ));
            }
        }
    }
    Ok(notes)
}

fn normalize_note(text: &str) -> String {
    let mut s = text
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '，' | ',' | '。' | '.' | ':' | '：')
        })
        .to_string();
    s = truncate_chars(&s, MAX_MEMORY_NOTE_CHARS);
    if s.is_empty() {
        return s;
    }
    if !s.ends_with(['。', '！', '？', '.', '!', '?', ';', '；']) {
        let end = if s.is_ascii() { "." } else { "。" };
        s.push_str(end);
    }
    s
}

pub(super) fn canonicalize(text: &str) -> String {
    text.replace('`', "")
        .trim()
        .trim_end_matches(['。', '.', '!', '?', ';', '；', '！', '？'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_store() -> (ProjectStore, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("goldbot-proj-test-{nanos}-{id}"));
        fs::create_dir_all(&base).unwrap();
        (ProjectStore { base: base.clone() }, base)
    }

    #[test]
    fn legacy_entries_survive_append_disable_restart_restore_and_remove() {
        let (store, base) = temp_store();
        let file = base.join("MEMORY.md");
        fs::write(&file, "- password=legacyvalue\n").unwrap();
        assert!(
            store
                .build_memory_message(Some("legacyvalue password"))
                .is_none()
        );
        assert_eq!(store.entries().unwrap().len(), 1);
        fs::write(&file, "- git rebase.\r\n- 第二条\r\n").unwrap();
        assert!(store.append_memory("补充").unwrap());
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert!(entries.iter().all(|n| n.active && n.source.is_none()));
        store.set_active(&entries[0], false).unwrap();
        let reopened = ProjectStore { base: base.clone() };
        assert!(!reopened.append_memory("GIT   rebase!").unwrap());
        assert!(reopened.build_memory_message(Some("git")).is_none());
        let inactive = reopened.entries().unwrap().remove(0);
        assert!(!inactive.active);
        assert!(reopened.remove_entry(&entries[0]).is_err());
        reopened.set_active(&inactive, true).unwrap();
        assert_eq!(store.entries().unwrap(), entries);
        store.remove_note(&entries[0].text).unwrap();
        assert_eq!(store.notes().unwrap().len(), 2);
        fs::write(&file, "## Memories\n- 唯一\n## Other\n- 隐藏\n").unwrap();
        store
            .set_active(&store.entries().unwrap()[0], false)
            .unwrap();
        assert!(store.build_memory_message(None).is_none());
        assert_eq!(store.entries().unwrap().len(), 1);
        store.remove_entry(&store.entries().unwrap()[0]).unwrap();
        assert!(store.entries().unwrap().is_empty());
        assert!(fs::read_to_string(&file).unwrap().contains("- 隐藏"));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn memory_pin_and_explicit_replacement_are_atomic_and_budgeted() {
        let (store, base) = temp_store();
        let source = MemorySource::new("source", 0, crate::MemoryMessage::Final, "原文");
        store
            .append("模型目录来自 models.dev", Some(source.clone()))
            .unwrap();
        store.append_memory("约定用中文").unwrap();
        store.append_memory("保留生成记录").unwrap();
        let initial = store.entries().unwrap();
        assert!(store.build_memory_message(Some("数据库")).is_none());
        store.set_pinned(&initial[1], true).unwrap();
        store.set_pinned(&initial[2], true).unwrap();
        assert!(store.set_pinned(&initial[0], true).is_err());
        assert!(
            store
                .replace_entry(&initial[0], "约定用中文", None)
                .is_err()
        );
        assert!(store.entries().unwrap()[0].active);
        store
            .replace_entry(&initial[0], "模型目录在本地维护", None)
            .unwrap();
        let reopened = ProjectStore { base: base.clone() };
        let entries = reopened.entries().unwrap();
        assert!(!entries[0].active && entries[1].pinned && entries[2].pinned);
        assert_eq!(entries[0].source, Some(source));
        assert!(entries[3].active && !entries[3].pinned && entries[3].source.is_none());
        let prompt = reopened.build_memory_message(Some("模型目录")).unwrap();
        assert!(prompt.contains("本地维护") && !prompt.contains("models.dev"));
        reopened.set_active(&entries[1], false).unwrap();
        let pins = store.build_memory_message(Some("数据库")).unwrap();
        assert!(!pins.contains("约定用中文") && pins.contains("保留生成记录"));
        for i in 0..8 {
            store
                .append_memory(&format!("数据库迁移 {i} {}", "样".repeat(110)))
                .unwrap();
        }
        let prompt = store.build_memory_message(Some("数据库迁移")).unwrap();
        assert!(prompt.matches("\n- ").count() <= MEMORY_TOP_N);
        assert!(
            prompt
                .lines()
                .filter_map(|l| l.strip_prefix("- "))
                .map(|l| l.chars().count())
                .sum::<usize>()
                <= 500
        );
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn append_memory_deduplicates() {
        let (store, base) = temp_store();
        assert!(store.append_memory("默认用中文回答").unwrap());
        assert!(!store.append_memory("默认用中文回答").unwrap());
        assert!(!store.append_memory("默认用中文回答！").unwrap());
        assert!(store.append_memory("password=fixture").is_err());
        let content = fs::read_to_string(base.join("MEMORY.md")).unwrap();
        assert_eq!(content.matches("默认用中文回答").count(), 1);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn build_memory_message_returns_none_when_empty() {
        let (store, base) = temp_store();
        assert!(store.build_memory_message(None).is_none());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn build_memory_message_returns_notes() {
        let (store, base) = temp_store();
        store.append_memory("用 Ctrl+d 折叠").unwrap();
        let msg = store.build_memory_message(None).unwrap();
        assert!(msg.contains("### Project Memory"));
        assert!(msg.contains("Ctrl+d"));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn build_memory_message_filters_by_keyword_when_over_limit() {
        let (store, base) = temp_store();
        // Add MEMORY_TOP_N + 2 notes; two are clearly relevant to "rebase git".
        for i in 0..(MEMORY_TOP_N - 1) {
            store
                .append_memory(&format!("数据库连接用 .env 文件 no{i}"))
                .unwrap();
        }
        store.append_memory("用 rebase -i 合并 git 提交").unwrap();
        store.append_memory("git push 前先 cargo test").unwrap();
        let msg = store
            .build_memory_message(Some("帮我 rebase 这个 git 分支"))
            .unwrap();
        assert!(msg.contains("rebase"), "relevant note must be included");
        assert!(
            !msg.contains("no0"),
            "unrelated notes should be filtered out"
        );
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn append_memory_inserts_inside_memories_section_before_other_sections() {
        let (store, base) = temp_store();
        fs::write(
            base.join("MEMORY.md"),
            "# Project Memory\n\n## Memories\n- 已有笔记\n\n## Manual Notes\n自定义内容\n",
        )
        .unwrap();
        assert!(store.append_memory("新增项目规则").unwrap());
        let msg = store.build_memory_message(None).unwrap();
        assert!(msg.contains("新增项目规则"));
        let raw = fs::read_to_string(base.join("MEMORY.md")).unwrap();
        assert!(raw.find("新增项目规则").unwrap() < raw.find("## Manual Notes").unwrap());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn stable_key_reuses_existing_legacy_memory_directory() {
        let root =
            std::env::temp_dir().join(format!("goldbot-mem-legacy-{}", uuid::Uuid::new_v4()));
        let workspace = root.join("proj");
        fs::create_dir_all(&workspace).unwrap();
        let legacy_dir = root.join("memory").join(project_key(&workspace));
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("MEMORY.md"),
            "# Project Memory\n\n## Memories\n- 历史笔记\n",
        )
        .unwrap();

        let store = ProjectStore::new(&root, &workspace);
        assert!(
            store
                .build_memory_message(None)
                .unwrap()
                .contains("历史笔记")
        );
        let _ = fs::remove_dir_all(root);
    }
}
