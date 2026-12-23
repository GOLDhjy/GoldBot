//! ACP v1 的标准输入输出入口。所有客户端共享相同的协议处理逻辑。

mod agent;
mod config;
mod events;
mod history;
mod permission;
mod session;

use std::path::{Path, PathBuf};

use agent_client_protocol::{
    Client, Error,
    v1::{ConnectionTo, schema},
};

type Connection = ConnectionTo<Client>;

fn invalid(message: &'static str) -> Error {
    Error::new(-32602, message)
}

fn missing_session(id: &schema::SessionId) -> Error {
    schema::Error::session_not_found(id.clone()).into()
}

/// 保留文件操作的规范路径，只转换发送给编辑器的 Windows 路径。
fn protocol_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(text) = path.to_str() {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(drive) = text.strip_prefix(r"\\?\")
            && drive.as_bytes().get(1) == Some(&b':')
        {
            return PathBuf::from(drive);
        }
    }
    path.to_owned()
}

pub(crate) async fn run(http: reqwest::Client) -> anyhow::Result<()> {
    agent::serve(http).await?;
    Ok(())
}
