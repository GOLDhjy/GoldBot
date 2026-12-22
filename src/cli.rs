/// ACP 入口独占标准输入输出，不消费单次任务参数。
pub(crate) fn is_acp_subcommand() -> bool {
    std::env::args().nth(1).is_some_and(|arg| arg == "acp")
}

/// 解析 CLI 参数，返回 (prompt, yolo_mode, use_memory)。
/// 支持的标志：
///   -p / --prompt <text>   启动时发送的初始任务消息。
///   -y / --yes             进入 Yolo 模式，自动执行所有 Confirm 级别的命令（非 Block）。
///   -M / --memory          启用记忆注入（默认不注入，带此标志才向 LLM 上下文注入历史记忆）。
pub(crate) fn parse_cli_args() -> (Option<String>, bool, bool) {
    let args: Vec<String> = std::env::args().collect();
    let mut prompt = None;
    let mut yes = false;
    let mut use_memory = false;
    let mut i = 1;
    while i < args.len() {
        if (args[i] == "-p" || args[i] == "--prompt") && i + 1 < args.len() {
            prompt = Some(args[i + 1].clone());
            i += 2;
        } else if args[i] == "-y" || args[i] == "--yes" {
            yes = true;
            i += 1;
        } else if args[i] == "-M" || args[i] == "--memory" {
            use_memory = true;
            i += 1;
        } else {
            i += 1;
        }
    }
    (prompt, yes, use_memory)
}

/// 是否传入了 `update` 子命令（即 `goldbot update`，按平台自更新后退出）。
pub(crate) fn is_update_subcommand() -> bool {
    std::env::args().nth(1).is_some_and(|arg| arg == "update")
}

/// 若 `~/.goldbot/.env` 不存在，则从内置模板创建。
pub(crate) fn ensure_dot_env() {
    let home = crate::tools::mcp::goldbot_home_dir();
    let env_path = home.join(".env");
    if env_path.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(&home);
    let _ = std::fs::write(&env_path, include_str!("../.env.example"));
}
