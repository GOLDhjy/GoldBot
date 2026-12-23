mod acp;
mod agent;
mod cli;
mod memory;
mod paths;
mod session;
mod tools;
mod types;
mod ui;
mod update;

use std::{
    io::{self, IsTerminal},
    time::Duration,
};

use agent::{
    executor::{can_compact, perform_manual_compact, refresh_llm_status, sync_context_budget},
    provider::build_http_client,
    react::find_nearest_agents_md,
    runtime::AgentRuntime,
    state::AgentState,
};
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    style::Print,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use session::{Session, SessionManager};
use tools::skills::{Skill, discover_skills};
use types::{AssistMode, SessionSettings};
use ui::input::handle_terminal_events;
use ui::screen::{Screen, format_mcp_status_line, format_skills_status_line};

pub(crate) const KEEP_RECENT_MESSAGES_AFTER_COMPACTION: usize = 18;
pub(crate) const MAX_COMPACTION_SUMMARY_ITEMS: usize = 8;

// ── App ───────────────────────────────────────────────────────────────────────
pub(crate) struct App {
    pub core: AgentState,
    pub quit: bool,
    pub pending_manual_compact: bool,
    pub interjection_mode: bool,
    pub pending_confirm_note: bool,
    pub answering_question: bool,
    pub paste_counter: usize,
    pub paste_chunks: Vec<PasteChunk>,
    /// When Some, input is treated as an API key value for this env var name.
    pub pending_api_key_name: Option<String>,
    pub at_file: AtFilePickerState,
    /// 全量文件路径索引（后台扫描一次，之后内存过滤）
    pub at_file_index: Vec<std::path::PathBuf>,
    /// 后台扫描线程的结果接收端
    pub at_file_index_rx: Option<std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>>,

    pub cmd_picker: CmdPickerState,

    pub model_picker: ModelPickerState,

