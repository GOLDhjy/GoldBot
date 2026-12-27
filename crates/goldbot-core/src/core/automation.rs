//! 本地无人值守间隔自动化引擎：规则模型、独占锁持久化与只读计划会话执行。
//! 与界面框架解耦，可供桌面客户端、CLI 守护进程或本地 Web 服务复用。

use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::{CoreEngine, CoreEvent, OpenSessionRequest, SessionHandle};
use crate::{session::TurnStatus, tools::atomic_file::write_private_file};

/// 中立自动化规则与独占锁文件名。
pub const AUTOMATIONS_FILE: &str = "goldbot-automations.json";
pub const AUTOMATIONS_LOCK_FILE: &str = "goldbot-automations.lock";

/// 存量桌面端遗留文件名（读取兼容，写入后迁移清理）。
const LEGACY_AUTOMATIONS_FILE: &str = "goldesk-automations.json";
const LEGACY_AUTOMATIONS_LOCK_FILE: &str = "goldesk-automations.lock";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: u64,
    pub cwd: PathBuf,
    pub name: String,
    pub prompt: String,
    pub minutes: i64,
    pub next: i64,
    pub enabled: bool,
    pub last: Option<Report>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub time: i64,
    pub status: String,
    pub session: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    pub rules: Vec<Rule>,
}

impl Book {
    pub fn add(
        &mut self,
        cwd: PathBuf,
        name: String,
        prompt: String,
        minutes: i64,
        now: i64,
    ) -> Result<(), String> {
        let name = name.trim().to_owned();
        let prompt = prompt.trim().to_owned();
        if name.is_empty()
            || name.chars().count() > 80
            || prompt.is_empty()
            || prompt.len() > 32 * 1024
        {
            return Err("请输入任务名和指令，名称最多 80 个字符，指令最多 32 KiB".into());
        }
        if !cwd.is_absolute() || !(1..=525600).contains(&minutes) {
            return Err("目录或时间间隔无效".into());
        }
        let id = self
            .rules
            .iter()
            .map(|r| r.id)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("任务数量超限")?;
        self.rules.push(Rule {
            id,
            cwd,
            name,
            prompt,
            minutes,
            next: now + minutes * 60,
            enabled: true,
            last: None,
        });
        Ok(())
    }

    pub fn next_due(&self, now: i64) -> Option<u64> {
        self.rules
            .iter()
            .filter(|r| r.enabled && r.next <= now)
            .min_by_key(|r| r.next)
            .map(|r| r.id)
    }

    pub fn reschedule(&mut self, id: u64, now: i64) -> Option<Rule> {
        let item = self.rules.iter_mut().find(|r| r.id == id)?;
        item.next = now + item.minutes * 60;
        Some(item.clone())
    }
}

/// 跨进程独占的自动化规则存储，兼容迁移旧版 `goldesk-automations.json`。
pub struct AutomationStore {
    _lock: File,
    _legacy_lock: Option<File>,
    dir: PathBuf,
}

fn open_exclusive_lock(path: &Path) -> Result<File, String> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|_| "无法打开调度锁")?;
    lock.try_lock()
        .map_err(|_| "已有实例正在管理自动化，关闭该窗口后可在这里重试")?;
    Ok(lock)
}

fn read_book_file(dir: &Path) -> Result<Book, String> {
    let primary = dir.join(AUTOMATIONS_FILE);
    match fs::read(&primary) {
        Ok(bytes) => {
            return serde_json::from_slice(&bytes)
                .map_err(|_| "自动化文件格式无效，已保留原文件".into());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("无法读取自动化文件".into()),
    }
    let legacy = dir.join(LEGACY_AUTOMATIONS_FILE);
    match fs::read(&legacy) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| "自动化文件格式无效，已保留原文件".into())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Book::default()),
        Err(_) => Err("无法读取自动化文件".into()),
    }
}

