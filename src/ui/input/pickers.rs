use crossterm::style::Stylize;

use goldbot_core::agent::credentials::{
    normalize_api_key_value, persist_api_key, resolve_key, set_runtime_key,
};
use goldbot_core::agent::provider::{
    BACKEND_PRESETS, LlmBackend, can_refresh_models, refresh_models,
};
use goldbot_core::tools::command::{
    BuiltinCommand, Command, CommandAction, all_commands, command_count, filter_commands,
};

use super::submit::clear_input_buffer;
use crate::ui::screen::Screen;
use crate::ui::session;
use crate::{App, AtFileChunk, ModelPickerItem, ModelPickerStage};

const REFRESHING_MODELS: &str = "正在刷新模型列表…";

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
    app.core.refresh_model_tools();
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
    if let Some(valid) = resolve_key(key_name) {
        return Some(valid);
    }

    read_key_from_dot_env(key_name).and_then(|v| normalize_api_key_value(key_name, &v))
}

fn read_key_from_dot_env(key_name: &str) -> Option<String> {
    let env_path = goldbot_core::paths::data_dir().join(".env");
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

pub(super) fn update_at_file_candidates(app: &mut App, screen: &mut Screen, query: &str) {
    let core = &app.core;
    let (handle, _) = app.at_file_search.get_or_insert_with(|| {
        goldbot_core::start_workspace_search_with_options(
            core.workspace.clone(),
            core.additional_directories.paths().to_vec(),
            goldbot_core::WorkspaceSearchOptions {
                include_dirs: false,
            },
        )
    });
    handle.search(format!("@{query}"));
    poll_at_file_results(app, screen);
}

pub(crate) fn poll_at_file_results(app: &mut App, screen: &mut Screen) {
    let Some(query) = app.at_file.query.as_deref() else {
        return;
    };
    let Some((_, rx)) = app.at_file_search.as_mut() else {
        return;
    };
    let Some(results) = rx.try_recv() else {
        return;
    };
    let expected_token = format!("@{query}");
    if results.token != expected_token {
        return;
    }
    let matched: Vec<std::path::PathBuf> = results
        .rows
        .into_iter()
        .map(|(path, _)| std::path::PathBuf::from(path))
        .take(8)
        .collect();
    let labels: Vec<String> = matched
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    if screen.at_file_labels == labels && app.at_file.candidates == matched {
        return;
    }
    app.at_file.candidates = matched;
    app.at_file.sel = 0;
    screen.at_file_sel = 0;
    screen.at_file_labels = labels;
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
    let query = app.at_file.query.as_deref().unwrap_or_default();
    let replace_end = at_pos + query.len();
    if screen.input.get(replace_start..at_pos) != Some("@")
        || screen.input.get(at_pos..replace_end) != Some(query)
    {
        cancel_at_file_mode(app, screen);
        return;
    }
    screen.replace_input(replace_start..replace_end, &placeholder);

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
        CommandAction::Template(_) | CommandAction::Skill(_) => {
            // 只填入命令名，用户可编辑参数；提交时统一展开并按原输入保留历史。
            screen.input = format!("/{} ", cmd.name);
            screen.input_cursor = screen.input.len();
            screen.refresh();
        }
    }
}

