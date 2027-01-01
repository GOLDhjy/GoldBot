//! 每个引擎按需启动一个写线程。请求结束只发内存消息，查询与退出使用同一队列作屏障。
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::{Duration, SystemTime},
};

use chrono::{Datelike, Local, Months, NaiveDate};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

use super::{Entry, Meter, Sink, UsageReport};

#[derive(Clone)]
pub(crate) struct Journal(Arc<Writer>);

struct Writer {
    dir: PathBuf,
    channel: OnceLock<Option<mpsc::Sender<Command>>>,
    pending: watch::Sender<usize>,
}

enum Command {
    Append(Entry),
    Query(oneshot::Sender<UsageReport>),
    Flush(oneshot::Sender<()>),
}

impl Journal {
    pub(crate) fn new(base: &Path) -> Self {
        Self(Arc::new(Writer {
            dir: base.join("usage"),
            channel: OnceLock::new(),
            pending: watch::channel(0).0,
        }))
    }

    pub(crate) fn meter(&self, cwd: &Path) -> Meter {
        Meter::new(cwd, self.0.clone())
    }

    pub(crate) async fn query(&self) -> UsageReport {
        let (tx, rx) = oneshot::channel();
        self.0.send(Command::Query(tx));
        rx.await.unwrap_or_else(|_| UsageReport {
            today: Local::now().date_naive(),
            degraded: true,
            ..Default::default()
        })
    }

    pub(crate) async fn flush(&self) {
        // abort 仅发出取消信号。等待对应 Future 析构，最后一条缺报也要进队。
        let _ = self.0.pending.subscribe().wait_for(|n| *n == 0).await;
        if self.0.channel.get().is_some() {
            let (tx, rx) = oneshot::channel();
            self.0.send(Command::Flush(tx));
            let _ = rx.await;
        }
    }
}

impl Sink for Writer {
    fn begin(&self) {
        self.pending.send_modify(|count| *count += 1);
    }

    fn finish(&self, entry: Entry) {
        self.send(Command::Append(entry));
        self.pending.send_modify(|count| *count -= 1);
    }
}

impl Writer {
    fn send(&self, command: Command) {
        let sender = self.channel.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            let dir = self.dir.clone();
            thread::Builder::new()
                .name("goldbot-usage".into())
                .spawn(move || serve(dir, rx))
                .ok()
                .map(|_| tx)
        });
        if let Some(sender) = sender {
            // 线程不可用时查询的 oneshot 被释放，调用方得到受限标志。
            let _ = sender.send(command);
        }
    }
}

