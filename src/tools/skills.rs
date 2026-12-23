use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub content: String,
}

// Project-local skill directories (searched from cwd up to git root).
const LOCAL_SUBDIRS: &[&str] = &[
    ".codex/skills",
    ".claude/skills",
    ".agents/skills",
    ".opencode/skills",
];

// Global skill directories under $HOME. GoldBot's own dir (~/.goldbot/skills) is checked first.
const GLOBAL_SUBDIRS: &[&str] = &[
    ".codex/skills",
    ".config/opencode/skills",
    ".claude/skills",
    ".agents/skills",
];
#[allow(dead_code)]
const CREATE_SKILL_ASSIST_PROMPT_APPENDIX_TEMPLATE: &str = "\
## Creating skills
Use shell commands to create a skill directory and SKILL.md file:
  Skills directory: {SKILLS_DIR}
  Structure: {SKILLS_DIR}/<name>/SKILL.md
  SKILL.md format:
    ---
    name: <name>
    description: one-line summary
    ---

    # Markdown content (free-form)";

/// Returns GoldBot's own skills directory: `$GOLDBOT_MEMORY_DIR/skills` or `~/.goldbot/skills`.
pub fn goldbot_skills_dir() -> PathBuf {
    crate::paths::data_dir().join("skills")
}

/// Build the assistant-prompt appendix for skill creation guidance.
/// This is intended for command-specific injection (not always-on system prompt).
#[allow(dead_code)]
pub fn create_skill_assist_prompt_appendix() -> String {
    let skills_dir = goldbot_skills_dir();
    CREATE_SKILL_ASSIST_PROMPT_APPENDIX_TEMPLATE
        .replace("{SKILLS_DIR}", &skills_dir.to_string_lossy())
}

/// Discover all skills. Priority: project-local → GoldBot own → other global.
/// First occurrence of each name wins.
pub fn discover_skills() -> Vec<Skill> {
    let cwd = std::env::current_dir().unwrap_or_default();
    discover_terminal_skills(&cwd)
}

/// 终端切换会话也从对应的工作区重新查找技能，保留向上搜索到 Git 根目录的规则。
pub(crate) fn discover_terminal_skills(cwd: &Path) -> Vec<Skill> {
    discover_skills_under(&walk_to_git_root(cwd), None)
}

/// 客户端指定的工作区是项目技能的边界，用户自己安装的全局技能仍可使用。
pub(crate) fn discover_skills_in(cwd: &Path) -> Vec<Skill> {
    discover_skills_under(&[cwd.to_owned()], Some(cwd))
}

fn discover_skills_under(roots: &[PathBuf], boundary: Option<&Path>) -> Vec<Skill> {
    let mut skills = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for dir in roots {
        for sub in LOCAL_SUBDIRS {
            scan_dir(&dir.join(sub), &mut skills, &mut seen, boundary);
        }
    }

    // GoldBot's own skills directory.
    scan_dir(&goldbot_skills_dir(), &mut skills, &mut seen, None);

    // Other global dirs under home directory.
    if let Some(home) = crate::paths::home_dir() {
        for sub in GLOBAL_SUBDIRS {
            scan_dir(&home.join(sub), &mut skills, &mut seen, None);
        }
    }

    skills
}

/// Build the system-prompt section that describes available skills.
pub fn skills_system_prompt(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n## Available Skills\n\
         If the user's task matches one of the skills below, you MUST load it FIRST \
         before taking any other action. Loading a skill gives you specialized instructions \
         for that task — do not attempt the task without loading the relevant skill first.\n\
         Call the skill function with the exact skill name.\n\n\
         Skills:\n",
    );
    for s in skills {
        out.push_str(&format!("- {}: {}\n", s.name, s.description));
    }
    out
}

/// Render the synthetic tool-result message injected after a skill is loaded.
pub fn skill_tool_result(skills: &[Skill], name: &str) -> String {
    if let Some(skill) = skills.iter().find(|s| s.name == name) {
        format!("Skill '{}' content:\n{}", name, skill.content)
    } else {
        format!("Skill '{}' not found.", name)
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// 命令和技能共用简单的头部字段解析，孤立的引号保留原样。
fn strip_yaml_quotes(s: &str) -> String {
    s.strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'')?.strip_suffix('\''))
        .unwrap_or(s)
        .to_owned()
}

fn walk_to_git_root(start: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = start.to_path_buf();
    loop {
        dirs.push(cur.clone());
        if cur.join(".git").exists() {
            break;
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
    dirs
}

fn scan_dir(
    dir: &Path,
    skills: &mut Vec<Skill>,
    seen: &mut HashSet<String>,
    boundary: Option<&Path>,
) {
    let allowed = |path: &Path| {
        boundary.is_none_or(|root| path.canonicalize().is_ok_and(|p| p.starts_with(root)))
    };
    if !allowed(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        if !allowed(&skill_file) || !skill_file.is_file() {
            continue;
        }
        if let Some(skill) = parse_skill(&skill_file, &path) {
            if seen.insert(skill.name.clone()) {
                skills.push(skill);
            }
        }
    }
}

fn parse_skill(file: &Path, dir: &Path) -> Option<Skill> {
    let raw = fs::read_to_string(file).ok()?;
    let (meta, body) = parse_frontmatter(&raw)?;

    let name = meta.get("name")?.trim().to_string();
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    // Frontmatter name must match the directory name.
    if dir.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
        return None;
    }

    let description = meta
        .get("description")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    Some(Skill {
        name,
        description,
        content: body.trim().to_string(),
    })
}

pub(super) fn parse_frontmatter(content: &str) -> Option<(HashMap<String, String>, String)> {
    let mut lines = content.lines();
    let first = lines.next()?;
    let first = first.strip_prefix('\u{feff}').unwrap_or(first);
    if first.trim() != "---" {
        return None;
    }
    let mut meta = HashMap::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_body = false;
    for line in lines {
        if !in_body && line.trim() == "---" {
            in_body = true;
            continue;
        }
        if in_body {
            body_lines.push(line);
        } else if let Some((k, v)) = line.split_once(':') {
            meta.insert(k.trim().to_string(), strip_yaml_quotes(v.trim()));
        }
    }
    if !in_body {
        return None;
    }
    Some((meta, body_lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::{Skill, skill_tool_result};

    #[test]
    fn skill_tool_result_returns_skill_content() {
        let skills = vec![Skill {
            name: "demo-skill".to_string(),
            description: "demo".to_string(),
            content: "Use this workflow.".to_string(),
        }];

        let result = skill_tool_result(&skills, "demo-skill");
        assert_eq!(result, "Skill 'demo-skill' content:\nUse this workflow.");
    }

    #[test]
    fn skill_tool_result_reports_missing_skill() {
        let result = skill_tool_result(&[], "missing-skill");
        assert_eq!(result, "Skill 'missing-skill' not found.");
    }
}
