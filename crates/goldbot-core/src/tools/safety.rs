use std::path::{Component, Path, PathBuf};

use crate::paths::display_path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskLevel {
    Safe,
    Confirm,
    Block,
}

const MAX_NESTING_DEPTH: usize = 8;

#[cfg(test)]
pub fn assess_command(command: &str) -> (RiskLevel, String) {
    assess_command_depth(command, 0, None)
}

pub(crate) fn assess_command_in(workspace: &Path, command: &str) -> (RiskLevel, String) {
    assess_command_depth(command, 0, Some(workspace))
}

fn assess_command_depth(
    command: &str,
    depth: usize,
    workspace: Option<&Path>,
) -> (RiskLevel, String) {
    let lower = command.to_lowercase();

    // Always block obvious shell bomb patterns.
    if lower.contains(":(){") {
        return (RiskLevel::Block, "已拦截：系统关键命令".into());
    }

    let stripped = strip_heredoc_bodies(command);
    let has_output_redirection = contains_unquoted_output_redirection(&stripped);
    let mut should_confirm = has_output_redirection;
    let mut confirm_reason = if has_output_redirection {
        Some("需要确认：命令包含覆盖重定向（>），会写入文件".to_string())
    } else {
        None
    };

    if depth < MAX_NESTING_DEPTH {
        for inner in extract_command_substitutions(&stripped) {
            let (risk, reason) = assess_command_depth(&inner, depth + 1, workspace);
            match risk {
                RiskLevel::Block => return (RiskLevel::Block, reason),
                RiskLevel::Confirm => {
                    should_confirm = true;
                    if confirm_reason.is_none() {
                        confirm_reason = Some(reason);
                    }
                }
                RiskLevel::Safe => {}
            }
        }
    }

    for segment in split_unquoted_segments(&stripped) {
        if let Some(unwrapped) = unwrap_grouped_segment(&segment)
            && depth < MAX_NESTING_DEPTH
        {
            let (risk, reason) = assess_command_depth(unwrapped, depth + 1, workspace);
            match risk {
                RiskLevel::Block => return (RiskLevel::Block, reason),
                RiskLevel::Confirm => {
                    should_confirm = true;
                    if confirm_reason.is_none() {
                        confirm_reason = Some(reason);
                    }
                }
                RiskLevel::Safe => {}
            }
            continue;
        }

        let tokens = tokenize_shell(&segment);
        let Some((cmd_index, cmd)) = primary_command(&tokens) else {
            continue;
        };

        if is_blocked_command(&cmd) {
            return (RiskLevel::Block, "已拦截：系统关键命令".into());
        }

        if cmd == "git"
            && let Some(cwd) = workspace
            && removes_current_worktree(cwd, &tokens, cmd_index)
        {
            return (
                RiskLevel::Block,
                "不能删除当前会话所在的工作树。请先切换到主项目，再从主项目的会话中删除该工作树。"
                    .into(),
            );
        }

        if depth < MAX_NESTING_DEPTH {
            let wrapped = extract_wrapped_commands(&cmd, &tokens, cmd_index);
            if !wrapped.is_empty() {
                for nested in wrapped {
                    match nested {
                        WrappedCommand::Inline(sub) => {
                            let (risk, reason) = assess_command_depth(&sub, depth + 1, workspace);
                            match risk {
                                RiskLevel::Block => return (RiskLevel::Block, reason),
                                RiskLevel::Confirm => {
                                    should_confirm = true;
                                    if confirm_reason.is_none() {
                                        confirm_reason = Some(reason);
                                    }
                                }
                                RiskLevel::Safe => {}
                            }
                        }
                        WrappedCommand::Confirm(reason) => {
                            should_confirm = true;
                            if confirm_reason.is_none() {
                                confirm_reason = Some(reason.into());
                            }
                        }
                    }
                }
                continue;
            }
        }

        if is_confirm_command(&cmd, &tokens, cmd_index) || is_script_file_token(&tokens[cmd_index])
        {
            should_confirm = true;
            if confirm_reason.is_none() {
                confirm_reason = Some("需要确认：该命令可能会修改文件或系统状态".to_string());
            }
        }
    }

    if should_confirm {
        (RiskLevel::Confirm, confirm_reason.unwrap_or_default())
    } else {
        (RiskLevel::Safe, "低风险只读命令".into())
    }
}

