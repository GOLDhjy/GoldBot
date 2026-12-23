use crossterm::style::Stylize;

use crate::agent::credentials::normalize_api_key_value;
use crate::agent::provider::{BACKEND_PRESETS, LlmBackend};
use crate::tools::command::{
    BuiltinCommand, Command, CommandAction, all_commands, filter_commands,
};
use crate::ui::screen::Screen;
use crate::ui::session;
use crate::{App, AtFileChunk};

use super::submit::clear_input_buffer;

pub(super) fn submit_api_key_input(app: &mut App, screen: &mut Screen, raw: String) {
    let Some(key_name) = app.pending_api_key_name.clone() else {
        return;
    };

    let parsed_value = parse_api_key_input(&raw, &key_name);
    let Some(key_value) = normalize_api_key_value(&key_name, &parsed_value) else {
        screen.status = format!("Please input a valid {} value.", key_name)
            .dark_yellow()
            .to_string();
        screen.refresh();
        return;
    };

    persist_api_key_to_env(&key_name, &key_value);
    clear_input_buffer(app, screen);

    app.pending_api_key_name = None;
    app.refresh_model_tools();
    screen.status.clear();
    screen.emit(&[format!("  {} 已保存。", key_name)]);
    screen.refresh();
}

fn parse_api_key_input(raw: &str, key_name: &str) -> String {
    let trimmed = raw.trim();
    if let Some((lhs, rhs)) = trimmed.split_once('=')
        && lhs.trim().eq_ignore_ascii_case(key_name)
    {
        return rhs.trim().trim_matches('"').trim_matches('\'').to_string();
    }
    trimmed.trim_matches('"').trim_matches('\'').to_string()
}

pub(super) fn resolve_valid_api_key(key_name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key_name)
        && let Some(valid) = normalize_api_key_value(key_name, &value)
    {
        return Some(valid);
    }

    read_key_from_dot_env(key_name).and_then(|v| normalize_api_key_value(key_name, &v))
}

fn read_key_from_dot_env(key_name: &str) -> Option<String> {
    let env_path = crate::paths::data_dir().join(".env");
    let raw = std::fs::read_to_string(env_path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((lhs, rhs)) = trimmed.split_once('=') else {
            continue;
        };
        if lhs.trim() == key_name {
            return Some(rhs.trim().to_string());
        }
    }
    None
}

pub(super) fn enter_at_file_mode(app: &mut App, screen: &mut Screen) {
    app.at_file.at_pos = screen.input_cursor;
    app.at_file.query = Some(String::new());
    app.at_file.sel = 0;
    update_at_file_candidates(app, screen, "");
}

pub(super) fn cancel_at_file_mode(app: &mut App, screen: &mut Screen) {
    app.at_file.query = None;
    app.at_file.candidates.clear();
    app.at_file.sel = 0;
    screen.at_file_labels.clear();
    screen.at_file_sel = 0;
}

pub(super) fn update_at_file_candidates(app: &mut App, screen: &mut Screen, _query: &str) {
    if app.at_file_index.is_empty() && app.at_file_index_rx.is_none() {
        let workspace = app.workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut results = Vec::new();
            collect_all_files(&workspace, &workspace, &mut results, 0);
            let _ = tx.send(results);
        });
        app.at_file_index_rx = Some(rx);
    }
    apply_at_file_filter(app, screen);
}

pub(crate) fn apply_at_file_filter(app: &mut App, screen: &mut Screen) {
    let query_lower = app.at_file.query.as_deref().unwrap_or("").to_lowercase();
    let mut matched: Vec<_> = app
        .at_file_index
        .iter()
        .filter(|p| {
            query_lower.is_empty() || p.to_string_lossy().to_lowercase().contains(&query_lower)
        })
        .cloned()
        .collect();
    matched.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    matched.truncate(8);
    app.at_file.candidates = matched;
    app.at_file.sel = 0;
    screen.at_file_sel = 0;
    screen.at_file_labels = app
        .at_file
        .candidates
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    screen.refresh();
}

pub(super) fn select_at_file(app: &mut App, screen: &mut Screen) {
    let sel = app.at_file.sel;
    let Some(rel_path) = app.at_file.candidates.get(sel).cloned() else {
        cancel_at_file_mode(app, screen);
        return;
    };

    let rel_str = rel_path.to_string_lossy().replace('\\', "/");
    let placeholder = format!("@{}", rel_str);
    let at_pos = app.at_file.at_pos;
    let replace_start = at_pos.saturating_sub(1);
    screen.input.truncate(replace_start);
    screen.input.push_str(&placeholder);
    screen.input_cursor = screen.input.len();

    let abs_path = app.workspace.join(&rel_path);
    app.at_file.chunks.push(AtFileChunk {
        placeholder,
        path: abs_path,
    });
    cancel_at_file_mode(app, screen);
}

