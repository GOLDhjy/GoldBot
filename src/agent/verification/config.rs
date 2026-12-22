use std::{fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

const CONFIG_PATH: &str = ".goldbot/verify.toml";
const DEFAULT_REPAIRS: usize = 2;
const MAX_REPAIRS: usize = 5;
const RUST_CHECKS: [&str; 3] = ["cargo fmt --check", "cargo check", "cargo test"];

#[derive(Debug, Clone)]
pub(super) struct Config {
    pub(super) commands: Vec<String>,
    pub(super) max_repairs: usize,
    pub(super) custom_commands: bool,
    pub(super) auto_detect_rust: bool,
}

impl Config {
    /// 本轮可能新建了 Cargo.toml，只补充内置检查，不重新加载本轮修改的自定义命令。
    pub(super) fn detect_rust(&mut self, root: &Path) {
        if self.auto_detect_rust && self.commands.is_empty() && root.join("Cargo.toml").is_file() {
            self.commands = RUST_CHECKS.map(String::from).into();
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    enabled: Option<bool>,
    commands: Option<Vec<String>>,
    max_repairs: Option<usize>,
}

/// 项目配置文件优先于 AGENTS.md，两处配置不合并，避免意外执行另一处的命令。
pub(super) fn load(root: &Path) -> Result<Config> {
    load_with(root, |name| read_optional(&root.join(name)))
}

pub(super) fn load_for_client(root: &Path) -> Result<Config> {
    load_with(root, |name| {
        let path =
            crate::tools::workspace_path(root, name).context("验证配置超出工作区或无法访问")?;
        read_optional(&path)
    })
}

fn load_with(root: &Path, read: impl Fn(&str) -> Result<Option<String>>) -> Result<Config> {
    let settings = if let Some(text) = read(CONFIG_PATH)? {
        parse(&text, CONFIG_PATH)?
    } else if let Some(text) = read("AGENTS.md")? {
        match verify_block(&text)? {
            Some(block) => parse(&block, "AGENTS.md 的 goldbot-verify 配置块")?,
            None => Settings::default(),
        }
    } else {
        Settings::default()
    };

    let custom_commands = settings.commands.is_some();
    let enabled = settings.enabled.unwrap_or(true);
    let mut config = Config {
        commands: settings.commands.filter(|_| enabled).unwrap_or_default(),
        max_repairs: settings.max_repairs.unwrap_or(DEFAULT_REPAIRS),
        custom_commands,
        auto_detect_rust: enabled && !custom_commands,
    };
    config.detect_rust(root);
    Ok(config)
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("无法读取验证配置 {}", path.display())),
    }
}

fn parse(text: &str, source: &str) -> Result<Settings> {
    // TOML 的原始报错可能含完整命令和令牌，仅显示位置与字段类型。
    let settings: Settings = toml::from_str(text).map_err(|e| {
        let line = e.span().map_or(1, |span| {
            1 + text.bytes().take(span.start).filter(|&b| b == b'\n').count()
        });
        anyhow!("{source} 第 {line} 行配置无效，仅支持 enabled（布尔值）、commands（字符串数组）、max_repairs（非负整数）")
    })?;
    ensure!(
        settings.max_repairs.unwrap_or(DEFAULT_REPAIRS) <= MAX_REPAIRS,
        "{source} 的 max_repairs 必须在 0 到 {MAX_REPAIRS} 之间"
    );
    if let Some(commands) = &settings.commands {
        ensure!(
            !commands.is_empty(),
            "{source} 的 commands 不能为空，请用 enabled = false 关闭验证"
        );
        for (index, cmd) in commands.iter().enumerate() {
            ensure!(
                !cmd.trim().is_empty() && !cmd.contains(['\r', '\n', '\0']),
                "{source} 的第 {} 条验证命令必须是非空单行文本",
                index + 1
            );
        }
    }
    Ok(settings)
}

/// 只读取明确标记的围栏，略过普通示例以及嵌套在示例中的配置文本。
fn verify_block(text: &str) -> Result<Option<String>> {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let mut block = None;
    while let Some(line) = lines.next() {
        // 四个及以上前导空格属于缩进代码块，不将其中的配置示例当成指令。
        if line.starts_with("    ") {
            continue;
        }
        let line = line.trim_start_matches(' ');
        let Some(marker @ ('`' | '~')) = line.chars().next() else {
            continue;
        };
        let info = line.trim_start_matches(marker);
        let width = line.len() - info.len();
        if width < 3 {
            continue;
        }
        let verify = matches!(info.trim(), "goldbot-verify" | "toml goldbot-verify");
        let mut body = String::new();
        let mut closed = false;
        for content in lines.by_ref() {
            let trimmed = content.trim_start_matches(' ').trim_end();
            if !content.starts_with("    ")
                && trimmed.len() >= width
                && trimmed.trim_start_matches(marker).is_empty()
            {
                closed = true;
                break;
            }
            if verify {
                body.push_str(content);
                body.push('\n');
            }
        }
        if verify {
            ensure!(
                block.is_none(),
                "AGENTS.md 中存在重复的 goldbot-verify 配置块"
            );
            ensure!(closed, "AGENTS.md 的 goldbot-verify 配置块缺少结束围栏");
            block = Some(body);
        }
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_defaults_and_config_precedence() {
        let root = test_dir("precedence");
        fs::create_dir(&root).unwrap();
        let mut config = load(&root).unwrap();
        assert!(config.commands.is_empty());
        assert_eq!(config.max_repairs, 2);
        fs::write(root.join("Cargo.toml"), "").unwrap();
        config.detect_rust(&root);
        assert_eq!(config.commands, RUST_CHECKS);
        assert!(!config.custom_commands);

        let agents = root.join("AGENTS.md");
        fs::write(
            &agents,
            "```goldbot-verify\r\ncommands = ['npm test']\r\n```",
        )
        .unwrap();
        let config = load(&root).unwrap();
        assert_eq!(config.commands, ["npm test"]);
        assert!(config.custom_commands);
        assert!(!config.auto_detect_rust);
        assert_eq!(config.max_repairs, 2);

        fs::create_dir(root.join(".goldbot")).unwrap();
        fs::write(root.join(CONFIG_PATH), "max_repairs = 1").unwrap();
        let config = load(&root).unwrap();
        assert_eq!(config.commands, RUST_CHECKS);
        assert_eq!(config.max_repairs, 1);
        assert!(!config.custom_commands);
        fs::write(root.join(CONFIG_PATH), "enabled = false").unwrap();
        let mut config = load(&root).unwrap();
        assert!(!config.auto_detect_rust);
        config.detect_rust(&root);
        assert!(config.commands.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "goldbot-verify-{name}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn zero_repairs_still_runs_verification() {
        let root = test_dir("zero");
        fs::create_dir_all(root.join(".goldbot")).unwrap();
        fs::write(
            root.join(CONFIG_PATH),
            "commands = ['npm test']\nmax_repairs = 0",
        )
        .unwrap();
        let config = load(&root).unwrap();
        assert_eq!(config.commands, ["npm test"]);
        assert_eq!(config.max_repairs, 0);
        assert!(config.custom_commands);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_explicit_top_level_verification_blocks_are_used() {
        let example =
            "Run cargo test\n````md\n```goldbot-verify\ncommands = ['example']\n```\n````";
        assert!(verify_block(example).unwrap().is_none());
        assert!(
            verify_block("    ```goldbot-verify\n    enabled = false\n    ```")
                .unwrap()
                .is_none()
        );
        let block = "```toml goldbot-verify\nenabled = false\n```";
        assert_eq!(
            verify_block(block).unwrap().as_deref(),
            Some("enabled = false\n")
        );
        assert!(verify_block(&format!("{block}\n{block}")).is_err());
        assert!(verify_block("```goldbot-verify\nenabled = false").is_err());
    }

    #[test]
    fn invalid_settings_fail_without_echoing_input() {
        for text in [
            "unknown = 'private'",
            "commands = 'private'",
            "commands = []",
            "commands = ['  ']",
            r#"commands = ["a\nb"]"#,
            "max_repairs = -1",
            "max_repairs = 6",
            "enabled = ",
        ] {
            let error = parse(text, CONFIG_PATH).err().unwrap().to_string();
            assert!(error.contains(CONFIG_PATH));
            assert!(!error.contains("private"));
        }
    }
}
