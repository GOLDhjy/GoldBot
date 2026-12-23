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
        CloseSessionResponse, CurrentModeUpdate, DeleteSessionRequest, DeleteSessionResponse,
        Implementation, InitializeRequest, InitializeResponse, ListSessionsRequest,
        LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
        PromptRequest, PromptResponse, SessionCapabilities, SessionCloseCapabilities,
        SessionDeleteCapabilities, SessionId, SessionListCapabilities, SessionNotification,
        SessionOptionsCapabilities, SessionOptionsRequest, SessionOptionsResponse, SessionUpdate,
        SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
        SetSessionModeResponse,
    },
};
use tokio::sync::{Mutex, watch};

use super::{Connection, history, invalid, missing_session, session::Conversation, session_error};
use crate::{
    session::{Session, SessionManager, workspace},
    types::SessionSettings as Settings,
};

// 这里只管理本连接的任务、取消通知和路由。持久化与写入互斥统一交给会话核心。
struct Slot {
    conversation: Arc<Mutex<Conversation>>,
    session: Session,
    cancel: watch::Sender<()>,
}

#[derive(Default)]
struct Routes {
    open: HashMap<SessionId, Slot>,
    loading: HashMap<SessionId, watch::Sender<()>>,
}

impl Routes {
    fn insert(
        &mut self,
        conversation: Conversation,
        settings: Settings,
        replay: Option<&Connection>,
    ) -> Result<SessionId> {
        let session = conversation.session().clone();
        let id = SessionId::new(session.id().to_owned());
        session
            .activate(settings)
            .map_err(|error| session_error(&id, error))?;
        if let Some(cx) = replay {
            history::replay(&session, cx)?;
        }
        if let Some(previous) = self.open.get(&id) {
            previous.session.close()?;
        }
        self.open.insert(
            id.clone(),
            Slot {
                session,
                conversation: Arc::new(Mutex::new(conversation)),
                cancel: watch::channel(()).0,
            },
        );
        Ok(id)
    }

    fn idle(&self, id: &SessionId) -> Result<()> {
        if self.loading.contains_key(id)
            || self
                .open
                .get(id)
                .is_some_and(|slot| slot.conversation.try_lock().is_err())
        {
            return Err(busy());
        }
        Ok(())
    }

    fn reserve(&mut self, id: &SessionId) -> Result<watch::Receiver<()>> {
        self.idle(id)?;
        let (stop, cancel) = watch::channel(());
        self.loading.insert(id.clone(), stop);
        Ok(cancel)
    }
}

#[derive(Default)]
struct Sessions {
    initialized: AtomicBool,
    manager: SessionManager,
    routes: Mutex<Routes>,
}

