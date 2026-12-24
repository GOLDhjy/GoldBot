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
    let _ = std::fs::create_dir_all(&home);
    let _ = std::fs::write(&env_path, include_str!("../.env.example"));
}
