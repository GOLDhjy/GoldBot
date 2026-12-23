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

use crate::paths::display_path as protocol_path;

type Connection = ConnectionTo<Client>;

impl From<crate::session::SessionError> for Error {
    fn from(error: crate::session::SessionError) -> Self {
        use crate::session::SessionError::*;
        let code = match error {
            NotFound => -32002,
            Busy | Stale => -32600,
            Invalid(_) => -32602,
            Storage | Corrupt | NotReady(_) => -32603,
        };
        Self::new(code, error.to_string())
    }
}

fn invalid(message: &'static str) -> Error {
    Error::new(-32602, message)
}

fn missing_session(id: &schema::SessionId) -> Error {
    schema::Error::session_not_found(id.clone()).into()
}

fn session_error(id: &schema::SessionId, error: crate::session::SessionError) -> Error {
    if matches!(error, crate::session::SessionError::NotFound) {
        missing_session(id)
    } else {
        error.into()
    }
}

pub(crate) async fn run(http: reqwest::Client) -> anyhow::Result<()> {
    agent::serve(http).await?;
    Ok(())
}
