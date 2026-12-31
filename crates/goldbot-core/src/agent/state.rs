//! 每个活动会话独占一份执行状态。宿主负责输入控件、渲染和传输。

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    agent::{
        self,
        profile::HostProfile,
        provider::{LlmBackend, Message},
        react::{build_system_prompt, build_workspace_context},
        runtime::ClientRun,
        sub_agent::SubAgents,
        tool_runner::ShellExecResult,
    },
    cancel::TurnCancel,
    memory::project::ProjectStore,
    session::{self, Session},
    tools::{
        self,
        command::{Command as UserCommand, discover_commands},
        skills::{Skill, discover_skills_in, skills_system_prompt},
    },
    types::{AgentEvent, AssistMode, Question, SessionSettings},
};

pub struct AgentState {
    /// 当前工作区会话。不同入口只持有各自的运行时和展示状态。
    pub(crate) session: Session,
    pub(super) project: ProjectStore,
    pub(crate) profile: HostProfile,
    /// 外部客户端使用独立事件流和取消信号，不读写终端。
    pub(super) client_run: Option<ClientRun>,
    /// 只标识当前内存中的请求边界，不复制模型消息、附件或凭据。
    pub(crate) model_retry: Option<crate::ModelRetry>,
    /// 仅当前活动会话记住的工具授权，重新打开会话时重置。
    pub(super) approvals: agent::approval::Approvals,
    /// 发给 LLM 的协议级对话轨迹。
    /// 这里保存用户/assistant 原始消息，以及 synthetic 的 tool result 回灌消息。
    pub(crate) messages: Vec<Message>,
    pub(super) task: String,
    pub(super) engine: agent::engine::ReactEngine,
    pub(super) file_edits: tools::file_edits::FileEdits,
    /// 审批、后台工具和子任务等待期间，保留同一条回复尚未执行的调用。
    pub(super) batch: agent::batch::ToolBatch,
    pub(super) verification: agent::verification::Verification,
    /// 只有用户显式传入 -y 才允许无交互执行项目自定义验证命令。
    pub(super) explicit_yes: bool,
    pub(crate) verification_failed: bool,
    pub(super) llm_calling: bool,
    /// 当前模型请求的开始时间。
    pub(super) llm_call_started_at: Option<std::time::Instant>,
    /// 当前任务的开始时间，跨多轮模型和工具调用。
    pub(super) task_started_at: Option<std::time::Instant>,
    /// 上一任务的总耗时。
    pub(super) last_task_elapsed: Option<std::time::Duration>,
    pub(super) needs_agent_executor: bool,
    pub(super) compacting: bool,
    pub(super) shell_task_running: bool,
    pub(super) shell_exec_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ShellExecResult>>,
    pub(super) buffered_shell: Option<ShellExecResult>,
    pub(super) shell_preview_rx: Option<tokio::sync::watch::Receiver<String>>,
    pub(super) buffered_preview: Option<String>,
    pub(super) web_search_pending: bool,
    pub(super) subagents: SubAgents,
    /// 当前轮次的工具和子任务只观察该会话的取消信号。
    pub(super) turn_cancel: TurnCancel,
    /// 下次轮询中断当前任务并丢弃已经排队的模型回复。
    pub(super) interrupt_llm_loop_requested: bool,
    pub(super) running: bool,
    pub(super) pending_confirm: Option<String>,
    /// 等待本地用户批准的 MCP 启动配置，仅保存在内存中。
    pub(super) pending_mcp: Option<serde_json::Value>,
    /// 当前阶段摘要，由运行时根据模型随工具调用附带的文字自动生成，仅用于中间进度展示。
    pub(super) current_phase_summary: Option<String>,
    /// 已完成的任务事件供宿主查看详情。
    /// 模型上下文只从独立消息记录恢复。
    pub(super) task_events: Vec<AgentEvent>,
    pub(super) final_summary: Option<String>,
    /// 本轮最终答复末尾顺带预测的下一条用户输入，仅保存在当前活动会话内存中。
    pub(crate) followup_suggestion: Option<String>,
    pub(crate) show_thinking: bool,
    /// 待回答的问题。
    pub(crate) pending_question: Option<Question>,
    pub(super) message_queue: VecDeque<String>,
    pub(super) pending_manual_compact: bool,
    pub(crate) mcp_registry: crate::tools::mcp::McpRegistry,
    pub(crate) discovery: tools::mcp::Discovery,
    pub(super) mcp_discovery_rx: Option<
        std::sync::mpsc::Receiver<(
            crate::tools::mcp::McpRegistry,
            Vec<crate::tools::mcp::McpDiscoveryWarning>,
        )>,
    >,
    pub(crate) skills: Vec<Skill>,
    /// 工具定义独立于提示词，在工作区或后端变化时刷新。
    pub(super) llm_tools: Arc<[serde_json::Value]>,
    /// 基础提示词包含当前可用的技能列表。
    pub(super) base_prompt: String,
    pub(super) assist_mode: AssistMode,
    pub(crate) workspace: std::path::PathBuf,
    pub(crate) additional_directories: tools::AdditionalDirectories,
    pub(super) system_prompt_append: String,
    pub(super) backend: LlmBackend,
    pub(crate) todo_items: Vec<crate::types::TodoItem>,
    /// 是否在用户消息中注入项目记忆。
    pub(crate) use_memory: Arc<AtomicBool>,

