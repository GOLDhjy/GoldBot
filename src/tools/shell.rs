use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use anyhow::Result;
use similar::{ChangeTag, TextDiff};

const MAX_OUTPUT_CHARS: usize = 10_000;
/// Maximum time (in seconds) a shell command is allowed to run before being
/// killed.  Can be overridden with the `GOLDBOT_CMD_TIMEOUT` environment
/// variable.
const DEFAULT_CMD_TIMEOUT_SECS: u64 = 120;
const MAX_SNAPSHOT_FILES: usize = 20_000;
const MAX_DIFF_PER_KIND: usize = 6;
const MAX_PREVIEW_FILES: usize = 2;
const MAX_PREVIEW_LINES: usize = 8;
const MAX_PREVIEW_CHARS_PER_LINE: usize = 140;
const MAX_COMPARE_CAPTURE_BYTES: usize = 64 * 1024;
/// Maximum number of unified-diff output lines shown per modified file.
const MAX_DIFF_LINES: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    Bash,
}

impl OperationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "Bash",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandIntent {
    pub kind: OperationKind,
    pub target: Option<String>,
}

impl CommandIntent {
    pub fn label(&self) -> String {
        match &self.target {
            Some(target) => format!("{}({target})", self.kind.as_str()),
            None => self.kind.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub exit_code: i32,
    pub output: String,
    /// 相对于命令工作目录的变更路径，不受预览条数和文本截断限制。
    pub changed_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    size: u64,
    modified_secs: u64,
    modified_nanos: u32,
}

pub fn classify_command(cmd: &str) -> CommandIntent {
    let trimmed = cmd.trim();
    let target = extract_target(trimmed).map(|t| absolutize_target_for_display(&t));
    CommandIntent {
        kind: OperationKind::Bash,
        target,
    }
}

/// 在启动时为子进程创建独立进程组，取消时可以一并停止它派生的工作进程。
pub(super) fn spawn_process_group(cmd: &mut Command) -> std::io::Result<Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
}

pub(super) fn terminate_child_process(child: &mut Child) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    #[cfg(target_os = "windows")]
    {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = child.kill();
    let _ = child.wait(); // reap zombie
}

pub fn run_command(cmd: &str) -> Result<CommandResult> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    run_in(&cwd, cmd, Capture::Head, None)
}

pub(crate) fn run_for_session(
    root: &Path,
    cmd: &str,
    verify: bool,
    cancel: &AtomicBool,
) -> Result<CommandResult> {
    let capture = if verify { Capture::Tail } else { Capture::Head };
    run_in(root, cmd, capture, Some(cancel))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Capture {
    Head,
    Tail,
}

fn run_in(
    root: &Path,
    cmd: &str,
    capture: Capture,
    cancel: Option<&AtomicBool>,
) -> Result<CommandResult> {
    let before_compare = (capture == Capture::Head).then(|| capture_before_compare(root, cmd));
    let before = WorkspaceSnapshot::capture(root);
    let timeout_secs: u64 = std::env::var("GOLDBOT_CMD_TIMEOUT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CMD_TIMEOUT_SECS);
    let timeout = Duration::from_secs(timeout_secs);

    let (status, mut text) = execute_shell(root, cmd, timeout, capture, cancel)?;
    let changes = before.changes(root);
    // 验证时只记录变更路径，避免生成的文件预览挤掉诊断信息。
    if let Some(before_compare) = before_compare {
        let fs_summary = build_fs_summary(root, &changes, &before_compare);
        if !fs_summary.is_empty() {
            if !text.trim_end().is_empty() {
                text.push('\n');
            }
            text.push_str(&fs_summary);
        }
    }

    if matches!(status, ShellExit::Exited(_)) && text.trim().is_empty() {
        text = "(no output)".to_string();
    }

    if capture == Capture::Head && text.len() > MAX_OUTPUT_CHARS {
        text.truncate(text.floor_char_boundary(MAX_OUTPUT_CHARS));
        text.push_str("\n...[truncated]");
    }

    let exit_code = match status {
        ShellExit::Exited(code) => code,
        ShellExit::Canceled | ShellExit::TimedOut => {
            if !text.trim_end().is_empty() {
                text.push('\n');
            }
            if matches!(status, ShellExit::Canceled) {
                text.push_str("[command canceled by user]");
            } else {
                text.push_str(&format!(
                    "[command timed out after {timeout_secs}s and was killed]"
                ));
            }
            -1
        }
    };

    Ok(CommandResult {
        exit_code,
        output: text,
        changed_paths: changes.into_paths(),
    })
}

struct PipeOutput {
    bytes: Arc<Mutex<VecDeque<u8>>>,
    done: mpsc::Receiver<()>,
}

impl PipeOutput {
    fn read_until(self, deadline: Instant) -> String {
        let _ = self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let mut bytes = self.bytes.lock().unwrap();
        String::from_utf8_lossy(bytes.make_contiguous()).into_owned()
    }
}

// 每个管道独立排空，保留上限外的一个字节以判断是否截断。
fn drain_pipe(mut pipe: impl Read + Send + 'static, capture: Capture) -> PipeOutput {
    const LIMIT: usize = MAX_OUTPUT_CHARS + 1;
    let (tx, done) = mpsc::channel();
    let bytes = Arc::new(Mutex::new(VecDeque::with_capacity(LIMIT)));
    let shared = Arc::downgrade(&bytes);
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let Some(output) = shared.upgrade() else {
                break;
            };
            let mut bytes = output.lock().unwrap();
            if capture == Capture::Head {
                let keep = n.min(LIMIT - bytes.len());
                bytes.extend(&buf[..keep]);
                if bytes.len() == LIMIT {
                    drop(bytes);
                    drop(output);
                    drop(tx);
                    let _ = std::io::copy(&mut pipe, &mut std::io::sink());
                    return;
                }
            } else {
                let discard = (bytes.len() + n).saturating_sub(LIMIT);
                bytes.drain(..discard);
                bytes.extend(&buf[..n]);
            }
        }
        drop(tx);
    });
    PipeOutput { bytes, done }
}

