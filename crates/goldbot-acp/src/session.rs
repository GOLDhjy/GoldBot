use std::{collections::HashMap, path::PathBuf, sync::Arc};

use agent_client_protocol::{
    Error, Result,
    v1::schema::{
        ContentBlock, NewSessionRequest, SessionId, SessionUpdate, StopReason, SystemPrompt,
        SystemPromptMode,
    },
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use goldbot_core::{
    ApprovalId, CoreEvent, EventReceiver, HostBridges, NoticeLevel, OpenSessionRequest,
    OpenedSession, QuestionId, SessionHandle, SessionPolicy, SessionSettings as Settings,
    TurnStatus, workspace,
};

use super::{
    capabilities::Client, config::SessionSettingsExt, elicitation, events, filesystem, history,
    invalid, map_session_error, mcp, permission,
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

/// 核心通知与宿主请求来自不同任务。发送文件或终端请求前，先让本会话转发早已入队的工具状态。
#[derive(Clone)]
pub(super) struct BeforeIo(mpsc::UnboundedSender<oneshot::Sender<()>>);

impl BeforeIo {
    pub async fn wait(&self) -> anyhow::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.0.send(tx).map_err(|_| anyhow::anyhow!("会话已关闭"))?;
        rx.await.map_err(|_| anyhow::anyhow!("工具调用已取消"))
    }
}

pub(super) struct OpenContext {
    unsupported_mcp: usize,
    before_io: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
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

/// 将 ACP 新建/恢复参数转换为统一的 `OpenSessionRequest`，并在启动 MCP 前完成全部静态校验。
pub(super) fn build_open_request(
    req: NewSessionRequest,
    client: Client,
) -> Result<(OpenSessionRequest, OpenContext)> {
    let cwd = workspace(&req.cwd).map_err(map_session_error)?;
    let system_prompt_append = append_prompt(req.system_prompt)?;
    // 预先校验初始配置项无重复键，避免无效参数仍启动 MCP。
    Settings::defaults().apply_initial(&req.config_options)?;
    let (servers, unsupported) = mcp::parse_servers(&cwd, req.mcp_servers)?;

    let (tx, before_io) = mpsc::unbounded_channel();
    let files = BeforeIo(tx);
    let terminals = files.clone();
    let client_for_fs = client.clone();
    let client_for_term = client;
    let bridges = HostBridges::default()
        .with_session_fs(Arc::new(move |sid: &str| {
            filesystem::host(
                &client_for_fs,
                &SessionId::new(sid.to_owned()),
                files.clone(),
            )
        }))
        .with_session_terminal(Arc::new(
            move |sid: &str, tool_id: &str, worker: Option<uuid::Uuid>| {
                terminal_host(&client_for_term, sid, tool_id, worker, terminals.clone())
            },
        ));

    let initial_options = req.config_options;
    let mut open_req = OpenSessionRequest::interactive_local(cwd)
        .with_policy(SessionPolicy::acp_hosted(servers))
        .with_additional_directories(req.additional_directories)
        .with_bridges(bridges)
        .with_settings_override(Arc::new(move |settings| {
            let _ = settings.apply_initial(&initial_options);
        }));
    if !system_prompt_append.is_empty() {
        open_req = open_req.with_system_prompt_append(system_prompt_append);
    }
    Ok((
        open_req,
        OpenContext {
            unsupported_mcp: unsupported,
            before_io,
        },
    ))
}

fn terminal_host(
    client: &Client,
    sid: &str,
    tool_id: &str,
    worker: Option<uuid::Uuid>,
    before_io: BeforeIo,
) -> Option<goldbot_core::terminal::Terminal> {
    super::terminal::host(
        client,
        &SessionId::new(sid.to_owned()),
        tool_id,
        worker,
        before_io,
    )
}

pub(super) struct Conversation {
    handle: SessionHandle,
    events: EventReceiver,
    before_io: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    additional_directories: Vec<PathBuf>,
}

impl Conversation {
    pub fn from_opened(opened: OpenedSession, context: OpenContext) -> (Self, Settings, Ready) {
        let OpenedSession {
            handle,
            snapshot,
            mut events,
        } = opened;

        let OpenContext {
            unsupported_mcp,
            before_io,
        } = context;
        let mut warnings = Vec::new();
        if unsupported_mcp > 0 {
            warnings.push(format!(
                "当前支持 stdio 和 HTTP，已跳过 {unsupported_mcp} 个使用其他传输方式的 MCP 服务。"
            ));
        }
        while let Ok(ev) = events.try_recv() {
            if let CoreEvent::Notice {
                level: NoticeLevel::Warning,
                message,
                ..
            } = ev
            {
                warnings.push(message);
            }
        }
        let warning = (!warnings.is_empty()).then(|| warnings.concat());
        let ready = Ready {
            commands: super::commands::available(&snapshot.commands),
            warning,
        };
        let settings = snapshot.settings;
        let conversation = Self {
            handle,
            events,
            additional_directories: snapshot.additional_directories,
            before_io,
        };
        (conversation, settings, ready)
    }

    pub fn handle(&self) -> &SessionHandle {
        &self.handle
    }

    pub fn additional_directories(&self) -> &[PathBuf] {
        &self.additional_directories
    }

    pub async fn prompt(
        &mut self,
        blocks: Vec<ContentBlock>,
        client: Client,
        mut cancel: watch::Receiver<()>,
    ) -> Result<StopReason> {
        let input = history::parse_prompt(blocks).await?;
        let id = SessionId::new(self.handle.id().to_owned());

        // 清空上一轮结束后可能残留的非轮次通知，避免混入本轮事件流。
        while self.events.try_recv().is_ok() {}

        self.handle
            .submit_turn(input)
            .await
            .map_err(map_session_error)?;

        let cx = client.cx.clone();
        let cancel_handle = self.handle.clone();
        let cancel_watcher = tokio::spawn(async move {
            tokio::select! {
                _ = cancel.changed() => cancel_handle.cancel_turn(),
                _ = cx.incoming_closed() => cancel_handle.cancel_turn(),
            }
        });

        let mut pending_approvals: HashMap<ApprovalId, JoinHandle<()>> = HashMap::new();
        let mut pending_questions: HashMap<QuestionId, JoinHandle<()>> = HashMap::new();
        let mut failure_reason: Option<String> = None;
        let mut send_error: Option<Error> = None;

        let mut waiting: Option<oneshot::Sender<()>> = None;
        let status = loop {
            let event = if let Some(ack) = waiting.take() {
                // 收到信号之后再检查事件队列，消除两个通道同时就绪时的竞态。
                if let Ok(event) = self.events.try_recv() {
                    waiting = Some(ack);
                    event
                } else {
                    if send_error.is_none() {
                        let _ = ack.send(());
                    }
                    continue;
                }
            } else {
                tokio::select! {
                    Some(ack)=self.before_io.recv()=>{waiting=Some(ack);continue}
                    event=self.events.recv()=>match event{Some(event)=>event,None=>break TurnStatus::Cancelled}
                }
            };
            match event {
                CoreEvent::ApprovalRequested(req) => {
                    let req_id = req.id;
                    let client = client.clone();
                    let sid = id.clone();
                    let handle = self.handle.clone();
                    let task = tokio::spawn(async move {
                        let decision = permission::request(&client, &sid, req).await;
                        let _ = handle.respond_approval(req_id, decision);
                    });
                    pending_approvals.insert(req_id, task);
                }
                CoreEvent::ApprovalCancelled { id: req_id } => {
                    if let Some(task) = pending_approvals.remove(&req_id) {
                        task.abort();
                    }
                }
                CoreEvent::QuestionRequested(req) => {
                    let req_id = req.id;
                    let client = client.clone();
                    let sid = id.clone();
                    let handle = self.handle.clone();
                    let task = tokio::spawn(async move {
                        let reply = elicitation::ask(&client, &sid, &req.question).await;
                        let _ = handle.respond_question(req_id, reply);
                    });
                    pending_questions.insert(req_id, task);
                }
                CoreEvent::QuestionCancelled { id: req_id } => {
                    if let Some(task) = pending_questions.remove(&req_id) {
                        task.abort();
                    }
                }
                CoreEvent::Failed { message, llm_error } => {
                    let reason = llm_error.map(|err| err.diagnostic()).unwrap_or(message);
                    failure_reason.get_or_insert(reason);
                }
                CoreEvent::TurnFinished { status, .. } => break status,
                other => {
                    if send_error.is_none()
                        && let Err(err) = events::send_core_event(&id, &client, other)
                    {
                        send_error = Some(err);
                        self.handle.cancel_turn();
                    }
                }
            }
        };

        cancel_watcher.abort();
        for (_, task) in pending_approvals {
            task.abort();
        }
        for (_, task) in pending_questions {
            task.abort();
        }

        if let Some(err) = send_error {
            return Err(err);
        }
        Ok(match status {
            TurnStatus::Cancelled => StopReason::Cancelled,
            TurnStatus::LimitReached => StopReason::MaxTurnRequests,
            TurnStatus::Completed | TurnStatus::WaitingForAnswer => StopReason::EndTurn,
            TurnStatus::Failed => {
                return Err(Error::new(
                    -32603,
                    failure_reason.unwrap_or_else(|| "Internal error".into()),
                ));
            }
            _ => return Err(Error::internal_error()),
        })
    }
}
