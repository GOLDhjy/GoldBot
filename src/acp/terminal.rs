//! 终端只属于本次获批的工具调用。编辑器实时展示终端，历史与模型只接收最终文本。

use std::time::Duration;

use agent_client_protocol::v1::schema::{
    CreateTerminalRequest, KillTerminalRequest, ReleaseTerminalRequest, SessionId, SessionUpdate,
    Terminal, TerminalId, TerminalOutputRequest, ToolCallContent, ToolCallId, ToolCallStatus,
    ToolCallUpdate, ToolCallUpdateFields, WaitForTerminalExitRequest,
};
use anyhow::{Context, Result};
use tokio::{runtime::Handle, sync::oneshot, time};

use super::{Connection, capabilities::Client, protocol_path};
use goldbot_core::tools::terminal::{self, Command, ShellExit};

const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);
const CREATE_ERROR: &str = "无法确认编辑器终端是否已启动命令，请先核实结果，不要重复执行";

pub(super) fn host(
    client: &Client,
    id: &SessionId,
    tool: &str,
    worker: Option<uuid::Uuid>,
    before_io: super::session::BeforeIo,
) -> Option<terminal::Terminal> {
    if !client.capabilities.terminal {
        return None;
    }
    let client = client.clone();
    let id = client.tool_session(id, worker);
    // 旧客户端不接收子代理工具详情，仍由其执行命令，但无需向父会话发送孤立的工具更新。
    let tool = (worker.is_none() || client.capabilities.subagents.is_some())
        .then(|| ToolCallId::new(tool.to_owned()));
    Some(Box::new(move |command| {
        // 与本地 shell 共用阻塞工作线程，等待期间不阻塞 ACP 的收发或其他会话。
        Handle::try_current()
            .context("编辑器终端运行时不可用")?
            .block_on(async move {
                tokio::select! {
                    _=command.cancel.cancelled()=>return Ok((ShellExit::Canceled,String::new())),
                    ready=before_io.wait()=>ready?,
                }
                execute(client, id, tool, command).await
            })
    }))
}

struct Lease {
    cx: Connection,
    session: SessionId,
    id: TerminalId,
    released: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // 创建响应可能在取消之后才到达。此时已无等待者，回调只排队清理，不阻塞连接。
        if !self.released {
            let _ = self.cx.prepare_request(self.kill_request()).detach();
            let _ = self.cx.prepare_request(self.release_request()).detach();
        }
    }
}

impl Lease {
    fn kill_request(&self) -> KillTerminalRequest {
        KillTerminalRequest::new(self.session.clone(), self.id.clone())
    }

    fn release_request(&self) -> ReleaseTerminalRequest {
        ReleaseTerminalRequest::new(self.session.clone(), self.id.clone())
    }

    async fn kill(&self) {
        let request = self.cx.send_request(self.kill_request()).block_task();
        // 即使 kill 失败也要继续 release，后者也会终止仍在运行的命令。
        let _ = time::timeout(CLEANUP_TIMEOUT, request).await;
    }

    async fn release(mut self) -> bool {
        // 只限制本轮等待时间，不能在等待超时后向客户端发出撤销清理的通知。
        let (tx, rx) = oneshot::channel();
        let request = self.cx.prepare_request(self.release_request());
        if request
            .on_receiving_result(move |result| async move {
                let _ = tx.send(result.is_ok());
                Ok(())
            })
            .is_err()
        {
            return false;
        }
        self.released = true;
        matches!(time::timeout(CLEANUP_TIMEOUT, rx).await, Ok(Ok(true)))
    }

    fn attach(&self, client: &Client, tool: ToolCallId) -> agent_client_protocol::Result<()> {
        let fields = ToolCallUpdateFields::new()
            .status(ToolCallStatus::InProgress)
            .content(vec![ToolCallContent::Terminal(Terminal::new(
                self.id.clone(),
            ))]);
        client.send(
            &self.session,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(tool, fields)),
        )
    }

    async fn output(&self, limit: usize) -> Option<String> {
        let request = TerminalOutputRequest::new(self.session.clone(), self.id.clone());
        let response = time::timeout(RPC_TIMEOUT, self.cx.send_request(request).block_task())
            .await
            .ok()?
            .ok()?;
        // 客户端按协议保留输出末尾。再次限制字节数，兼容忽略上限的客户端。
        let text = response.output;
        let start = text.ceil_char_boundary(text.len().saturating_sub(limit));
        let mut output = if response.truncated || start > 0 {
            format!("...[truncated]\n{}", &text[start..])
        } else {
            text
        };
        output.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        Some(output)
    }
}

