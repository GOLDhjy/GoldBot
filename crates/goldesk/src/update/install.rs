//! Windows 交接。助手是当前程序的临时副本，不加载偏好或启动核心。
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{self, Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_READ,
    },
    System::Threading::{CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

use super::{FILES, Progress, release::Release};
use crate::Launch;

const PREFIX: &str = ".goldesk-update-";
const HELPER: &str = "apply.exe";
const GUI: &str = "goldesk.exe";
const MAX_RESTART: usize = 64 * 1024;

pub(super) struct Pending {
    stage: TempDir,
    helper: Child,
    hashes: [[u8; 32]; 2],
}

#[derive(Serialize, Deserialize)]
struct Restart {
    project: Option<PathBuf>,
    session: Option<String>,
    hashes: [[u8; 32]; 2],
}

fn regular(path: &Path) -> Result<()> {
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "更新路径包含链接或特殊文件"
    );
    Ok(())
}

pub(super) fn directory() -> Result<PathBuf> {
    let exe = env::current_exe()?;
    ensure!(
        exe.file_name().is_some_and(|s| s.eq_ignore_ascii_case(GUI)),
        "请从原始 Goldesk 程序启动更新"
    );
    let dir = exe.parent().context("找不到当前程序目录")?.canonicalize()?;
    for name in FILES {
        regular(&dir.join(name)).context("请确认当前目录同时包含 goldesk.exe 和 goldbot.exe")?;
    }
    Ok(dir)
}

fn fingerprint(path: &Path) -> Result<[u8; 32]> {
    regular(path)?;
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash.finalize().into())
}

fn check_architecture(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    ensure!(&header[..2] == b"MZ", "无效的 Windows 程序");
    let offset = u32::from_le_bytes(header[60..64].try_into()?);
    file.seek(SeekFrom::Start(offset.into()))?;
    file.read_exact(&mut header)?;
    ensure!(
        &header[..6] == b"PE\0\0\x64\x86" && header[24..26] == [0x0b, 0x02],
        "程序不是 Windows x86_64 版本"
    );
    Ok(())
}

// 先校验整个压缩包和两个程序的目标架构，再在暂存目录内核对同一版本。
fn check_version(stage: &Path, name: &str, tag: &str) -> Result<()> {
    let child = Command::new(stage.join(name))
        .current_dir(stage)
        .arg("--version")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    // SAFETY: child 在等待期间持有此进程句柄，等待不转移所有权。
    ensure!(
        unsafe { WaitForSingleObject(child.as_raw_handle(), 10000) } == WAIT_OBJECT_0,
        "校验程序版本超时"
    );
    let output = child.wait_with_output()?;
    let program = if name == GUI { "Goldesk" } else { "GoldBot" };
    ensure!(
        output.status.success()
            && std::str::from_utf8(&output.stdout)?.trim() == format!("{program} {}", &tag[1..]),
        "更新包中的 {program} 版本与发布版本不符"
    );
    Ok(())
}

pub(super) fn prepare(release: Release, progress: impl Fn(Progress)) -> Result<Pending> {
    let dir = directory()?;
    let stage = tempfile::Builder::new()
        .prefix(PREFIX)
        .rand_bytes(16)
        .tempdir_in(&dir)
        .context("无法在当前目录暂存更新，请检查写入权限")?;
    let path = stage.path();
    let hashes = release.download(path, progress)?;
    // 固定两个文件后再核对解压时的指纹，阻止版本探测期间替换程序。
    let mut pins = Vec::new();
    for (i, name) in FILES.into_iter().enumerate() {
        pins.push(
            File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path.join(name))?,
        );
        ensure!(
            fingerprint(&path.join(name))? == hashes[i],
            "暂存文件与更新包不一致"
        );
        check_architecture(&path.join(name))?;
    }
    for name in FILES {
        check_version(path, name, &release.tag)?;
    }
    let exe = path.join(HELPER);
    {
        let mut source = File::open(env::current_exe()?)?;
        let mut target = File::create_new(&exe)?;
        io::copy(&mut source, &mut target)?;
        target.sync_all()?;
    }
    let _pin = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&exe)?;
    ensure!(
        fingerprint(&exe)? == fingerprint(&dir.join(GUI))?,
        "更新助手与当前程序不一致"
    );
    let mut helper = Command::new(&exe)
        .arg("--apply-update")
        .arg(process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("无法启动更新助手")?;
    let output = helper.stdout.take().unwrap();
    let pending = Pending {
        stage,
        helper,
        hashes,
    };
    let (send, recv) = mpsc::channel();
    thread::spawn(move || {
        let mut reply = String::new();
        let _ = io::BufReader::new(output).read_line(&mut reply);
        let _ = send.send(reply);
    });
    let reply = recv
        .recv_timeout(Duration::from_secs(20))
        .context("等待更新助手超时")?;
    ensure!(
        reply.trim() == "ready",
        "无法准备更新，请关闭其他 GoldBot 进程并检查目录权限"
    );
    Ok(pending)
}