fn preview_undo(app: &mut App, screen: &mut Screen) {
    let files = match app.undo_preview() {
        Err(goldbot_core::session::SessionError::Busy) => {
            screen.emit(&["  请等待当前任务结束后再撤销。".to_string()]);
            return;
        }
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
                "    Ctrl+V         粘贴文本或截图，终端拦截时用 F4 粘贴图片".to_string(),
                "    F4             从剪贴板附图，看到 [图片] 后按 Enter 发送".to_string(),
                "    Tab            切换原生 Thinking ON/OFF".to_string(),
                "    Shift+Tab      循环切换协助模式 (agent / Yolo / plan)".to_string(),
                "    ↑ / ↓          导航菜单选项".to_string(),
                "    Enter          确认选择 / 提交输入".to_string(),
                "    Esc            中断 LLM / 取消输入焦点".to_string(),
                "    @              搜索并引用文件路径".to_string(),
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
            let notice = if app.core.request_compaction() {
                "已加入压缩队列。"
            } else {
                "已在排队，等待当前步骤结束后执行。"
            };
            screen.emit(&[format!("  /compact: {notice}")]);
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
            let enabled = app.core.toggle_use_memory();
            let state = if enabled {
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
                let names: Vec<_> = app.skills.iter().map(|skill| skill.name.as_str()).collect();
                screen.emit(&[format!("  Skills ({}): {}", names.len(), names.join(", "))]);
            }
        }
        BuiltinCommand::Mcp => {
            let status = app.mcp_registry.startup_status();
            let mut lines = Vec::new();
            if status.ok.is_empty() && status.failed.is_empty() {
                lines.push("  未配置任何已加载的 MCP 服务器。".to_string());
            } else {
                lines.push("  MCP 服务器：".to_string());
                for (server, tool_count) in &status.ok {
                    lines.push(format!("    ✓ {}  ({} 个工具)", server, tool_count));
                }
                for server in &status.failed {
                    lines.push(format!("    ✗ {}  (连接失败)", server));
                }
            }
            if let Some(bundle) = &app.pending_project_mcp {
                let names = bundle
                    .servers
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!(
                    "  待信任的项目 MCP：{names}（输入 /mcp trust 立即信任并加载）"
                ));
            }
            screen.emit(&lines);
        }
        BuiltinCommand::Status => {
            let settings = app.session.settings();
            let backend = &settings.backend;
            let ws = goldbot_core::paths::display_path(&app.workspace)
                .to_string_lossy()
                .replace('\\', "/");
            let mode_str = settings.mode.display_name();
            let thinking = backend.thought_level().unwrap_or("fixed").to_uppercase();
            let preview = if app.show_thinking { "ON" } else { "OFF" };
            let memory = if app.use_memory { "ON" } else { "OFF" };
            let images = if backend.supports_images() {
                "支持图片 (F4)"
            } else {
                "仅文本，使用 /model 切换模型"
            };
            screen.emit(&[
                format!("  Workspace:  {}", ws),
                format!("  Session:    {}", app.session.id()),
                format!("  Backend:    {}", backend.backend_label()),
                format!("  Model:      {}", backend.model_name()),
                format!("  Images:     {images}"),
                format!("  Mode:       {}", mode_str),
                format!("  Thinking:   {}", thinking),
                format!("  Preview:    {}", preview),
                format!("  Memory:     {}", memory),
                format!("  Skills:     {}", app.skills.len()),
                format!("  Commands:   {} 可用", command_count(templates(app))),
                format!("  Messages:   {}", app.messages.len()),
            ]);
        }
        BuiltinCommand::Model => {
            enter_model_picker_backend_stage(app, screen);
        }
    }
}

pub(super) fn toggle_thinking(
    app: &mut App,
    screen: &mut Screen,
) -> goldbot_core::session::Result<()> {
    app.core.toggle_thinking(screen)?;
    // 切换预览来源时，不把已缓存的思考内容拼到正文中。
    screen.clear_preview();
    Ok(())
}

fn persist_api_key_to_env(key_name: &str, key_value: &str) {
    let _ = persist_api_key(&goldbot_core::paths::data_dir(), key_name, key_value);
}

pub(super) fn enter_model_picker_backend_stage(app: &mut App, screen: &mut Screen) {
    app.model_picker.stage = ModelPickerStage::Backend;
    app.model_picker.pending_backend = None;
    app.model_picker.sel = 0;
    app.model_picker.values = BACKEND_PRESETS
        .iter()
        .map(|(label, _)| ModelPickerItem::Choice(label.to_string()))
        .collect();
    update_backend_labels(app, screen);
    screen.model_picker_sel = 0;
    clear_input_buffer(app, screen);
    screen.refresh();
}

fn update_backend_labels(app: &mut App, screen: &mut Screen) {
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
    screen.model_picker_labels = app.model_picker.labels.clone();
}

pub(super) fn enter_model_picker_model_stage(app: &mut App, screen: &mut Screen, backend: &str) {
    app.model_picker.stage = ModelPickerStage::Model;
    app.model_picker.pending_backend = Some(backend.to_string());
    app.model_picker.pending_model = None;
    update_model_choices(app, screen, backend, None);
    screen.refresh();
}

