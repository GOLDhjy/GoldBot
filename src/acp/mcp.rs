use std::{collections::BTreeMap, path::Path};

use agent_client_protocol::{Result, v1::schema::McpServer};

use super::invalid;
use goldbot_core::tools::mcp::{LocalServerSpec, McpRegistry, RemoteServerSpec, ServerSpec};

pub(super) async fn connect(
    cwd: &Path,
    input: Vec<McpServer>,
) -> Result<(McpRegistry, Option<String>)> {
    let mut specs = BTreeMap::new();
    let mut unsupported = 0;
    for item in input {
        let (name, spec) = match item {
            McpServer::Stdio(server) => {
                if !server.command.is_absolute() {
                    return Err(invalid("MCP 命令必须为绝对路径"));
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
                (server.name, ServerSpec::Local(spec))
            }
            McpServer::Http(server) => {
                // 按客户端提供的字面值传递，不引用本机环境变量或终端配置。
                let headers = server
                    .headers
                    .into_iter()
                    .map(|h| (h.name, h.value))
                    .collect();
                let spec = RemoteServerSpec::new(server.url, headers);
                (server.name, ServerSpec::Remote(spec))
            }
            _ => {
                unsupported += 1;
                continue;
            }
        };
        if name.trim().is_empty() || specs.insert(name, spec).is_some() {
            return Err(invalid("MCP 服务名必须唯一且非空"));
        }
    }

    // 全部本地配置校验通过后才启动进程。提示中不回显服务名、地址、请求头或启动参数。
    let (registry, failed) = McpRegistry::for_client(specs).await;
    let mut warnings = Vec::new();
    if unsupported > 0 {
        warnings.push(format!(
            "当前支持 stdio 和 HTTP，已跳过 {unsupported} 个使用其他传输方式的 MCP 服务。"
        ));
    }
    if failed > 0 {
        warnings.push(format!("无法获取 {failed} 个 MCP 服务的工具列表，已跳过。"));
    }
    let warning = (!warnings.is_empty()).then(|| warnings.concat());
    Ok((registry, warning))
}