pub(super) fn attach_files_to_task(chunks: &[AtFileChunk], task: &str) -> String {
    if chunks.is_empty() {
        return task.to_string();
    }
    let mut result = task.to_string();
    let mut refs = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let at_ref = chunk
            .placeholder
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&chunk.placeholder)
            .to_string();
        result = result.replace(&chunk.placeholder, &at_ref);
        refs.push(at_ref);
    }
    result.push_str("\n\nAttached file paths:");
    for (chunk, at_ref) in chunks.iter().zip(refs.iter()) {
        let abs_path = chunk.path.to_string_lossy().replace('\\', "/");
        result.push_str(&format!("\n- {at_ref} ({abs_path})"));
    }
    result
}

fn collect_all_files(
    base: &std::path::Path,
    dir: &std::path::Path,
    results: &mut Vec<std::path::PathBuf>,
    depth: usize,
) {
    if depth > 6 || results.len() >= 20_000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with('.')
            || matches!(
                name,
                "target"
                    | "node_modules"
                    | "dist"
                    | "build"
                    | "out"
                    | "obj"
                    | "vendor"
                    | "__pycache__"
                    | "Binaries"
                    | "Saved"
                    | "Intermediate"
                    | "DerivedDataCache"
            )
        {
            continue;
        }
        if path.is_dir() {
            collect_all_files(base, &path, results, depth + 1);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(base) {
                results.push(rel.to_path_buf());
            }
        }
    }
}

pub(super) fn enter_command_mode(app: &mut App, screen: &mut Screen) {
    app.cmd_picker.query = Some(String::new());
    app.cmd_picker.sel = 0;
    update_command_candidates(app, screen, "");
}

pub(super) fn cancel_command_mode(app: &mut App, screen: &mut Screen) {
    app.cmd_picker.query = None;
    app.cmd_picker.candidates.clear();
    app.cmd_picker.sel = 0;
    screen.command_labels.clear();
    screen.command_sel = 0;
}

fn templates(app: &App) -> &[Command] {
    // 收起待答问题后仍可通过内置命令切换模型或会话。此时文本提交只会作为回答。
    if app.pending_question.is_some() {
        &[]
    } else {
        &app.user_commands
    }
}

pub(super) fn exact_template(app: &App) -> bool {
    app.cmd_picker.query.as_deref().is_some_and(|query| {
        templates(app)
            .iter()
            .any(|cmd| cmd.name.eq_ignore_ascii_case(query))
    })
}

pub(super) fn update_command_candidates(app: &mut App, screen: &mut Screen, query: &str) {
    let all = all_commands(templates(app));
    let filtered = filter_commands(&all, query);
    // 收起问题后仍可输入以斜杠开头的答案，不能在没有匹配项时让回车清空回答。
    if app.pending_question.is_some() && filtered.is_empty() {
        cancel_command_mode(app, screen);
        return;
    }
    app.cmd_picker.candidates = filtered.iter().map(|c| c.name.clone()).collect();
    screen.command_labels = filtered
        .iter()
        .map(|c| format!("/{:<16}  {}", c.name, c.description))
        .collect();
    app.cmd_picker.sel = 0;
    screen.command_sel = 0;
}

pub(super) fn select_command(app: &mut App, screen: &mut Screen) {
    let sel = app.cmd_picker.sel;
    let Some(name) = app.cmd_picker.candidates.get(sel).cloned() else {
        cancel_command_mode(app, screen);
        return;
    };

    let all = all_commands(templates(app));
    let Some(cmd) = all.into_iter().find(|c| c.name == name) else {
        cancel_command_mode(app, screen);
        return;
    };

    clear_input_buffer(app, screen);

    match cmd.action {
        CommandAction::Builtin(builtin) => {
            dispatch_builtin_command(app, screen, builtin);
        }
        CommandAction::Template(_) => {
            // 只填入命令名，用户可编辑参数；提交时统一展开并按原输入保留历史。
            screen.input = format!("/{} ", cmd.name);
            screen.input_cursor = screen.input.len();
            screen.refresh();
        }
    }
}