    /// 用户通过 COMMAND.md 自定义的命令列表（启动时加载一次）。
    pub(crate) user_commands: Vec<UserCommand>,
    pub(super) previous_effort: Option<&'static str>,

    pub(crate) total_usage: crate::agent::provider::Usage,
    /// 主代理和所有子代理共享 HTTP 连接池。
    pub(super) http_client: Option<reqwest::Client>,
    /// 当前任务内已加载的 skill 完整内容列表。
    /// 新任务开始时清空，每次成功加载技能时追加，
    /// 派发 Sub-Agent 时注入到子代理初始上下文，确保 skill 上下文不丢失。
    pub(super) active_skill_contents: Vec<String>,
}
impl AgentState {
    pub(crate) fn resumable_workers(&self) -> Vec<String> {
        self.subagents.manager.resumable_workers()
    }

    pub fn for_session(
        session: Session,
        mcp_registry: tools::mcp::McpRegistry,
        profile: HostProfile,
    ) -> session::Result<Self> {
        let workspace = session.cwd().to_owned();
        let project = ProjectStore::new(session.manager.data_dir(), &workspace);
        let SessionSettings { backend, mode } = session.settings();
        let thinking = backend.thought_level() != Some("off");
        let skills = discover_skills_in(&workspace, profile.policy().project_scope);
        let skills_section = skills_system_prompt(&skills);
        let user_commands = discover_commands(&skills);
        let mut base_prompt = build_system_prompt(profile.policy());
        base_prompt.push_str(&skills_section);

        let mut app = Self {
            session,
            project,
            profile,
            client_run: None,
            model_retry: None,
            approvals: Default::default(),
            // 先预留系统消息，入口确定工作区的读取范围后再加载项目指令。
            messages: vec![Message::system(String::new())],

            task: String::new(),
            engine: Default::default(),
            file_edits: Default::default(),
            batch: Default::default(),
            verification: Default::default(),
            explicit_yes: false,
            verification_failed: false,
            llm_calling: false,
            llm_call_started_at: None,
            task_started_at: None,
            last_task_elapsed: None,
            needs_agent_executor: false,
            compacting: false,
            shell_task_running: false,
            shell_exec_rx: None,
            buffered_shell: None,
            shell_preview_rx: None,
            buffered_preview: None,
            web_search_pending: false,
            subagents: SubAgents::default(),
            turn_cancel: TurnCancel::default(),
            interrupt_llm_loop_requested: false,
            running: false,
            pending_confirm: None,
            pending_mcp: None,

            current_phase_summary: None,
            task_events: Vec::new(),
            final_summary: None,
            followup_suggestion: None,
            show_thinking: thinking,
            pending_question: None,
            message_queue: VecDeque::new(),
            pending_manual_compact: false,
            mcp_registry,
            discovery: Default::default(),
            mcp_discovery_rx: None,
            skills,
            base_prompt,
            llm_tools: Arc::default(),
            assist_mode: mode,
            workspace,
            additional_directories: Default::default(),
            system_prompt_append: String::new(),
            todo_items: Vec::new(),
            backend,
            use_memory: Arc::default(),
            user_commands,
            previous_effort: None,
            total_usage: Default::default(),
            http_client: None,
            active_skill_contents: Vec::new(),
        };
        app.subagents.manager.initialize_ids(&app.session)?;
        app.restore_context()?;
        Ok(app)
    }

    /// 同一打开句柄清空上下文时保留授权。即使会话 ID 相同，重新打开也须隔离授权和宿主工具。
    pub fn replace_session(&mut self, session: Session) -> session::Result<()> {
        self.ensure_idle()?;
        let same = self.session.same_handle(&session);
        let reuse_mcp =
            same || (self.profile.policy().uses_local_mcp() && self.workspace == session.cwd());
        let registry = if reuse_mcp {
            self.mcp_registry.clone()
        } else {
            Default::default()
        };
        let mut next = Self::for_session(session, registry, self.profile)?;
        next.http_client = self.http_client.clone();
        next.explicit_yes = self.explicit_yes;
        next.use_memory = Arc::clone(&self.use_memory);
        if same {
            next.additional_directories = std::mem::take(&mut self.additional_directories);
            next.system_prompt_append = std::mem::take(&mut self.system_prompt_append);
            next.approvals = std::mem::take(&mut self.approvals);
            if self.backend == next.backend {
                next.previous_effort = self.previous_effort;
                next.show_thinking = self.show_thinking;
            }
            next.rebuild_system_message();
        } else {
            self.session.close()?;
        }
        next.discovery = std::mem::take(&mut self.discovery);
        if !reuse_mcp || self.backend.backend_label() != next.backend.backend_label() {
            next.refresh_model_tools();
        } else {
            next.mcp_discovery_rx = self.mcp_discovery_rx.take();
        }
        *self = next;
        Ok(())
    }