fn is_blocked_command(cmd: &str) -> bool {
    cmd == "mkfs"
        || cmd.starts_with("mkfs.")
        || matches!(
            cmd,
            "sudo"
                | "su"
                | "doas"
                | "runas"
                | "format"
                | "diskpart"
                | "clear-disk"
                | "format-volume"
                | "fdisk"
                | "parted"
                | "dd"
                | "shutdown"
                | "reboot"
                | "poweroff"
                | "halt"
        )
}

enum WrappedCommand {
    Inline(String),
    Confirm(&'static str),
}

fn is_ps_param(token_lower: &str, full_name: &str, min_prefix: usize) -> bool {
    let Some(name) = token_lower
        .strip_prefix('-')
        .or_else(|| token_lower.strip_prefix('/'))
    else {
        return false;
    };
    name.len() >= min_prefix && full_name.starts_with(name)
}

fn is_script_file_token(raw_token: &str) -> bool {
    let lower = raw_token
        .trim_start_matches('&')
        .trim()
        .to_ascii_lowercase();
    [
        ".sh", ".bash", ".zsh", ".ps1", ".bat", ".cmd", ".vbs", ".js",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn extract_wrapped_commands(cmd: &str, tokens: &[String], cmd_index: usize) -> Vec<WrappedCommand> {
    let rest = &tokens[cmd_index + 1..];
    let mut out = Vec::new();
    match cmd {
        "sh" | "bash" | "zsh" | "dash" | "ash" | "ksh" => {
            let mut i = 0;
            let mut has_script_file = false;
            while i < rest.len() {
                let tok = &rest[i];
                if tok == "--" {
                    if i + 1 < rest.len() {
                        has_script_file = true;
                    }
                    break;
                }
                if tok == "-c"
                    || (tok.starts_with('-')
                        && !tok.starts_with("--")
                        && tok[1..].chars().all(|c| c.is_ascii_alphabetic())
                        && tok.contains('c'))
                {
                    if let Some(script) = rest.get(i + 1) {
                        out.push(WrappedCommand::Inline(script.clone()));
                    }
                    return out;
                }
                if tok == "-o" || tok == "+o" {
                    i += 2;
                    continue;
                }
                if tok.starts_with('-') || tok.starts_with('+') {
                    i += 1;
                    continue;
                }
                has_script_file = true;
                break;
            }
            if has_script_file {
                out.push(WrappedCommand::Confirm(
                    "需要确认：执行外部 Shell 脚本文件，无法静态审计",
                ));
            }
        }
        "pwsh" | "powershell" => {
            let mut i = 0;
            let mut has_script_file = false;
            while i < rest.len() {
                let lower = rest[i].to_ascii_lowercase();
                if is_ps_param(&lower, "command", 1) {
                    if let Some(tail) = rest.get(i + 1..) {
                        let body = tail.join(" ");
                        if !body.trim().is_empty() {
                            out.push(WrappedCommand::Inline(body));
                        }
                    }
                    break;
                }
                if lower == "-ec"
                    || lower == "/ec"
                    || is_ps_param(&lower, "encodedcommand", 1)
                    || is_ps_param(&lower, "encodedarguments", 8)
                {
                    out.push(WrappedCommand::Confirm(
                        "需要确认：编码后的 PowerShell 命令无法静态审计",
                    ));
                    i += 2;
                    continue;
                }
                if is_ps_param(&lower, "file", 1) {
                    out.push(WrappedCommand::Confirm(
                        "需要确认：执行 PowerShell 脚本文件，无法静态审计",
                    ));
                    i += 2;
                    continue;
                }
                if lower.starts_with('-') || lower.starts_with('/') {
                    if matches!(
                        lower.as_str(),
                        "-ep" | "/ep" | "-wd" | "/wd" | "-if" | "/if" | "-of" | "/of"
                    ) || is_ps_param(&lower, "executionpolicy", 2)
                        || is_ps_param(&lower, "workingdirectory", 2)
                        || is_ps_param(&lower, "windowstyle", 1)
                        || is_ps_param(&lower, "inputformat", 2)
                        || is_ps_param(&lower, "outputformat", 2)
                        || is_ps_param(&lower, "configurationname", 4)
                        || is_ps_param(&lower, "custompipename", 4)
                    {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                has_script_file = true;
                i += 1;
            }
            if has_script_file && out.is_empty() {
                out.push(WrappedCommand::Confirm(
                    "需要确认：执行 PowerShell 脚本文件，无法静态审计",
                ));
            }
        }
        "python" | "python3" | "py" | "node" | "deno" | "bun" | "ruby" | "php" | "lua" => {
            let safe_only = !rest.is_empty()
                && rest
                    .iter()
                    .all(|t| matches!(t.as_str(), "-v" | "-V" | "--version" | "-h" | "--help"));
            if !rest.is_empty() && !safe_only {
                out.push(WrappedCommand::Confirm(
                    "需要确认：脚本解释器会执行未审计的代码",
                ));
            }
        }
        "cmd" => {
            let mut i = 0;
            while i < rest.len() {
                let lower = rest[i].to_ascii_lowercase();
                if matches!(lower.as_str(), "/c" | "/k") {
                    if let Some(tail) = rest.get(i + 1..) {
                        let body = tail.join(" ");
                        if !body.trim().is_empty() {
                            out.push(WrappedCommand::Inline(body));
                        }
                    }
                    break;
                }
                i += 1;
            }
        }
        "eval" => {
            let body = rest.join(" ");
            if !body.trim().is_empty() {
                out.push(WrappedCommand::Inline(body));
            }
        }
        "xargs" => {
            let mut i = 0;
            while i < rest.len() {
                let tok = &rest[i];
                if matches!(
                    tok.as_str(),
                    "-I" | "-L" | "-n" | "-P" | "-s" | "-d" | "-E" | "-a" | "-J"
                ) {
                    i += 2;
                    continue;
                }
                if tok.starts_with('-') {
                    i += 1;
                    continue;
                }
                let body = rest[i..].join(" ");
                out.push(WrappedCommand::Inline(body));
                break;
            }
        }
        "find" => {
            let mut i = 0;
            while i < rest.len() {
                let tok = &rest[i];
                if tok == "-delete" {
                    out.push(WrappedCommand::Confirm(
                        "需要确认：find -delete 会删除匹配的文件",
                    ));
                    i += 1;
                    continue;
                }
                if matches!(tok.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
                    let start = i + 1;
                    let mut end = start;
                    while end < rest.len() && !matches!(rest[end].as_str(), ";" | "+") {
                        end += 1;
                    }
                    if end > start {
                        out.push(WrappedCommand::Inline(rest[start..end].join(" ")));
                    }
                    i = (end + 1).min(rest.len());
                    continue;
                }
                i += 1;
            }
        }
        _ => {}
    }
    out
}

fn is_confirm_command(cmd: &str, tokens: &[String], cmd_index: usize) -> bool {
    if cmd == "sed" {
        // `sed -n ...` is read-only; only in-place edits need confirmation.
        return sed_in_place_edit(tokens, cmd_index);
    }

    if matches!(
        cmd,
        "rm" | "del"
            | "erase"
            | "rmdir"
            | "rd"
            | "mv"
            | "move"
            | "ren"
            | "cp"
            | "copy"
            | "xcopy"
            | "robocopy"
            | "chmod"
            | "chown"
            | "icacls"
            | "takeown"
            | "attrib"
            | "reg"
            | "net"
            | "schtasks"
            | "wmic"
            | "cscript"
            | "wscript"
            | "mshta"
            | "perl"
            | "tee"
            | "curl"
            | "wget"
            | "truncate"
            | "shred"
            | "ssh"
            | "scp"
            | "rsync"
            | "kill"
            | "pkill"
            | "killall"
            | "taskkill"
            // Windows PowerShell write/modify/remote execution commands
            | "set-content"
            | "sc"
            | "out-file"
            | "add-content"
            | "ac"
            | "new-item"
            | "ni"
            | "remove-item"
            | "ri"
            | "copy-item"
            | "cpi"
            | "move-item"
            | "mi"
            | "rename-item"
            | "rni"
            | "clear-content"
            | "clc"
            | "clear-item"
            | "invoke-webrequest"
            | "iwr"
            | "invoke-restmethod"
            | "irm"
            | "invoke-expression"
            | "iex"
            | "start-process"
            | "stop-process"
    ) {
        return true;
    }

    if cmd == "git"
        && let Some((sub_index, sub)) = git_subcommand(tokens, cmd_index)
    {
        if matches!(
            sub.as_str(),
            "add"
                | "rm"
                | "mv"
                | "commit"
                | "push"
                | "rebase"
                | "reset"
                | "checkout"
                | "switch"
                | "clean"
                | "restore"
                | "apply"
                | "cherry-pick"
                | "merge"
                | "config"
        ) {
            return true;
        }
        if sub == "branch" {
            return tokens[sub_index + 1..].iter().any(|t| {
                matches!(
                    t.as_str(),
                    "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-f" | "--force"
                )
            });
        }
    }

    false
}

/// 跳过 `git -C <dir>`、`-c <k=v>`、`--git-dir <d>` 等全局选项后再定位真正的子命令。
fn git_subcommand(tokens: &[String], cmd_index: usize) -> Option<(usize, String)> {
    let mut i = cmd_index + 1;
    while i < tokens.len() {
        let tok = &tokens[i];
        if matches!(
            tok.as_str(),
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
        ) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        return Some((i, normalize_command_token(tok)));
    }
    None
}

// 审批时只比较路径分量，不在事件循环查询磁盘。Windows 会话路径通常带有扩展前缀。
fn shell_path(path: &Path) -> PathBuf {
    let path = display_path(path);
    #[cfg(windows)]
    let path = PathBuf::from(path.to_string_lossy().to_lowercase());
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            _ => clean.push(part),
        }
    }
    clean
}

fn removes_current_worktree(cwd: &Path, tokens: &[String], git: usize) -> bool {
    let Some((sub, name)) = git_subcommand(tokens, git) else {
        return false;
    };
    let Some((verb, args)) = tokens[sub + 1..].split_first() else {
        return false;
    };
    if name != "worktree" || !verb.eq_ignore_ascii_case("remove") {
        return false;
    }
    let mut args = args.iter().map(String::as_str);
    let target = loop {
        match args.next() {
            Some("-f" | "-ff" | "--force" | "--no-force") => continue,
            Some("--") => break args.next(),
            arg => break arg,
        }
    };
    let Some(target) = target else { return false };
    let workspace = shell_path(cwd);
    let mut base = workspace.clone();
    // 多个 -C 依次切换目录，-c 则只是设置 Git 配置项。
    for pair in tokens[git + 1..sub].windows(2) {
        if pair[0] == "-C" {
            base.push(&pair[1]);
        }
    }
    let target = Path::new(target);
    let absolute = shell_path(&base.join(target));
    // 会话也可打开工作树内的子目录。Git 还接受唯一工作树名作为简写。
    workspace.starts_with(absolute)
        || (target.file_name() == Some(target.as_os_str())
            && workspace.ends_with(shell_path(target)))
}

fn sed_in_place_edit(tokens: &[String], cmd_index: usize) -> bool {
    tokens.iter().skip(cmd_index + 1).any(|t| {
        t == "-i" || t.starts_with("-i") || t == "--in-place" || t.starts_with("--in-place=")
    })
}

fn primary_command(tokens: &[String]) -> Option<(usize, String)> {
    if tokens.is_empty() {
        return None;
    }

    let mut i = 0;
    loop {
        while i < tokens.len() && is_env_assignment(&tokens[i]) {
            i += 1;
        }
        if i >= tokens.len() {
            return None;
        }
        let cmd = normalize_command_token(&tokens[i]);
        match cmd.as_str() {
            "env" => {
                i += 1;
                while i < tokens.len()
                    && (tokens[i].starts_with('-') || is_env_assignment(&tokens[i]))
                {
                    i += 1;
                }
            }
            "command" | "builtin" | "nohup" | "time" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    i += 1;
                }
            }
            "nice" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if tokens[i] == "-n" {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            "timeout" => {
                i += 1;
                while i < tokens.len() && tokens[i].starts_with('-') {
                    if matches!(tokens[i].as_str(), "-k" | "-s") {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                // 跳过 timeout 的时长参数。
                if i < tokens.len() {
                    i += 1;
                }
            }
            _ => return Some((i, cmd)),
        }
    }
}

fn normalize_command_token(token: &str) -> String {
    let trimmed = token.trim_start_matches('&').trim();
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    for suffix in [".exe", ".com", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return stem.to_owned();
        }
    }
    lower
}

fn is_env_assignment(token: &str) -> bool {
    if token.starts_with('-') {
        return false;
    }
    let Some(eq) = token.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    token[..eq]
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unwrap_grouped_segment(segment: &str) -> Option<&str> {
    let trimmed = segment.trim();
    if trimmed.len() < 2 {
        return None;
    }
    if trimmed.starts_with('(') && trimmed.ends_with(')') {
        return Some(trimmed[1..trimmed.len() - 1].trim());
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed[1..trimmed.len() - 1].trim());
    }
    None
}

/// 提取未在单引号内的 `$(...)`、`<(...)`、`>(...)` 与反引号命令替换正文。
fn extract_command_substitutions(command: &str) -> Vec<String> {
    let b = command.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while i < b.len() {
        let c = b[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single {
            if matches!(c, b'$' | b'<' | b'>') && i + 1 < b.len() && b[i + 1] == b'(' {
                let start = i + 2;
                let mut depth = 1usize;
                let mut j = start;
                let mut sub_single = false;
                let mut sub_double = false;
                let mut sub_esc = false;
                while j < b.len() && depth > 0 {
                    let ch = b[j];
                    if sub_esc {
                        sub_esc = false;
                    } else if ch == b'\\' && !sub_single {
                        sub_esc = true;
                    } else if ch == b'\'' && !sub_double {
                        sub_single = !sub_single;
                    } else if ch == b'"' && !sub_single {
                        sub_double = !sub_double;
                    } else if !sub_single && !sub_double {
                        if ch == b'(' {
                            depth += 1;
                        } else if ch == b')' {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                    j += 1;
                }
                let inner = command[start..j].trim();
                if !inner.is_empty() {
                    out.push(inner.to_owned());
                }
                i = (j + 1).min(b.len());
                continue;
            }
            if c == b'`' {
                let start = i + 1;
                let mut j = start;
                let mut sub_esc = false;
                while j < b.len() {
                    let ch = b[j];
                    if sub_esc {
                        sub_esc = false;
                    } else if ch == b'\\' {
                        sub_esc = true;
                    } else if ch == b'`' {
                        break;
                    }
                    j += 1;
                }
                let inner = command[start..j].trim();
                if !inner.is_empty() {
                    out.push(inner.to_owned());
                }
                i = (j + 1).min(b.len());
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Strip the body lines of heredoc blocks so their content is not mistaken
/// for shell commands. The delimiter line and the `<<`-bearing line are kept;
/// only the interior content lines are removed.
fn strip_heredoc_bodies(command: &str) -> String {
    let mut out = String::new();
    let mut delimiter: Option<String> = None;

    for line in command.split('\n') {
        if let Some(ref delim) = delimiter {
            if line.trim() == delim.as_str() {
                delimiter = None;
                out.push_str(line);
                out.push('\n');
            }
            continue;
        }

        if let Some(delim) = extract_heredoc_delimiter(line) {
            delimiter = Some(delim);
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 仅在引号外匹配真正的 heredoc（`<<` / `<<-`），忽略引号内文本和 `<<<` here-string。
fn extract_heredoc_delimiter(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0usize;
    let mut pos = None;

    while i + 1 < b.len() {
        let c = b[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && c == b'<' && b[i + 1] == b'<' {
            // `<<<` 为 here-string，不会吞掉后续行。
            if i + 2 < b.len() && b[i + 2] == b'<' {
                i += 3;
                continue;
            }
            pos = Some(i);
            break;
        }
        i += 1;
    }

    let pos = pos?;
    let after = line[pos + 2..].trim_start_matches('-').trim_start();
    let delim = if after.starts_with('\'') {
        after[1..].split('\'').next().unwrap_or("").to_string()
    } else if after.starts_with('"') {
        after[1..].split('"').next().unwrap_or("").to_string()
    } else {
        after.split_whitespace().next().unwrap_or("").to_string()
    };
    if delim.is_empty() { None } else { Some(delim) }
}

fn split_unquoted_segments(command: &str) -> Vec<String> {
    let b = command.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;

    while i < b.len() {
        let c = b[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }

        if !in_single && !in_double {
            if c == b'(' {
                paren_depth += 1;
                i += 1;
                continue;
            }
            if c == b')' && paren_depth > 0 {
                paren_depth -= 1;
                i += 1;
                continue;
            }
            if paren_depth == 0 {
                let split_len = if c == b';' || c == b'\n' {
                    1
                } else if i + 1 < b.len()
                    && ((c == b'&' && b[i + 1] == b'&') || (c == b'|' && b[i + 1] == b'|'))
                {
                    2
                } else if c == b'|' || c == b'&' {
                    1
                } else {
                    0
                };

                if split_len > 0 {
                    let seg = command[start..i].trim();
                    if !seg.is_empty() {
                        out.push(seg.to_string());
                    }
                    i += split_len;
                    start = i;
                    continue;
                }
            }
        }

        i += 1;
    }

    let seg = command[start..].trim();
    if !seg.is_empty() {
        out.push(seg.to_string());
    }
    out
}

fn tokenize_shell(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            // 仅在转义空白、引号或元字符时消耗反斜杠，保留 Windows 路径分隔符（如 C:\Windows\...）。
            '\\' if !in_single => {
                if let Some(&next) = chars.peek()
                    && (next.is_whitespace()
                        || matches!(next, '\\' | '\'' | '"' | ';' | '|' | '&' | '>' | '<' | '$'))
                {
                    cur.push(chars.next().unwrap());
                } else {
                    cur.push('\\');
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn contains_unquoted_output_redirection(command: &str) -> bool {
    let b = command.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while i < b.len() {
        let c = b[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }

        if !in_single && !in_double && c == b'>' {
            let mut j = i + 1;
            // `>(...)` 为进程替换，已在命令替换路径审计。
            if j < b.len() && b[j] == b'(' {
                i = j + 1;
                continue;
            }
            // >> (append) is safe — it can't destroy existing content.
            // >| (noclobber override) is treated same as >.
            if j < b.len() && b[j] == b'>' {
                i = j + 1;
                continue;
            }
            if j < b.len() && b[j] == b'|' {
                j += 1;
            }

            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= b.len() {
                return true;
            }

            // FD duplication like 2>&1 is not a filesystem mutation.
            if b[j] == b'&' {
                i = j + 1;
                continue;
            }

            let start = j;
            while j < b.len() {
                let ch = b[j];
                if ch.is_ascii_whitespace() || matches!(ch, b';' | b'|' | b'&') {
                    break;
                }
                j += 1;
            }

            let target = command[start..j].trim_matches(|ch| matches!(ch, '"' | '\''));
            if is_safe_redirection_target(target) {
                i = j;
                continue;
            }

            return true;
        }

        i += 1;
    }

    false
}

fn is_safe_redirection_target(target: &str) -> bool {
    if target == "/dev/null" {
        return true;
    }
    cfg!(target_os = "windows") && target.eq_ignore_ascii_case("nul")
}

#[cfg(test)]
mod tests {
    use super::{Path, RiskLevel, assess_command, assess_command_in};

    #[test]
    fn git_worktree_remove_guards_the_session_even_from_another_directory() {
        let main = Path::new(env!("CARGO_MANIFEST_DIR"));
        let tree = main.join(".goldbot/worktrees/测试 分支");
        for command in [
            "git worktree remove .".to_owned(),
            "git worktree remove -ff '../测试 分支'".to_owned(),
            "git worktree remove '测试 分支'".to_owned(),
            "git -C .. -C ../.. worktree remove -f -- '.goldbot/worktrees/测试 分支'".to_owned(),
            format!(
                "git -C '{}' worktree remove --force '{}'",
                main.display(),
                tree.display()
            ),
            "git status && git -c color.ui=false worktree remove --force ./".to_owned(),
        ] {
            let (risk, reason) = assess_command_in(&tree, &command);
            assert_eq!(risk, RiskLevel::Block, "{command}");
            assert!(reason.contains("主项目"));
        }
        assert_eq!(
            assess_command_in(&tree.join("src"), "git worktree remove -f ..").0,
            RiskLevel::Block
        );
        for command in [
            "git worktree remove -f '../测试 分支2'",
            "git -C .. worktree remove --force '另一个分支'",
            "git worktree remove ../other",
            "git worktree list",
            "git worktree add ../other",
            "echo 'git worktree remove .'",
            "git worktree remove --help",
        ] {
            assert_eq!(assess_command_in(&tree, command), assess_command(command));
        }
        let command = format!("git worktree remove --force '{}'", tree.display());
        assert_eq!(assess_command_in(main, &command), assess_command(&command));
    }

    #[cfg(windows)]
    #[test]
    fn windows_worktree_removal_matches_verbatim_paths_case_and_slashes() {
        let cwd = Path::new(r"\\?\E:\GoldBot\.goldbot\worktrees\GoldBot-ABCD");
        for command in [
            r"git.exe -C E:\GoldBot worktree remove -f e:/goldbot/.goldbot/worktrees/goldbot-abcd",
            r"& 'C:\Program Files\Git\bin\git.exe' -C .. worktree remove --force '.\goldbot-abcd'",
        ] {
            assert_eq!(assess_command_in(cwd, command).0, RiskLevel::Block);
        }
    }

    #[test]
    fn rm_requires_confirmation() {
        let (risk, _) = assess_command("rm README_EN.md");
        assert_eq!(risk, RiskLevel::Confirm);
    }

    #[test]
    fn ls_is_safe() {
        let (risk, _) = assess_command("ls -la");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn echo_with_risky_words_in_quotes_is_safe() {
        let cmd =
            "echo \"- File operations (ls, cat, mkdir, etc.)\" && echo \"- System information\"";
        let (risk, _) = assess_command(cmd);
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn git_add_requires_confirmation() {
        let (risk, _) = assess_command("git add src/main.rs");
        assert_eq!(risk, RiskLevel::Confirm);
    }

    #[test]
    fn sed_print_mode_is_safe() {
        let (risk, _) = assess_command("sed -n '738,920p' src/main.rs");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn sed_in_place_requires_confirmation() {
        let (risk, _) = assess_command("sed -i '' 's/foo/bar/g' src/main.rs");
        assert_eq!(risk, RiskLevel::Confirm);
        assert_eq!(
            assess_command("sed --in-place 's/a/b/' file.txt").0,
            RiskLevel::Confirm
        );
    }

    #[test]
    fn cat_read_is_safe() {
        let (risk, _) = assess_command("cat README.md");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn cat_heredoc_alone_is_safe() {
        let (risk, _) = assess_command("cat << 'EOF'");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn cat_heredoc_with_redirect_requires_confirmation() {
        let (risk, reason) = assess_command("cat > README_EN.md << 'EOF'");
        assert_eq!(risk, RiskLevel::Confirm);
        assert!(reason.contains("重定向"), "unexpected reason: {reason}");
    }

    #[test]
    fn find_with_stderr_redirect_to_dev_null_is_safe() {
        let (risk, _) =
            assess_command(r#"find .. -maxdepth 2 -type d -iname "*gold*" 2>/dev/null"#);
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn ls_stderr_redirect_to_dev_null_is_safe() {
        let (risk, _) =
            assess_command(r#"ls -la .github/ 2>/dev/null || echo "No .github directory""#);
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn ls_redirect_to_file_requires_confirmation() {
        let (risk, reason) = assess_command("ls > out.txt");
        assert_eq!(risk, RiskLevel::Confirm);
        assert!(reason.contains("重定向"), "unexpected reason: {reason}");
    }

    #[test]
    fn append_redirect_is_safe() {
        let (risk, _) = assess_command("cat >> README.md << 'EOF'");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn echo_append_is_safe() {
        let (risk, _) = assess_command("echo 'hello' >> notes.txt");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn mkdir_p_is_safe() {
        let (risk, _) = assess_command("mkdir -p .github/workflows Formula");
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn heredoc_with_sudo_in_content_is_confirm_not_block() {
        let cmd = "cat > README.md << 'EOF'\n## Install\nsudo make install\nEOF";
        let (risk, _) = assess_command(cmd);
        assert_eq!(risk, RiskLevel::Confirm);
    }

    #[test]
    fn heredoc_without_redirect_is_safe() {
        let cmd = "cat << 'EOF'\nsudo make install\nEOF";
        let (risk, _) = assess_command(cmd);
        assert_eq!(risk, RiskLevel::Safe);
    }

    #[test]
    fn command_substitution_and_subshells_cannot_bypass_block_or_confirm() {
        assert_eq!(assess_command("echo $(sudo id)").0, RiskLevel::Block);
        assert_eq!(assess_command("echo `format c:`").0, RiskLevel::Block);
        assert_eq!(assess_command("(sudo rm -rf /)").0, RiskLevel::Block);
        assert_eq!(
            assess_command("echo \"$(rm foo.txt)\"").0,
            RiskLevel::Confirm
        );
        // 单引号内属于字面文本，不执行命令替换。
        assert_eq!(assess_command("echo '$(sudo id)'").0, RiskLevel::Safe);
    }

    #[test]
    fn shell_wrappers_and_exec_runners_are_unwrapped() {
        assert_eq!(assess_command("sh -c 'sudo id'").0, RiskLevel::Block);
        assert_eq!(
            assess_command("bash -lc 'rm -rf temp'").0,
            RiskLevel::Confirm
        );
        assert_eq!(
            assess_command("pwsh -c 'Remove-Item -Force foo'").0,
            RiskLevel::Confirm
        );
        assert_eq!(
            assess_command("cmd /c del /f foo.txt").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("eval 'sudo reboot'").0, RiskLevel::Block);
        assert_eq!(assess_command("command sudo id").0, RiskLevel::Block);
        assert_eq!(assess_command("timeout 5 sudo id").0, RiskLevel::Block);
        assert_eq!(assess_command("xargs -n 1 rm -f").0, RiskLevel::Confirm);
        assert_eq!(
            assess_command("find . -name '*.tmp' -delete").0,
            RiskLevel::Confirm
        );
        assert_eq!(
            assess_command("find . -exec sudo rm {} +").0,
            RiskLevel::Block
        );
    }

    #[test]
    fn windows_paths_and_executable_suffixes_are_normalized() {
        assert_eq!(
            assess_command(r"C:\Windows\System32\diskpart.exe").0,
            RiskLevel::Block
        );
        assert_eq!(assess_command("format.com C:").0, RiskLevel::Block);
        assert_eq!(assess_command("sudo.exe id").0, RiskLevel::Block);
        assert_eq!(
            assess_command("curl.exe https://example.com").0,
            RiskLevel::Confirm
        );
        assert_eq!(
            assess_command("iwr https://example.com").0,
            RiskLevel::Confirm
        );
    }

    #[test]
    fn git_global_flags_cannot_bypass_subcommand_checks() {
        assert_eq!(
            assess_command("git -C repo push --force").0,
            RiskLevel::Confirm
        );
        assert_eq!(
            assess_command("git -c core.autocrlf=false reset --hard").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("git -C repo status").0, RiskLevel::Safe);
        assert_eq!(
            assess_command("git branch -D feature").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("git branch --list").0, RiskLevel::Safe);
    }

    #[test]
    fn quoted_heredoc_and_here_strings_cannot_hide_following_commands() {
        assert_eq!(assess_command("echo '<<EOF'\nsudo id").0, RiskLevel::Block);
        assert_eq!(
            assess_command("cat <<< \"hello\"\nsudo id").0,
            RiskLevel::Block
        );
    }

    #[test]
    fn script_interpreters_ps_abbreviations_and_windows_mutators_require_confirmation() {
        // 脚本文件与解释器不能当作低风险只读命令放行。
        assert_eq!(assess_command("bash x.sh").0, RiskLevel::Confirm);
        assert_eq!(assess_command("sh ./deploy.sh").0, RiskLevel::Confirm);
        assert_eq!(assess_command("pwsh -File x.ps1").0, RiskLevel::Confirm);
        assert_eq!(assess_command("pwsh -fi x.ps1").0, RiskLevel::Confirm);
        assert_eq!(assess_command("pwsh x.ps1").0, RiskLevel::Confirm);
        assert_eq!(assess_command("pwsh -enco dGVzdA==").0, RiskLevel::Confirm);
        assert_eq!(
            assess_command("powershell -encodedc dGVzdA==").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("pwsh -comm 'format C:'").0, RiskLevel::Block);
        assert_eq!(
            assess_command("pwsh -ep Bypass -c 'format C:'").0,
            RiskLevel::Block
        );
        assert_eq!(
            assess_command("pwsh -w Hidden -c 'sudo id'").0,
            RiskLevel::Block
        );
        assert_eq!(
            assess_command(r"find . -exec echo {} \; -exec sudo rm -rf / \;").0,
            RiskLevel::Block
        );
        assert_eq!(
            assess_command("find . -exec echo {} + -exec sudo rm -rf / +").0,
            RiskLevel::Block
        );
        assert_eq!(
            assess_command(r"find . -exec echo {} \; -delete").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("python x.py").0, RiskLevel::Confirm);
        assert_eq!(
            assess_command("python3 -c 'import os'").0,
            RiskLevel::Confirm
        );
        assert_eq!(assess_command("node script.js").0, RiskLevel::Confirm);
        assert_eq!(assess_command("python --version").0, RiskLevel::Safe);
        assert_eq!(assess_command("node -v").0, RiskLevel::Safe);
        assert_eq!(assess_command("./run.sh").0, RiskLevel::Confirm);
        assert_eq!(assess_command(r".\setup.bat").0, RiskLevel::Confirm);

        // Windows 常见写/删/同步命令必须确认。
        for cmd in [
            "move a.txt b.txt",
            "copy a.txt b.txt",
            "rd /s /q build",
            "erase secret.txt",
            "robocopy src dst /mir",
            "xcopy a b /e",
        ] {
            assert_eq!(
                assess_command(cmd).0,
                RiskLevel::Confirm,
                "expected Confirm for `{cmd}`"
            );
        }
    }
}