fn preview_undo(app: &mut App, screen: &mut Screen) {
    if app.session.is_active()
        || app.running
        || app.llm_calling
        || app.shell_task_running
        || app.subagents.busy()
    {
        screen.emit(&["  请等待当前任务结束后再撤销。".to_string()]);
        return;
    }
    let files = match app.file_edits.undo_preview() {
        Ok(files) if files.is_empty() => {
            screen.emit(&["  本轮没有可撤销的原生文件修改。".to_string()]);
            return;
        }
        Ok(files) => files,
        Err(e) => {
            screen.emit(&[format!("  无法预览撤销，{e}")]);
            return;
        }
    };
    let mut lines = vec![format!(
        "  /undo 将撤销 {} 个文件的修改，仅限本轮 write 和 update。",
        files.len()
    )];
    let root = app
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| app.workspace.clone());
    for (path, created) in files {
        let action = if created {
            "删除新文件"
        } else {
            "恢复原文"
        };
        let display = path.strip_prefix(&root).unwrap_or(&path);
        lines.push(format!("    {action}  {}", display.display()));
    }
    screen.emit(&lines);
    screen.pending_undo = true;
    screen.question_labels = vec!["取消".to_string(), "确认撤销".to_string()];
    screen.confirm_selected = Some(0);
    screen.input_focused = false;
    screen.refresh();
}

pub(super) fn dispatch_builtin_command(app: &mut App, screen: &mut Screen, cmd: BuiltinCommand) {
    match cmd {
        BuiltinCommand::Help => {
            screen.emit(&[
                "  键位绑定：".to_string(),
                "    Ctrl+C         退出".to_string(),
                "    Ctrl+D         展开/折叠任务详情".to_string(),
                "    Ctrl+G         展开/收起子代理，↑/↓ 切换，PgUp/PgDn 翻阅活动".to_string(),
                "    Tab            切换原生 Thinking ON/OFF".to_string(),
                "    Shift+Tab      循环切换协助模式 (agent / Yolo / plan)".to_string(),
                "    ↑ / ↓          导航菜单选项".to_string(),
                "    Enter          确认选择 / 提交输入".to_string(),
                "    Esc            中断 LLM / 取消输入焦点".to_string(),
                "    @              搜索并附加文件".to_string(),
                "    /              打开命令选择器".to_string(),
                String::new(),
                "  内置命令：/help  /Session  /new  /clear  /delete-session  /compact  /undo  /memory  /nomemory  /model  /thinking  /skills  /mcp  /status"
                    .to_string(),
            ]);
        }
        BuiltinCommand::Clear | BuiltinCommand::NewSession | BuiltinCommand::DeleteSession => {
            let result = match cmd {
                BuiltinCommand::Clear => session::clear(app, screen),
                BuiltinCommand::NewSession => session::new_session(app, screen),
                _ => session::confirm_delete(app, screen),
            };
            if let Err(error) = result {
                app.report_session_error(screen, &error);
            }
        }
        BuiltinCommand::Undo => preview_undo(app, screen),
        BuiltinCommand::Compact => {
            if app.pending_manual_compact {
                screen.emit(&["  /compact: 已在排队，等待当前步骤结束后执行。".to_string()]);
            } else {
                app.pending_manual_compact = true;
                let busy = app.llm_calling || app.shell_task_running || app.subagents.busy();
                if busy {
                    screen.emit(&[
                        "  /compact: 已加入队列，将在当前步骤结束后走 LLM 压缩摘要。".to_string(),
                    ]);
                } else {
                    screen.emit(&["  /compact: 开始走 LLM 压缩摘要流程。".to_string()]);
                }
            }
        }
        BuiltinCommand::Memory => match app.project.build_memory_message(None) {
            Some(mem) => {
                let lines: Vec<String> = mem.lines().map(|l| format!("  {l}")).collect();
                screen.emit(&lines);
            }
            None => {
                screen.emit(&["  （暂无项目记忆内容）".to_string()]);
            }
        },
        BuiltinCommand::Session => session::picker(app, screen),
        BuiltinCommand::Thinking => {
            if let Err(error) = toggle_thinking(app, screen) {
                app.report_session_error(screen, &error);
                return;
            }
            let state = if app.show_thinking { "ON" } else { "OFF" };
            let label = format!("  Thinking: {}", state);
            screen.emit(&[label]);
        }
        BuiltinCommand::NoMemory => {
            app.use_memory = !app.use_memory;
            let state = if app.use_memory {
                "ON（记忆注入已启用）"
            } else {
                "OFF（记忆注入已禁用）"
            };
            screen.emit(&[format!("  Memory: {}", state)]);
        }
        BuiltinCommand::Skills => {
            if app.skills.is_empty() {
                screen.emit(&["  未发现任何 Skill。".to_string()]);
            } else {
                let names: Vec<String> = app.skills.iter().map(|s| s.name.clone()).collect();
                screen.emit(&[format!("  Skills ({}): {}", names.len(), names.join(", "))]);
            }
        }
        BuiltinCommand::Mcp => {
            let status = app.mcp_registry.startup_status();
            if status.ok.is_empty() && status.failed.is_empty() {
                screen.emit(&["  未配置任何 MCP 服务器。".to_string()]);
            } else {
                let mut lines = vec!["  MCP 服务器：".to_string()];
                for (server, tool_count) in &status.ok {
                    lines.push(format!("    ✓ {}  ({} 个工具)", server, tool_count));
                }
                for server in &status.failed {
                    lines.push(format!("    ✗ {}  (连接失败)", server));
                }
                screen.emit(&lines);
            }
        }
        BuiltinCommand::Status => {
            let ws = crate::paths::display_path(&app.workspace)
                .to_string_lossy()
                .replace('\\', "/");
            let mode_str = app.assist_mode.display_name();
            let thinking = app
                .backend
                .thought_level()
                .unwrap_or("fixed")
                .to_uppercase();
            let preview = if app.show_thinking { "ON" } else { "OFF" };
            let memory = if app.use_memory { "ON" } else { "OFF" };
            screen.emit(&[
                format!("  Workspace:  {}", ws),
                format!("  Session:    {}", app.session.id()),
                format!("  Backend:    {}", app.backend.backend_label()),
                format!("  Model:      {}", app.backend.model_name()),
                format!("  Mode:       {}", mode_str),
                format!("  Thinking:   {}", thinking),
                format!("  Preview:    {}", preview),
                format!("  Memory:     {}", memory),
                format!("  Skills:     {}", app.skills.len()),
                format!(
                    "  Commands:   {} 可用",
                    all_commands(&app.user_commands).len()
                ),
                format!("  Messages:   {}", app.messages.len()),
            ]);
        }
        BuiltinCommand::Model => {
            enter_model_picker_backend_stage(app, screen);
        }
    }
}

