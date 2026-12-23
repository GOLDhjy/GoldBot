mod acp;
mod agent;
mod cli;
mod consensus;
mod memory;
mod paths;
mod session;
mod tools;
mod types;
mod ui;
mod update;

use std::{
    io::{self, IsTerminal},
    sync::Arc,
    time::Duration,
};

use agent::{
    executor::{
        ShellExecResult, perform_manual_compact, refresh_llm_status,
        should_run_pending_manual_compact, sync_context_budget,
    },
    provider::{LlmBackend, Message, build_http_client},
    react::{build_system_prompt, build_workspace_context, find_nearest_agents_md},
    runtime::{AgentRuntime, ClientRun},
    sub_agent::SubAgents,
};
use crossterm::{
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
    style::Print,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use memory::project::ProjectStore;
use session::{Session, SessionManager};
use tools::command::{Command as UserCommand, discover_commands};
use tools::skills::{Skill, discover_skills, skills_system_prompt};
use types::{AssistMode, Event, InputQueue, Mode, SessionSettings};
use ui::ge::drain_ge_events;
use ui::input::handle_terminal_events;
use ui::screen::{Screen, format_mcp_status_line, format_skills_status_line};

pub(crate) const KEEP_RECENT_MESSAGES_AFTER_COMPACTION: usize = 18;
pub(crate) const MAX_COMPACTION_SUMMARY_ITEMS: usize = 8;

// ── App ───────────────────────────────────────────────────────────────────────
pub(crate) struct App {
    /// 当前工作区会话。不同入口只持有各自的运行时和展示状态。
    pub session: Session,
    pub project: ProjectStore,
    pub external: bool,
    /// 外部客户端使用独立事件流和取消信号，不读写终端。
    pub client_run: Option<ClientRun>,
    /// 发给 LLM 的协议级对话轨迹。
    /// 这里保存用户/assistant 原始消息，以及 synthetic 的 tool result 回灌消息。
    pub messages: Vec<Message>,
    pub task: String,
    pub(crate) engine: agent::engine::ReactEngine,
    pub file_edits: tools::file_edits::FileEdits,
    pub verification: agent::verification::Verification,
    /// 只有用户显式传入 -y 才允许无交互执行项目自定义验证命令。
    pub explicit_yes: bool,
    pub verification_failed: bool,
    pub llm_calling: bool,
    /// Start time of the current in-flight LLM request (for status elapsed display).
    pub llm_call_started_at: Option<std::time::Instant>,
    /// Start time of the current task (persists across multiple LLM/tool rounds until final).
    pub task_started_at: Option<std::time::Instant>,
    /// Total elapsed time of the last finished task, for post-final UI display.
    pub last_task_elapsed: Option<std::time::Duration>,
    pub llm_stream_preview: String,
    pub llm_preview_shown: String,
    pub needs_agent_executor: bool,
    pub shell_task_running: bool,
    pub shell_exec_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ShellExecResult>>,
    pub web_search_pending: bool,
    pub subagents: SubAgents,
    /// 当前轮次的工具和子任务只观察该会话的取消信号。
    pub turn_cancel: session::TurnCancel,
    /// User pressed Esc to stop the active LLM loop; run_loop should abort the in-flight worker.
    pub interrupt_llm_loop_requested: bool,
    /// Next normal user input should be sent as an in-conversation interjection, not a new task.
    pub interjection_mode: bool,
    pub running: bool,
    pub quit: bool,
    pub pending_confirm: Option<String>,
    /// 等待本地用户批准的 MCP 启动配置，仅保存在内存中。
    pub pending_mcp: Option<serde_json::Value>,
    pub pending_confirm_note: bool,
    /// 当前阶段摘要。
    /// 可由 LLM 的 `phase` 工具显式设置，也可由运行时自动生成用于中间进度展示。
    pub current_phase_summary: Option<String>,
    /// 当前任务的展示事件日志，仅供 TUI 渲染。
    /// 这里允许折叠、美化、压缩，绝不能作为 LLM 上下文来源。
    pub task_events: Vec<Event>,
    pub final_summary: Option<String>,
    pub task_collapsed: bool,
    pub show_thinking: bool,
    pub paste_counter: usize,
    pub paste_chunks: Vec<PasteChunk>,
    /// Pending question from LLM: (question text, raw options vec).
    pub pending_question: Option<(String, Vec<String>)>,
    /// True when user is typing a free-text answer to a question/plan supplement.
    pub answering_question: bool,
    /// When Some, input is treated as an API key value for this env var name.
    pub pending_api_key_name: Option<String>,
    pub message_queue: InputQueue,
    pub mcp_registry: crate::tools::mcp::McpRegistry,
    pub mcp_discovery_rx:
        Option<std::sync::mpsc::Receiver<(crate::tools::mcp::McpRegistry, Vec<String>)>>,
    pub skills: Vec<Skill>,
    /// 工具定义独立于提示词，在工作区或后端变化时刷新。
    pub llm_tools: Arc<[serde_json::Value]>,
    /// 基础提示词包含当前可用的技能列表。
    pub base_prompt: String,
    pub mode: Mode,
    pub assist_mode: AssistMode,
    pub workspace: std::path::PathBuf,
    pub backend: LlmBackend,
    pub ge_agent: Option<crate::consensus::subagent::GeSubagent>,
    pub todo_items: Vec<crate::types::TodoItem>,
    /// True when launched with -p: auto-quit after task finishes, print final_summary to stdout.
    pub headless: bool,
    pub headless_error: Option<String>,
    /// True when memory injection is enabled (-M/--memory flag or /memory command toggle).
    pub use_memory: bool,

    /// 覆盖 UserTask 事件的 TUI 显示文本（命令展开时显示占位符而非完整内容）。
    pub task_display_override: Option<String>,

    // ── @ file picker ──────────────────────────────────────────────────────────
    pub at_file: AtFilePickerState,
    /// 全量文件路径索引（后台扫描一次，之后内存过滤）
    pub at_file_index: Vec<std::path::PathBuf>,
    /// 后台扫描线程的结果接收端
    pub at_file_index_rx: Option<std::sync::mpsc::Receiver<Vec<std::path::PathBuf>>>,

    // ── / command picker ───────────────────────────────────────────────────────
    /// 用户通过 COMMAND.md 自定义的命令列表（启动时加载一次）。
    pub user_commands: Vec<UserCommand>,
    pub cmd_picker: CmdPickerState,

    // ── /model picker ──────────────────────────────────────────────────────────
    pub model_picker: ModelPickerState,

    // ── /Session picker ────────────────────────────────────────────────────────
    /// Session IDs shown in the /Session picker (None = picker not active).
    pub pending_session_list: Option<Vec<String>>,
    pub pending_session_delete: bool,
    pub previous_effort: Option<&'static str>,

    pub total_usage: crate::agent::provider::Usage,
    /// 主代理和所有子代理共享 HTTP 连接池。
    pub http_client: Option<reqwest::Client>,
    /// 用户通过 /compact 命令请求手动压缩
    pub pending_manual_compact: bool,
    /// 当前任务内已加载的 skill 完整内容列表。
    /// 新任务开始时清空，每次成功加载技能时追加，
    /// 派发 Sub-Agent 时注入到子代理初始上下文，确保 skill 上下文不丢失。
    pub active_skill_contents: Vec<String>,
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
    /// 用户选中模板命令后暂存的 (占位符, 模板内容)，提交时把占位符替换成内容。
    pub pending_template: Option<(String, String)>,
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

impl App {
    #[cfg(test)]
    fn new() -> Self {
        Self::terminal(terminal_workspace().unwrap(), SessionManager::default()).unwrap()
    }

    fn terminal(workspace: std::path::PathBuf, manager: SessionManager) -> session::Result<Self> {
        let mut settings = SessionSettings::defaults();
        settings.mode = AssistMode::default();
        let (mut mcp_registry, mcp_warnings) = crate::tools::mcp::McpRegistry::from_env();
        mcp_registry.inject_builtin_for_backend(settings.backend.backend_label());
        for warning in mcp_warnings {
            eprintln!("[mcp] {warning}");
        }
        let skills = discover_skills();
        let session = manager.draft(workspace, settings)?;
        Self::for_session(session, skills, mcp_registry, false)
    }

    fn for_session(
        session: Session,
        skills: Vec<Skill>,
        mcp_registry: tools::mcp::McpRegistry,
        external: bool,
    ) -> session::Result<Self> {
        let workspace = session.cwd().to_owned();
        let project = ProjectStore::new(session.manager.data_dir(), &workspace);
        let SessionSettings { backend, mode } = session.settings();
        let thinking = backend.thought_level() != Some("off");
        let skills_section = skills_system_prompt(&skills);
        let mut base_prompt = if external {
            agent::react::build_client_system_prompt()
        } else {
            build_system_prompt()
        };
        base_prompt.push_str(&skills_section);

        let mut app = Self {
            session,
            project,
            external,
            client_run: None,
            // 先预留系统消息，入口确定工作区的读取范围后再加载项目指令。
            messages: vec![Message::system(String::new())],

            task: String::new(),
            engine: Default::default(),
            file_edits: Default::default(),
            verification: Default::default(),
            explicit_yes: false,
            verification_failed: false,
            llm_calling: false,
            llm_call_started_at: None,
            task_started_at: None,
            last_task_elapsed: None,
            llm_stream_preview: String::new(),
            llm_preview_shown: String::new(),
            needs_agent_executor: false,
            shell_task_running: false,
            shell_exec_rx: None,
            web_search_pending: false,
            subagents: SubAgents::default(),
            turn_cancel: session::TurnCancel::default(),
            interrupt_llm_loop_requested: false,
            interjection_mode: false,
            running: false,
            quit: false,
            pending_confirm: None,
            pending_mcp: None,

            pending_confirm_note: false,
            current_phase_summary: None,
            task_events: Vec::new(),
            final_summary: None,
            task_collapsed: false,
            show_thinking: thinking,
            paste_counter: 0,
            paste_chunks: Vec::new(),
            pending_question: None,
            answering_question: false,
            pending_api_key_name: None,
            message_queue: InputQueue::default(),
            mcp_registry,
            mcp_discovery_rx: None,
            skills,
            base_prompt,
            llm_tools: Arc::default(),
            mode: Mode::Normal,
            assist_mode: mode,
            workspace,
            ge_agent: None,
            todo_items: Vec::new(),
            backend,
            headless: false,
            headless_error: None,
            use_memory: false,
            task_display_override: None,
            at_file: AtFilePickerState::default(),
            at_file_index: Vec::new(),
            at_file_index_rx: None,
            user_commands: Vec::new(),
            cmd_picker: CmdPickerState::default(),
            model_picker: ModelPickerState::default(),
            pending_session_list: None,
            pending_session_delete: false,
            previous_effort: None,
            total_usage: Default::default(),
            http_client: None,
            pending_manual_compact: false,
            active_skill_contents: Vec::new(),
        };
        app.restore_context()?;
        Ok(app)
    }
    pub(crate) fn refresh_model_tools(&mut self) {
        self.mcp_registry
            .inject_builtin_for_backend(self.backend.backend_label());
        self.rebuild_system_message();
        self.mcp_discovery_rx = None;
        if self.http_client.is_some() {
            self.discover_model_tools();
        }
    }

    fn discover_model_tools(&mut self) {
        if self.mcp_registry.has_servers() {
            let registry = self.mcp_registry.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(registry.run_discovery());
            });
            self.mcp_discovery_rx = Some(rx);
        }
    }

    /// 同步模型可用的工具和工作区上下文。
    pub(crate) fn rebuild_system_message(&mut self) {
        let tools = agent::react::model_tools(self.external, &self.mcp_registry);
        self.engine.set_tools(&tools);
        self.llm_tools = tools.into();
        let system = &self.base_prompt;
        let context = if self.external {
            agent::react::build_client_context(&self.workspace, self.assist_mode)
        } else {
            build_workspace_context(&self.workspace, self.assist_mode, &self.project)
        };
        if let Some(msg) = self.messages.first_mut() {
            msg.content = format!("{system}\n\n{context}");
        }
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

    pub(crate) fn clear_message_queue(&mut self, screen: &mut Screen) {
        self.message_queue.clear();
        self.sync_message_queue_labels(screen);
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

    // Discover user-defined slash commands.
    app.user_commands = discover_commands();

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
    if app.headless {
        if let Some(error) = app.headless_error {
            anyhow::bail!(error);
        }
        if let Some(summary) = &app.final_summary {
            println!("{summary}");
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
        app.headless = true;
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

        drain_ge_events(app, screen);

        if should_run_pending_manual_compact(app) {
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

        if !app.headless || io::stdin().is_terminal() {
            handle_terminal_events(app, screen).await?;
        }

        if app.quit {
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