// 测试失败详情常在 stdout 末尾，编译诊断常在 stderr 末尾。各保留一半，余量可复用。
fn verification_log(stdout: &str, stderr: &str) -> String {
    if stdout.len() + stderr.len() <= MAX_OUTPUT_CHARS {
        return format!("{stdout}{stderr}");
    }
    let err_limit = stderr
        .len()
        .min(MAX_OUTPUT_CHARS - stdout.len().min(MAX_OUTPUT_CHARS / 2));
    let out_limit = MAX_OUTPUT_CHARS - err_limit;
    let tail = |s: &str, limit| s.ceil_char_boundary(s.len().saturating_sub(limit));
    let out = &stdout[tail(stdout, out_limit)..];
    let err = &stderr[tail(stderr, err_limit)..];
    format!("...[truncated]\n{out}{err}")
}

#[derive(Debug, PartialEq, Eq)]
enum ShellExit {
    Exited(i32),
    Canceled,
    TimedOut,
}

// Windows PowerShell 5.1 会把 2>&1 捕获的原生进度输出也计为错误。
// 只修正最后一条管道的原生输出。显式错误策略可能让下游错误不进 $Error，保留失败状态。
#[cfg(windows)]
const POWERSHELL_EXIT: &str = r#"
if (-not $?) {
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
    if ($PSVersionTable.PSVersion.Major -eq 5 -and $LASTEXITCODE -eq 0 -and $Error.Count -and
        !($Error.FullyQualifiedErrorId -notmatch '^NativeCommandError(Message)?$')) {
        $last = $MyInvocation.MyCommand.ScriptBlock.Ast.EndBlock.Statements[-2].Extent
        $source = $Error[0].InvocationInfo
        if ($last.Text -match '2>&1' -and $last.Text -notmatch '-(ea|erroraction)\b' -and
            $ErrorActionPreference -ne 'Ignore' -and
            $source.ScriptLineNumber -eq $last.StartLineNumber -and
            $source.OffsetInLine -eq $last.StartColumnNumber) { exit 0 }
    }
    exit 1
}"#;

fn spawn_shell(root: &Path, cmd: &str) -> std::io::Result<Child> {
    let spawn = |command: &mut Command| {
        command
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        spawn_process_group(command)
    };
    #[cfg(windows)]
    {
        // 优先使用能正确处理原生 stderr 的 PowerShell 7，仅在程序不存在时回退，绝不重放命令。
        let script = format!("{cmd}{POWERSHELL_EXIT}");
        let run =
            |shell: &str| spawn(Command::new(shell).args(["-NoProfile", "-Command", &script]));
        match run("pwsh") {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => run("powershell"),
            result => result,
        }
    }
    #[cfg(not(windows))]
    spawn(Command::new("bash").args(["-lc", cmd]))
}