pub(super) fn toggle_thinking(app: &mut App, screen: &mut Screen) -> crate::session::Result<()> {
    let enabled = !app.show_thinking;
    if app.backend.thought_levels().contains(&"off") {
        let previous = app.backend.thought_level();
        let level = if !enabled {
            "off"
        } else if app.backend.thought_levels().contains(&"on") {
            "on"
        } else {
            app.previous_effort.unwrap_or("high")
        };
        app.change_settings(screen, |settings| settings.set("thought_level", level))?;
        if !enabled {
            app.previous_effort = previous;
        }
    }
    // 切换预览来源时，不把已缓存的思考内容拼到正文中。
    screen.clear_preview();
    app.show_thinking = enabled;
    Ok(())
}

fn persist_api_key_to_env(key_name: &str, key_value: &str) {
    let env_path = crate::paths::data_dir().join(".env");
    let raw = std::fs::read_to_string(&env_path).unwrap_or_default();

    let mut lines: Vec<String> = raw.lines().map(|l| l.to_string()).collect();
    let mut found = false;
    for line in &mut lines {
        let trimmed = line.trim_start();
        if trimmed.starts_with(&format!("{key_name}="))
            || trimmed.starts_with(&format!("{key_name} ="))
        {
            *line = format!("{key_name}={key_value}");
            found = true;
        }
    }
    if !found {
        lines.push(format!("{key_name}={key_value}"));
    }

    let content = lines.join("\n") + "\n";
    let _ = std::fs::write(&env_path, content);
    unsafe {
        std::env::set_var(key_name, key_value);
    }
}

pub(super) fn enter_model_picker_backend_stage(app: &mut App, screen: &mut Screen) {
    app.model_picker.stage = crate::ModelPickerStage::Backend;
    app.model_picker.pending_backend = None;
    app.model_picker.sel = 0;
    let models = LlmBackend::session_models();
    app.model_picker.labels = BACKEND_PRESETS
        .iter()
        .map(|(label, _)| {
            format!(
                "{label}  ({} 个模型)",
                models
                    .iter()
                    .filter(|m| m.backend_label() == *label)
                    .count()
            )
        })
        .collect();
    app.model_picker.values = BACKEND_PRESETS
        .iter()
        .map(|(label, _)| label.to_string())
        .collect();
    screen.model_picker_labels = app.model_picker.labels.clone();
    screen.model_picker_sel = 0;
    clear_input_buffer(app, screen);
    screen.refresh();
}

