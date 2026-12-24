use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, NewSessionRequest, SessionId, SessionUpdate, StopReason, SystemPrompt,
        SystemPromptMode,
    },
};
use tokio::sync::watch;

use goldbot_core::{
    agent::profile::HostProfile,
    agent::runtime::{AgentRuntime, Host},
    agent::state::AgentState,
    session::{Session, SessionManager, TurnStatus, workspace},
    tools::AdditionalDirectories,
    types::SessionSettings as Settings,
};

use super::{
    capabilities::Client, config::SessionSettingsExt, elicitation, events::Turn, filesystem,
    history, invalid, map_session_error, mcp,
};

fn append_prompt(prompt: Option<SystemPrompt>) -> Result<String> {
    let Some(prompt) = prompt else {
        return Ok(String::new());
    };
    if prompt.mode != SystemPromptMode::Append || prompt.content.is_empty() {
        return Err(invalid("系统提示仅支持 append 模式和非空文本块列表"));
    }
    let mut parts = Vec::with_capacity(prompt.content.len());
    for block in prompt.content {
        let ContentBlock::Text(text) = block else {
            return Err(invalid("系统提示仅支持文本块"));
        };
        parts.push(text.text);
    }
    Ok(parts.join("\n"))
}

pub(super) struct Ready {
    commands: SessionUpdate,
    warning: Option<String>,
}

impl Ready {
    pub fn send(self, client: &Client, id: &SessionId) -> Result<()> {
        client.send(id, self.commands)?;
        client.warning(id, self.warning)
    }
}

pub(super) struct Conversation {
    app: AgentState,
    http: reqwest::Client,
}

impl Conversation {
    pub fn session(&self) -> &Session {
        &self.app.session
    }

    pub fn additional_directories(&self) -> &AdditionalDirectories {
        &self.app.additional_directories
    }

    pub async fn open(
        manager: &SessionManager,
        req: NewSessionRequest,
        id: Option<SessionId>,
        http: reqwest::Client,
    ) -> Result<(Self, Settings, Ready)> {
        let cwd = workspace(&req.cwd).map_err(map_session_error)?;
        let additional_directories = AdditionalDirectories::new(&cwd, &req.additional_directories)
            .map_err(map_session_error)?;
        let system_prompt_append = append_prompt(req.system_prompt)?;
        let session = if let Some(id) = id {
            let session = manager
                .inspect(&cwd, &id.0)
                .map_err(|error| super::session_error(&id, error))?;
            session
                .check_idle()
                .map_err(|error| super::session_error(&id, error))?;
            session
        } else {
            manager
                .draft(cwd.clone(), Settings::defaults())
                .map_err(map_session_error)?
        };
        let mut settings = session.settings();
        settings.apply_initial(&req.config_options)?;
        let (registry, warning) = mcp::connect(&cwd, req.mcp_servers).await?;
        let profile = HostProfile::hosted(
            "This model accepts image blocks sent by the ACP client. Attachment controls depend on the client.",
            "This model cannot accept images. Select a vision model in the ACP client before attaching images.",
        );
        let mut app =
            AgentState::for_session(session, registry, profile).map_err(map_session_error)?;
        app.configure_host_grants(additional_directories, system_prompt_append);
        let ready = Ready {
            commands: super::commands::available(&app),
            warning,
        };
        Ok((Self { app, http }, settings, ready))
    }

    pub async fn prompt(
        &mut self,
        blocks: Vec<ContentBlock>,
        client: Client,
        mut cancel: watch::Receiver<()>,
    ) -> Result<StopReason> {
        let input = history::parse_prompt(blocks).await?;
        let id = SessionId::new(self.app.session.id().to_owned());
        let cx = client.cx.clone();
        let mut turn = Turn::new(id, client);
        let cancelled = async {
            tokio::select! {
                _ = cancel.changed() => (),
                _ = cx.incoming_closed() => (),
            }
        };
        let status =
            AgentRuntime::run_turn(&mut self.app, input, &mut turn, &self.http, cancelled).await?;
        Ok(match status {
            TurnStatus::Cancelled => StopReason::Cancelled,
            TurnStatus::LimitReached => StopReason::MaxTurnRequests,
            TurnStatus::Completed | TurnStatus::WaitingForAnswer => StopReason::EndTurn,
            _ => return Err(Error::internal_error()),
        })
    }
}

impl Host for Turn {
    fn files(&self) -> goldbot_core::tools::file_edits::FileHost {
        filesystem::host(&self.client, &self.id)
    }

    async fn ask(
        &mut self,
        question: &goldbot_core::types::Question,
    ) -> goldbot_core::types::QuestionReply {
        elicitation::ask(self, question).await
    }
}