fn serve(dir: PathBuf, rx: mpsc::Receiver<Command>) {
    let mut failed = false;
    let mut cache = None;
    for command in rx {
        match command {
            Command::Append(entry) => {
                if append(&dir, &entry).is_err() {
                    failed = true;
                    // 当月分片被占用等情况，允许另一个进程也能发现写入缺口。
                    let _ = File::create_new(dir.join("incomplete"));
                }
            }
            Command::Query(tx) => {
                let today = Local::now().date_naive();
                let mut report = query_cached(&dir, today, &mut cache);
                report.degraded |= failed;
                let _ = tx.send(report);
            }
            Command::Flush(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

// 同一分片的不同进程共用文件锁。避免外部长期占用导致退出无限等待。
fn lock(file: &File) -> io::Result<()> {
    for _ in 0..50 {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
    Err(io::ErrorKind::WouldBlock.into())
}

pub(super) fn append(dir: &Path, entry: &Entry) -> io::Result<()> {
    // 整行写完即可让下一位写者追加。慢盘同步不能占用其他引擎的分片锁预算，
    // 但当前队列仍须等同步成功，才能处理查询或退出屏障。
    append_line(dir, entry)?.sync_data()
}

pub(super) fn append_line(dir: &Path, entry: &Entry) -> io::Result<File> {
    let mut directory = fs::DirBuilder::new();
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        directory.mode(0o700);
        options.mode(0o600);
    }
    directory.recursive(true).create(dir)?;
    let path = dir.join(format!("{}.jsonl", &entry.date[..7]));
    let mut file = options.create(true).read(true).append(true).open(path)?;
    lock(&file)?;
    let mut line = Vec::new();
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            // 保留损坏行供读取时提示，避免吞掉后续第一条完整记录。
            line.push(b'\n');
        }
    }
    serde_json::to_writer(&mut line, entry)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.unlock()?;
    Ok(file)
}

// 用量页面打开时会周期性查询。只比较小量文件元数据，避免每次重放一年的请求。
struct Cache {
    files: Vec<(u64, SystemTime)>,
    report: UsageReport,
}

fn months(today: NaiveDate) -> impl Iterator<Item = NaiveDate> {
    let oldest = UsageReport::first_day(today).with_day(1).unwrap();
    std::iter::successors(Some(oldest), |m| m.checked_add_months(Months::new(1)))
        .take_while(move |m| *m <= today)
}

fn stamp(dir: &Path, today: NaiveDate) -> io::Result<Vec<(u64, SystemTime)>> {
    let paths = months(today).map(|m| dir.join(format!("{}.jsonl", m.format("%Y-%m"))));
    paths
        .chain([dir.join("incomplete")])
        .map(|file| match file.metadata() {
            Ok(info) => Ok((info.len(), info.modified()?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok((0, SystemTime::UNIX_EPOCH)),
            Err(err) => Err(err),
        })
        .collect()
}

fn query_cached(dir: &Path, today: NaiveDate, cache: &mut Option<Cache>) -> UsageReport {
    let Ok(files) = stamp(dir, today) else {
        return read(dir, today);
    };
    if let Some(previous) = cache
        && previous.report.today == today
        && previous.files == files
        && dir.is_dir()
    {
        return previous.report.clone();
    }
    let report = read(dir, today);
    if !report.degraded {
        *cache = Some(Cache {
            files,
            report: report.clone(),
        });
    } else {
        *cache = None;
    }
    report
}

pub(super) fn read(dir: &Path, today: NaiveDate) -> UsageReport {
    let first = UsageReport::first_day(today);
    let mut report = UsageReport {
        today,
        degraded: dir.join("incomplete").try_exists().unwrap_or(true),
        ..Default::default()
    };
    match dir.metadata() {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return report,
        _ => {
            report.degraded = true;
            return report;
        }
    }
    let mut seen = HashMap::new();
    for month in months(today) {
        let path = dir.join(format!("{}.jsonl", month.format("%Y-%m")));
        match File::open(path) {
            Ok(file) => {
                if read_month(file, month, first, &mut report, &mut seen).is_err() {
                    report.degraded = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => report.degraded = true,
        }
    }
    // 若总和超出展示精度，各级饱和累计并明确提示，不能静默回绕。
    report.degraded |= report
        .days
        .values()
        .try_fold(0u64, |n, day| n.checked_add(day.total.tokens))
        .is_none();
    report
}

fn read_month(
    file: File,
    month: NaiveDate,
    first: NaiveDate,
    report: &mut UsageReport,
    seen: &mut HashMap<Uuid, u64>,
) -> io::Result<()> {
    use std::hash::{BuildHasher, RandomState};
    // Windows 区间锁也限制读取。锁内取得当月快照，解析期间不占写锁。
    lock(&file)?;
    let mut bytes = Vec::new();
    (&file).read_to_end(&mut bytes)?;
    file.unlock()?;
    let hasher = RandomState::new();
    for line in bytes.split(|b| *b == b'\n').filter(|s| !s.is_empty()) {
        let Ok(entry) = serde_json::from_slice::<Entry>(line) else {
            report.degraded = true;
            continue;
        };
        let (Ok(date), Ok(id)) = (entry.date.parse::<NaiveDate>(), entry.id.parse::<Uuid>()) else {
            report.degraded = true;
            continue;
        };
        if date.with_day(1) != Some(month) || entry.model.is_empty() || entry.project.is_empty() {
            report.degraded = true;
            continue;
        }
        let hash = hasher.hash_one(line);
        if let Some(previous) = seen.insert(id, hash) {
            report.degraded |= previous != hash;
            continue;
        }
        if (first..=report.today).contains(&date) {
            report.include(date, entry.project, entry.model, entry.tokens);
        }
    }
    Ok(())
}