pub(super) fn enter_model_picker_model_stage(app: &mut App, screen: &mut Screen, backend: &str) {
    let models = LlmBackend::session_models()
        .into_iter()
        .filter(|m| m.backend_label() == backend)
        .map(|m| m.model_name().to_owned())
        .collect::<Vec<_>>();
    if models.is_empty() {
        cancel_model_picker(app, screen);
        return;
    }
    let current_model = if app.backend.backend_label() == backend {
        app.backend.model_name().to_string()
    } else {
        String::new()
    };
    app.model_picker.stage = crate::ModelPickerStage::Model;
    app.model_picker.pending_backend = Some(backend.to_string());
    app.model_picker.pending_model = None;
    app.model_picker.labels = models
        .iter()
        .map(|m| {
            let label = match (backend, m.as_str()) {
                ("DeepSeek", "deepseek-flash") => "DeepSeek-V4.1-Flash",
                ("DeepSeek", "deepseek-v4-pro") => "DeepSeek-V4-Pro",
                _ => m.as_str(),
            };
            if *m == current_model {
                format!("{label}  ✓")
            } else {
                label.to_string()
            }
        })
        .collect();
    app.model_picker.values = models;
    app.model_picker.sel = app
        .model_picker
        .values
        .iter()
        .position(|m| *m == current_model)
        .unwrap_or(0);
    screen.model_picker_labels = app.model_picker.labels.clone();
    screen.model_picker_sel = app.model_picker.sel;
    screen.refresh();
}

pub(super) fn cancel_model_picker(app: &mut App, screen: &mut Screen) {
    app.model_picker.stage = crate::ModelPickerStage::Backend;
    app.model_picker.labels.clear();
    app.model_picker.values.clear();
    app.model_picker.sel = 0;
    app.model_picker.pending_backend = None;
    app.model_picker.pending_model = None;
    screen.model_picker_labels.clear();
    screen.model_picker_sel = 0;
}

fn enter_effort_stage(app: &mut App, screen: &mut Screen, selected: &LlmBackend) {
    let mut settings = app.session.settings();
    settings.select_model(selected.clone());
    let current = settings.backend.thought_level();
    let levels = selected.thought_levels();
    app.model_picker.stage = crate::ModelPickerStage::Effort;
    app.model_picker.labels = levels
        .iter()
        .map(|&level| {
            if Some(level) == current {
                format!("{level}  ✓")
            } else {
                level.to_owned()
            }
        })
        .collect();
    app.model_picker.values = levels.iter().map(|l| l.to_string()).collect();
    app.model_picker.sel = levels
        .iter()
        .position(|&level| Some(level) == current)
        .unwrap_or(0);
    screen.model_picker_labels = app.model_picker.labels.clone();
    screen.model_picker_sel = app.model_picker.sel;
    screen.refresh();
}

pub(super) fn select_model_item(app: &mut App, screen: &mut Screen) {
    let sel = app.model_picker.sel;
    let Some(value) = app.model_picker.values.get(sel).cloned() else {
        cancel_model_picker(app, screen);
        return;
    };
    match app.model_picker.stage {
        crate::ModelPickerStage::Backend => {
            enter_model_picker_model_stage(app, screen, &value);
        }
        crate::ModelPickerStage::Model | crate::ModelPickerStage::Effort => {
            let backend = app.model_picker.pending_backend.clone().unwrap_or_default();
            let effort = if app.model_picker.stage == crate::ModelPickerStage::Model {
                app.model_picker.pending_model = Some(value);
                None
            } else {
                Some(value)
            };
            let model = app
                .model_picker
                .pending_model
                .as_deref()
                .unwrap_or_default();
            let Some(selected) = LlmBackend::session_models()
                .into_iter()
                .find(|m| m.backend_label() == backend && m.model_name() == model)
            else {
                cancel_model_picker(app, screen);
                return;
            };
            if effort.is_none() && !selected.thought_levels().is_empty() {
                enter_effort_stage(app, screen, &selected);
            } else {
                apply_model_selection(app, screen, selected, effort);
            }
        }
    }
}

