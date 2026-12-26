//! `goldbot update` 子命令：复用 `goldbot-updater` 的发布查询、Semver 校验、锁协议与安装脚本调度。
use anyhow::Result;

const USER_AGENT: &str = concat!("goldbot/", env!("CARGO_PKG_VERSION"));

/// `goldbot update` 子命令入口：检查最新正式版本后按平台执行官方安装脚本自更新。
pub(crate) fn run() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    println!("GoldBot v{current}");

    // reqwest::blocking 自带独立 runtime，在 tokio 异步上下文里创建/销毁会 panic，放到独立线程执行。
    let latest =
        std::thread::spawn(|| goldbot_updater::release::fetch_latest_stable_tag(USER_AGENT))
            .join()
            .ok()
            .flatten();
    if let Some(latest) = latest {
        if !goldbot_updater::release::is_newer_stable_tag(&latest, current) {
            println!("已是最新版本 {latest}，无需更新。");
            return Ok(());
        }
        println!("发现新版本 {latest}，开始更新...");
    } else {
        println!("无法检查最新版本，直接执行更新脚本...");
    }

    goldbot_updater::script::run_installer_script()
}

/// 尽力删除自身旁边遗留的 `.old` 备份（Windows 上运行中的 exe 无法立即删除）。
pub(crate) fn cleanup_stale_backup() {
    goldbot_updater::lock::cleanup_stale_backups();
}
