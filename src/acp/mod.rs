//! ACP v1 的标准输入输出入口。所有客户端共享相同的协议处理逻辑。

mod agent;
mod capabilities;
mod commands;
mod config;
mod elicitation;
mod events;
mod filesystem;
mod history;
mod mcp;
mod permission;
mod session;
mod terminal;

use agent_client_protocol::{
    Client, Error,
    v1::{ConnectionTo, schema},
};

use goldbot_core::{paths::display_path as protocol_path, session::SessionError};

type Connection = ConnectionTo<Client>;

pub(super) struct AcpError(pub Error);

impl From<SessionError> for AcpError {
    fn from(error: SessionError) -> Self {
        Self(map_session_error(error))
    }
}

impl From<Error> for AcpError {
    fn from(error: Error) -> Self {
        Self(error)
    }
}

impl From<AcpError> for Error {
    fn from(error: AcpError) -> Self {
        error.0
    }
}

pub(super) fn map_session_error(error: SessionError) -> Error {
    use SessionError::*;
    let code = match error {
        NotFound => -32002,
        Busy | Stale => -32600,
        Invalid(_) => -32602,
        Storage | Corrupt | NotReady(_) => -32603,
    };
    Error::new(code, error.to_string())
}

fn invalid(message: &'static str) -> Error {
    Error::new(-32602, message)
}

fn missing_session(id: &schema::SessionId) -> Error {
    schema::Error::session_not_found(id.clone()).into()
}

fn session_error(id: &schema::SessionId, error: SessionError) -> Error {
    if matches!(error, SessionError::NotFound) {
        missing_session(id)
    } else {
        map_session_error(error)
    }
}

pub(crate) async fn run(http: reqwest::Client) -> anyhow::Result<()> {
    agent::serve(http).await?;
    Ok(())
}