impl AutomationStore {
    /// 获取目录独占锁并加载规则；若存在旧版 `goldesk-automations.json` 则平滑回退读取。
    pub fn load(dir: PathBuf, now: i64) -> Result<(Self, Book), String> {
        fs::create_dir_all(&dir).map_err(|_| "无法创建自动化数据目录")?;
        let lock = open_exclusive_lock(&dir.join(AUTOMATIONS_LOCK_FILE))?;
        // 兼容仍在运行的旧版桌面实例：仅当旧锁文件已存在时一同加锁，不额外创建旧锁文件。
        let legacy_lock_path = dir.join(LEGACY_AUTOMATIONS_LOCK_FILE);
        let legacy_lock = if legacy_lock_path.exists() {
            Some(open_exclusive_lock(&legacy_lock_path)?)
        } else {
            None
        };
        let mut book = read_book_file(&dir)?;
        let mut seen = HashSet::new();
        for r in &mut book.rules {
            if !seen.insert(r.id)
                || !(1..=525600).contains(&r.minutes)
                || !r.cwd.is_absolute()
                || r.prompt.trim().is_empty()
            {
                return Err("自动化定义无效，请检查本机配置".into());
            }
            // 实例关闭时错过的轮次不追补，避免在下次启动时集中消耗模型额度。
            if r.next <= now {
                r.next = now + r.minutes * 60;
            }
        }
        Ok((
            Self {
                _lock: lock,
                _legacy_lock: legacy_lock,
                dir,
            },
            book,
        ))
    }

    /// 原子私有写入中立名 `goldbot-automations.json`，成功后清理遗留的旧版配置文件。
    pub fn save(&self, book: &Book) -> Result<(), String> {
        let bytes =
            serde_json::to_vec_pretty(book).map_err(|_| "写入自动化文件失败，未启动新任务")?;
        write_private_file(&self.dir.join(AUTOMATIONS_FILE), &bytes)
            .map_err(|_| "写入自动化文件失败，未启动新任务")?;
        let legacy = self.dir.join(LEGACY_AUTOMATIONS_FILE);
        let _ = fs::remove_file(legacy);
        Ok(())
    }
}

/// 使用 `OpenSessionRequest::unattended_readonly` 执行单条自动化规则。
/// `started` 回调在提交首轮任务后调用，返回 `false` 时立即取消本轮执行。
pub async fn run_automation_rule(
    engine: &CoreEngine,
    rule: &Rule,
    started: impl FnOnce(&SessionHandle) -> bool,
) -> Report {
    run_automation_rule_with_timeout(engine, rule, None, started).await
}

