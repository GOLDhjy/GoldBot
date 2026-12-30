use crossterm::style::Stylize;
use goldbot_core::{
    ModelEntry, SessionError, SessionResult,
    command::{
        BuiltinCommand, Command, CommandAction, all_commands, command_count, filter_commands,
    },
    normalize_api_key_value, refresh_failure_notice,
};
use tokio::sync::oneshot;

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

    if let Err(error) = app.engine.update_api_key(&key_name, &key_value) {
        screen.status = format!("保存 {} 失败，{error}", key_name)
            .dark_yellow()
            .to_string();
        screen.refresh();
        return;
    }

    clear_input_buffer(app, screen);
    app.pending_api_key_name = None;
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
    let cwd = app.snapshot.cwd.clone();
    let extra = app.snapshot.additional_directories.clone();
    let (handle, _) = app.at_file_search.get_or_insert_with(|| {
        goldbot_core::start_workspace_search_with_options(
            cwd,
            extra,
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

    let abs_path = app.snapshot.cwd.join(&rel_path);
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
    if app.has_pending_question() {
        &[]
    } else {
        &app.snapshot.commands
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
    if app.has_pending_question() && filtered.is_empty() {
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

pub(super) async fn select_command(app: &mut App, screen: &mut Screen) {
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
            dispatch_builtin_command(app, screen, builtin).await;
        }
        CommandAction::Template(_) | CommandAction::Skill(_) => {
            // 只填入命令名，用户可编辑参数；提交时统一展开并按原输入保留历史。
            screen.input = format!("/{} ", cmd.name);
            screen.input_cursor = screen.input.len();
            screen.refresh();
        }
    }
}

async fn preview_undo(app: &mut App, screen: &mut Screen) {
    let files = match app.handle.undo_preview().await {
        Err(SessionError::Busy) => {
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
        .snapshot
        .cwd
        .canonicalize()
        .unwrap_or_else(|_| app.snapshot.cwd.clone());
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

pub(super) async fn dispatch_builtin_command(
    app: &mut App,
    screen: &mut Screen,
    cmd: BuiltinCommand,
) {
    match cmd {
        BuiltinCommand::Help => {
            screen.emit(&[
                "  键位绑定：".to_string(),
                "    Ctrl+C         退出".to_string(),
                "    Ctrl+D         展开/折叠任务详情".to_string(),
                "    Ctrl+G         展开/收起子代理，↑/↓ 切换，PgUp/PgDn 翻阅活动".to_string(),
                "    Ctrl+V         粘贴文本或截图，终端拦截时用 F4 粘贴图片".to_string(),
                "    F4             从剪贴板附图，看到 [图片] 后按 Enter 发送".to_string(),
                "    Tab            输入框为空时采纳追问建议 / 菜单补全".to_string(),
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
                BuiltinCommand::Clear => session::clear(app, screen).await,
                BuiltinCommand::NewSession => session::new_session(app, screen).await,
                _ => session::confirm_delete(app, screen),
            };
            if let Err(error) = result {
                app.report_session_error(screen, &error);
            }
        }
        BuiltinCommand::Undo => preview_undo(app, screen).await,
        BuiltinCommand::Compact => {
            if app.pending_compact.is_some() {
                screen.emit(&["  /compact: 已在排队，等待当前步骤结束后执行。".to_string()]);
                return;
            }
            let handle = app.handle.clone();
            let (tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                let _ = tx.send(handle.compact().await);
            });
            app.pending_compact = Some(rx);
            screen.emit(&["  /compact: 已加入压缩队列。".to_string()]);
        }
        BuiltinCommand::Memory => {
            let memory = app
                .engine
                .project_configuration(&app.snapshot.cwd)
                .ok()
                .and_then(|cfg| cfg.memory_message());
            match memory {
                Some(mem) => {
                    let lines: Vec<String> = mem.lines().map(|l| format!("  {l}")).collect();
                    screen.emit(&lines);
                }
                None => {
                    screen.emit(&["  （暂无项目记忆内容）".to_string()]);
                }
            }
        }
        BuiltinCommand::Session => session::picker(app, screen).await,
        BuiltinCommand::Thinking => {
            if let Err(error) = toggle_thinking(app, screen).await {
                app.report_session_error(screen, &error);
                return;
            }
            let state = if app.snapshot.show_thinking {
                "ON"
            } else {
                "OFF"
            };
            let label = format!("  Thinking: {}", state);
            screen.emit(&[label]);
        }
        BuiltinCommand::NoMemory => {
            let enabled = !app.snapshot.use_memory;
            if let Err(error) = app.handle.set_use_memory(enabled).await {
                app.report_session_error(screen, &error);
                return;
            }
            app.sync_snapshot();
            let state = if enabled {
                "ON（记忆注入已启用）"
            } else {
                "OFF（记忆注入已禁用）"
            };
            screen.emit(&[format!("  Memory: {}", state)]);
        }
        BuiltinCommand::Skills => {
            if app.snapshot.skills.is_empty() {
                screen.emit(&["  未发现任何 Skill。".to_string()]);
            } else {
                screen.emit(&[format!(
                    "  Skills ({}): {}",
                    app.snapshot.skills.len(),
                    app.snapshot.skills.join(", ")
                )]);
            }
        }
        BuiltinCommand::Mcp => {
            let status = &app.snapshot.mcp_status;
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
            if let Some(req) = &app.pending_mcp_consent {
                let names = req.servers.join(", ");
                lines.push(format!(
                    "  待信任的项目 MCP：{names}（输入 /mcp trust 立即信任并加载）"
                ));
            }
            screen.emit(&lines);
        }
        BuiltinCommand::Status => {
            app.sync_snapshot();
            let settings = &app.snapshot.settings;
            let backend = &settings.backend;
            let ws = goldbot_core::paths::display_path(&app.snapshot.cwd)
                .to_string_lossy()
                .replace('\\', "/");
            let mode_str = settings.mode.display_name();
            let thinking = backend.thought_level().unwrap_or("fixed").to_uppercase();
            let preview = if app.snapshot.show_thinking {
                "ON"
            } else {
                "OFF"
            };
            let memory = if app.snapshot.use_memory { "ON" } else { "OFF" };
            let images = if app.snapshot.supports_images {
                "支持图片 (F4)"
            } else {
                "仅文本，使用 /model 切换模型"
            };
            screen.emit(&[
                format!("  Workspace:  {}", ws),
                format!("  Session:    {}", app.handle.id()),
                format!("  Backend:    {}", backend.backend_label()),
                format!("  Model:      {}", backend.model_name()),
                format!("  Images:     {images}"),
                format!("  Mode:       {}", mode_str),
                format!("  Thinking:   {}", thinking),
                format!("  Preview:    {}", preview),
                format!("  Memory:     {}", memory),
                format!("  Skills:     {}", app.snapshot.skills.len()),
                format!("  Commands:   {} 可用", command_count(templates(app))),
                format!("  Messages:   {}", app.snapshot.message_count),
            ]);
        }
        BuiltinCommand::Model => {
            enter_model_picker_backend_stage(app, screen);
        }
    }
}

pub(super) fn poll_compaction(app: &mut App, screen: &mut Screen) {
    let Some(rx) = app.pending_compact.as_mut() else {
        return;
    };
    let result = match rx.try_recv() {
        Ok(res) => res,
        Err(oneshot::error::TryRecvError::Empty) => return,
        Err(oneshot::error::TryRecvError::Closed) => Err(SessionError::Storage),
    };
    app.pending_compact = None;
    app.sync_snapshot();
    if let Err(error) = result {
        app.report_session_error(screen, &error);
    }
}

pub(super) async fn toggle_thinking(app: &mut App, screen: &mut Screen) -> SessionResult<()> {
    app.handle.toggle_thinking().await?;
    app.sync_snapshot();
    // 切换预览来源时，不把已缓存的思考内容拼到正文中。
    screen.clear_preview();
    Ok(())
}

pub(super) fn enter_model_picker_backend_stage(app: &mut App, screen: &mut Screen) {
    let providers = app.engine.provider_settings();
    app.model_picker.stage = ModelPickerStage::Backend;
    app.model_picker.pending_backend = None;
    app.model_picker.sel = 0;
    app.model_picker.values = providers
        .iter()
        .map(|p| ModelPickerItem::Choice(p.name.to_string()))
        .collect();
    update_backend_labels(app, screen);
    screen.model_picker_sel = 0;
    clear_input_buffer(app, screen);
    screen.refresh();
}

fn update_backend_labels(app: &mut App, screen: &mut Screen) {
    let providers = app.engine.provider_settings();
    app.model_picker.labels = providers
        .iter()
        .map(|p| format!("{}  ({} 个模型)", p.name, p.models.len()))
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

fn provider_can_refresh(app: &App, backend: &str) -> bool {
    app.engine
        .provider_settings()
        .into_iter()
        .find(|p| p.name == backend)
        .is_some_and(|p| p.can_refresh)
}

fn model_choice_label(entry: &ModelEntry, current_model: &str) -> String {
    let mut label = entry.display_name().to_owned();
    if entry.is_deprecated() {
        label.push_str(" (已废弃)");
    }
    if entry.model == current_model {
        label.push_str("  ✓");
    }
    label
}

fn update_model_choices(
    app: &mut App,
    screen: &mut Screen,
    backend: &str,
    cursor: Option<ModelPickerItem>,
) {
    let catalog = app.engine.catalog();
    let entries: Vec<ModelEntry> = catalog
        .models
        .into_iter()
        .filter(|m| m.provider == backend)
        .collect();
    if entries.is_empty() {
        cancel_model_picker(app, screen);
        return;
    }
    let current_backend = &app.snapshot.settings.backend;
    let current_model = if current_backend.backend_label() == backend {
        current_backend.model_name().to_string()
    } else {
        String::new()
    };
    app.model_picker.labels = entries
        .iter()
        .map(|m| model_choice_label(m, &current_model))
        .collect();
    let can_refresh = provider_can_refresh(app, backend);
    let refreshing = app.model_refresh.is_some();
    let picker = &mut app.model_picker;
    picker.sel = entries
        .iter()
        .position(|m| m.model == current_model)
        .unwrap_or(0);
    picker.values = entries
        .into_iter()
        .map(|m| ModelPickerItem::Choice(m.model))
        .collect();
    if can_refresh {
        let label = if refreshing {
            REFRESHING_MODELS
        } else {
            "刷新模型列表"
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
    if app.model_refresh.is_some() {
        return;
    }
    let Some(backend) = app.model_picker.pending_backend.clone() else {
        return;
    };
    let engine = app.engine.clone();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = engine.refresh_models(&backend).await;
        let _ = tx.send((backend, result));
    });
    app.model_refresh = Some(rx);
    app.model_picker.labels[app.model_picker.sel] = REFRESHING_MODELS.into();
    screen.model_picker_labels = app.model_picker.labels.clone();
    screen.refresh();
}

fn format_refresh_failure_line(backend: &str, error: &anyhow::Error) -> String {
    match refresh_failure_notice(error) {
        Some((_, detail)) => format!("  刷新 {backend} 模型目录失败（内置目录仍可用）：{detail}"),
        None => format!("  刷新 {backend} 模型失败，{error:#}"),
    }
}

pub(super) fn poll_model_refresh(app: &mut App, screen: &mut Screen) {
    let Some(rx) = app.model_refresh.as_mut() else {
        return;
    };
    let result = match rx.try_recv() {
        Ok(res) => Ok(res),
        Err(oneshot::error::TryRecvError::Empty) => return,
        Err(oneshot::error::TryRecvError::Closed) => Err(()),
    };
    app.model_refresh = None;
    let note = match result {
        Ok((backend, Ok(count))) => format!("  {backend} 模型列表已刷新，发现 {count} 个模型。"),
        Ok((backend, Err(error))) => format_refresh_failure_line(&backend, &error),
        Err(()) => "  刷新模型列表的任务意外中止。".into(),
    };
    if app.model_picker.stage == ModelPickerStage::Backend && !app.model_picker.labels.is_empty() {
        update_backend_labels(app, screen);
    } else if app.model_picker.stage == ModelPickerStage::Model
        && let Some(backend) = app.model_picker.pending_backend.clone()
        && provider_can_refresh(app, &backend)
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

fn enter_effort_stage(app: &mut App, screen: &mut Screen, entry: &ModelEntry) {
    let current = if app.snapshot.settings.backend.backend_label() == entry.provider
        && app.snapshot.settings.backend.model_name() == entry.model
    {
        app.snapshot.settings.backend.thought_level()
    } else {
        entry.default_thought_level
    };
    let levels = entry.thought_levels;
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

pub(super) async fn select_model_item(app: &mut App, screen: &mut Screen) {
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
            let Some(entry) = app
                .engine
                .catalog()
                .models
                .into_iter()
                .find(|m| m.provider == backend && m.model == model)
            else {
                cancel_model_picker(app, screen);
                return;
            };
            if effort.is_none() && !entry.thought_levels.is_empty() {
                enter_effort_stage(app, screen, &entry);
            } else {
                apply_model_selection(app, screen, entry, effort).await;
            }
        }
    }
}

/// 选择只影响当前会话，密钥由 `CoreEngine` 统一管理。
async fn apply_model_selection(
    app: &mut App,
    screen: &mut Screen,
    entry: ModelEntry,
    effort: Option<String>,
) {
    if let Err(error) = app.handle.select_catalog_model(&entry.id, effort).await {
        cancel_model_picker(app, screen);
        app.report_session_error(screen, &error);
        return;
    }
    app.sync_snapshot();
    cancel_model_picker(app, screen);
    clear_input_buffer(app, screen);
    let backend = &app.snapshot.settings.backend;
    let mut lines = vec![format!(
        "  已切换至 {} / {}",
        backend.backend_label(),
        backend.model_name()
    )];
    if let Some(effort) = backend.thought_level() {
        lines.push(format!("  思考等级: {effort}"));
    }
    app.pending_api_key_name = None;
    screen.status.clear();
    if !entry.configured {
        let key_name = entry.required_key_name.to_string();
        let env_path = app.engine.data_dir().join(".env");
        app.pending_api_key_name = Some(key_name.clone());
        screen.followup_suggestion = None;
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
    use crossterm::event::{KeyCode, KeyModifiers};
    use goldbot_core::CoreEvent;
    use tokio::sync::oneshot;

    use super::{
        REFRESHING_MODELS, cancel_model_picker, enter_model_picker_model_stage, poll_model_refresh,
        select_model_item, submit_api_key_input,
    };
    use crate::App;
    use crate::ENGINE_TEST_LOCK;
    use crate::ModelPickerItem;
    use crate::ui::input::{handle_key, handle_paste, poll_background_tasks};
    use crate::ui::screen::Screen;

    // 全程持锁：其他测试无法在此期间启动引擎并清空本测试声明的通用供应商。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn model_picker_lists_generic_providers_declared_in_models_toml() {
        use super::enter_model_picker_backend_stage;
        let _guard = ENGINE_TEST_LOCK.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("goldbot-ui-test-gateway-{}", uuid::Uuid::new_v4()));
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("models.toml"),
            r#"
[providers."my-gateway"]
base_url = "https://gateway.invalid/v1"
api_key_env = "MY_GATEWAY_KEY"
models = ["model-a", "model-b"]
context_window_tokens = 32000
"#,
        )
        .unwrap();
        let mut app = App::with_dir(dir).await;
        let mut screen = Screen::new_headless().unwrap();
        enter_model_picker_backend_stage(&mut app, &mut screen);
        assert!(
            app.model_picker
                .labels
                .iter()
                .any(|l| l == "my-gateway  (2 个模型)"),
            "{:?}",
            app.model_picker.labels
        );
        assert!(
            app.model_picker
                .values
                .contains(&ModelPickerItem::Choice("my-gateway".into()))
        );
        enter_model_picker_model_stage(&mut app, &mut screen, "my-gateway");
        assert_eq!(screen.model_picker_labels, ["model-a", "model-b"]);
        assert_eq!(screen.model_picker_sel, 0, "通用供应商没有刷新入口");
        // 服务端思考模式下没有档位阶段，回车直接选中。
        app.model_picker.sel = 1;
        select_model_item(&mut app, &mut screen).await;
        assert_eq!(app.snapshot.settings.model_id(), "my-gateway/model-b");
        assert!(app.model_picker.values.is_empty(), "选中后关闭选择器");
    }

    // 全程持锁：避免其他测试覆盖进程级 models-dev.json 缓存。
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn model_picker_marks_deprecated_models_without_hiding_them() {
        let _guard = ENGINE_TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "goldbot-ui-test-deprecated-{}",
            uuid::Uuid::new_v4()
        ));
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("models-dev.json"),
            r#"{
  "providers": {
    "minimax-cn": {
      "api": "https://api.minimaxi.com/v1",
      "models": {
        "MiniMax-M2.5": { "tool_call": true, "deprecated": true },
        "MiniMax-M2.7": { "tool_call": true, "deprecated": false }
      }
    }
  }
}"#,
        )
        .unwrap();
        let mut app = App::with_dir(dir).await;
        let mut screen = Screen::new_headless().unwrap();
        enter_model_picker_model_stage(&mut app, &mut screen, "MiniMax");

        let deprecated_pos = app
            .model_picker
            .values
            .iter()
            .position(|v| *v == ModelPickerItem::Choice("MiniMax-M2.5".into()))
            .expect("已废弃模型仍应保留在列表中可选");
        assert!(
            app.model_picker.labels[deprecated_pos].contains("(已废弃)"),
            "{:?}",
            app.model_picker.labels
        );

        let active_pos = app
            .model_picker
            .values
            .iter()
            .position(|v| *v == ModelPickerItem::Choice("MiniMax-M2.7".into()))
            .expect("未废弃模型应正常列出");
        assert!(
            !app.model_picker.labels[active_pos].contains("(已废弃)"),
            "{:?}",
            app.model_picker.labels
        );

        // 已废弃模型仍可直接选中。
        app.model_picker.sel = deprecated_pos;
        select_model_item(&mut app, &mut screen).await;
        assert_eq!(app.snapshot.settings.model_id(), "minimax/MiniMax-M2.5");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn model_refresh_is_single_flight_and_does_not_reopen_a_closed_picker() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        let original = app.snapshot.settings.model_id();
        // models.dev 覆盖全部内置供应商，MiMo 之外的选择器也提供刷新入口。
        enter_model_picker_model_stage(&mut app, &mut screen, "GLM");
        assert_eq!(screen.model_picker_labels[0], "刷新模型列表");
        assert_ne!(screen.model_picker_sel, 0);
        enter_model_picker_model_stage(&mut app, &mut screen, "Mimo");
        assert_eq!(screen.model_picker_labels[0], "刷新模型列表");
        assert_ne!(screen.model_picker_sel, 0);

        // 单线程运行时在首次让出执行权前仅启动一次刷新任务。
        app.model_picker.sel = 0;
        select_model_item(&mut app, &mut screen).await;
        select_model_item(&mut app, &mut screen).await;
        assert!(app.model_refresh.is_some());
        assert_eq!(screen.model_picker_labels[0], REFRESHING_MODELS);
        app.model_refresh = None;

        for closed in [false, true] {
            let (tx, rx) = oneshot::channel();
            tx.send(("Mimo".into(), Ok(3))).unwrap();
            app.model_refresh = Some(rx);
            if closed {
                cancel_model_picker(&mut app, &mut screen);
            } else {
                app.model_picker.sel = 2;
            }
            poll_model_refresh(&mut app, &mut screen);
            assert!(app.model_refresh.is_none());
            assert_eq!(screen.model_picker_labels.is_empty(), closed);
            if !closed {
                assert_eq!(screen.model_picker_labels[0], "刷新模型列表");
                assert_eq!(screen.model_picker_sel, 2);
            }
            assert_eq!(app.snapshot.settings.model_id(), original);
        }
    }

    #[tokio::test]
    async fn api_key_input_persists_via_core_engine_into_data_dir_env() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().unwrap();
        app.pending_api_key_name = Some("DEEPSEEK_API_KEY".into());
        submit_api_key_input(
            &mut app,
            &mut screen,
            "DEEPSEEK_API_KEY=\"sk-test-123456\"".into(),
        );
        assert!(app.pending_api_key_name.is_none());
        let env_text = std::fs::read_to_string(app.engine.data_dir().join(".env")).unwrap();
        assert!(env_text.contains("DEEPSEEK_API_KEY=sk-test-123456"));
    }

    #[tokio::test]
    async fn typed_and_pasted_compact_run_in_background_without_submitting_a_turn() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().expect("headless screen");

        for paste in [false, true] {
            if paste {
                handle_paste(&mut app, &mut screen, "/compact");
                assert!(app.cmd_picker.query.is_none());
            } else {
                for c in "/compact".chars() {
                    handle_key(&mut app, &mut screen, KeyCode::Char(c), KeyModifiers::NONE).await;
                }
                assert_eq!(app.cmd_picker.candidates[0], "compact");
            }
            handle_key(&mut app, &mut screen, KeyCode::Enter, KeyModifiers::NONE).await;
            assert!(screen.input.is_empty() && app.cmd_picker.query.is_none());
            assert!(app.pending_compact.is_some());
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while app.pending_compact.is_some() {
                    tokio::task::yield_now().await;
                    poll_background_tasks(&mut app, &mut screen);
                }
            })
            .await
            .expect("独立压缩应返回空闲");
            let mut notice = false;
            while let Ok(event) = app.events.try_recv() {
                match event {
                    CoreEvent::Notice { message, .. } => notice |= message.contains("历史不足"),
                    CoreEvent::ModelStarted | CoreEvent::TurnStarted { .. } => {
                        panic!("/compact 不应启动模型对话")
                    }
                    _ => {}
                }
            }
            assert!(notice, "空会话应提示无需压缩");
            assert!(!app.is_running() && !app.is_compacting());
            assert!(app.handle.history().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn at_file_picker_uses_core_index_for_deep_fuzzy_and_gitignore_rules() {
        let mut app = App::new().await;
        let mut screen = Screen::new_headless().expect("headless screen");
        let root = std::env::temp_dir().join(format!("goldbot-at-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("a/b/c/d/e/f/g/h")).unwrap();
        std::fs::create_dir_all(root.join(".goldbot/worktrees/tree")).unwrap();
        std::fs::write(root.join(".gitignore"), "secret.rs\n").unwrap();
        std::fs::write(root.join("secret.rs"), "").unwrap();
        std::fs::write(root.join(".goldbot/worktrees/tree/CoreMinimal.h"), "").unwrap();
        std::fs::write(root.join("a/b/c/d/e/f/g/h/CoreMinimal.h"), "").unwrap();

        app.snapshot.cwd = goldbot_core::workspace(&root).unwrap();
        app.at_file_search = None;
        super::enter_at_file_mode(&mut app, &mut screen);
        app.at_file.query = Some("cmh".into());
        super::update_at_file_candidates(&mut app, &mut screen, "cmh");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while app.at_file.candidates.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(15));
            super::poll_at_file_results(&mut app, &mut screen);
        }
        assert_eq!(screen.at_file_labels, vec!["a/b/c/d/e/f/g/h/CoreMinimal.h"]);

        app.at_file.query = Some("secret".into());
        super::update_at_file_candidates(&mut app, &mut screen, "secret");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !app.at_file.candidates.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(15));
            super::poll_at_file_results(&mut app, &mut screen);
        }
        assert!(app.at_file.candidates.is_empty());

        app.at_file_search = None;
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn refresh_failure_uses_core_structured_notice_and_preserves_error_chain() {
        let typed = anyhow::Error::new(goldbot_core::ModelRefreshError::Status(503))
            .context("请求上游目录超时");
        let line = super::format_refresh_failure_line("GLM", &typed);
        assert!(line.contains("内置目录仍可用"), "{line}");
        assert!(line.contains("请求上游目录超时"), "{line}");
        assert!(line.contains("503"), "{line}");

        let generic = anyhow::anyhow!("未注册供应商").context("配置检查失败");
        let line = super::format_refresh_failure_line("Demo", &generic);
        assert!(!line.contains("内置目录仍可用"), "{line}");
        assert!(
            line.contains("配置检查失败") && line.contains("未注册供应商"),
            "{line}"
        );
    }
}