fn execute_shell(
    root: &Path,
    cmd: &str,
    timeout: Duration,
    capture: Capture,
    cancel: Option<&AtomicBool>,
) -> Result<(ShellExit, String)> {
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Ok((ShellExit::Canceled, String::new()));
    }
    let mut child = spawn_shell(root, cmd)?;

    let stdout = drain_pipe(child.stdout.take().unwrap(), capture);
    let stderr = drain_pipe(child.stderr.take().unwrap(), capture);
    let start = Instant::now();
    let poll_interval = Duration::from_millis(200);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break ShellExit::Exited(status.code().unwrap_or(-1));
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            terminate_child_process(&mut child);
            break ShellExit::Canceled;
        }
        if start.elapsed() >= timeout {
            terminate_child_process(&mut child);
            break ShellExit::TimedOut;
        }
        std::thread::sleep(poll_interval);
    };

    // 后台进程可能继承管道，主进程退出后只短暂等待剩余输出。
    let deadline = Instant::now() + Duration::from_millis(500);
    let stdout = stdout.read_until(deadline);
    let stderr = stderr.read_until(deadline);
    let text = match capture {
        Capture::Head => stdout + &stderr,
        Capture::Tail => verification_log(&stdout, &stderr),
    };
    Ok((status, text))
}

fn looks_update(trimmed: &str, lower: &str) -> bool {
    contains_write_redirection(trimmed)
        || lower.contains("<<")
        || matches_any_prefix(lower, &["tee "])
        || lower.contains("open(") && (lower.contains("\"w\"") || lower.contains("'w'"))
        || matches_any_prefix(
            lower,
            &[
                "rm ",
                "mv ",
                "cp ",
                "mkdir ",
                "rmdir ",
                "chmod ",
                "chown ",
                "sed -i",
                "perl -pi",
                "git add ",
                "git rm ",
                "git mv ",
                // Windows PowerShell write commands
                "set-content ",
                "sc ",
                "out-file ",
                "add-content ",
                "ac ",
                "new-item ",
                "ni ",
                "remove-item ",
                "ri ",
                "copy-item ",
                "cpi ",
                "move-item ",
                "mi ",
                "rename-item ",
                "rni ",
                "clear-content ",
                "clc ",
                "clear-item ",
            ],
        )
}

fn matches_any_prefix(lower: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| lower.starts_with(p))
}

fn contains_write_redirection(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            let mut j = i + 1;
            if j < bytes.len() && (bytes[j] == b'>' || bytes[j] == b'|') {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() {
                return true;
            }
            if bytes[j] == b'&' {
                i = j + 1;
                continue;
            }

            let start = j;
            while j < bytes.len() {
                let ch = bytes[j];
                if ch.is_ascii_whitespace() || matches!(ch, b';' | b'|' | b'&') {
                    break;
                }
                j += 1;
            }
            let target = cmd[start..j].trim_matches(|ch| matches!(ch, '"' | '\''));
            if is_non_mutating_redirection_target(target) {
                i = j;
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

fn extract_target(cmd: &str) -> Option<String> {
    if let Some(target) = extract_target_from_redirection(cmd) {
        return Some(target);
    }

    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }

    let first = tokens[0];
    let first_lower = first.to_lowercase();
    let candidate = match first_lower.as_str() {
        "pwd" | "get-location" | "gl" => Some("."),
        "ls" | "find" | "get-childitem" | "gci" => tokens
            .iter()
            .skip(1)
            .find(|t| !t.starts_with('-'))
            .copied()
            .or(Some(".")),
        "grep" | "rg" | "select-string" | "sls" => {
            let args: Vec<&&str> = tokens
                .iter()
                .skip(1)
                .filter(|t| !t.starts_with('-'))
                .collect();
            if args.len() >= 2 {
                args.last().copied().copied()
            } else {
                None
            }
        }
        "git" => extract_git_target(&tokens),
        "cat" | "less" | "more" | "head" | "tail" | "stat" | "get-content" | "gc" | "get-item"
        | "gi" => tokens.iter().skip(1).find(|t| !t.starts_with('-')).copied(),
        "sed" => tokens.last().copied(),
        "rm" | "mkdir" | "rmdir" | "touch" | "chmod" | "chown" => {
            tokens.iter().skip(1).find(|t| !t.starts_with('-')).copied()
        }
        "mv" | "cp" => tokens.last().copied(),
        "python" | "python3" => extract_python_script_target(cmd),
        _ => None,
    }?;

    normalize_target(candidate)
}

fn extract_git_target<'a>(tokens: &'a [&'a str]) -> Option<&'a str> {
    let mut i = 1usize;
    while i < tokens.len() && tokens[i].starts_with('-') {
        i += 1;
    }
    let sub = *tokens.get(i)?;
    match sub {
        "status" => Some("."),
        "diff" => {
            if let Some(pos) = tokens.iter().position(|t| *t == "--") {
                return tokens.get(pos + 1).copied();
            }
            Some(".")
        }
        _ => None,
    }
}

fn absolutize_target_for_display(target: &str) -> String {
    let path = expand_tilde(target).unwrap_or_else(|| PathBuf::from(target));
    let abs = if path.is_absolute() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) if target == "." => cwd,
            Ok(cwd) => cwd.join(&path),
            Err(_) => path,
        }
    };
    crate::paths::display_path(&abs)
        .to_string_lossy()
        .replace('\\', "/")
}