/// 带可选超时保护的无人值守只读规则执行器。
pub async fn run_automation_rule_with_timeout(
    engine: &CoreEngine,
    rule: &Rule,
    timeout: Option<Duration>,
    started: impl FnOnce(&SessionHandle) -> bool,
) -> Report {
    let failure = |status: &str| Report {
        time: Utc::now().timestamp(),
        status: status.into(),
        session: None,
    };
    let req = OpenSessionRequest::unattended_readonly(rule.cwd.clone());
    let Ok(mut opened) = engine.create_session(req).await else {
        return failure("项目无法打开");
    };
    let h = opened.handle;
    if h.submit_text(rule.prompt.clone()).await.is_err() {
        let _ = h.close().await;
        return failure("提交失败，请检查默认模型和项目配置");
    }
    if !started(&h) {
        h.cancel_turn();
    }
    let mut report = failure("中断");
    let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);
    let mut timed_out = false;
    loop {
        let next = match deadline {
            Some(at) if !timed_out => match tokio::time::timeout_at(at, opened.events.recv()).await
            {
                Ok(event) => event,
                Err(_) => {
                    timed_out = true;
                    h.cancel_turn();
                    continue;
                }
            },
            _ => opened.events.recv().await,
        };
        let Some(event) = next else {
            break;
        };
        match event {
            CoreEvent::TurnFinished { status, .. } => {
                report.status = if timed_out && status == TurnStatus::Cancelled {
                    "已超时"
                } else {
                    match status {
                        TurnStatus::Completed => "已完成",
                        TurnStatus::WaitingForAnswer => "等待补充",
                        TurnStatus::Cancelled => "已取消",
                        TurnStatus::LimitReached => "达到上限",
                        TurnStatus::Failed => "执行失败",
                        TurnStatus::ContextCleared => "上下文已清空",
                    }
                }
                .into();
                if h.history().await.is_ok_and(|history| !history.is_empty()) {
                    let _ = h.set_title(format!("自动化 · {}", rule.name)).await;
                    report.session = Some(h.id().to_owned());
                }
                break;
            }
            // 非交互策略不应产生授权请求。遇到意外请求时取消，不自行代答。
            CoreEvent::ApprovalRequested(_)
            | CoreEvent::QuestionRequested(_)
            | CoreEvent::McpConsentRequested(_) => h.cancel_turn(),
            _ => {}
        }
    }
    let _ = h.close().await;
    report.time = Utc::now().timestamp();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_prevents_double_runs_and_reopen_skips_missed_ticks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let (owner, mut book) = AutomationStore::load(dir.clone(), 0).unwrap();
        assert!(AutomationStore::load(dir.clone(), 0).is_err());
        book.add(dir.clone(), "每日检查".into(), "查看代码".into(), 10, 20)
            .unwrap();
        assert_eq!(book.next_due(619), None);
        assert_eq!(book.next_due(620), Some(1));
        book.reschedule(1, 640);
        assert_eq!(book.next_due(1240), Some(1));
        book.rules[0].enabled = false;
        assert_eq!(book.next_due(3000), None);
        book.rules[0].enabled = true;
        owner.save(&book).unwrap();
        assert!(dir.join(AUTOMATIONS_FILE).is_file());
        assert!(!dir.join(LEGACY_AUTOMATIONS_FILE).exists());
        drop(owner);

        let (owner, book) = AutomationStore::load(dir.clone(), 3000).unwrap();
        assert_eq!(book.next_due(3000), None);
        assert_eq!(book.next_due(3600), Some(1));
        drop(owner);

        fs::write(dir.join(AUTOMATIONS_FILE), "invalid").unwrap();
        assert!(AutomationStore::load(dir.clone(), 4000).is_err());
        assert_eq!(
            fs::read_to_string(dir.join(AUTOMATIONS_FILE)).unwrap(),
            "invalid"
        );
    }

    #[test]
    fn legacy_goldesk_automations_file_is_loaded_and_migrated_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let legacy_path = dir.join(LEGACY_AUTOMATIONS_FILE);
        let primary_path = dir.join(AUTOMATIONS_FILE);

        let mut legacy_book = Book::default();
        legacy_book
            .add(dir.clone(), "存量规则".into(), "检查改动".into(), 30, 100)
            .unwrap();
        legacy_book.rules[0].last = Some(Report {
            time: 100,
            status: "已完成".into(),
            session: Some("sess-legacy".into()),
        });
        fs::write(
            &legacy_path,
            serde_json::to_vec_pretty(&legacy_book).unwrap(),
        )
        .unwrap();
        assert!(!primary_path.exists());

        // 无新文件时回退读取旧名 goldesk-automations.json。
        let (store, loaded) = AutomationStore::load(dir.clone(), 120).unwrap();
        assert_eq!(loaded.rules.len(), 1);
        assert_eq!(loaded.rules[0].name, "存量规则");
        assert_eq!(
            loaded.rules[0]
                .last
                .as_ref()
                .and_then(|r| r.session.as_deref()),
            Some("sess-legacy")
        );

        // 保存时写入中立名 goldbot-automations.json 并清理旧文件。
        store.save(&loaded).unwrap();
        assert!(primary_path.is_file());
        assert!(!legacy_path.exists());
        drop(store);

        // 新旧文件并存时优先读取新中立名。
        fs::write(&legacy_path, "corrupted legacy should be ignored").unwrap();
        let (_store, reloaded) = AutomationStore::load(dir, 120).unwrap();
        assert_eq!(reloaded.rules.len(), 1);
        assert_eq!(reloaded.rules[0].name, "存量规则");
    }

    #[test]
    fn existing_legacy_lock_blocks_concurrent_store_load() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let legacy_lock = open_exclusive_lock(&dir.join(LEGACY_AUTOMATIONS_LOCK_FILE)).unwrap();
        assert!(AutomationStore::load(dir.clone(), 0).is_err());
        drop(legacy_lock);
        assert!(AutomationStore::load(dir, 0).is_ok());
    }
}