async fn execute(
    client: Client,
    session: SessionId,
    tool: Option<ToolCallId>,
    command: Command,
) -> Result<(ShellExit, String)> {
    if command.cancel.is_cancelled() {
        return Ok((ShellExit::Canceled, String::new()));
    }
    if command.timeout.is_zero() {
        return Ok((ShellExit::TimedOut, String::new()));
    }
    let mut args = command.args;
    // Zed 使用 PowerShell 包装终端任务时会把以 $ 开头的参数改写成环境变量。
    // 前导空格仅用于传输脚本，审批、历史和本机命令均保留原文。
    if matches!(command.program, "pwsh" | "powershell")
        && let Some(script) = args.last_mut()
        && script.starts_with('$')
    {
        script.insert(0, ' ');
    }
    let request = CreateTerminalRequest::new(session.clone(), command.program)
        .args(args)
        .cwd(protocol_path(&command.cwd))
        .output_byte_limit(command.output_limit as u64);
    let cx = client.cx.clone();
    let prepared = cx.prepare_request(request);
    let cancel_create = prepared.cancellation_handle();
    let (tx, mut rx) = oneshot::channel();
    // 取消请求不会丢弃迟到的响应，确保已经创建的终端总有所有者负责释放。
    prepared
        .on_receiving_result(move |result| async move {
            let _ = tx.send(result.ok().map(|reply| Lease {
                cx,
                session,
                id: reply.terminal_id,
                released: false,
            }));
            Ok(())
        })
        .map_err(|_| anyhow::anyhow!(CREATE_ERROR))?;

    let deadline = time::sleep(command.timeout);
    tokio::pin!(deadline);
    let opened = tokio::select! {
        biased;
        reply = &mut rx => Ok(reply.ok().flatten().context(CREATE_ERROR)?),
        _ = command.cancel.cancelled() => Err(ShellExit::Canceled),
        _ = &mut deadline => Err(ShellExit::TimedOut),
        _ = time::sleep(RPC_TIMEOUT) => Err(ShellExit::Exited(-1)),
    };
    let lease = match opened {
        Ok(lease) => lease,
        Err(reason) => {
            let _ = cancel_create.cancel();
            if let Ok(Ok(Some(lease))) = time::timeout(CLEANUP_TIMEOUT, rx).await {
                lease.kill().await;
                lease.release().await;
            }
            return Ok((reason, CREATE_ERROR.into()));
        }
    };

    let wait = WaitForTerminalExitRequest::new(lease.session.clone(), lease.id.clone());
    let status = if command.cancel.is_cancelled() {
        Some(ShellExit::Canceled)
    } else if tool.is_some_and(|id| lease.attach(&client, id).is_err()) {
        None
    } else {
        tokio::select! {
            biased;
            _ = command.cancel.cancelled() => Some(ShellExit::Canceled),
            _ = &mut deadline => Some(ShellExit::TimedOut),
            result = client.cx.send_request(wait).block_task() => result.ok().map(|reply| {
                let exit = reply.exit_status;
                let code = exit.exit_code.filter(|_| exit.signal.is_none())
                    .and_then(|code| i32::try_from(code).ok()).unwrap_or(-1);
                ShellExit::Exited(code)
            }),
        }
    };
    if !matches!(status, Some(ShellExit::Exited(_))) {
        lease.kill().await;
    }
    let mut output = match status {
        None => "无法确认编辑器终端的执行结果，请先核实，不要重复执行".into(),
        Some(ShellExit::Canceled) => String::new(),
        _ => tokio::select! {
            biased;
            _ = command.cancel.cancelled() => String::new(),
            result = lease.output(command.output_limit) => result.unwrap_or_else(|| {
                "无法获取编辑器终端输出，请勿重复执行命令".into()
            }),
        },
    };
    if !lease.release().await {
        output.push_str("\n[无法确认编辑器已释放终端]");
    }
    Ok((status.unwrap_or(ShellExit::Exited(-1)), output))
}
