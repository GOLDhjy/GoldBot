use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, McpServer, NewSessionRequest, SessionId, SessionMode, SessionModeState,
        StopReason,
    },
};
use tokio::sync::watch;

use super::{Connection, events::Turn, history::History, invalid, permission::authorize};
use crate::{
    App,
    agent::{
        executor::{self, execute_actions, execute_command, push_tool_result_to_llm},
        plan::is_plan_echo,
        provider::{LlmBackend, Message},
        runtime::{AgentRuntime, ClientRun},
        verification,
    },
    memory::project::ProjectStore,
    tools::{
        mcp::{LocalServerSpec, McpRegistry},
        skills::discover_skills_in,
    },
    types::{AgentEvent, AssistMode, LlmAction},
    ui::screen::Screen,
};

const MAX_TURN_REQUESTS: usize = 128;

pub(super) struct Conversation {
    pub id: SessionId,
    pub history: History,
    app: App,
    screen: Screen,
    http: reqwest::Client,
}

pub(super) fn workspace(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(invalid("cwd 必须是存在的绝对目录"));
    }
    path.canonicalize().map_err(|_| invalid("工作区无法访问"))
}

pub(super) fn prompt_text(blocks: &[ContentBlock]) -> Result<String> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(text) => parts.push(text.text.clone()),
            ContentBlock::ResourceLink(link) => {
                // 链接是用户提供的引用，不隐式下载内容或授予跨目录读取权限。
                parts.push(format!("[资源引用] {} ({})", link.name, link.uri));
            }
            _ => return Err(invalid("当前支持文本及资源链接")),
        }
    }
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return Err(invalid("请输入任务内容"));
    }
    Ok(text)
}

fn servers(cwd: &Path, input: Vec<McpServer>) -> Result<BTreeMap<String, LocalServerSpec>> {
    let mut specs = BTreeMap::new();
    for item in input {
        let McpServer::Stdio(server) = item else {
            return Err(invalid("当前仅支持 stdio MCP 服务"));
        };
        if server.name.trim().is_empty()
            || specs.contains_key(&server.name)
            || !server.command.is_absolute()
        {
            return Err(invalid("MCP 服务名必须唯一且非空，命令必须为绝对路径"));
        }
        let command = server
            .command
            .into_os_string()
            .into_string()
            .map_err(|_| invalid("MCP 命令路径无效"))?;
        let spec = LocalServerSpec {
            command,
            args: server.args,
            env: server.env.into_iter().map(|v| (v.name, v.value)).collect(),
            cwd: Some(cwd.to_owned()),
            transport: Some("stdio".into()),
        };
        specs.insert(server.name, spec);
    }
    Ok(specs)
}

impl Conversation {
    pub async fn open(
        req: NewSessionRequest,
        id: Option<SessionId>,
        http: reqwest::Client,
    ) -> Result<Self> {
        if req.system_prompt.is_some() || !req.additional_directories.is_empty() {
            return Err(invalid("不支持自定义系统提示或额外目录"));
        }
        let cwd = workspace(&req.cwd)?;
        let specs = servers(&cwd, req.mcp_servers)?;
        let history = History::open(cwd.clone(), id)?;
        let registry = McpRegistry::for_client(specs).await;
        let skills = discover_skills_in(&cwd);
        let mode = if history.mode == "plan" {
            AssistMode::Plan
        } else {
            AssistMode::Off
        };
        let mut app = App::for_workspace(cwd, LlmBackend::from_env(), skills, registry, Some(mode));
        app.http_client = Some(http.clone());
        app.show_thinking = false;
        history.restore(&mut app.messages);
        let mut screen = Screen::new_headless().map_err(|_| Error::internal_error())?;
        screen.assist_mode = mode;
        screen.workspace = app.workspace.to_string_lossy().into_owned();
        Ok(Self {
            id: history.id.clone(),
            history,
            app,
            screen,
            http,
        })
    }

    pub fn modes(&self) -> SessionModeState {
        SessionModeState::new(
            self.app.assist_mode.display_name().to_owned(),
            vec![
                SessionMode::new("agent", "Agent").description("修改文件和执行命令前请求确认"),
                SessionMode::new("plan", "Plan").description("只读分析并制定计划"),
            ],
        )
    }

    pub fn set_mode(&mut self, id: &str) -> Result<()> {
        let mode = match id {
            "agent" => AssistMode::Off,
            "plan" => AssistMode::Plan,
            _ => return Err(invalid("未知的会话模式")),
        };
        let write = self.history.begin_write()?;
        self.history.save(write, id, vec![])?;
        self.app.assist_mode = mode;
        self.screen.assist_mode = mode;
        Ok(())
    }

    pub async fn prompt(
        &mut self,
        blocks: Vec<ContentBlock>,
        cx: Connection,
        mut cancel: watch::Receiver<()>,
    ) -> Result<StopReason> {
        let text = prompt_text(&blocks)?;
        let write = self.history.begin_write()?;
        let mut turn = Turn::new(self.id.clone(), cx.clone(), blocks);
        let mut runtime = AgentRuntime::new();
        let run = ClientRun::default();
        self.app.dag_cancel_flag = run.cancel.clone();
        self.app.client_run = Some(run);
        if self.app.pending_question.take().is_some() {
            self.app.rebuild_system_message();
            self.app
                .messages
                .push(Message::user(format!("[回答]: {text}")));
            self.app.running = true;
            self.app.needs_agent_executor = true;
            self.app.steps_taken = 0;
        } else {
            executor::start_task(&mut self.app, &mut self.screen, text);
        }
        let outcome = tokio::select! {
            biased;
            _ = cancel.changed() => Ok(StopReason::Cancelled),
            _ = cx.incoming_closed() => Ok(StopReason::Cancelled),
            result = self.drive(&mut runtime, &mut turn) => result,
        };
        if !matches!(outcome, Ok(StopReason::EndTurn)) {
            self.stop(&mut runtime).await;
            let reason = if matches!(outcome, Ok(StopReason::Cancelled)) {
                "任务已取消"
            } else {
                "任务已停止"
            };
            self.app.messages.push(Message::user(format!("[{reason}]")));
            turn.complete(-1, reason.into())?;
        }
        self.app.client_run = None;
        self.history
            .save(write, self.app.assist_mode.display_name(), turn.updates)?;
        outcome
    }