    /// Session IDs shown in the /Session picker (None = picker not active).
    pub pending_session_list: Option<Vec<String>>,
    pub pending_session_delete: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct PasteChunk {
    pub placeholder: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub(crate) struct AtFileChunk {
    /// The placeholder token inserted into the input, e.g. `@src/main.rs`.
    pub placeholder: String,
    /// Resolved path to the file (relative to workspace).
    pub path: std::path::PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum ModelPickerStage {
    /// 第一级：选择后端（GLM / Kimi / Mimo / DeepSeek / MiniMax）
    #[default]
    Backend,
    /// 第二级：选择具体模型（已知选定的后端 label）
    Model,
    /// 第三级：选择思考等级（仅 GLM 后端）
    Effort,
}

#[derive(Debug, Default)]
pub(crate) struct ModelPickerState {
    pub stage: ModelPickerStage,
    /// 当前页显示的标签列表（第一级=后端名，第二级=模型名，第三级=思考等级）
    pub labels: Vec<String>,
    /// 与 labels 一一对应的原始值（用于逻辑判断）
    pub values: Vec<String>,
    /// 当前高亮索引
    pub sel: usize,
    /// 第一级选定的后端 label（进入第二级后使用）
    pub pending_backend: Option<String>,
    /// 第二级选定的模型名（进入第三级后使用）
    pub pending_model: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct CmdPickerState {
    /// 当 `Some` 时，/ 命令选择器激活；值为 `/` 之后已输入的过滤字符串。
    pub query: Option<String>,
    /// 当前过滤后匹配的命令名列表（用于渲染面板）。
    pub candidates: Vec<String>,
    /// 当前选中的索引。
    pub sel: usize,
}

#[derive(Debug, Default)]
pub(crate) struct AtFilePickerState {
    /// When `Some`, the @ file picker is active; value is the search query after `@`.
    pub query: Option<String>,
    /// Byte position in `screen.input` immediately after the `@` that opened the picker.
    pub at_pos: usize,
    /// Current file candidates matching `query`.
    pub candidates: Vec<std::path::PathBuf>,
    /// Index of the selected candidate in `candidates`.
    pub sel: usize,
    /// Files attached to the current input via @ selection, waiting to be sent with the message.
    pub chunks: Vec<AtFileChunk>,
}

fn terminal_workspace() -> anyhow::Result<std::path::PathBuf> {
    let cwd = std::env::current_dir()?;
    let root = std::env::var_os("GOLDBOT_WORKSPACE").map_or(cwd.clone(), |path| cwd.join(path));
    Ok(session::workspace(&root)?)
}

impl std::ops::Deref for App {
    type Target = AgentState;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
impl std::ops::DerefMut for App {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl App {
    #[cfg(test)]
    fn new() -> Self {
        Self::terminal(terminal_workspace().unwrap(), SessionManager::default()).unwrap()
    }

    fn terminal(workspace: std::path::PathBuf, manager: SessionManager) -> session::Result<Self> {
        let settings = SessionSettings::defaults();
        let (mut mcp_registry, mcp_warnings) = crate::tools::mcp::McpRegistry::from_env();
        mcp_registry.inject_builtin_for_backend(settings.backend.backend_label());
        for warning in mcp_warnings {
            eprintln!("[mcp] {warning}");
        }
        let skills = discover_skills();
        let session = manager.draft(workspace, settings)?;
        Self::for_session(session, skills, mcp_registry)
    }

    fn for_session(
        session: Session,
        skills: Vec<Skill>,
        mcp_registry: tools::mcp::McpRegistry,
    ) -> session::Result<Self> {
        Ok(Self {
            core: AgentState::for_session(session, skills, mcp_registry, false)?,
            quit: false,
            pending_manual_compact: false,
            interjection_mode: false,
            pending_confirm_note: false,
            answering_question: false,
            paste_counter: 0,
            paste_chunks: Vec::new(),
            pending_api_key_name: None,
            at_file: AtFilePickerState::default(),
            at_file_index: Vec::new(),
            at_file_index_rx: None,
            cmd_picker: CmdPickerState::default(),
            model_picker: ModelPickerState::default(),
            pending_session_list: None,
            pending_session_delete: false,
        })
    }
    pub(crate) fn sync_message_queue_labels(&self, screen: &mut Screen) {
        screen.message_queue_labels = self.message_queue.labels();
    }

    pub(crate) fn enqueue_message(&mut self, screen: &mut Screen, text: String) -> usize {
        let len = self.message_queue.push(text);
        self.sync_message_queue_labels(screen);
        len
    }

    pub(crate) fn dequeue_message(&mut self, screen: &mut Screen) -> Option<String> {
        let item = self.message_queue.pop().map(|queued| queued.text);
        self.sync_message_queue_labels(screen);
        item
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn configured_http_client() -> anyhow::Result<reqwest::Client> {
    // 在初始化模型及 HTTP 客户端之前读取用户配置。
    cli::ensure_dot_env();
    let _ = dotenvy::from_path(crate::paths::data_dir().join(".env"));
    build_http_client()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ACP 独占协议管道，不修改控制台、工作目录或解析终端任务参数。
    if cli::is_acp_subcommand() {
        return acp::run(configured_http_client()?).await;
    }

    // 在 Windows 老终端（CMD/PowerShell conhost）里强制 UTF-8 代码页，
    // 否则 ❯ 等 Unicode 字符会显示乱码。
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn SetConsoleOutputCP(wCodePageID: u32) -> i32;
            fn SetConsoleCP(wCodePageID: u32) -> i32;
        }
        unsafe {
            SetConsoleOutputCP(65001);
            SetConsoleCP(65001);
        }
    }

    // `goldbot update` 子命令：按平台执行官方安装脚本自更新，完成后直接退出。
    if cli::is_update_subcommand() {
        update::run()?;
        return Ok(());
    }
    // 清理上次自更新遗留的备份文件（Windows 上运行中的 exe 无法立即删除）。
    update::cleanup_stale_backup();

    let options = cli::parse_cli_args()?;
    let headless = options.prompt.is_some() || std::env::var("GOLDBOT_TASK").is_ok();

    if options.list_sessions {
        // 查询不要求模型密钥，也不创建模板、启动 MCP 或切换进程目录。
        let _ = dotenvy::from_path(crate::paths::data_dir().join(".env"));
        ui::session::list(&SessionManager::default(), &terminal_workspace()?);
        return Ok(());
    }
    let http_client = configured_http_client()?;
    let workspace = terminal_workspace()?;
    let manager = SessionManager::default();
    std::env::set_current_dir(&workspace)?;
    let mut app = App::terminal(workspace, manager)?;
    if let Some(id) = &options.session {
        ui::session::open(&mut app, id)?;
    }
    app.http_client = Some(http_client.clone());

    if !headless {
        enable_raw_mode()?;
        execute!(io::stdout(), EnableBracketedPaste)?;
    }
    let mut screen = if headless {
        Screen::new_headless()?
    } else {
        Screen::new(&app.session)?
    };
    screen.assist_mode = app.assist_mode;
    sync_context_budget(&app, &mut screen);
    if options.session.is_some() && !headless {
        ui::session::replay(&app, &mut screen)?;
    }

    // 显示已读入上下文的 AGENTS.md
    if find_nearest_agents_md(&app.workspace).is_some() {
        screen.emit(&[format!(
            "  {}{}",
            crossterm::style::Stylize::grey("Context  "),
            crossterm::style::Stylize::green("AGENTS.md")
        )]);
    }

    // Display discovered skills below the banner.
    let skill_names: Vec<String> = app.skills.iter().map(|s| s.name.clone()).collect();
    if let Some(line) = format_skills_status_line(&skill_names) {
        screen.emit(&[line]);
    }

    // Start MCP discovery in background; results arrive via channel in run_loop.
    app.discover_model_tools();

    app.use_memory = options.use_memory;
    let run_result = run_loop(
        &mut app,
        &mut screen,
        http_client,
        options.prompt,
        options.yes,
    )
    .await;

    if !headless {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), crossterm::cursor::Show, Print("\r\n"));
    }
    // headless 模式：直接把最终答案打印到 stdout
    if app.non_interactive {
        if let Some(error) = screen.task_error.take() {
            anyhow::bail!(error);
        }
        if let Some(summary) = &app.final_summary {
            println!("{}", ui::events::display_summary(&app, summary));
        }
        if app.verification_failed {
            anyhow::bail!("自动验证未通过");
        }
    }
    run_result
}

async fn run_loop(
    app: &mut App,
    screen: &mut Screen,
    http_client: reqwest::Client,
    initial_task: Option<String>,
    yolo_mode: bool,
) -> anyhow::Result<()> {
    let startup_task = initial_task.or_else(|| std::env::var("GOLDBOT_TASK").ok());
    app.explicit_yes = yolo_mode;
    // -y / --yes 直接进入 Yolo 模式，自动执行非 Block 命令。
    if yolo_mode {
        app.change_settings(screen, |settings| {
            settings.mode = AssistMode::Yolo;
            Ok(())
        })?;
    }
    if let Some(task) = startup_task {
        app.non_interactive = true;
        app.submit_text(screen, task)?;
    }

    let mut runtime = AgentRuntime::new();
    let mut last_spinner_refresh = std::time::Instant::now();

    loop {
        // 更新模型可用的 MCP 函数并显示服务状态
        let mcp_result = app
            .mcp_discovery_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some((registry, warnings)) = mcp_result {
            for w in &warnings {
                screen.emit(&[format!(
                    "  {}",
                    crossterm::style::Stylize::dark_yellow(w.as_str())
                )]);
            }
            app.mcp_registry = registry;
            app.rebuild_system_message();
            // Display result below the banner.
            let status = app.mcp_registry.startup_status();
            if let Some(line) = format_mcp_status_line(&status.ok, &status.failed) {
                screen.emit(&[line]);
            }
            app.mcp_discovery_rx = None;
        }

        // 轮询 @ 文件索引后台扫描结果
        if let Some(rx) = &app.at_file_index_rx {
            if let Ok(index) = rx.try_recv() {
                app.at_file_index = index;
                app.at_file_index_rx = None;
                // @ picker 仍然活跃时，用新索引刷新候选
                if app.at_file.query.is_some() {
                    ui::input::apply_at_file_filter(app, screen);
                }
            }
        }

        runtime.poll(app, screen);

        if app.pending_manual_compact && can_compact(app) {
            perform_manual_compact(app, screen).await;
            app.pending_manual_compact = false;
        }

        // 只在没有工具等待回执时消费排队消息。版本冲突保留终端，用户可以重新打开会话。
        if app.running
            && app.pending_confirm.is_none()
            && app.pending_mcp.is_none()
            && !app.llm_calling
            && !app.shell_task_running
            && !app.subagents.busy()
            && !app.needs_agent_executor
            && let Some(msg) = app.dequeue_message(screen)
            && let Err(error) = app.submit_interjection(screen, &msg)
        {
            app.running = false;
            app.report_session_error(screen, &error);
            screen.emit(&[format!("未发送的补充信息：{msg}")]);
        }

        runtime.advance(app, screen, &http_client).await;

        // 同步运行状态，每 400ms 推进一次 spinner 帧，避免频繁刷屏闪烁
        screen.is_running = app.running;
        if app.running && last_spinner_refresh.elapsed() >= Duration::from_millis(400) {
            screen.spinner_tick = screen.spinner_tick.wrapping_add(1);
            if app.llm_calling {
                refresh_llm_status(app, screen);
            } else {
                screen.refresh_status_only();
            }
            last_spinner_refresh = std::time::Instant::now();
        }

        if !app.non_interactive || io::stdin().is_terminal() {
            handle_terminal_events(app, screen).await?;
        }

        if app.quit
            || (app.non_interactive && (app.final_summary.is_some() || screen.task_error.is_some()))
        {
            runtime.shutdown(app, screen).await;
            // 退出时删除 debug 日志（仅在开启了 GOLDBOT_DEBUG_LOG 时才有该文件）。
            if !std::env::var("GOLDBOT_DEBUG_LOG")
                .unwrap_or_default()
                .is_empty()
            {
                let log_path = crate::paths::data_dir().join("llm_context.log");
                let _ = std::fs::remove_file(&log_path);
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}
