use std::{collections::BTreeMap, path::Path, time::Duration};

use agent_client_protocol::{
    Error, Result,
    v1::schema::{ContentBlock, McpServer, NewSessionRequest, SessionId, StopReason},
};
use tokio::sync::watch;

use super::{Connection, events::Turn, history, invalid, permission::authorize};
use crate::{
    App,
    agent::{
        executor::{
            delegate, execute_actions, execute_command, poll_subagents, push_tool_result_to_llm,
        },
        react::reply_to_tool,
        runtime::AgentRuntime,
        verification,
    },
    session::{Session, SessionManager, TurnStatus, workspace},
    tools::{
        mcp::{LocalServerSpec, McpRegistry},
        skills::discover_skills_in,
    },
    types::{AgentAction, AgentEvent, LlmAction, SessionSettings as Settings},
    ui::screen::Screen,
};

const MAX_TURN_REQUESTS: usize = 128;

pub(super) struct Conversation {
    app: App,
    screen: Screen,
    http: reqwest::Client,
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
    pub fn session(&self) -> &Session {
        &self.app.session
    }

    pub async fn open(
        manager: &SessionManager,
        req: NewSessionRequest,
        id: Option<SessionId>,
        http: reqwest::Client,
    ) -> Result<(Self, Settings)> {
        if req.system_prompt.is_some() || !req.additional_directories.is_empty() {
            return Err(invalid("不支持自定义系统提示或额外目录"));
        }
        let cwd = workspace(&req.cwd)?;
        let specs = servers(&cwd, req.mcp_servers)?;
        let session = if let Some(id) = id {
            let session = manager
                .inspect(&cwd, &id.0)
                .map_err(|error| super::session_error(&id, error))?;
            session
                .check_idle()
                .map_err(|error| super::session_error(&id, error))?;
            session
        } else {
            manager.draft(cwd.clone(), Settings::defaults())?
        };
        let mut settings = session.settings();
        settings.apply_initial(&req.config_options)?;
        let registry = McpRegistry::for_client(specs).await;
        let skills = discover_skills_in(&cwd);
        let mut app = App::for_session(session, skills, registry, true)?;
        app.http_client = Some(http.clone());
        let mut screen = Screen::new_headless().map_err(|_| Error::internal_error())?;
        screen.assist_mode = settings.mode;
        Ok((Self { app, screen, http }, settings))
    }

    pub async fn prompt(
        &mut self,
        blocks: Vec<ContentBlock>,
        cx: Connection,
        mut cancel: watch::Receiver<()>,
    ) -> Result<StopReason> {
        let (text, events) = history::prompt(blocks)?;
        self.app.submit_turn(&mut self.screen, text, events)?;
        let id = SessionId::new(self.app.session.id().to_owned());
        let mut turn = Turn::new(id, cx.clone(), self.app.session.clone());
        let mut runtime = AgentRuntime::new();
        let mut outcome = tokio::select! {
            biased;
            _ = cancel.changed() => Ok(StopReason::Cancelled),
            _ = cx.incoming_closed() => Ok(StopReason::Cancelled),
            result = self.drive(&mut runtime, &mut turn) => result,
        };
        let status = match outcome {
            Ok(StopReason::EndTurn) if self.app.pending_question.is_some() => {
                TurnStatus::WaitingForAnswer
            }
            Ok(StopReason::EndTurn) => TurnStatus::Completed,
            Ok(StopReason::Cancelled) => TurnStatus::Cancelled,
            Ok(StopReason::MaxTurnRequests) => TurnStatus::LimitReached,
            _ => TurnStatus::Failed,
        };
        if let Some(reason) = status.interruption() {
            self.stop(&mut runtime).await;
            if let Err(error) = turn.complete(-1, reason.into()) {
                outcome = Err(error);
            }
        }
        self.app.finish_turn(status)?;
        outcome
    }

    async fn stop(&mut self, runtime: &mut AgentRuntime) {
        let app = &mut self.app;
        runtime.shutdown(app, &mut self.screen).await;
        app.pending_confirm = None;
        app.pending_question = None;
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
            if self.app.needs_agent_executor && self.app.engine.steps >= MAX_TURN_REQUESTS {
                return Ok(StopReason::MaxTurnRequests);
            }
            runtime
                .advance(&mut self.app, &mut self.screen, &self.http)
                .await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn actions(&mut self, turn: &mut Turn, actions: Vec<LlmAction>) -> Result<()> {
        let app = &mut self.app;
        let mut delegated = false;
        for mut action in actions {
            match action {
                LlmAction::Phase { text } => {
                    if app.current_phase_summary.as_ref() != Some(&text) {
                        turn.message(format!("{text}\n\n"))?;
                        app.current_phase_summary = Some(text);
                    }
                    reply_to_tool(&mut app.messages, "[phase updated]");
                }
                LlmAction::Plan { content } => {
                    turn.message(format!("{content}\n\n"))?;
                    reply_to_tool(&mut app.messages, "[plan shown]");
                }
                LlmAction::Todo { items } => {
                    turn.present(app.update_todos(items))?;
                }
                LlmAction::Question { text, options } => {
                    let body = app.ask_question(text, options);
                    app.publish(AgentEvent::Finished(body));
                    return Ok(());
                }
                LlmAction::SetMode { .. } => {
                    reply_to_tool(
                        &mut app.messages,
                        "[仅客户端可以切换模式，请按当前权限继续]",
                    );
                }
                LlmAction::Final { .. } => {
                    execute_actions(app, &mut self.screen, vec![action]);
                    return Ok(());
                }
                _ => {
                    let immediate = matches!(
                        action,
                        LlmAction::Memory { .. } | LlmAction::Agent(AgentAction::Spawn { .. })
                    );
                    if let Some(reason) = authorize(turn, app, &mut action).await? {
                        turn.complete(-1, reason.clone())?;
                        push_tool_result_to_llm(app, "Tool result (exit=-1):", &reason);
                        if immediate {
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
                            let (code, result) = app.save_project_memory(&note);
                            turn.complete(code, result.into())?;
                            continue;
                        }
                        action @ (LlmAction::Agent(_) | LlmAction::SubAgent { .. }) => {
                            delegated = true;
                            if let Some((code, output)) = delegate(app, &mut self.screen, action) {
                                // ACP 同时跟踪一个调用。先结束当前回执，再开始下一次创建。
                                turn.complete(code, output)?;
                                continue;
                            }
                            poll_subagents(app, &mut self.screen);
                        }
                        _ => execute_actions(app, &mut self.screen, vec![action]),
                    }
                    return Ok(());
                }
            }
        }
        app.needs_agent_executor = true;
        if delegated {
            poll_subagents(app, &mut self.screen);
        }
        Ok(())
    }
}
