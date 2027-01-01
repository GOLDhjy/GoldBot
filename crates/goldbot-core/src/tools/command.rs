use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::skills::{Skill, parse_frontmatter};

// ── 数据类型 ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Command {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub action: CommandAction,
}

impl Command {
    pub fn is_skill(&self) -> bool {
        matches!(self.action, CommandAction::Skill(_))
    }
}

#[derive(Debug, Clone)]
pub enum CommandAction {
    Builtin(BuiltinCommand),
    /// 选择器过滤时只复制引用，提交时才将模板正文展开为用户输入。
    Template(Arc<str>),
    /// 技能与模板共享参数展开规则，但只有技能接受 `$` 前缀。
    Skill(Arc<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCommand {
    Help,
    Clear,
    Compact,
    Undo,
    Memory,
    NoMemory,
    Session,
    NewSession,
    DeleteSession,
    Thinking,
    Skills,
    Mcp,
    Status,
    Model,
}

// ── 内置命令列表（单一数据源）────────────────────────────────────────────────

/// 内置操作由宿主分派，模板和技能不得占用这些名字。
const BUILTIN_COMMANDS: &[(BuiltinCommand, &str, &str)] = &[
    (
        BuiltinCommand::Clear,
        "clear",
        "清空模型上下文，保留会话历史和配置",
    ),
    (BuiltinCommand::NewSession, "new", "保留当前会话并新建会话"),
    (
        BuiltinCommand::DeleteSession,
        "delete-session",
        "确认后从列表移除当前会话",
    ),
    (
        BuiltinCommand::Compact,
        "compact",
        "立即压缩上下文（节省 Token）",
    ),
    (BuiltinCommand::Help, "help", "显示键位绑定和可用命令列表"),
    (BuiltinCommand::Mcp, "mcp", "列出所有已注册的 MCP 工具"),
    (BuiltinCommand::Memory, "memory", "查看当前项目记忆内容"),
    (
        BuiltinCommand::NoMemory,
        "nomemory",
        "关闭当前项目的记忆（所有入口）",
    ),
    (BuiltinCommand::Model, "model", "切换 LLM 后端与模型"),
    (BuiltinCommand::Session, "Session", "浏览并恢复历史会话"),
    (BuiltinCommand::Skills, "skills", "列出所有已发现的 Skill"),
    (
        BuiltinCommand::Status,
        "status",
        "显示 workspace、模型、环境配置摘要",
    ),
    (
        BuiltinCommand::Thinking,
        "thinking",
        "切换原生 Thinking 模式（同 Tab）",
    ),
    (
        BuiltinCommand::Undo,
        "undo",
        "预览并撤销本轮原生文件工具的修改",
    ),
];

// ── 目录发现 ──────────────────────────────────────────────────────────────────

/// GoldBot 用户命令目录：`~/.goldbot/commands/`
pub fn goldbot_command_dir() -> PathBuf {
    crate::paths::data_dir().join("commands")
}

/// 随二进制分发，不能从当前项目下同名的 builtin-commands 目录加载。
const BUNDLED_COMMANDS: &[(&str, &str)] = &[(
    "commit",
    include_str!("../../../../builtin-commands/commit.md"),
)];

/// 精确匹配不含参数的内置斜杠命令（如 `/undo`、`/model`），供插话态安全逃逸。
pub fn match_builtin(input: &str) -> Option<BuiltinCommand> {
    let name = input.trim().strip_prefix('/')?;
    if name.contains(char::is_whitespace) {
        return None;
    }
    BUILTIN_COMMANDS
        .iter()
        .find(|(_, cmd_name, _)| cmd_name.eq_ignore_ascii_case(name))
        .map(|(cmd, _, _)| *cmd)
}

/// 命令优先级为 GoldBot 用户模板、Claude 模板、随程序分发的模板、会话可见技能。
pub fn discover_commands(skills: &[Skill]) -> Vec<Command> {
    let mut commands = Vec::new();
    scan_flat_dir(&goldbot_command_dir(), &mut commands);
    if let Some(home) = crate::paths::home_dir() {
        scan_flat_dir(&home.join(".claude/commands"), &mut commands);
    }
    for &(name, text) in BUNDLED_COMMANDS {
        if let Some(command) = parse_template(name, text) {
            commands.push(command);
        }
    }
    merge_skills(commands, skills)
}

fn merge_skills(mut commands: Vec<Command>, skills: &[Skill]) -> Vec<Command> {
    for skill in skills {
        if skill.content.trim().is_empty() {
            continue;
        }
        let body = format!(
            "请使用技能 `{}` 完成任务。\n\n{}",
            skill.name, skill.content
        );
        commands.push(Command {
            name: skill.name.clone(),
            description: skill.description.clone(),
            argument_hint: None,
            action: CommandAction::Skill(body.into()),
        });
    }
    let mut seen = HashSet::new();
    commands.retain(|cmd| !is_builtin(&cmd.name) && seen.insert(cmd.name.to_ascii_lowercase()));
    // 工作区技能可由项目提供，元数据进入终端与编辑器菜单前去掉控制字符。
    for command in &mut commands {
        command.description.retain(|c| !c.is_control());
        if let Some(hint) = &mut command.argument_hint {
            hint.retain(|c| !c.is_control());
        }
    }
    commands.sort_by_cached_key(|cmd| cmd.name.to_ascii_lowercase());
    commands
}

/// 只匹配开头的完整命令名。参数按原文传递，不执行命令替换，也不递归解析展开后的文本。
pub(crate) fn expand(commands: &[Command], text: &str) -> Option<String> {
    let raw = text.strip_prefix(['/', '$'])?;
    let (name, rest) = raw.split_once(char::is_whitespace).unwrap_or((raw, ""));
    let command = commands
        .iter()
        .find(|cmd| cmd.name.eq_ignore_ascii_case(name))?;
    let body = match &command.action {
        CommandAction::Skill(body) => body,
        CommandAction::Template(body) if text.starts_with('/') => body,
        _ => return None,
    };
    let args = rest.trim();
    let expanded = if body.contains("$ARGUMENTS") {
        // 工作区技能可能重复占位符。只替换首处，展开后的长度不会超过正文与参数之和。
        body.replacen("$ARGUMENTS", args, 1)
    } else if args.is_empty() {
        body.to_string()
    } else {
        format!("{body}\n\n{args}")
    };
    (!expanded.trim().is_empty()).then_some(expanded)
}

pub fn command_count(user_commands: &[Command]) -> usize {
    BUILTIN_COMMANDS.len() + user_commands.len()
}

/// 返回内置命令 + 用户自定义命令的完整列表（内置命令优先）。
pub fn all_commands(user_commands: &[Command]) -> Vec<Command> {
    let mut out = Vec::with_capacity(command_count(user_commands));
    out.extend(
        BUILTIN_COMMANDS
            .iter()
            .map(|&(variant, name, desc)| Command {
                name: name.to_string(),
                description: desc.to_string(),
                argument_hint: None,
                action: CommandAction::Builtin(variant),
            }),
    );
    out.extend_from_slice(user_commands);
    out
}

pub fn is_builtin(name: &str) -> bool {
    BUILTIN_COMMANDS
        .iter()
        .any(|(_, builtin, _)| builtin.eq_ignore_ascii_case(name))
}

/// 按 query 包含匹配过滤命令列表（大小写不敏感）。query 为空返回全部。
pub fn filter_commands<'a>(commands: &'a [Command], query: &str) -> Vec<&'a Command> {
    if query.is_empty() {
        return commands.iter().collect();
    }
    let q = query.to_lowercase();
    let mut matched: Vec<_> = commands
        .iter()
        .filter(|c| c.name.to_lowercase().contains(&q) || c.description.to_lowercase().contains(&q))
        .collect();
    // 完整命令优先于前缀和描述匹配，输入 /Session 时不能默认选中 /delete-session。
    matched.sort_by_cached_key(|c| {
        let name = c.name.to_lowercase();
        (name != q, !name.starts_with(&q))
    });
    matched
}

