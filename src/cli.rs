use std::process::{Command, Stdio};

use anyhow::Context;

pub(crate) fn print_help() {
    println!(
        "GoldBot {}\n\n  goldbot [--session ID] [-M] [-y]  启动终端\n  goldbot -p \"任务\"                   单次任务\n  goldbot gui [--session ID]         在当前项目打开 Goldesk\n  goldbot gui --version             检查桌面端版本\n  goldbot --list-sessions            列出会话\n  goldbot acp                        启动编辑器协议进程\n  goldbot update                     更新终端与桌面端",
        env!("CARGO_PKG_VERSION")
    );
}

/// 只启动同一安装目录内的桌面端，避免误用 PATH 上其他版本。
pub(crate) fn launch_desktop() -> anyhow::Result<()> {
    let exe =
        std::env::current_exe()?.with_file_name(format!("goldesk{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(exe);
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let session = match args.as_slice() {
        [] => None,
        [flag] if flag == "--version" || flag == "-V" => {
            let output = cmd
                .arg("--version")
                .output()
                .context("同一安装目录下没有可用的 Goldesk")?;
            let version = String::from_utf8_lossy(&output.stdout);
            anyhow::ensure!(
                output.status.success()
                    && version.trim() == concat!("Goldesk ", env!("CARGO_PKG_VERSION")),
                "GoldBot 与 Goldesk 版本不一致，请从同一发行包重新安装"
            );
            println!("{}", version.trim());
            return Ok(());
        }
        [flag, id] if flag == "--session" && !id.to_string_lossy().trim().is_empty() => Some(id),
        _ => anyhow::bail!("用法：goldbot gui [--session ID] 或 goldbot gui --version"),
    };
    cmd.arg("--project")
        .arg(crate::terminal_workspace()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(id) = session {
        cmd.arg("--session").arg(id);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .context("无法启动 Goldesk，请安装完整发行包或在同一构建目录编译 goldesk")?;
    Ok(())
}

/// ACP 入口独占标准输入输出，不消费单次任务参数。
pub(crate) fn is_acp_subcommand() -> bool {
    std::env::args().nth(1).is_some_and(|arg| arg == "acp")
}

#[derive(Default)]
pub(crate) struct Options {
    pub prompt: Option<String>,
    pub yes: bool,
    pub use_memory: bool,
    pub session: Option<String>,
    pub list_sessions: bool,
}

pub(crate) fn parse_cli_args() -> anyhow::Result<Options> {
    let mut args = std::env::args().skip(1);
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-p" | "--prompt" => {
                options.prompt = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("请传入任务内容"))?,
                )
            }
            "-y" | "--yes" => options.yes = true,
            "-M" | "--memory" => options.use_memory = true,
            "--session" => {
                options.session = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("请传入会话 ID"))?,
                )
            }
            "--list-sessions" => options.list_sessions = true,
            _ => {}
        }
    }
    Ok(options)
}

/// 是否传入了 `update` 子命令（即 `goldbot update`，按平台自更新后退出）。
pub(crate) fn is_update_subcommand() -> bool {
    std::env::args().nth(1).is_some_and(|arg| arg == "update")
}

/// 若 `~/.goldbot/.env` 不存在，则从内置模板创建。
pub(crate) fn ensure_dot_env() {
    let home = goldbot_core::paths::data_dir();
    let env_path = home.join(".env");
    if env_path.exists() {
        return;
    }
    let _ =
        goldbot_core::agent::credentials::create_template(&home, include_str!("../.env.example"));
}