    async fn stop(&mut self, runtime: &mut AgentRuntime) {
        let app = &mut self.app;
        app.dag_cancel_flag.store(true, Ordering::SeqCst);
        runtime.interrupt(app, &mut self.screen);
        app.pending_confirm = None;
        app.pending_question = None;
        // 等待工作线程真正停止，防止下一轮开始后仍有命令修改文件。
        if let Some(mut rx) = app.shell_exec_rx.take() {
            let _ = rx.recv().await;
        }
        app.shell_task_running = false;
    }

    async fn drive(&mut self, runtime: &mut AgentRuntime, turn: &mut Turn) -> Result<StopReason> {
        loop {
            runtime.poll(&mut self.app, &mut self.screen);
            while let Some(event) = self.app.next_client_event() {
                match event {
                    AgentEvent::TextDelta(text) => turn.message(text)?,
                    AgentEvent::Actions(actions) => self.actions(turn, actions).await?,
                    AgentEvent::ToolResult { exit_code, output } => {
                        turn.complete(exit_code, output)?
                    }
                    AgentEvent::Progress(message) => turn.message(format!("{message}\n\n"))?,
                    AgentEvent::Finished(text) => {
                        if !text.is_empty() {
                            turn.message(text)?;
                        }
                        return Ok(StopReason::EndTurn);
                    }
                    AgentEvent::Failed(reason) => return Err(Error::new(-32603, reason)),
                }
            }
            if let Some(command) = self.app.pending_confirm.take() {
                let mut action = LlmAction::Shell {
                    command: command.clone(),
                };
                if let Some(reason) = authorize(turn, &mut self.app, &mut action).await? {
                    turn.complete(-1, reason.clone())?;
                    verification::skip(&mut self.app, &mut self.screen, &reason);
                    continue;
                }
                execute_command(&mut self.app, &mut self.screen, &command);
            }
            if self.app.needs_agent_executor && self.app.steps_taken >= MAX_TURN_REQUESTS {
                return Ok(StopReason::MaxTurnRequests);
            }
            runtime
                .advance(&mut self.app, &mut self.screen, &self.http)
                .await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn actions(&mut self, turn: &mut Turn, actions: Vec<LlmAction>) -> Result<()> {
        let echo = is_plan_echo(&actions);
        let app = &mut self.app;
        for mut action in actions {
            match action {
                LlmAction::Phase { text } => {
                    if app.current_phase_summary.as_ref() != Some(&text) {
                        turn.message(format!("{text}\n\n"))?;
                        app.current_phase_summary = Some(text);
                    }
                }
                LlmAction::Plan { content } => {
                    if !echo {
                        turn.message(format!("{content}\n\n"))?;
                        app.messages.push(Message::user("[plan shown]"));
                    }
                }
                LlmAction::Todo { items } => {
                    turn.plan(items)?;
                    app.messages.push(Message::user("[todo updated]"));
                }
                LlmAction::Question { text, options } => {
                    let mut body = text.clone();
                    for option in options.iter().filter(|s| *s != "<user_input>") {
                        body.push_str(&format!("\n- {option}"));
                    }
                    app.pending_question = Some((text, options));
                    app.running = false;
                    app.publish(AgentEvent::Finished(body));
                    return Ok(());
                }
                LlmAction::SetMode { .. } => {
                    app.messages
                        .push(Message::user("[仅客户端可以切换模式，请按当前权限继续]"));
                }
                LlmAction::Final { .. } => {
                    execute_actions(app, &mut self.screen, vec![action]);
                    return Ok(());
                }
                _ => {
                    let memory = matches!(action, LlmAction::Memory { .. });
                    if let Some(reason) = authorize(turn, app, &mut action).await? {
                        turn.complete(-1, reason.clone())?;
                        push_tool_result_to_llm(app, "Tool result (exit=-1):", &reason);
                        if memory {
                            continue;
                        }
                        app.needs_agent_executor = true;
                        return Ok(());
                    }
                    match action {
                        LlmAction::Shell { command } => {
                            execute_command(app, &mut self.screen, &command)
                        }
                        LlmAction::Mcp { tool, arguments } => {
                            app.verification.before_external(&app.workspace);
                            let result = app.mcp_registry.call_client_tool(&tool, arguments).await;
                            app.verification.after_external(&app.workspace);
                            let (code, output) = match result {
                                Ok(out) => (out.exit_code, out.output),
                                Err(_) => (-1, "MCP 工具执行失败或超时".into()),
                            };
                            push_tool_result_to_llm(
                                app,
                                &format!("Tool result (exit={code}):"),
                                &output,
                            );
                            turn.complete(code, output)?;
                            app.needs_agent_executor = true;
                        }
                        LlmAction::Memory { note } => {
                            if ProjectStore::new(&app.workspace)
                                .append_memory(&note)
                                .is_ok()
                            {
                                turn.complete(0, "已保存项目记忆".into())?;
                            } else {
                                turn.complete(-1, "无法保存项目记忆".into())?;
                            }
                            continue;
                        }
                        _ => execute_actions(app, &mut self.screen, vec![action]),
                    }
                    return Ok(());
                }
            }
        }
        app.needs_agent_executor = true;
        Ok(())
    }
}