    pub fn refresh_model_tools(&mut self) {
        if self.prepare_model_tools_refresh() && self.http_client.is_some() {
            self.discover_model_tools();
        }
    }

    /// 刷新内置 MCP 注册表并重建系统提示，返回是否需要异步触发本地 MCP 工具发现。
    pub(crate) fn prepare_model_tools_refresh(&mut self) -> bool {
        if self.profile.policy().uses_local_mcp() {
            self.mcp_registry
                .inject_builtin_for_backend(self.backend.backend_label());
        }
        self.rebuild_system_message();
        self.discovery.token().cancel();
        self.mcp_discovery_rx = None;
        self.profile.policy().uses_local_mcp() && self.mcp_registry.has_servers()
    }

    /// 取出尚未消费的本地 MCP 发现通道（供非轮询宿主接管）。
    pub(crate) fn take_mcp_discovery_rx(
        &mut self,
    ) -> Option<
        std::sync::mpsc::Receiver<(
            crate::tools::mcp::McpRegistry,
            Vec<crate::tools::mcp::McpDiscoveryWarning>,
        )>,
    > {
        self.mcp_discovery_rx.take()
    }

    pub fn discover_model_tools(&mut self) {
        if self.profile.policy().uses_local_mcp() && self.mcp_registry.has_servers() {
            let registry = self.mcp_registry.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.discovery.start(registry, move |_, result| {
                let _ = tx.send(result);
            });
            self.mcp_discovery_rx = Some(rx);
        }
    }

    /// 会话退出前取消正在等待的 MCP 初始化，确认本机进程已经回收。
    pub async fn shutdown_model_tools(&mut self) {
        self.mcp_discovery_rx = None;
        self.discovery.shutdown().await;
    }

    pub fn current_mode(&self) -> AssistMode {
        self.session.settings().mode
    }

    pub fn verification_label(&self) -> Option<String> {
        self.verification.label()
    }

    pub fn set_http_client(&mut self, client: reqwest::Client) {
        self.http_client = Some(client);
    }

    pub fn set_explicit_yes(&mut self, explicit_yes: bool) {
        self.explicit_yes = explicit_yes;
    }

    pub fn use_memory(&self) -> bool {
        self.use_memory.load(Ordering::Acquire)
    }

    pub fn set_use_memory(&self, enabled: bool) {
        self.use_memory.store(enabled, Ordering::Release);
    }

    /// 配置本次打开的宿主附加目录和追加指令，并立即刷新系统提示词。
    pub fn configure_host_grants(
        &mut self,
        additional_directories: tools::AdditionalDirectories,
        system_prompt_append: String,
    ) {
        self.additional_directories = additional_directories;
        self.system_prompt_append = system_prompt_append;
        self.rebuild_system_message();
    }

    /// 同步模型可用的工具和工作区上下文。
    pub fn rebuild_system_message(&mut self) {
        let mode = self.current_mode();
        let mut tools = agent::react::model_tools(
            self.profile.policy(),
            &self.mcp_registry,
            mode == AssistMode::Plan,
        );
        agent::protocol::apply_file_rules(&mut tools, self.profile.policy(), mode);
        self.engine.set_tools(&tools);
        self.llm_tools = tools.into();
        let system = &self.base_prompt;
        let images = self.profile.image_hint(self.backend.supports_images());
        let mut context = build_workspace_context(&self.workspace, mode, self.profile.policy());
        context.push_str(&agent::react::session_context(
            &self.additional_directories,
            &self.system_prompt_append,
        ));
        if let Some(msg) = self.messages.first_mut() {
            msg.content = format!("{system}\n\n{images}\n\n{context}");
        }
    }
}

#[cfg(test)]
pub(crate) fn test_state() -> (tempfile::TempDir, AgentState) {
    // 修改模式也会提交会话。临时目录必须覆盖整个测试的生命周期，且不能指向用户目录。
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("project");
    std::fs::create_dir(&workspace).unwrap();
    let session = session::SessionManager::new(dir.path().join("data"))
        .draft(workspace, SessionSettings::defaults())
        .unwrap();
    let state =
        AgentState::for_session(session, Default::default(), HostProfile::default()).unwrap();
    (dir, state)
}

#[test]
fn test_mode_changes_are_isolated_and_cleaned_up() {
    let path = {
        let (dir, mut state) = test_state();
        let data = dir.path().join("data");
        assert_eq!(state.session.manager.data_dir(), data);
        state.change_mode(&mut VecDeque::new(), AssistMode::Plan);
        let sessions = session::SessionManager::new(data).list(None);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].cwd, state.workspace);
        dir.path().to_owned()
    };
    assert!(!path.exists());
}
