mod acp;
mod cli;
mod ui;
mod update;

use std::{
    collections::HashMap,
    io::{self, IsTerminal},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    style::Print,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use goldbot_core::{
    AgentEvent, ApprovalKind, ApprovalRequest, AssistMode, CoreConfig, CoreEngine, EventReceiver,
    McpConsentRequest, OpenSessionRequest, OpenedSession, PageRequest, QuestionRequest,
    SessionError, SessionFilter, SessionHandle, SessionResult, SessionSnapshot, workspace,
};
use tokio::sync::oneshot;

use ui::input::handle_terminal_events;
use ui::screen::{Screen, format_skills_status_line};

type CompactResult = SessionResult<Option<(String, usize)>>;

// ── App ───────────────────────────────────────────────────────────────────────
pub(crate) struct App {
    pub engine: CoreEngine,
    pub handle: SessionHandle,
    pub events: EventReceiver,
    pub snapshot: SessionSnapshot,
    pub headless: bool,
    pub explicit_yes: bool,
    pub quit: bool,
    pub interjection_mode: bool,
    pub pending_confirm_note: bool,
    pub answering_question: bool,
    pub paste_counter: usize,
    pub paste_chunks: Vec<PasteChunk>,
    /// When Some, input is treated as an API key value for this env var name.
    pub pending_api_key_name: Option<String>,
    pub at_file: AtFilePickerState,
    /// 复用核心的后台工作区文件索引与模糊匹配会话（按需启动并随工作区复用）。
    pub at_file_search: Option<(
        goldbot_core::WorkspaceSearchHandle,
        goldbot_core::WorkspaceSearchReceiver,
    )>,

    pub cmd_picker: CmdPickerState,

    pub model_picker: ModelPickerState,
    /// 通过 CoreEngine 发起的单飞后台模型目录刷新任务。
    pub model_refresh: Option<oneshot::Receiver<(String, anyhow::Result<usize>)>>,
    /// 后台可取消的手动上下文压缩任务（按 Esc 调用 `handle.cancel_turn()` 中断）。
    pub pending_compact: Option<oneshot::Receiver<CompactResult>>,

    pub pending_approval: Option<ApprovalRequest>,
    pub pending_live_question: Option<QuestionRequest>,
    pub pending_mcp_consent: Option<McpConsentRequest>,

    /// Session IDs shown in the /Session picker (None = picker not active).
    pub pending_session_list: Option<Vec<String>>,
    pub pending_session_delete: bool,
    pub mcp_status_announced: bool,

    // 用于终端渲染、耗时展示与 Ctrl+D 折叠的轮次本地视图状态
    pub task: String,
    pub task_events: Vec<AgentEvent>,
    pub turn_assistant_text: String,
    pub final_summary: Option<String>,
    pub turn_finished: bool,
    pub llm_calling: bool,
    pub task_started_at: Option<Instant>,
    pub last_task_elapsed: Option<Duration>,
    pub last_retry_status: Option<String>,
    pub active_tools: HashMap<String, String>,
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
    pub path: PathBuf,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum ModelPickerStage {
    /// 第一级：选择后端（GLM / Kimi / Mimo / DeepSeek / MiniMax）
    #[default]
    Backend,
    /// 第二级：选择具体模型（已知选定的后端 label）
    Model,
    /// 第三级：选择思考等级（支持时）
    Effort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelPickerItem {
    Choice(String),
    Refresh,
}

#[derive(Debug, Default)]
pub(crate) struct ModelPickerState {
    pub stage: ModelPickerStage,
    /// 当前页显示的标签列表（第一级=后端名，第二级=模型名，第三级=思考等级）
    pub labels: Vec<String>,
    /// 与 labels 一一对应，刷新操作不占用模型 ID。
    pub values: Vec<ModelPickerItem>,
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
    pub candidates: Vec<PathBuf>,
    /// Index of the selected candidate in `candidates`.
    pub sel: usize,
    /// Files attached to the current input via @ selection, waiting to be sent with the message.
    pub chunks: Vec<AtFileChunk>,
}

fn terminal_workspace() -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let root = std::env::var_os("GOLDBOT_WORKSPACE").map_or(cwd.clone(), |path| cwd.join(path));
    Ok(workspace(&root)?)
}

/// 模型目录（含 `models.toml` 声明的通用供应商）是进程级状态。测试在启动引擎时持锁，
/// 需要跨 `await` 保留目录的测试则全程持锁，避免并行测试互相清空。
#[cfg(test)]
pub(crate) static ENGINE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl App {
    // 锁在引擎构造期间跨越 await；测试运行在单线程运行时，等待期间不会死锁。
    #[cfg(test)]
    #[allow(clippy::await_holding_lock)]
    pub(crate) async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("goldbot-ui-test-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&dir);
        let _guard = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self::with_dir(dir).await
    }

    /// 调用方可预先在 `dir/data` 写入 `models.toml` 等本机配置；不持测试锁。
    #[cfg(test)]
    pub(crate) async fn with_dir(dir: std::path::PathBuf) -> Self {
        let cwd = workspace(&dir).unwrap();
        let engine = CoreEngine::with_runtime(
            CoreConfig::with_data_dir(dir.join("data")),
            tokio::runtime::Handle::current(),
        )
        .unwrap()
        .without_user_mcp();
        let req = OpenSessionRequest::terminal(cwd, false, false);
        let opened = engine.create_session(req).await.unwrap();
        Self::from_opened(engine, opened, false, false)
    }

    pub(crate) fn from_opened(
        engine: CoreEngine,
        opened: OpenedSession,
        headless: bool,
        explicit_yes: bool,
    ) -> Self {
        Self {
            engine,
            handle: opened.handle,
            events: opened.events,
            snapshot: opened.snapshot,
            headless,
            explicit_yes,
            quit: false,
            interjection_mode: false,
            pending_confirm_note: false,
            answering_question: false,
            paste_counter: 0,
            paste_chunks: Vec::new(),
            pending_api_key_name: None,
            at_file: AtFilePickerState::default(),
            at_file_search: None,
            cmd_picker: CmdPickerState::default(),
            model_picker: ModelPickerState::default(),
            model_refresh: None,
            pending_compact: None,
            pending_approval: None,
            pending_live_question: None,
            pending_mcp_consent: None,
            pending_session_list: None,
            pending_session_delete: false,
            mcp_status_announced: false,
            task: String::new(),
            task_events: Vec::new(),
            turn_assistant_text: String::new(),
            final_summary: None,
            turn_finished: false,
            llm_calling: false,
            task_started_at: None,
            last_task_elapsed: None,
            last_retry_status: None,
            active_tools: HashMap::new(),
        }
    }

    pub(crate) fn open_request(&self) -> OpenSessionRequest {
        OpenSessionRequest::terminal(self.snapshot.cwd.clone(), self.headless, self.explicit_yes)
    }

    pub(crate) fn sync_snapshot(&mut self) {
        self.snapshot = self.handle.snapshot();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.snapshot.running || self.pending_compact.is_some()
    }

    pub(crate) fn is_compacting(&self) -> bool {
        self.snapshot.compacting || self.pending_compact.is_some()
    }

    pub(crate) fn ensure_idle(&mut self) -> SessionResult<()> {
        self.sync_snapshot();
        if self.is_running() {
            return Err(SessionError::Busy);
        }
        Ok(())
    }

    pub(crate) fn can_interrupt(&self) -> bool {
        (self.is_compacting() || self.snapshot.running)
            && self.pending_approval.is_none()
            && self.pending_live_question.is_none()
    }

    pub(crate) fn has_pending_question(&self) -> bool {
        self.pending_live_question.is_some() || self.snapshot.pending_question.is_some()
    }

    pub(crate) fn is_create_mcp_approval(&self) -> bool {
        matches!(
            self.pending_approval.as_ref().map(|r| &r.kind),
            Some(ApprovalKind::CreateMcp { .. })
        )
    }

    pub(crate) fn report_session_error(&self, screen: &mut Screen, error: &SessionError) {
        let message = format!("会话操作失败，{error}");
        if self.headless {
            screen.task_error.get_or_insert(message);
        } else {
            screen.emit(&[message]);
        }
    }

    pub(crate) fn replace_opened(&mut self, opened: OpenedSession) {
        self.handle = opened.handle;
        self.events = opened.events;
        self.snapshot = opened.snapshot;
        self.pending_approval = None;
        self.pending_live_question = None;
        self.pending_mcp_consent = None;
        self.pending_compact = None;
        self.mcp_status_announced = false;
        self.task.clear();
        self.task_events.clear();
        self.turn_assistant_text.clear();
        self.final_summary = None;
        self.turn_finished = false;
        self.llm_calling = false;
        self.task_started_at = None;
        self.last_task_elapsed = None;
        self.last_retry_status = None;
        self.active_tools.clear();
    }

    pub(crate) fn drain_events(&mut self, screen: &mut Screen) {
        while let Ok(event) = self.events.try_recv() {
            ui::events::handle_core_event(self, screen, event);
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    fn enable() -> anyhow::Result<Self> {
        enable_raw_mode()?;
        let guard = Self { active: true };
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(guard)
    }

    fn inactive() -> Self {
        Self { active: false }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), crossterm::cursor::Show, Print("\r\n"));
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // ACP 独占协议管道，不修改控制台、工作目录或解析终端任务参数。
    if cli::is_acp_subcommand() {
        cli::ensure_dot_env();
        return acp::run().await;
    }

    if std::env::args_os().nth(1).is_some_and(|arg| arg == "gui") {
        return cli::launch_desktop();
    }
    if let Some(arg) = std::env::args_os().nth(1) {
        if arg == "--version" || arg == "-V" {
            println!("GoldBot {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        if arg == "--help" || arg == "-h" {
            cli::print_help();
            return Ok(());
        }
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

    if options.list_sessions {
        // 查询不要求模型密钥，也不创建模板、启动 MCP 或切换进程目录。
        let engine =
            CoreEngine::with_runtime(CoreConfig::default(), tokio::runtime::Handle::current())?;
        let cwd = terminal_workspace()?;
        let page = engine
            .list_sessions(SessionFilter { cwd: Some(cwd) }, PageRequest::default())
            .await?;
        ui::session::print_list(&page.sessions);
        return Ok(());
    }

    cli::ensure_dot_env();
    let engine =
        CoreEngine::with_runtime(CoreConfig::default(), tokio::runtime::Handle::current())?;
    let startup_task = options
        .prompt
        .or_else(|| std::env::var("GOLDBOT_TASK").ok());
    let headless = startup_task.is_some();
    let cwd = terminal_workspace()?;
    std::env::set_current_dir(&cwd)?;

    let mut req = OpenSessionRequest::terminal(cwd, headless, options.yes);
    if options.yes {
        req = req.with_settings_override(Arc::new(|settings| {
            settings.mode = AssistMode::Yolo;
        }));
    }
    let opened = match &options.session {
        Some(id) => engine.open_session(id.clone(), req).await?,
        None => engine.create_session(req).await?,
    };
    if options.use_memory {
        opened.handle.set_use_memory(true).await?;
    }
    let mut app = App::from_opened(engine, opened, headless, options.yes);
    app.sync_snapshot();

    let raw_mode = if !headless {
        RawModeGuard::enable()?
    } else {
        RawModeGuard::inactive()
    };
    let mut screen = if headless {
        Screen::new_headless()?
    } else {
        Screen::new(&app.snapshot)?
    };
    screen.assist_mode = app.snapshot.settings.mode;
    ui::events::sync_context_usage(&app.snapshot, &mut screen);
    if options.session.is_some() && !headless {
        ui::session::replay(&app, &mut screen).await?;
    }

    // 显示已读入上下文的 AGENTS.md
    if goldbot_core::has_project_agents_md(&app.snapshot.cwd) {
        screen.emit(&[format!(
            "  {}{}",
            crossterm::style::Stylize::grey("Context  "),
            crossterm::style::Stylize::green("AGENTS.md")
        )]);
    }

    // Display discovered skills below the banner.
    if let Some(line) = format_skills_status_line(&app.snapshot.skills) {
        screen.emit(&[line]);
    }

    // 先消费启动阶段已入队的告警与待信任项目 MCP 提示。
    app.drain_events(&mut screen);

    let run_result = run_loop(&mut app, &mut screen, startup_task).await;

    drop(raw_mode);
    app.engine.shutdown().await;
    app.sync_snapshot();

    // headless 模式：直接把最终答案打印到 stdout
    if app.headless {
        if let Some(error) = screen.task_error.take() {
            anyhow::bail!(error);
        }
        if let Some(summary) = &app.final_summary {
            println!("{}", ui::events::display_summary(&app, summary));
        }
        if app.snapshot.verification_failed {
            anyhow::bail!("自动验证未通过");
        }
    }
    run_result
}

async fn run_loop(
    app: &mut App,
    screen: &mut Screen,
    initial_task: Option<String>,
) -> anyhow::Result<()> {
    if let Some(task) = initial_task
        && let Err(error) = app.handle.submit_text(task).await
    {
        app.report_session_error(screen, &error);
    }

    let mut last_spinner_refresh = Instant::now();

    loop {
        app.drain_events(screen);
        ui::input::poll_background_tasks(app, screen);

        // 同步运行状态，每 400ms 推进一次 spinner 帧，避免频繁刷屏闪烁
        let busy = app.is_running();
        screen.is_running = busy;
        if busy && last_spinner_refresh.elapsed() >= Duration::from_millis(400) {
            screen.spinner_tick = screen.spinner_tick.wrapping_add(1);
            if app.llm_calling {
                ui::events::refresh_llm_status(app, screen);
            } else {
                screen.refresh_status_only();
            }
            last_spinner_refresh = Instant::now();
        }

        if !app.headless || io::stdin().is_terminal() {
            handle_terminal_events(app, screen).await?;
        }

        if app.quit || (app.headless && (app.turn_finished || screen.task_error.is_some())) {
            app.engine.shutdown().await;
            app.drain_events(screen);
            // 退出时删除 debug 日志（仅在开启了 GOLDBOT_DEBUG_LOG 时才有该文件）。
            if !std::env::var("GOLDBOT_DEBUG_LOG")
                .unwrap_or_default()
                .is_empty()
            {
                let log_path = goldbot_core::paths::data_dir().join("llm_context.log");
                let _ = std::fs::remove_file(&log_path);
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    Ok(())
}