fn update_model_choices(
    app: &mut App,
    screen: &mut Screen,
    backend: &str,
    cursor: Option<ModelPickerItem>,
) {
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
    let picker = &mut app.model_picker;
    picker.sel = models.iter().position(|m| *m == current_model).unwrap_or(0);
    picker.values = models.into_iter().map(ModelPickerItem::Choice).collect();
    if can_refresh_models(backend) {
        let label = if app.model_refresh.is_empty() {
            "刷新模型列表"
        } else {
            REFRESHING_MODELS
        };
        picker.labels.insert(0, label.into());
        picker.values.insert(0, ModelPickerItem::Refresh);
        picker.sel += 1;
    }
    // 刷新期间用户仍可移动光标，按模型 ID 保持高亮，避免新结果改变回车的目标。
    if let Some(item) = cursor
        && let Some(index) = picker.values.iter().position(|value| *value == item)
    {
        picker.sel = index;
    }
    screen.model_picker_labels = picker.labels.clone();
    screen.model_picker_sel = picker.sel;
}

fn start_model_refresh(app: &mut App, screen: &mut Screen) {
    if !app.model_refresh.is_empty() {
        return;
    }
    let Some(backend) = app.model_picker.pending_backend.clone() else {
        return;
    };
    let Some(client) = app.http_client.clone() else {
        screen.emit(&["  HTTP 客户端未初始化，无法刷新模型列表。".into()]);
        return;
    };
    let data_dir = app.session.manager.data_dir().to_owned();
    app.model_refresh.spawn(async move {
        let result = refresh_models(&backend, &client, &data_dir).await;
        (backend, result)
    });
    app.model_picker.labels[app.model_picker.sel] = REFRESHING_MODELS.into();
    screen.model_picker_labels = app.model_picker.labels.clone();
    screen.refresh();
}

pub(super) fn poll_model_refresh(app: &mut App, screen: &mut Screen) {
    let Some(result) = app.model_refresh.try_join_next() else {
        return;
    };
    let note = match result {
        Ok((backend, Ok(count))) => format!("  {backend} 模型列表已刷新，发现 {count} 个模型。"),
        Ok((backend, Err(error))) => format!("  刷新 {backend} 模型列表失败，{error}"),
        Err(_) => "  刷新模型列表的任务意外中止。".into(),
    };
    if app.model_picker.stage == ModelPickerStage::Backend && !app.model_picker.labels.is_empty() {
        update_backend_labels(app, screen);
    } else if app.model_picker.stage == ModelPickerStage::Model
        && let Some(backend) = app.model_picker.pending_backend.clone()
        && can_refresh_models(&backend)
    {
        let cursor = app.model_picker.values.get(app.model_picker.sel).cloned();
        update_model_choices(app, screen, &backend, cursor);
    }
    screen.emit(&[note]);
}