impl Pending {
    // 仅当 UI 复核空闲后才发送完整指令。提前关闭窗口时管道断开，助手不动原文件。
    pub fn authorize(mut self, launch: Launch) -> Result<()> {
        let restart = Restart {
            project: launch.project,
            session: launch.session,
            hashes: self.hashes,
        };
        let message = serde_json::to_vec(&restart)?;
        ensure!(message.len() <= MAX_RESTART, "项目路径过长，无法重启");
        let pipe = self.helper.stdin.as_mut().context("更新助手已断开")?;
        pipe.write_all(&message)?;
        self.stage.disable_cleanup(true);
        self.helper.stdin.take();
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(input) = self.helper.stdin.take() {
            drop(input);
            // 未授权的助手收到 EOF 后立即退出，异步清理避免占用渲染线程。
            let path = self.stage.path().to_owned();
            thread::spawn(move || cleanup_helper(&path));
        }
    }
}

fn lock(dir: &Path) -> Result<File> {
    let marker = dir.join(".goldbot-install.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).share_mode(0);
    if marker.try_exists()? {
        regular(&marker)?;
        return Ok(options.open(marker)?);
    }
    // 便携版不能留下安装标记，也不能删除已有的锁文件。
    Ok(options
        .create_new(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(dir.join(".goldesk-update.lock"))?)
}

fn available(path: &Path) -> Result<()> {
    regular(path)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(path)?;
    Ok(())
}

fn stage_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let suffix = name.strip_prefix(PREFIX)?;
    (suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(name)
}

pub fn apply(pid: u32) -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let stage = exe.parent().context("缺少暂存目录")?;
    let dir = stage.parent().context("缺少程序目录")?;
    ensure!(
        exe.file_name().is_some_and(|n| n == HELPER) && stage_name(stage).is_some(),
        "更新助手启动路径不合法"
    );
    // SAFETY: 仅请求等待权限，非空的返回句柄由 OwnedHandle 唯一持有并关闭。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    ensure!(!handle.is_null(), "无法等待主进程");
    let parent = unsafe { OwnedHandle::from_raw_handle(handle) };
    let _lock = lock(dir)?;
    available(&dir.join("goldbot.exe"))?;
    ensure!(
        fingerprint(&dir.join(GUI))? == fingerprint(&exe)?,
        "当前程序在下载期间发生变化"
    );
    println!("ready");
    io::stdout().flush()?;
    let restart: Restart = serde_json::from_reader(io::stdin().take(MAX_RESTART as u64))?;
    // SAFETY: handle 由 parent 持有，打开时父进程仍在等待 ready，防止 PID 复用。
    ensure!(
        unsafe { WaitForSingleObject(parent.as_raw_handle(), 60000) } == WAIT_OBJECT_0,
        "等待 Goldesk 退出超时"
    );
    let launch = |success: bool| -> Result<()> {
        let mut command = Command::new(dir.join(GUI));
        if let Some(project) = &restart.project {
            command.arg("--project").arg(project);
        }
        if let Some(id) = &restart.session {
            command.arg("--session").arg(id);
        }
        let mut child = command
            .arg("--update-result")
            .arg(format!(
                "{}:{}",
                if success { "ok" } else { "failed" },
                stage_name(stage).unwrap()
            ))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // 新进程若因缺失运行库等立即退出，也要恢复原版。已运行的 GUI 不强制终止。
        // SAFETY: child 持有进程句柄直至等待结束。
        if success
            && unsafe { WaitForSingleObject(child.as_raw_handle(), 2000) } == WAIT_OBJECT_0
            && !child.wait()?.success()
        {
            bail!("新版启动失败");
        }
        Ok(())
    };
    let result = replace_pair(dir, stage, &restart.hashes, || launch(true));
    if result.is_err() {
        launch(false)?;
    }
    for name in FILES {
        let _ = fs::remove_file(stage.join(name));
    }
    Ok(())
}

fn replace_pair(
    dir: &Path,
    stage: &Path,
    hashes: &[[u8; 32]; 2],
    launch: impl FnOnce() -> Result<()>,
) -> Result<()> {
    for (index, name) in FILES.iter().enumerate() {
        available(&dir.join(name))?;
        ensure!(
            fingerprint(&stage.join(name))? == hashes[index],
            "暂存程序已改变"
        );
    }
    let mut backups = vec![];
    let result = (|| -> Result<()> {
        for name in FILES {
            let dest = dir.join(name);
            let backup = stage.join(format!("{name}.bak"));
            fs::rename(&dest, &backup)?;
            backups.push((dest, backup));
        }
        for name in FILES {
            fs::rename(stage.join(name), dir.join(name))?;
        }
        for (index, name) in FILES.iter().enumerate() {
            ensure!(
                fingerprint(&dir.join(name))? == hashes[index],
                "安装文件已改变"
            );
        }
        launch()
    })();
    let failed = result.is_err();
    let mut restore_failed = false;
    for (dest, backup) in backups.into_iter().rev() {
        if failed {
            // Windows 的同卷 rename 可替换已放入的新文件，失败时保留原始备份。
            restore_failed |= fs::rename(backup, dest).is_err();
        } else {
            let _ = fs::remove_file(backup);
        }
    }
    if restore_failed {
        bail!("未能完全回滚更新，请检查暂存目录内的备份");
    }
    result
}

fn cleanup_helper(stage: &Path) {
    for _ in 0..50 {
        if fs::remove_file(stage.join(HELPER)).is_ok() {
            // 只删除空目录，始终保留未能还原的备份。
            let _ = fs::remove_dir(stage);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

pub fn restart_result(value: &str) -> Option<bool> {
    let (status, folder) = value.split_once(':')?;
    let name = Path::new(folder);
    if stage_name(name)? != folder || !matches!(status, "ok" | "failed") {
        return None;
    }
    let stage = directory().ok()?.join(name);
    if stage.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        thread::spawn(move || cleanup_helper(&stage));
    }
    Some(status == "ok")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_and_portable_preserve_other_files_on_success_and_rollback() {
        for installed in [true, false] {
            for fail_launch in [true, false] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("当前副本");
                let other = tmp.path().join("另一副本");
                fs::create_dir(&dir).unwrap();
                fs::create_dir(&other).unwrap();
                let stage = tempfile::tempdir_in(&dir).unwrap();
                let mut keep = vec![("用户文件.txt", "数据"), ("Goldesk.lnk", "快捷方式")];
                if installed {
                    keep.extend([
                        ("Uninstall-GoldBot.exe", "模拟卸载程序"),
                        (".goldbot-install.lock", "原有安装锁"),
                    ]);
                }
                for (name, content) in &keep {
                    fs::write(dir.join(name), content).unwrap();
                }
                let guard = lock(&dir).unwrap();
                assert!(lock(&dir).is_err());
                let hashes = FILES.map(|name| {
                    fs::write(dir.join(name), format!("old {name}")).unwrap();
                    fs::write(other.join(name), "other").unwrap();
                    fs::write(stage.path().join(name), format!("new {name}")).unwrap();
                    fingerprint(&stage.path().join(name)).unwrap()
                });
                let result = replace_pair(&dir, stage.path(), &hashes, || {
                    for name in FILES {
                        assert_eq!(fs::read_to_string(dir.join(name))?, format!("new {name}"));
                    }
                    ensure!(!fail_launch, "模拟启动失败");
                    Ok(())
                });
                assert_eq!(result.is_err(), fail_launch);
                drop(guard);
                for name in FILES {
                    let prefix = if fail_launch { "old" } else { "new" };
                    assert_eq!(
                        fs::read_to_string(dir.join(name)).unwrap(),
                        format!("{prefix} {name}")
                    );
                    assert_eq!(fs::read_to_string(other.join(name)).unwrap(), "other");
                }
                for (name, content) in keep {
                    assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), content);
                }
                assert_eq!(dir.join(".goldbot-install.lock").exists(), installed);
                assert!(!dir.join(".goldesk-update.lock").exists());
            }
        }
    }

    #[test]
    fn locked_or_modified_files_prevent_pair_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir_in(dir.path()).unwrap();
        let hashes = FILES.map(|name| {
            fs::write(dir.path().join(name), "old").unwrap();
            fs::write(stage.path().join(name), "new").unwrap();
            fingerprint(&stage.path().join(name)).unwrap()
        });
        let attempt = || replace_pair(dir.path(), stage.path(), &hashes, || panic!("不可重启"));
        let busy = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.path().join(GUI))
            .unwrap();
        assert!(attempt().is_err());
        drop(busy);
        fs::write(stage.path().join(GUI), "changed").unwrap();
        assert!(attempt().is_err());
        for name in FILES {
            assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), "old");
        }
        assert!(check_architecture(&stage.path().join(GUI)).is_err());
    }
}
