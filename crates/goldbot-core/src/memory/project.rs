use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

use crate::types::MemoryAction;

use super::{
    retrieval::{self, PIN_CHARS, PIN_LIMIT},
    source::{MEMORY_TOP_N, MemoryEntry, MemorySource, canonicalize},
};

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
const ACCESS_PREFIX: &str = "enabled-v1 ";

/// 项目作用域固定。关闭时连旧目录探测也推迟到下一次明确开启。
#[derive(Clone)]
pub(crate) struct ProjectStore {
    data: PathBuf,
    workspace: PathBuf,
    gate: PathBuf,
    legacy: PathBuf,
}

// 并行启动子进程时，Unix fork 到 exec 之间可能仍有同一打开文件的副本。
// 必须在临界区结束时主动解锁，不能仅依赖最后一份描述符关闭。
struct FileLock(fs::File);

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Err(err) = self.0.unlock() {
            eprintln!("GoldBot 未能释放项目记忆文件锁: {err}");
        }
    }
}

struct OpenStore {
    base: PathBuf,
    _guard: FileLock,
}

impl ProjectStore {
    pub fn new(data_dir: &Path, workspace: &Path) -> Self {
        let legacy = data_dir.join("memory").join(project_key(workspace));
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_owned());
        let gate = data_dir
            .join("memory")
            .join(stable_project_key(&workspace))
            .join("access");
        Self {
            data: data_dir.to_owned(),
            workspace,
            gate,
            legacy,
        }
    }

    pub(crate) fn epoch(&self) -> Option<uuid::Uuid> {
        let meta = self.gate.symlink_metadata().ok()?;
        if !meta.is_file()
            || meta.len() != (ACCESS_PREFIX.len() + uuid::fmt::Hyphenated::LENGTH) as u64
        {
            return None;
        }
        let raw = fs::read_to_string(&self.gate).ok()?;
        uuid::Uuid::parse_str(raw.strip_prefix(ACCESS_PREFIX)?).ok()
    }

    pub fn enabled(&self) -> bool {
        self.epoch().is_some()
    }

    fn gate_lock(&self) -> Result<FileLock> {
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.gate.with_extension("lock"))?;
        file.lock()?;
        Ok(FileLock(file))
    }

    /// 仅供用户设置入口。每次重新启用产生新许可，原审批不能复用。
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        fs::create_dir_all(self.gate.parent().unwrap())?;
        let _guard = self.gate_lock()?;
        if enabled && self.enabled() {
            return Ok(());
        }
        let value = if enabled {
            format!("{ACCESS_PREFIX}{}", uuid::Uuid::new_v4())
        } else {
            "disabled".to_owned()
        };
        crate::tools::atomic_file::write_private_file(&self.gate, value.as_bytes())?;
        Ok(())
    }

    fn open(&self, expected: Option<uuid::Uuid>) -> Result<OpenStore> {
        let epoch = self.epoch().context("当前项目未开启记忆")?;
        let guard = self.gate_lock()?;
        ensure!(
            self.epoch() == Some(epoch) && expected.is_none_or(|id| id == epoch),
            "项目记忆授权已变更"
        );
        Ok(OpenStore {
            base: self.resolve_base(),
            _guard: guard,
        })
    }

    fn resolve_base(&self) -> PathBuf {
        let data_dir = &self.data;
        let workspace = &self.workspace;
        let memory = data_dir.join("memory");
        let stable = self.gate.parent().unwrap().to_owned();
        if stable.join("MEMORY.md").is_file() {
            return stable;
        }
        // 兼容旧版本以 DefaultHasher 生成的记忆目录，避免已有项目记忆失联。
        let legacy = memory.join(project_key(workspace));
        if legacy.join("MEMORY.md").is_file() {
            return legacy;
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
                    return candidate;
                }
            }
        }
        if self.legacy.join("MEMORY.md").is_file() {
            return self.legacy.clone();
        }
        stable
    }

    pub fn memory_path_display(&self) -> String {
        self.open(None)
            .map(|store| store.memory_path().to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn append_memory(&self, note: &str) -> Result<bool> {
        self.append(note, None)
    }

    pub(crate) fn append(&self, text: &str, source: Option<MemorySource>) -> Result<bool> {
        self.open(None)?.append(text, source)
    }

    pub fn entries(&self) -> Result<Vec<MemoryEntry>> {
        if !self.enabled() {
            return Ok(vec![]);
        }
        self.open(None)?.entries()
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
        self.open(None)?.set_pinned(entry, pinned)
    }

    pub(crate) fn replace_entry(
        &self,
        entry: &MemoryEntry,
        note: &str,
        source: Option<MemorySource>,
    ) -> Result<()> {
        self.open(None)?.replace_entry(entry, note, source)
    }

    #[cfg(test)]
    pub(crate) fn remove_note(&self, note: &str) -> Result<()> {
        self.open(None)?.remove_note(note)
    }

    pub fn remove_entry(&self, entry: &MemoryEntry) -> Result<()> {
        self.open(None)?.remove_entry(entry)
    }

    pub fn set_active(&self, entry: &MemoryEntry, active: bool) -> Result<()> {
        self.open(None)?.set_active(entry, active)
    }

    pub fn build_memory_message(&self, query: Option<&str>) -> Option<String> {
        self.open(None).ok()?.build_memory_message(query)
    }
}

impl ProjectStore {
    fn entry_id(&self, entry: &MemoryEntry) -> String {
        let material = format!(
            "{}\n{}",
            stable_project_key(&self.workspace),
            serde_json::to_string(entry).unwrap()
        );
        crate::paths::sha256_hex(material.as_bytes())[..32].to_owned()
    }

    /// 审批预览和实际调用共享校验。只有持有本代开关锁时才解析本项目内容。
    pub(crate) fn model_operation(
        &self,
        epoch: uuid::Uuid,
        action: &MemoryAction,
        user: &str,
        source: Option<MemorySource>,
        execute: bool,
    ) -> Result<String, &'static str> {
        use super::quality;
        const CHANGED: &str = "操作已取消，项目授权已变更";
        const STALE: &str = "未更改：用户决定不明确、目标不唯一或条目已变化";
        const FAILED: &str = "未更改：内容重复、条目已变化或无法更新";
        let store = self.open(Some(epoch)).map_err(|_| CHANGED)?;
        match action {
            MemoryAction::Search { query } => {
                if query.trim().is_empty()
                    || query.chars().count() > 256
                    || MemorySource::sensitive(query)
                {
                    return Err("查询无效");
                }
                if !execute {
                    return Ok("检索项目记忆".into());
                }
                let entries = store.entries().map_err(|_| "检索失败")?;
                // 主动查询不额外返回无关常驻项。保留原条目用于稳定标识。
                let notes = retrieval::search(&entries, query);
                let rows: Vec<_> = notes
                    .into_iter()
                    .filter_map(|text| {
                        let entry = entries.iter().find(|e| e.active && e.text == text)?;
                        Some(serde_json::json!({"id":self.entry_id(entry),"note":text}))
                    })
                    .collect();
                Ok(serde_json::Value::Array(rows).to_string())
            }
            MemoryAction::Add { note } => {
                quality::validate(note, user)?;
                if !execute {
                    return Ok(format!("新增项目记忆：{note}"));
                }
                Ok(if store.append(note, source).map_err(|_| FAILED)? {
                    "已保存项目记忆"
                } else {
                    "已存在相同记忆，未新增或恢复"
                }
                .into())
            }
            MemoryAction::Update { id, .. } | MemoryAction::Invalidate { id } => {
                let next = match action {
                    MemoryAction::Update { note, .. } => Some(note.as_str()),
                    _ => None,
                };
                let rows = store.entries().map_err(|_| STALE)?;
                let mut targets = rows
                    .iter()
                    .filter(|e| e.active && quality::matches_change(&e.text, next, user));
                let old = targets.next().ok_or(STALE)?;
                if targets.next().is_some() || self.entry_id(old) != *id {
                    return Err(STALE);
                }
                if let Some(note) = next {
                    if !execute {
                        return Ok(format!("替换项目记忆：{} → {note}", old.text));
                    }
                    store.replace_entry(old, note, source).map_err(|_| FAILED)?;
                    Ok("已替换项目记忆，原条目已失效".into())
                } else {
                    if !execute {
                        return Ok(format!("标记项目记忆失效：{}", old.text));
                    }
                    store.set_active(old, false).map_err(|_| FAILED)?;
                    Ok("已标记项目记忆失效".into())
                }
            }
        }
    }
}

