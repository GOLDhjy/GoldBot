//! 调度记录由一个桌面实例独占。会话正文和执行权限始终留在核心。
use std::{
    fs::{self, File},
    io,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

const FILE: &str = "goldesk-automations.json";

#[derive(Clone, Serialize, Deserialize)]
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

#[derive(Clone, Serialize, Deserialize)]
pub struct Report {
    pub time: i64,
    pub status: String,
    pub session: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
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

pub struct Store {
    _lock: File,
    dir: PathBuf,
}
impl Store {
    pub fn load(dir: PathBuf, now: i64) -> Result<(Self, Book), String> {
        fs::create_dir_all(&dir).map_err(|_| "无法创建自动化数据目录")?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("goldesk-automations.lock"))
            .map_err(|_| "无法打开调度锁")?;
        lock.try_lock()
            .map_err(|_| "已有 Goldesk 窗口管理自动化，关闭该窗口后可在这里重试")?;
        let mut book: Book = match fs::read(dir.join(FILE)) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|_| "自动化文件格式无效，已保留原文件")?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Book::default(),
            Err(_) => return Err("无法读取自动化文件".into()),
        };
        let mut seen = std::collections::HashSet::new();
        for r in &mut book.rules {
            if !seen.insert(r.id)
                || !(1..=525600).contains(&r.minutes)
                || !r.cwd.is_absolute()
                || r.prompt.trim().is_empty()
            {
                return Err("自动化定义无效，请检查本机配置".into());
            }
            // 窗口关闭时错过的轮次不追补，避免在下次启动时集中消耗模型额度。
            if r.next <= now {
                r.next = now + r.minutes * 60;
            }
        }
        Ok((Self { _lock: lock, dir }, book))
    }

    pub fn save(&self, book: &Book) -> Result<(), String> {
        crate::preferences::save_json(&self.dir, FILE, book)
            .map_err(|_| "写入自动化文件失败，未启动新任务".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lock_prevents_double_runs_and_reopen_skips_missed_ticks() {
        let dir = std::env::temp_dir().join(format!(
            "goldesk-automation-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros()
        ));
        let (owner, mut book) = Store::load(dir.clone(), 0).unwrap();
        assert!(Store::load(dir.clone(), 0).is_err());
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
        drop(owner);
        let (owner, book) = Store::load(dir.clone(), 3000).unwrap();
        assert_eq!(book.next_due(3000), None);
        assert_eq!(book.next_due(3600), Some(1));
        drop(owner);
        fs::write(dir.join(FILE), "invalid").unwrap();
        assert!(Store::load(dir.clone(), 4000).is_err());
        assert_eq!(fs::read_to_string(dir.join(FILE)).unwrap(), "invalid");
        fs::remove_dir_all(dir).unwrap();
    }
}