fn expand_tilde(target: &str) -> Option<PathBuf> {
    if target == "~" {
        return crate::paths::home_dir();
    }
    if let Some(rest) = target.strip_prefix("~/") {
        return crate::paths::home_dir().map(|home| home.join(rest));
    }
    None
}

fn extract_target_from_redirection(cmd: &str) -> Option<String> {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    for (idx, token) in tokens.iter().enumerate() {
        if *token == ">" || *token == ">>" {
            if let Some(next) = tokens.get(idx + 1) {
                let target = next.trim_matches(|ch| matches!(ch, '"' | '\''));
                if is_non_mutating_redirection_target(target) {
                    continue;
                }
                return normalize_target(target);
            }
        }
    }

    let bytes = cmd.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'>' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                continue;
            }
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'>' {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && !bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if start < j {
                let target = cmd[start..j].trim_matches(|ch| matches!(ch, '"' | '\''));
                if is_non_mutating_redirection_target(target) {
                    continue;
                }
                return normalize_target(target);
            }
        }
    }
    None
}

fn is_non_mutating_redirection_target(target: &str) -> bool {
    if target == "/dev/null" {
        return true;
    }
    cfg!(target_os = "windows") && target.eq_ignore_ascii_case("nul")
}

fn extract_python_script_target(cmd: &str) -> Option<&str> {
    if let Some(i) = cmd.find("open(") {
        let s = &cmd[i + "open(".len()..];
        let quote = s.chars().next()?;
        if quote == '\'' || quote == '"' {
            let rest = &s[quote.len_utf8()..];
            if let Some(end) = rest.find(quote) {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

fn normalize_target(s: &str) -> Option<String> {
    let cleaned = s
        .trim_matches(|c| c == '\'' || c == '"' || c == '`' || c == ';' || c == ',' || c == ')')
        .trim();
    if cleaned.is_empty() || cleaned.starts_with('-') {
        return None;
    }
    Some(cleaned.to_string())
}

/// 保存相对路径和文件签名，用于比较工具执行前后的工作区。
pub(crate) struct WorkspaceSnapshot(BTreeMap<PathBuf, FileSignature>);

#[derive(Default)]
struct FileChanges {
    created: Vec<PathBuf>,
    deleted: Vec<PathBuf>,
    updated: Vec<PathBuf>,
}

impl FileChanges {
    fn into_paths(mut self) -> Vec<PathBuf> {
        self.created.extend(self.updated);
        self.created.extend(self.deleted);
        self.created
    }
}

impl WorkspaceSnapshot {
    pub(crate) fn capture(root: &Path) -> Self {
        let mut files = BTreeMap::new();
        walk_dir(root, root, &mut files);
        Self(files)
    }

    pub(crate) fn changed_paths(self, root: &Path) -> Vec<PathBuf> {
        self.changes(root).into_paths()
    }

    fn changes(mut self, root: &Path) -> FileChanges {
        let mut changes = FileChanges::default();
        for (path, signature) in Self::capture(root).0 {
            match self.0.remove(&path) {
                None => changes.created.push(path),
                Some(old) if old != signature => changes.updated.push(path),
                Some(_) => {}
            }
        }
        changes.deleted = self.0.into_keys().collect();
        changes
    }
}

fn walk_dir(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, FileSignature>) {
    if out.len() >= MAX_SNAPSHOT_FILES {
        return;
    }

    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        if out.len() >= MAX_SNAPSHOT_FILES {
            return;
        }

        let path = entry.path();
        let rel = match path.strip_prefix(root) {
            Ok(p) => p,
            Err(_) => continue,
        };

        if should_skip(rel) {
            continue;
        }

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };

        if file_type.is_dir() {
            walk_dir(root, &path, out);
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        if let Ok(meta) = entry.metadata() {
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            out.insert(
                rel.to_path_buf(),
                FileSignature {
                    size: meta.len(),
                    modified_secs: modified.0,
                    modified_nanos: modified.1,
                },
            );
        }
    }
}

fn should_skip(rel: &Path) -> bool {
    let first = rel.iter().next().and_then(|s| s.to_str()).unwrap_or("");
    matches!(first, ".git" | "target")
}

/// 构建文件系统变更摘要，同时收集 diff 内容供写入短期记忆
/// 返回 (显示文本, [(文件路径标签, diff文本)])
fn build_fs_summary(
    root: &Path,
    changes: &FileChanges,
    before_compare: &HashMap<PathBuf, String>,
) -> String {
    let FileChanges {
        created,
        deleted,
        updated,
    } = changes;
    if created.is_empty() && deleted.is_empty() && updated.is_empty() {
        return String::new();
    }

    let mut lines: Vec<String> = Vec::new();

    lines.push("Filesystem changes:".to_string());
    push_change_lines(&mut lines, "created", created, '+');
    push_change_lines(&mut lines, "updated", updated, '~');
    push_change_lines(&mut lines, "deleted", deleted, '-');

    for p in created.iter().chain(updated).take(MAX_PREVIEW_FILES) {
        let path_label = display_path(p);
        if updated.contains(p) {
            let before_text = before_compare.get(p.as_path());
            let after_text = read_text_limited(&root.join(p), MAX_COMPARE_CAPTURE_BYTES);
            if let (Some(before_text), Some(after_text)) = (before_text, after_text) {
                let diff = render_unified_diff(before_text, &after_text, 0);
                // 差异随工具结果返回，由发起调用的会话统一记录。
                lines.push(format!("Diff {}:", path_label));
                lines.extend(diff.lines().map(|l| format!("  {l}")));
                continue;
            }
        }
        if let Some(preview) = read_preview(root, p) {
            lines.push(format!("Preview {}:", path_label));
            lines.extend(preview.lines().map(|l| format!("  {l}")));
        }
    }

    lines.join("\n")
}

fn push_change_lines(lines: &mut Vec<String>, label: &str, paths: &[PathBuf], marker: char) {
    if paths.is_empty() {
        return;
    }
    lines.push(format!("  {label} ({})", paths.len()));
    for path in paths.iter().take(MAX_DIFF_PER_KIND) {
        lines.push(format!("    {marker} {}", display_path(path)));
    }
    if paths.len() > MAX_DIFF_PER_KIND {
        lines.push(format!(
            "    ... and {} more",
            paths.len() - MAX_DIFF_PER_KIND
        ));
    }
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn read_preview(root: &Path, rel: &Path) -> Option<String> {
    let full = root.join(rel);
    let content = read_text_limited(&full, MAX_COMPARE_CAPTURE_BYTES)?;
    let mut out = String::new();
    for (i, line) in content.lines().take(MAX_PREVIEW_LINES).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if line.chars().count() > MAX_PREVIEW_CHARS_PER_LINE {
            let truncated: String = line.chars().take(MAX_PREVIEW_CHARS_PER_LINE).collect();
            out.push_str(&truncated);
            out.push_str("...");
        } else {
            out.push_str(line);
        }
    }
    if out.is_empty() {
        out.push_str("(empty file)");
    }
    Some(out)
}

fn capture_before_compare(root: &Path, cmd: &str) -> HashMap<PathBuf, String> {
    let mut out = HashMap::new();

    // Also try extract_target for simple commands
    if let Some(target) = extract_target(cmd) {
        let abs = absolutize_for_runtime(root, &target);
        if let Ok(meta) = fs::metadata(&abs) {
            if meta.is_file() {
                if let Ok(rel) = abs.strip_prefix(root).map(PathBuf::from) {
                    if !should_skip(&rel) {
                        if let Some(text) = read_text_limited(&abs, MAX_COMPARE_CAPTURE_BYTES) {
                            out.insert(rel, text);
                        }
                    }
                }
            }
        }
    }

    // For write/update operations, also scan the entire command for file paths
    // This handles complex commands like "$content = Get-Content 'file'; Set-Content 'file' ..."
    let cmd_lower = cmd.to_lowercase();
    let is_write_or_update = looks_update(cmd, &cmd_lower);

    if is_write_or_update {
        // Extract all quoted paths from the command
        // Match paths in quotes like "file.txt" or 'file.md'
        // Also handle paths with dots anywhere (not just extensions)
        let re = regex::Regex::new(r#"["']([^"']+)["']"#).ok();
        if let Some(re) = re {
            for caps in re.captures_iter(cmd) {
                if let Some(path_match) = caps.get(1) {
                    let path_str = path_match.as_str();
                    // Skip if it looks like a command or option
                    if path_str.starts_with('-') || path_str.contains('$') {
                        continue;
                    }
                    // Try to resolve the path
                    let abs = absolutize_for_runtime(root, path_str);
                    if abs.is_file() {
                        if let Ok(rel) = abs.strip_prefix(root).map(PathBuf::from) {
                            if !should_skip(&rel) && !out.contains_key(&rel) {
                                if let Some(text) =
                                    read_text_limited(&abs, MAX_COMPARE_CAPTURE_BYTES)
                                {
                                    out.insert(rel, text);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

fn absolutize_for_runtime(root: &Path, target: &str) -> PathBuf {
    let path = expand_tilde(target).unwrap_or_else(|| PathBuf::from(target));
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

fn read_text_limited(path: &Path, limit: usize) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(limit.min(8192));
    let mut take = file.by_ref().take(limit as u64);
    if take.read_to_end(&mut buf).is_err() {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// 生成 unified diff 文本，行内容不截断。
/// `line_offset` 为 old_string 在原文件中的起始行号（0-based），用于显示真实行号。
pub(crate) fn render_unified_diff(before: &str, after: &str, line_offset: usize) -> String {
    let diff = TextDiff::from_lines(before, after);
    let mut out = String::new();
    let mut total = 0usize;
    let mut truncated = false;

    // 计算最大行号位数，保证列对齐（含 offset 后的最大行号）
    let max_line = (before.lines().count() + line_offset).max(after.lines().count() + line_offset);
    let num_width = max_line.to_string().len().max(3);

    'outer: for group in diff.grouped_ops(3) {
        // 不同 hunk 之间加分隔线
        if !out.is_empty() {
            out.push_str(&format!("{}\n", "─".repeat(num_width + 4)));
        }

        for op in &group {
            for change in diff.iter_changes(op) {
                if total >= MAX_DIFF_LINES {
                    truncated = true;
                    break 'outer;
                }
                let (lineno, marker) = match change.tag() {
                    ChangeTag::Delete => (change.old_index().unwrap_or(0) + 1 + line_offset, '-'),
                    ChangeTag::Insert => (change.new_index().unwrap_or(0) + 1 + line_offset, '+'),
                    ChangeTag::Equal => (change.old_index().unwrap_or(0) + 1 + line_offset, ' '),
                };
                let value = change.value().trim_end_matches('\n');
                out.push_str(&format!("{lineno:>num_width$} {marker} {value}\n"));
                total += 1;
            }
        }
    }

    if truncated {
        out.push_str("... (diff truncated)\n");
    }
    if out.is_empty() {
        out.push_str("(no textual changes)\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use super::{
        Capture, MAX_OUTPUT_CHARS, OperationKind, WorkspaceSnapshot, classify_command,
        run_for_session,
    };

    fn temp_workspace(name: &str) -> std::path::PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("goldbot-{name}-{}-{id}", std::process::id()));
        fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn snapshot_includes_deleted_and_non_previewed_files() {
        let root = temp_workspace("snapshot");
        fs::write(root.join("removed"), "old").unwrap();
        fs::write(root.join("updated"), "old").unwrap();
        let before = WorkspaceSnapshot::capture(&root);
        fs::remove_file(root.join("removed")).unwrap();
        fs::write(root.join("updated"), "different").unwrap();
        for i in 0..10 {
            fs::write(root.join(format!("created{i}")), "").unwrap();
        }
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target").join("artifact"), "ignored").unwrap();
        let paths = before.changed_paths(&root);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(paths.len(), 12);
        for path in ["removed", "updated", "created9"] {
            assert!(paths.iter().any(|p| p == Path::new(path)));
        }
    }

    #[test]
    fn verification_preserves_native_status_and_both_log_tails() {
        let root = temp_workspace("verify");
        let cmd = if cfg!(windows) {
            "Set-Content new.rs 'new'; [Console]::Out.Write(('o' * 1048576) + 'FAILED'); [Console]::Error.Write(('e' * 1048576) + 'DIAGNOSTIC'); cmd.exe /c exit 37"
        } else {
            "printf new > new.rs; head -c 1048576 /dev/zero; printf FAILED; head -c 1048576 /dev/zero >&2; printf DIAGNOSTIC >&2; exit 37"
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let result = run_for_session(&root, cmd, true, &cancel).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(result.exit_code, 37);
        assert_eq!(result.changed_paths, [Path::new("new.rs")]);
        assert!(result.output.contains("FAILED"));
        assert!(result.output.contains("DIAGNOSTIC"));
        assert!(result.output.starts_with("...[truncated]"));
        assert!(result.output.len() <= MAX_OUTPUT_CHARS + 32);
    }

    #[cfg(windows)]
    #[test]
    fn redirected_native_progress_does_not_fail_an_otherwise_successful_pipeline() {
        let command = r#"Write-Output 'start'; cmd.exe /d /c "echo progress 1>&2 & exit /b 0" 2>&1 | Select-Object -Last 40 | Out-String"#;
        let (status, output) = super::execute_shell(
            Path::new("."),
            command,
            Duration::from_secs(10),
            Capture::Head,
            None,
        )
        .unwrap();
        assert_eq!(status, super::ShellExit::Exited(0));
        assert!(output.contains("progress"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_preserves_errors_after_redirected_progress() {
        let progress = r#"cmd.exe /d /c "echo progress 1>&2 & exit /b 0" 2>&1 | Out-String"#;
        for (command, expected) in [
            (progress.to_string(), 0),
            (progress.replace("/b 0", "/b 23"), 23),
            (format!("{progress}; Write-Error 'failed'"), 1),
            (format!("{progress} | Get-Item -ErrorAction Ignore"), 1),
            (
                format!("{progress}; Get-Item ./no-such-path -ErrorAction Ignore"),
                1,
            ),
            (format!("{progress}; exit 17"), 17),
        ] {
            let result = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!("{command}{}", super::POWERSHELL_EXIT),
                ])
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(expected), "{command}");
        }
    }

    #[test]
    fn shell_drains_both_pipes_beyond_capture_limit() {
        let cmd = if cfg!(windows) {
            "[Console]::Error.Write(('e' * 1048576)); [Console]::Out.Write(('o' * 1048576))"
        } else {
            "head -c 1048576 /dev/zero >&2; head -c 1048576 /dev/zero"
        };
        let (code, output) = super::execute_shell(
            Path::new("."),
            cmd,
            Duration::from_secs(10),
            Capture::Head,
            None,
        )
        .unwrap();
        assert_eq!(code, super::ShellExit::Exited(0));
        assert_eq!(output.len(), 2 * (super::MAX_OUTPUT_CHARS + 1));
    }

    #[test]
    fn shell_timeout_preserves_partial_output() {
        let cmd = if cfg!(windows) {
            "[Console]::Out.Write('ready'); Start-Sleep -Seconds 20"
        } else {
            "printf ready; exec sleep 20"
        };
        let (status, output) = super::execute_shell(
            Path::new("."),
            cmd,
            Duration::from_secs(2),
            Capture::Head,
            None,
        )
        .unwrap();
        assert_eq!(status, super::ShellExit::TimedOut);
        assert!(output.contains("ready"));
    }

    #[test]
    fn classify_any_command_is_bash() {
        let intent = classify_command("git status");
        assert_eq!(intent.kind, OperationKind::Bash);
    }

    #[cfg(windows)]
    #[test]
    fn shell_target_drops_windows_verbatim_prefix() {
        assert_eq!(
            super::absolutize_target_for_display(r"\\?\E:\GoldBot\src"),
            "E:/GoldBot/src"
        );
        assert_eq!(
            super::absolutize_target_for_display(r"\\?\UNC\server\share"),
            "//server/share"
        );
    }
}