/// 选择只影响当前会话，密钥由本机单独管理。
fn apply_model_selection(
    app: &mut App,
    screen: &mut Screen,
    selected: LlmBackend,
    effort: Option<String>,
) {
    let result = app.change_settings(screen, |settings| {
        settings.select_model(selected);
        if let Some(level) = effort {
            settings.set("thought_level", &level)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        cancel_model_picker(app, screen);
        app.report_session_error(screen, &error);
        return;
    }
    app.show_thinking = app.backend.thought_level() != Some("off");
    cancel_model_picker(app, screen);
    clear_input_buffer(app, screen);
    let mut lines = vec![format!(
        "  已切换至 {} / {}",
        app.backend.backend_label(),
        app.backend.model_name()
    )];
    if let Some(effort) = app.backend.thought_level() {
        lines.push(format!("  思考等级: {effort}"));
    }
    app.pending_api_key_name = None;
    screen.status.clear();
    let key_name = app.backend.required_key_name().to_string();
    if let Some(key_value) = resolve_valid_api_key(&key_name) {
        unsafe {
            std::env::set_var(&key_name, &key_value);
        }
    } else {
        let env_path = crate::paths::data_dir().join(".env");
        app.pending_api_key_name = Some(key_name.clone());
        app.running = false;
        app.needs_agent_executor = false;
        screen.input_focused = true;
        lines.push(format!(
            "  {} {} 未配置，请编辑: {}",
            crossterm::style::Stylize::yellow(crate::ui::symbols::Symbols::current().warning),
            key_name,
            env_path.display()
        ));
        lines.push(format!(
            "  Paste {key_name} now and press Enter to continue this session."
        ));
        screen.status = format!("Waiting for {} input...", key_name)
            .dark_yellow()
            .to_string();
    }
    screen.emit(&lines);
}

#[cfg(test)]
mod tests {
    use super::dispatch_builtin_command;
    use crate::App;
    use crate::agent::provider::Message;
    use crate::tools::command::BuiltinCommand;
    use crate::ui::screen::Screen;

    #[test]
    fn undo_previews_files_and_requires_explicit_confirmation() {
        use crate::tools::file_edits::Edit;
        use crate::ui::input::handle_key;
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        let root = std::env::temp_dir().join(format!("goldbot-undo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let manager = crate::session::SessionManager::new(root.clone());
        app.session = manager
            .draft(app.workspace.clone(), app.session.settings())
            .unwrap();
        let file = root.join("undo.txt");
        app.file_edits.apply(&file, Edit::Write("example")).unwrap();
        for cancel in [KeyCode::Enter, KeyCode::Esc] {
            dispatch_builtin_command(&mut app, &mut screen, BuiltinCommand::Undo);
            assert!(screen.pending_undo && file.exists());
            handle_key(&mut app, &mut screen, cancel, KeyModifiers::NONE);
            assert!(!screen.pending_undo && file.exists());
        }
        dispatch_builtin_command(&mut app, &mut screen, BuiltinCommand::Undo);
        handle_key(&mut app, &mut screen, KeyCode::Down, KeyModifiers::NONE);
        handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE);
        assert!(!screen.pending_undo && !file.exists());
        assert!(app.messages.last().unwrap().content.contains("/undo"));
        let reopened = manager.open(&app.workspace, app.session.id()).unwrap();
        assert!(
            reopened
                .context()
                .unwrap()
                .messages
                .last()
                .unwrap()
                .content
                .contains("/undo")
        );
        assert_eq!(reopened.history().unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compact_command_queues_manual_compaction() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().expect("headless screen");

        dispatch_builtin_command(&mut app, &mut screen, BuiltinCommand::Compact);

        assert!(app.pending_manual_compact);
    }

    #[test]
    fn compact_command_does_not_truncate_messages_immediately() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().expect("headless screen");
        app.messages.push(Message::user("task"));
        app.messages.push(Message::assistant("step 1"));
        app.messages.push(Message::user("more context"));
        app.messages.push(Message::assistant("step 2"));
        let before: Vec<_> = app
            .messages
            .iter()
            .map(|msg| (msg.role.clone(), msg.content.clone()))
            .collect();

        dispatch_builtin_command(&mut app, &mut screen, BuiltinCommand::Compact);

        let after: Vec<_> = app
            .messages
            .iter()
            .map(|msg| (msg.role.clone(), msg.content.clone()))
            .collect();
        assert_eq!(after, before);
        assert!(app.pending_manual_compact);
    }
}
