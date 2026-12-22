use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol::{
    Agent, Error, Result, Stdio, on_receive_notification, on_receive_request,
    schema::ProtocolVersion,
    v1::schema::{
        AgentCapabilities, AuthenticateRequest, CancelNotification, CloseSessionRequest,
        CloseSessionResponse, CurrentModeUpdate, Implementation, InitializeRequest,
        InitializeResponse, ListSessionsRequest, LoadSessionRequest, LoadSessionResponse,
        NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, SessionCapabilities,
        SessionCloseCapabilities, SessionId, SessionListCapabilities, SessionNotification,
        SessionUpdate, SetSessionModeRequest, SetSessionModeResponse,
    },
};
use tokio::sync::{Mutex, watch};

use super::{Connection, history, invalid, missing_session, session::Conversation};

struct Slot {
    conversation: Arc<Mutex<Conversation>>,
    cancel: watch::Sender<()>,
}

#[derive(Default)]
struct Sessions {
    initialized: AtomicBool,
    slots: Mutex<HashMap<SessionId, Slot>>,
}

impl Sessions {
    fn ready(&self) -> Result<()> {
        if self.initialized.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(Error::new(-32600, "请先调用 initialize"))
        }
    }

    async fn insert(&self, session: Conversation, replay: Option<&Connection>) -> Result<()> {
        let mut slots = self.slots.lock().await;
        if let Some(slot) = slots.get(&session.id) {
            // 允许其他编辑器更新后重新加载，但不能覆盖运行中或发现工具期间已变化的会话。
            let current = slot.conversation.try_lock().map_err(|_| busy())?;
            if current.history.updated_at != session.history.updated_at {
                session.history.begin_write()?;
            }
        }
        if let Some(cx) = replay {
            session.history.replay(cx)?;
        }
        slots.insert(
            session.id.clone(),
            Slot {
                conversation: Arc::new(Mutex::new(session)),
                cancel: watch::channel(()).0,
            },
        );
        Ok(())
    }

    async fn change_mode(
        &self,
        req: SetSessionModeRequest,
        cx: &Connection,
    ) -> Result<SetSessionModeResponse> {
        let slots = self.slots.lock().await;
        let slot = slots
            .get(&req.session_id)
            .ok_or_else(|| missing_session(&req.session_id))?;
        let mut session = slot.conversation.try_lock().map_err(|_| busy())?;
        session.set_mode(&req.mode_id.0)?;
        cx.send_notification(SessionNotification::new(
            req.session_id,
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(req.mode_id)),
        ))?;
        Ok(SetSessionModeResponse::new())
    }
}

fn busy() -> Error {
    Error::new(-32600, "同一会话已有任务在执行，请先取消或等待完成")
}

pub(super) async fn serve(http: reqwest::Client) -> Result<()> {
    let sessions = Arc::new(Sessions::default());
    Agent
        .v1()
        .name("goldbot")
        .on_receive_request(
            async |_req: InitializeRequest, reply, _| {
                sessions.initialized.store(true, Ordering::Release);
                let capabilities = AgentCapabilities::new()
                    .load_session(true)
                    .session_capabilities(
                        SessionCapabilities::new()
                            .close(SessionCloseCapabilities::new())
                            .list(SessionListCapabilities::new()),
                    );
                reply.respond(
                    InitializeResponse::new(ProtocolVersion::V1)
                        .agent_info(Implementation::new("goldbot", env!("CARGO_PKG_VERSION")))
                        .agent_capabilities(capabilities),
                )
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |_req: AuthenticateRequest, reply, _| {
                reply.respond_with_error(invalid("请在 GoldBot 配置中设置模型密钥"))
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: NewSessionRequest, reply, cx| {
                if let Err(e) = sessions.ready() {
                    return reply.respond_with_error(e);
                }
                let sessions = sessions.clone();
                let http = http.clone();
                cx.spawn(async move {
                    let result = async {
                        let session = Conversation::open(req, None, http).await?;
                        let response =
                            NewSessionResponse::new(session.id.clone()).modes(session.modes());
                        sessions.insert(session, None).await?;
                        Ok(response)
                    }
                    .await;
                    reply.respond_with_result(result)
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: LoadSessionRequest, reply, cx| {
                if let Err(e) = sessions.ready() {
                    return reply.respond_with_error(e);
                }
                let sessions = sessions.clone();
                let http = http.clone();
                cx.clone().spawn(async move {
                    let result = async {
                        let setup = NewSessionRequest::new(req.cwd)
                            .mcp_servers(req.mcp_servers)
                            .additional_directories(req.additional_directories)
                            .system_prompt(req.system_prompt);
                        let session = Conversation::open(setup, Some(req.session_id), http).await?;
                        let response = LoadSessionResponse::new().modes(session.modes());
                        sessions.insert(session, Some(&cx)).await?;
                        Ok(response)
                    }
                    .await;
                    reply.respond_with_result(result)
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: ListSessionsRequest, reply, cx| {
                if let Err(e) = sessions.ready() {
                    return reply.respond_with_error(e);
                }
                cx.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || history::list(req))
                        .await
                        .unwrap_or_else(|_| Err(Error::internal_error()));
                    reply.respond_with_result(result)
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: SetSessionModeRequest, reply, cx| {
                reply.respond_with_result(sessions.change_mode(req, &cx).await)
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: PromptRequest, reply, cx| {
                let slots = sessions.slots.lock().await;
                let Some(slot) = slots.get(&req.session_id) else {
                    return reply.respond_with_error(missing_session(&req.session_id));
                };
                let Ok(mut session) = slot.conversation.clone().try_lock_owned() else {
                    return reply.respond_with_error(busy());
                };
                // 接收循环必须立即返回，否则等待审批时无法处理取消和客户端应答。
                let cancel = slot.cancel.subscribe();
                cx.clone().spawn(async move {
                    let result = session.prompt(req.prompt, cx, cancel).await;
                    drop(session);
                    reply.respond_with_result(result.map(PromptResponse::new))
                })
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async |req: CancelNotification, _| {
                if let Some(slot) = sessions.slots.lock().await.get(&req.session_id) {
                    slot.cancel.send_replace(());
                }
                Ok(())
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            async |req: CloseSessionRequest, reply, cx| {
                let slot = sessions.slots.lock().await.remove(&req.session_id);
                if let Some(slot) = slot {
                    slot.cancel.send_replace(());
                    cx.spawn(async move {
                        drop(slot.conversation.lock().await);
                        reply.respond(CloseSessionResponse::new())
                    })
                } else {
                    reply.respond(CloseSessionResponse::new())
                }
            },
            on_receive_request!(),
        )
        .connect_to(Stdio::new())
        .await
}