// ── 私有辅助 ──────────────────────────────────────────────────────────────────

/// 扫描平铺目录：每个 `<name>.md` 文件即一个命令。
fn scan_flat_dir(dir: &Path, commands: &mut Vec<Command>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files = entries
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    files.sort();
    for path in files {
        if path.extension().is_some_and(|ext| ext == "md")
            && let Some(name) = path.file_stem().and_then(|s| s.to_str())
            && path.is_file()
            && let Ok(text) = fs::read_to_string(&path)
            && let Some(cmd) = parse_template(name, &text)
        {
            commands.push(cmd);
        }
    }
}

/// 解析平铺命令文件（`<name>.md`）。
/// - 文件名（不含扩展名）作为命令名
/// - frontmatter 中 `description` 作为描述（可选）
/// - frontmatter body 作为模板内容；无 frontmatter 则整个文件作为模板
fn parse_template(name: &str, raw: &str) -> Option<Command> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let (mut meta, body) =
        parse_frontmatter(raw).unwrap_or_else(|| (Default::default(), raw.into()));
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    Some(Command {
        name: name.to_owned(),
        description: meta.remove("description").unwrap_or_default(),
        argument_hint: meta
            .remove("argument-hint")
            .filter(|s| !s.trim().is_empty()),
        action: CommandAction::Template(body.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_parsing_preserves_literal_arguments_and_handles_partial_frontmatter() {
        let source = "\u{feff}---\r\ndescription: '简介'\r\nargument-hint: \"[任务]\"\r\n---\r\n说明：$ARGUMENTS";
        let command = parse_template("hello", source).unwrap();
        assert_eq!(command.description, "简介");
        assert_eq!(command.argument_hint.as_deref(), Some("[任务]"));
        let commands = [command];
        let args = "'x y' \n  /hello $ARGUMENTS $(echo 1)";
        assert_eq!(
            expand(&commands, &format!("/HELLO  {args}")).unwrap(),
            format!("说明：{args}")
        );
        assert_eq!(expand(&commands, "/hello").unwrap(), "说明：");
        assert!(parse_template("wrong name", "a").is_none());
        assert!(parse_template("empty", "---\ndescription: abc\n---\n").is_none());
        assert!(parse_template("hello", "---\ndescription: '\n---\nbody").is_some());
    }

    #[test]
    fn repeated_placeholders_cannot_multiply_the_argument_length() {
        let body = "$ARGUMENTS".repeat(64);
        let args = "参数".repeat(1024);
        let commands = [parse_template("demo", &body).unwrap()];
        let expanded = expand(&commands, &format!("/demo {args}")).unwrap();
        assert_eq!(
            expanded.strip_prefix(&args),
            body.strip_prefix("$ARGUMENTS")
        );
    }

    #[test]
    fn expansion_requires_an_exact_template_name_at_the_start() {
        let commands = all_commands(&[parse_template("hello", "/help").unwrap()]);
        for input in [
            "/help",
            "/HEL",
            "/hello/world",
            "/hellos",
            " /hello",
            "@/hello",
            "看 /hello",
            "@note.md\n\nAttached file paths:\n- @note.md (/hello)",
        ] {
            assert_eq!(expand(&commands, input), None, "{input}");
        }
        assert_eq!(expand(&commands, "/hello").unwrap(), "/help");
        assert_eq!(expand(&commands, "/hello @a").unwrap(), "/help\n\n@a");
    }

    #[test]
    fn dollar_only_expands_visible_skills_and_keeps_slash_precedence() {
        let skill = |name: &str| Skill {
            name: name.into(),
            description: String::new(),
            content: "检查 $ARGUMENTS".into(),
        };
        let commands = merge_skills(
            vec![parse_template("commit", "提交").unwrap()],
            &[skill("COMMIT"), skill("clear"), skill("audit")],
        );
        assert_eq!(commands.len(), 2);
        assert!(commands[0].is_skill());
        assert!(!commands[1].is_skill());
        assert_eq!(expand(&commands, "/commit").unwrap(), "提交");
        for text in ["$commit", "$clear", "$aud", "$audit/x", "查看 $audit"] {
            assert_eq!(expand(&commands, text), None, "{text}");
        }
        let expanded = expand(&commands, "$AUDIT  @a $ARGUMENTS").unwrap();
        assert!(expanded.ends_with("检查 @a $ARGUMENTS"));
        assert_eq!(expand(&commands, "/audit @a $ARGUMENTS").unwrap(), expanded);
    }

    #[test]
    fn bundled_commands_cover_the_distributed_markdown_files() {
        let mut files = Vec::new();
        scan_flat_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../builtin-commands"),
            &mut files,
        );
        assert_eq!(files.len(), BUNDLED_COMMANDS.len());
        for (file, (name, text)) in files.into_iter().zip(BUNDLED_COMMANDS) {
            assert_eq!(file.name, *name);
            assert!(parse_template(name, text).is_some());
        }
    }
}