impl Sessions {
    fn ready(&self) -> Result<()> {
        if self.initialized.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(Error::new(-32600, "请先调用 initialize"))
        }
    }

    async fn load(
        &self,
        req: LoadSessionRequest,
        http: reqwest::Client,
        cx: &Connection,
        mut cancel: watch::Receiver<()>,
    ) -> Result<LoadSessionResponse> {
        let id = req.session_id;
        let setup = NewSessionRequest::new(req.cwd)
            .config_options(req.config_options)
            .mcp_servers(req.mcp_servers)
            .additional_directories(req.additional_directories)
            .system_prompt(req.system_prompt);
        let result = tokio::select! {
            biased;
            _ = cancel.changed() => return Err(missing_session(&id)),
            opened = Conversation::open(&self.manager, setup, Some(id.clone()), http) => opened,
        };
        // close 与异步初始化同时完成时，只有最初预留的加载任务仍有效才可回放、写盘或注册。
        let mut routes = self.routes.lock().await;
        if cancel.has_changed().unwrap_or(true) {
            return Err(missing_session(&id));
        }
        routes.loading.remove(&id);
        let (conversation, settings) = result?;
        routes.insert(conversation, settings.clone(), Some(cx))?;
        Ok(LoadSessionResponse::new()
            .modes(settings.modes())
            .config_options(settings.options()))
    }

    async fn change(&self, id: &SessionId, key: &str, value: &str) -> Result<Settings> {
        let routes = self.routes.lock().await;
        if routes.loading.contains_key(id) {
            return Err(busy());
        }
        let slot = routes.open.get(id).ok_or_else(|| missing_session(id))?;
        slot.session
            .change(|settings| settings.set(key, value))
            .map_err(|error| session_error(id, error))
    }

    async fn delete(&self, id: &SessionId) -> Result<DeleteSessionResponse> {
        self.ready()?;
        let mut routes = self.routes.lock().await;
        routes.idle(id)?;
        let result = match routes.open.get(id) {
            Some(slot) => slot.session.delete(),
            None => self.manager.delete(&id.0),
        };
        match result {
            Ok(()) | Err(crate::session::SessionError::NotFound) => {
                routes.open.remove(id);
                Ok(DeleteSessionResponse::new())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn options(&self, req: SessionOptionsRequest) -> Result<SessionOptionsResponse> {
        self.ready()?;
        if !req.additional_directories.is_empty() {
            return Err(invalid("不支持额外目录"));
        }
        let cwd = workspace(&req.cwd)?;
        // 查询不创建会话、不启动 MCP，也不向客户端回放任何消息。
        let settings = match req.session_id {
            Some(id) => self
                .manager
                .inspect(&cwd, &id.0)
                .map_err(|error| session_error(&id, error))?
                .settings(),
            None => Settings::defaults(),
        };
        Ok(SessionOptionsResponse::new()
            .modes(settings.modes())
            .config_options(settings.options()))
    }

    async fn change_option(
        &self,
        req: SetSessionConfigOptionRequest,
    ) -> Result<SetSessionConfigOptionResponse> {
        let value = req
            .value
            .as_value_id()
            .ok_or_else(|| invalid("配置值必须为选项标识符"))?;
        let settings = self
            .change(&req.session_id, &req.config_id.0, &value.0)
            .await?;
        Ok(SetSessionConfigOptionResponse::new(settings.options()))
    }

    async fn change_mode(
        &self,
        req: SetSessionModeRequest,
        cx: &Connection,
    ) -> Result<SetSessionModeResponse> {
        self.change(&req.session_id, "mode", &req.mode_id.0).await?;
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
                            .options(SessionOptionsCapabilities::new())
                            .close(SessionCloseCapabilities::new())
                            .delete(SessionDeleteCapabilities::new())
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
            async |req: SessionOptionsRequest, reply, _| {
                reply.respond_with_result(sessions.options(req))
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
                        let (conversation, settings) =
                            Conversation::open(&sessions.manager, req, None, http).await?;
                        let id = sessions.routes.lock().await.insert(
                            conversation,
                            settings.clone(),
                            None,
                        )?;
                        Ok(NewSessionResponse::new(id)
                            .modes(settings.modes())
                            .config_options(settings.options()))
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
                // 在启动任何 MCP 进程前占用会话，确保后到的 close 可以取消并等待本次加载。
                let cancel = match sessions.routes.lock().await.reserve(&req.session_id) {
                    Ok(cancel) => cancel,
                    Err(error) => return reply.respond_with_error(error),
                };
                let sessions = sessions.clone();
                let http = http.clone();
                cx.clone().spawn(async move {
                    reply.respond_with_result(sessions.load(req, http, &cx, cancel).await)
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: ListSessionsRequest, reply, cx| {
                if let Err(e) = sessions.ready() {
                    return reply.respond_with_error(e);
                }
                let manager = sessions.manager.clone();
                cx.spawn(async move {
                    let result = tokio::task::spawn_blocking(move || history::list(&manager, req))
                        .await
                        .unwrap_or_else(|_| Err(Error::internal_error()));
                    reply.respond_with_result(result)
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: SetSessionConfigOptionRequest, reply, _| {
                reply.respond_with_result(sessions.change_option(req).await)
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
                let routes = sessions.routes.lock().await;
                if routes.loading.contains_key(&req.session_id) {
                    return reply.respond_with_error(busy());
                }
                let Some(slot) = routes.open.get(&req.session_id) else {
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
                if let Some(slot) = sessions.routes.lock().await.open.get(&req.session_id) {
                    slot.cancel.send_replace(());
                }
                Ok(())
            },
            on_receive_notification!(),
        )
        .on_receive_request(
            async |req: DeleteSessionRequest, reply, _| {
                reply.respond_with_result(sessions.delete(&req.session_id).await)
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: CloseSessionRequest, reply, cx| {
                let mut routes = sessions.routes.lock().await;
                let slot = routes.open.remove(&req.session_id);
                let loading = routes.loading.remove(&req.session_id);
                if let Some(stop) = &loading {
                    stop.send_replace(());
                }
                if let Some(slot) = &slot {
                    slot.cancel.send_replace(());
                }
                drop(routes);
                cx.spawn(async move {
                    if let Some(stop) = loading {
                        stop.closed().await;
                    }
                    if let Some(slot) = slot {
                        drop(slot.conversation.lock().await);
                        slot.session.close()?;
                    }
                    reply.respond(CloseSessionResponse::new())
                })
            },
            on_receive_request!(),
        )
        .connect_to(Stdio::new())
        .await
}