pub(super) fn cancel_model_picker(app: &mut App, screen: &mut Screen) {
    app.model_picker.stage = ModelPickerStage::Backend;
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
    app.model_picker.stage = ModelPickerStage::Effort;
    app.model_picker.labels = levels
        .iter()
        .map(|&level| {
            let label = match level {
                "off" => "关闭思考",
                "on" => "深度思考",
                other => other,
            };
            if Some(level) == current {
                format!("{label}  ✓")
            } else {
                label.to_owned()
            }
        })
        .collect();
    app.model_picker.values = levels
        .iter()
        .map(|l| ModelPickerItem::Choice(l.to_string()))
        .collect();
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
    let Some(item) = app.model_picker.values.get(sel).cloned() else {
        cancel_model_picker(app, screen);
        return;
    };
    let ModelPickerItem::Choice(value) = item else {
        start_model_refresh(app, screen);
        return;
    };
    match app.model_picker.stage {
        ModelPickerStage::Backend => {
            enter_model_picker_model_stage(app, screen, &value);
        }
        ModelPickerStage::Model | ModelPickerStage::Effort => {
            let backend = app.model_picker.pending_backend.clone().unwrap_or_default();
            let effort = if app.model_picker.stage == ModelPickerStage::Model {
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
    let result = app.core.change_settings(screen, |settings| {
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
        set_runtime_key(&key_name, &key_value);
    } else {
        let env_path = goldbot_core::paths::data_dir().join(".env");
        app.pending_api_key_name = Some(key_name.clone());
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
    use goldbot_core::agent::provider::Message;
    use goldbot_core::tools::command::BuiltinCommand;

    use super::{
        REFRESHING_MODELS, cancel_model_picker, dispatch_builtin_command,
        enter_model_picker_model_stage, poll_model_refresh, select_model_item,
    };
    use crate::ui::screen::Screen;
    use crate::{App, ModelPickerItem};

    #[tokio::test(flavor = "current_thread")]
    async fn model_refresh_is_single_flight_and_does_not_reopen_a_closed_picker() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        let original = app.session.settings().model_id();
        enter_model_picker_model_stage(&mut app, &mut screen, "GLM");
        assert!(!app.model_picker.values.contains(&ModelPickerItem::Refresh));
        enter_model_picker_model_stage(&mut app, &mut screen, "Mimo");
        assert_eq!(screen.model_picker_labels[0], "刷新模型列表");
        assert_ne!(screen.model_picker_sel, 0);

        // 单线程运行时在首次让出执行权前就取消任务，不读取真实密钥或发起联网请求。
        app.core.set_http_client(reqwest::Client::new());
        app.model_picker.sel = 0;
        select_model_item(&mut app, &mut screen);
        select_model_item(&mut app, &mut screen);
        assert_eq!(app.model_refresh.len(), 1);
        assert_eq!(screen.model_picker_labels[0], REFRESHING_MODELS);
        app.model_refresh.shutdown().await;

        for closed in [false, true] {
            let task = app.model_refresh.spawn(async { ("Mimo".into(), Ok(3)) });
            if closed {
                cancel_model_picker(&mut app, &mut screen);
            } else {
                app.model_picker.sel = 2;
            }
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            poll_model_refresh(&mut app, &mut screen);
            assert!(app.model_refresh.is_empty());
            assert_eq!(screen.model_picker_labels.is_empty(), closed);
            if !closed {
                assert_eq!(screen.model_picker_labels[0], "刷新模型列表");
                assert_eq!(screen.model_picker_sel, 2);
            }
            assert_eq!(app.session.settings().model_id(), original);
        }
    }

    #[test]
    fn undo_previews_files_and_requires_explicit_confirmation() {
        use crate::ui::input::handle_key;
        use crossterm::event::{KeyCode, KeyModifiers};
        use goldbot_core::tools::file_edits::Edit;

        let mut app = App::new();
        let mut screen = Screen::new_headless().unwrap();
        let root = std::env::temp_dir().join(format!("goldbot-undo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let manager = goldbot_core::session::SessionManager::new(root.clone());
        app.core.session = manager
            .draft(app.workspace.clone(), app.session.settings())
            .unwrap();
        let file = root.join("undo.txt");
        app.core
            .file_edits
            .apply(&file, Edit::Write("example"))
            .unwrap();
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
        app.core.messages.push(Message::user("task"));
        app.core.messages.push(Message::assistant("step 1"));
        app.core.messages.push(Message::user("more context"));
        app.core.messages.push(Message::assistant("step 2"));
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

    #[test]
    fn at_file_picker_uses_core_index_for_deep_fuzzy_and_gitignore_rules() {
        let mut app = App::new();
        let mut screen = Screen::new_headless().expect("headless screen");
        let root = std::env::temp_dir().join(format!("goldbot-at-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("a/b/c/d/e/f/g/h")).unwrap();
        std::fs::create_dir_all(root.join(".goldbot/worktrees/tree")).unwrap();
        std::fs::write(root.join(".gitignore"), "secret.rs\n").unwrap();
        std::fs::write(root.join("secret.rs"), "").unwrap();
        std::fs::write(root.join(".goldbot/worktrees/tree/CoreMinimal.h"), "").unwrap();
        std::fs::write(root.join("a/b/c/d/e/f/g/h/CoreMinimal.h"), "").unwrap();

        app.core.workspace = root.canonicalize().unwrap();
        super::enter_at_file_mode(&mut app, &mut screen);
        app.at_file.query = Some("CrMnml".into());
        super::update_at_file_candidates(&mut app, &mut screen, "CrMnml");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while screen.at_file_labels.is_empty() && std::time::Instant::now() < deadline {
            super::poll_at_file_results(&mut app, &mut screen);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(screen.at_file_labels, ["a/b/c/d/e/f/g/h/CoreMinimal.h"]);

        app.at_file.query = Some("secret".into());
        super::update_at_file_candidates(&mut app, &mut screen, "secret");
        std::thread::sleep(std::time::Duration::from_millis(60));
        super::poll_at_file_results(&mut app, &mut screen);
        assert!(
            !screen
                .at_file_labels
                .iter()
                .any(|label| label.contains("secret.rs"))
        );

        app.at_file_search = None;
        std::fs::remove_dir_all(root).unwrap();
    }
}