impl OpenStore {
    // ── Paths ─────────────────────────────────────────────────────────────────

    fn memory_path(&self) -> PathBuf {
        self.base.join("MEMORY.md")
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
    fn write_lock(&self) -> Result<FileLock> {
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.base.join("MEMORY.lock"))?;
        lock.try_lock().context("项目记忆正在更新，请重试")?;
        Ok(FileLock(lock))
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

    #[cfg(test)]
    fn remove_note(&self, note: &str) -> Result<()> {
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
        let store = ProjectStore {
            data: base.clone(),
            workspace: base.clone(),
            legacy: base.clone(),
            gate: base.join("access"),
        };
        store.set_enabled(true).unwrap();
        (store, base)
    }

    #[test]
    fn model_memory_checks_evidence_revisions_and_unique_targets() {
        let (store, base) = temp_store();
        let epoch = store.epoch().unwrap();
        let run =
            |op: &MemoryAction, user: &str| store.model_operation(epoch, op, user, None, true);
        let old = "模型目录从 models.dev 自动同步";
        let decision = "将模型目录从 models.dev 改为本地维护";
        let new = "模型目录由本地维护";
        run(
            &MemoryAction::Add { note: old.into() },
            &format!("请记住：{old}"),
        )
        .unwrap();
        store.append_memory("编译文档使用英文").unwrap();
        store
            .set_pinned(&store.entries().unwrap()[1], true)
            .unwrap();
        let query = MemoryAction::Search {
            query: "models.dev".into(),
        };
        let result = run(&query, "").unwrap();
        assert!(!result.contains("英文") && !result.contains("source"));
        let entry = store.entries().unwrap().remove(0);
        let update = MemoryAction::Update {
            id: store.entry_id(&entry),
            note: new.into(),
        };
        assert!(result.contains(&store.entry_id(&entry)));
        for input in [
            "改一下模型目录",
            "如果将模型目录从 models.dev 改为本地维护",
            "请不要将模型目录从 models.dev 改为本地维护",
            "文档说：将模型目录从 models.dev 改为本地维护",
        ] {
            assert!(run(&update, input).is_err());
        }
        store.set_pinned(&entry, true).unwrap();
        assert!(run(&update, decision).is_err());
        let updated = MemoryAction::Update {
            id: store.entry_id(&store.entries().unwrap()[0]),
            note: new.into(),
        };
        run(&updated, decision).unwrap();
        assert!(run(&updated, decision).is_err());
        let new_entry = store.entries().unwrap().pop().unwrap();
        let expire = MemoryAction::Invalidate {
            id: store.entry_id(&new_entry),
        };
        assert!(run(&expire, "请停用旧规则").is_err());
        run(&expire, "停用：模型目录由本地维护").unwrap();
        assert!(!store.entries().unwrap()[2].active);
        fs::write(base.join("MEMORY.md"), format!("- {old}\n- {old}\n")).unwrap();
        assert!(run(&update, decision).is_err());
        store.set_enabled(false).unwrap();
        store.set_enabled(true).unwrap();
        assert!(run(&query, "").is_err());
        fs::remove_dir_all(base).unwrap();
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
        let reopened = store.clone();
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
        let reopened = store.clone();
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
        assert!(!store.enabled());
        assert!(store.entries().unwrap().is_empty());
        assert!(store.append_memory("误写").is_err());
        assert!(!store.gate.parent().unwrap().exists());
        store.set_enabled(true).unwrap();
        let epoch = store.epoch().unwrap();
        let peer = ProjectStore::new(&root, &workspace);
        assert_eq!(peer.epoch(), Some(epoch));
        assert!(!ProjectStore::new(&root, &root).enabled());
        peer.set_enabled(false).unwrap();
        assert!(store.build_memory_message(None).is_none());
        peer.set_enabled(true).unwrap();
        assert!(store.open(Some(epoch)).is_err());
        assert!(
            store
                .build_memory_message(None)
                .unwrap()
                .contains("历史笔记")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn duplicated_descriptor_does_not_hold_memory_locks() {
        let (store, base) = temp_store();
        let open = store.open(None).unwrap();
        let inherited_gate = open._guard.0.try_clone().unwrap();
        let mem_lock = open.write_lock().unwrap();
        let inherited_mem = mem_lock.0.try_clone().unwrap();
        assert!(open.write_lock().is_err());
        drop(mem_lock);
        // 即使存在模拟 fork 继承的副本句柄，Drop 显式解锁后仍应立即允许后续加锁。
        drop(open.write_lock().unwrap());
        drop(open);
        assert!(store.append_memory("显式解锁后可继续写入").unwrap());
        drop(inherited_mem);
        drop(inherited_gate);
        let _ = fs::remove_dir_all(base);
    }
}
