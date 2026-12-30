use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, MutexGuard},
    time::Duration,
};

use agent_client_protocol::{
    Agent, Error, Result, Stdio, on_receive_notification, on_receive_request,
    v1::Responder,
    v1::schema::{
        AuthenticateRequest, CancelNotification, CloseSessionRequest, CloseSessionResponse,
        CurrentModeUpdate, DeleteSessionRequest, DeleteSessionResponse, InitializeRequest,
        ListSessionsRequest, LoadSessionRequest, LoadSessionResponse, NewSessionRequest,
        NewSessionResponse, PromptRequest, PromptResponse, ResumeSessionRequest,
        ResumeSessionResponse, SessionId, SessionInfoUpdate, SessionNotification,
        SessionOptionsRequest, SessionOptionsResponse, SessionUpdate,
        SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
        SetSessionModeResponse, SetSessionTitleRequest, SetSessionTitleResponse,
    },
};
use tokio::sync::{Mutex, watch};

use goldbot_core::{
    AdditionalDirectories, CoreConfig, CoreEngine, ModelCatalog, SessionError, SessionHandle,
    SessionSettings as Settings, workspace,
};

use super::{
    Connection,
    capabilities::{Client, Handshake},
    config::SessionSettingsExt,
    history, invalid, map_session_error, missing_session,
    session::{Conversation, Ready, build_open_request},
    session_error,
};

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

// 这里只管理本连接的任务、取消通知和路由。持久化、执行与写入互斥统一交给 CoreEngine。
struct Slot {
    additional_directories: Vec<PathBuf>,
    conversation: Arc<Mutex<Conversation>>,
    handle: SessionHandle,
    cancel: watch::Sender<()>,
}

struct LoadingEntry {
    token: u64,
    stop: watch::Sender<()>,
}

#[derive(Default)]
struct Routes {
    open: HashMap<SessionId, Slot>,
    loading: HashMap<SessionId, LoadingEntry>,
    next_load: u64,
    closing: bool,
}

impl Routes {
    /// 注册已激活会话并返回被替换的旧 `Slot`，由调用方在锁外关闭和释放。
    fn insert(&mut self, conversation: Conversation) -> Result<(SessionId, Option<Slot>)> {
        let handle = conversation.handle().clone();
        if self.closing {
            return Err(Error::internal_error());
        }
        let id = SessionId::new(handle.id().to_owned());
        let previous = self.open.insert(
            id.clone(),
            Slot {
                additional_directories: conversation.additional_directories().to_vec(),
                handle,
                conversation: Arc::new(Mutex::new(conversation)),
                cancel: watch::channel(()).0,
            },
        );
        Ok((id, previous))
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

    fn reserve(&mut self, id: &SessionId) -> Result<(u64, watch::Receiver<()>)> {
        if self.closing {
            return Err(Error::internal_error());
        }
        self.idle(id)?;
        self.next_load = self.next_load.wrapping_add(1);
        let token = self.next_load;
        let (stop, cancel) = watch::channel(());
        self.loading
            .insert(id.clone(), LoadingEntry { token, stop });
        Ok((token, cancel))
    }

    fn remove_loading(&mut self, id: &SessionId, token: u64) {
        if self
            .loading
            .get(id)
            .is_some_and(|entry| entry.token == token)
        {
            self.loading.remove(id);
        }
    }
}

struct Sessions {
    handshake: Handshake,
    engine: CoreEngine,
    routes: StdMutex<Routes>,
}

/// 保证异步加载任务异常、取消或派发失败时都能释放 `routes.loading` 占位。
struct LoadingGuard {
    sessions: Arc<Sessions>,
    id: SessionId,
    token: u64,
    armed: bool,
}

impl LoadingGuard {
    fn new(sessions: Arc<Sessions>, id: SessionId, token: u64) -> Self {
        Self {
            sessions,
            id,
            token,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.sessions
                .lock_routes()
                .remove_loading(&self.id, self.token);
        }
    }
}

// 两种恢复请求共用接管和取消流程，仅 load 向客户端回放历史。
enum RestoreReply {
    Load(Responder<LoadSessionResponse>),
    Resume(Responder<ResumeSessionResponse>),
}

impl RestoreReply {
    fn respond(self, result: Result<Settings>, catalog: &ModelCatalog) -> Result<()> {
        match self {
            Self::Load(reply) => reply.respond_with_result(result.map(|settings| {
                LoadSessionResponse::new()
                    .modes(settings.modes())
                    .config_options(settings.options(catalog))
            })),
            Self::Resume(reply) => reply.respond_with_result(result.map(|settings| {
                ResumeSessionResponse::new()
                    .modes(settings.modes())
                    .config_options(settings.options(catalog))
            })),
        }
    }
}

impl Sessions {
    fn new(engine: CoreEngine) -> Self {
        Self {
            handshake: Handshake::default(),
            engine,
            routes: StdMutex::default(),
        }
    }

    fn lock_routes(&self) -> MutexGuard<'_, Routes> {
        self.routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 连接断开或退出前取消全部运行中任务与挂起加载，等待核心收尾落盘并释放会话锁。
    async fn shutdown(&self) {
        let (open, loading) = {
            let mut routes = self.lock_routes();
            routes.closing = true;
            let open = routes
                .open
                .drain()
                .map(|(_, slot)| slot)
                .collect::<Vec<_>>();
            let loading = routes
                .loading
                .drain()
                .map(|(_, entry)| entry.stop)
                .collect::<Vec<_>>();
            (open, loading)
        };
        for stop in &loading {
            stop.send_replace(());
        }
        for slot in &open {
            slot.cancel.send_replace(());
            slot.handle.cancel_turn();
        }
        let engine = self.engine.clone();
        let _ = tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async move {
            for stop in loading {
                stop.closed().await;
            }
            for slot in open {
                drop(slot.conversation.lock().await);
                let _ = slot.handle.close().await;
            }
            engine.shutdown().await;
        })
        .await;
    }

    async fn new_session(
        &self,
        req: NewSessionRequest,
        client: Client,
    ) -> Result<(NewSessionResponse, Ready)> {
        let (open_req, open_context) = build_open_request(req, client)?;
        let opened = self
            .engine
            .create_session(open_req)
            .await
            .map_err(map_session_error)?;
        let (conversation, settings, ready) = Conversation::from_opened(opened, open_context);
        let handle = conversation.handle().clone();
        let inserted = self.lock_routes().insert(conversation);
        let (id, previous) = match inserted {
            Ok(pair) => pair,
            Err(error) => {
                let _ = handle.close().await;
                return Err(error);
            }
        };
        if let Some(previous) = previous {
            let _ = previous.handle.close().await;
        }
        let catalog = self.engine.catalog();
        let response = NewSessionResponse::new(id)
            .modes(settings.modes())
            .config_options(settings.options(&catalog));
        Ok((response, ready))
    }

    async fn start_restore(
        self: &Arc<Self>,
        id: SessionId,
        setup: NewSessionRequest,
        reply: RestoreReply,
        cx: &Connection,
    ) -> Result<()> {
        let catalog = self.engine.catalog();
        let client = match self.handshake.client(cx) {
            Ok(client) => client,
            Err(error) => return reply.respond(Err(error), &catalog),
        };
        if let Err(error) = self.handshake.require_root(&id) {
            return reply.respond(Err(error), &catalog);
        }
        // 在启动任何 MCP 进程前占用会话，确保后到的 close 可以取消并等待本次加载。
        let (token, cancel) = match self.lock_routes().reserve(&id) {
            Ok(reserved) => reserved,
            Err(error) => return reply.respond(Err(error), &catalog),
        };
        let guard = LoadingGuard::new(self.clone(), id.clone(), token);
        let sessions = self.clone();
        cx.spawn(async move {
            let do_replay = matches!(reply, RestoreReply::Load(_));
            match sessions
                .restore(&id, setup, client.clone(), do_replay, cancel, guard)
                .await
            {
                Ok((settings, ready)) => {
                    let catalog = sessions.engine.catalog();
                    if reply.respond(Ok(settings), &catalog).is_ok() {
                        let _ = ready.send(&client, &id);
                    }
                }
                Err(error) => {
                    let catalog = sessions.engine.catalog();
                    let _ = reply.respond(Err(error), &catalog);
                }
            }
            Ok(())
        })
    }

    async fn restore(
        &self,
        id: &SessionId,
        setup: NewSessionRequest,
        client: Client,
        do_replay: bool,
        mut cancel: watch::Receiver<()>,
        mut guard: LoadingGuard,
    ) -> Result<(Settings, Ready)> {
        let (open_req, open_context) = build_open_request(setup, client.clone())?;
        let prepared = tokio::select! {
            biased;
            _ = cancel.changed() => return Err(missing_session(id)),
            res = self.engine.prepare_open_session(id.0.to_string(), open_req) => {
                res.map_err(|error| session_error(id, error))?
            }
        };

        // 激活落盘前再次核对取消与关闭状态，并在锁外关闭同 ID 旧句柄，防止在锁内阻塞或丢弃资源。
        let previous = {
            let mut routes = self.lock_routes();
            if cancel.has_changed().unwrap_or(true) || routes.closing {
                return Err(missing_session(id));
            }
            routes.open.remove(id)
        };
        if let Some(previous) = previous {
            drop(previous.conversation.lock().await);
            let _ = previous.handle.close().await;
        }

        let opened = self
            .engine
            .activate_prepared(prepared)
            .await
            .map_err(|error| session_error(id, error))?;
        let (conversation, settings, ready) = Conversation::from_opened(opened, open_context);
        let handle = conversation.handle().clone();

        if do_replay {
            let turns = handle
                .raw_history()
                .await
                .map_err(|error| session_error(id, error))?;
            if cancel.has_changed().unwrap_or(true) {
                let _ = handle.close().await;
                return Err(missing_session(id));
            }
            if let Err(error) = history::replay(id, turns, &client) {
                let _ = handle.close().await;
                return Err(error);
            }
        }

        let insert_result = {
            let mut routes = self.lock_routes();
            if cancel.has_changed().unwrap_or(true) || routes.closing {
                Err(missing_session(id))
            } else {
                routes.remove_loading(id, guard.token);
                guard.disarm();
                routes.insert(conversation).map(|(_, previous)| previous)
            }
        };
        let previous = match insert_result {
            Ok(previous) => previous,
            Err(error) => {
                let _ = handle.close().await;
                return Err(error);
            }
        };
        if let Some(previous) = previous {
            let _ = previous.handle.close().await;
        }
        Ok((settings, ready))
    }

    async fn set_title(
        &self,
        req: SetSessionTitleRequest,
        cx: &Connection,
    ) -> Result<SetSessionTitleResponse> {
        self.handshake.ready()?;
        let id = req.session_id;
        self.handshake.require_root(&id)?;
        let active = {
            let routes = self.lock_routes();
            if routes.loading.contains_key(&id) {
                return Err(busy());
            }
            routes.open.get(&id).map(|slot| slot.handle.clone())
        };
        let title = match &active {
            Some(handle) => handle.set_title(req.title).await,
            None => {
                self.engine
                    .rename_session(id.0.to_string(), req.title)
                    .await
            }
        }
        .map_err(|error| session_error(&id, error))?;
        if active.is_some() {
            cx.send_notification(SessionNotification::new(
                id,
                SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title.clone())),
            ))?;
        }
        Ok(SetSessionTitleResponse::new(title))
    }

    async fn change(&self, id: &SessionId, key: &str, value: &str) -> Result<Settings> {
        self.handshake.ready()?;
        self.handshake.require_root(id)?;
        let handle = {
            let routes = self.lock_routes();
            if routes.loading.contains_key(id) {
                return Err(busy());
            }
            routes
                .open
                .get(id)
                .map(|slot| slot.handle.clone())
                .ok_or_else(|| missing_session(id))?
        };
        handle
            .set_option(key, value)
            .await
            .map_err(|error| session_error(id, error))
    }

    async fn delete(self: &Arc<Self>, id: &SessionId) -> Result<DeleteSessionResponse> {
        self.handshake.ready()?;
        self.handshake.require_root(id)?;
        let (token, active) = {
            let mut routes = self.lock_routes();
            let (token, _cancel) = routes.reserve(id)?;
            let active = routes.open.get(id).map(|slot| slot.handle.clone());
            (token, active)
        };
        let _guard = LoadingGuard::new(self.clone(), id.clone(), token);
        let result = match active {
            Some(handle) => handle.delete().await,
            None => self.engine.delete_session(id.0.to_string()).await,
        };
        match result {
            Ok(()) | Err(SessionError::NotFound) => {
                let removed = self.lock_routes().open.remove(id);
                drop(removed);
                Ok(DeleteSessionResponse::new())
            }
            Err(error) => Err(map_session_error(error)),
        }
    }

    async fn options(&self, req: SessionOptionsRequest) -> Result<SessionOptionsResponse> {
        self.handshake.ready()?;
        if let Some(id) = &req.session_id {
            self.handshake.require_root(id)?;
        }
        let cwd = workspace(&req.cwd).map_err(map_session_error)?;
        AdditionalDirectories::new(&cwd, &req.additional_directories).map_err(map_session_error)?;
        // 查询不创建会话、不启动 MCP，也不向客户端回放任何消息。
        let settings = match req.session_id {
            Some(id) => {
                // 运行中的模式可能包含不落盘的 Yolo 授权。
                let active = self
                    .lock_routes()
                    .open
                    .get(&id)
                    .map(|slot| slot.handle.clone());
                match active {
                    Some(handle) if handle.cwd() == cwd => handle.snapshot().settings,
                    Some(_) => return Err(missing_session(&id)),
                    None => self
                        .engine
                        .inspect_session_settings(cwd, id.0.to_string())
                        .await
                        .map_err(|error| session_error(&id, error))?,
                }
            }
            None => Settings::defaults(),
        };
        let catalog = self.engine.catalog();
        Ok(SessionOptionsResponse::new()
            .modes(settings.modes())
            .config_options(settings.options(&catalog)))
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
        let catalog = self.engine.catalog();
        Ok(SetSessionConfigOptionResponse::new(
            settings.options(&catalog),
        ))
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

pub(super) async fn serve() -> Result<()> {
    let engine = CoreEngine::with_runtime(CoreConfig::default(), tokio::runtime::Handle::current())
        .map_err(|_| Error::internal_error())?;
    let sessions = Arc::new(Sessions::new(engine));
    let drain = sessions.clone();
    let result = Agent
        .v1()
        .name("goldbot")
        .on_receive_request(
            async |req: InitializeRequest, reply, _| {
                let catalog = sessions.engine.catalog();
                reply.respond_with_result(sessions.handshake.initialize(req, &catalog))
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
                reply.respond_with_result(sessions.options(req).await)
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: NewSessionRequest, reply, cx| {
                let client = match sessions.handshake.client(&cx) {
                    Ok(client) => client,
                    Err(e) => return reply.respond_with_error(e),
                };
                let sessions = sessions.clone();
                cx.spawn(async move {
                    let (response, ready) = match sessions.new_session(req, client.clone()).await {
                        Ok(opened) => opened,
                        Err(error) => {
                            let _ = reply.respond_with_error(error);
                            return Ok(());
                        }
                    };
                    let id = response.session_id.clone();
                    if reply.respond(response).is_ok() {
                        let _ = ready.send(&client, &id);
                    }
                    Ok(())
                })
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: LoadSessionRequest, reply, cx| {
                let setup = NewSessionRequest::new(req.cwd)
                    .config_options(req.config_options)
                    .mcp_servers(req.mcp_servers)
                    .additional_directories(req.additional_directories)
                    .system_prompt(req.system_prompt);
                sessions
                    .start_restore(req.session_id, setup, RestoreReply::Load(reply), &cx)
                    .await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: ResumeSessionRequest, reply, cx| {
                let setup = NewSessionRequest::new(req.cwd)
                    .config_options(req.config_options)
                    .mcp_servers(req.mcp_servers)
                    .additional_directories(req.additional_directories)
                    .system_prompt(req.system_prompt);
                sessions
                    .start_restore(req.session_id, setup, RestoreReply::Resume(reply), &cx)
                    .await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: SetSessionTitleRequest, reply, cx| {
                reply.respond_with_result(sessions.set_title(req, &cx).await)
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async |req: ListSessionsRequest, reply, cx| {
                if let Err(e) = sessions.handshake.ready() {
                    return reply.respond_with_error(e);
                }
                let engine = sessions.engine.clone();
                let sessions = sessions.clone();
                cx.spawn(async move {
                    let mut result = history::list(&engine, req).await;
                    if let Ok(list) = &mut result {
                        let routes = sessions.lock_routes();
                        for info in &mut list.sessions {
                            if let Some(slot) = routes.open.get(&info.session_id) {
                                info.additional_directories = slot
                                    .additional_directories
                                    .iter()
                                    .map(|path| super::protocol_path(path))
                                    .collect();
                            }
                        }
                    }
                    let _ = reply.respond_with_result(result);
                    Ok(())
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
                let client = match sessions.handshake.client(&cx) {
                    Ok(client) => client,
                    Err(e) => return reply.respond_with_error(e),
                };
                if let Err(error) = sessions.handshake.require_root(&req.session_id) {
                    return reply.respond_with_error(error);
                }
                let (mut session, cancel) = {
                    let routes = sessions.lock_routes();
                    if routes.loading.contains_key(&req.session_id) {
                        return reply.respond_with_error(busy());
                    }
                    let Some(slot) = routes.open.get(&req.session_id) else {
                        return reply.respond_with_error(missing_session(&req.session_id));
                    };
                    let Ok(session) = slot.conversation.clone().try_lock_owned() else {
                        return reply.respond_with_error(busy());
                    };
                    (session, slot.cancel.subscribe())
                };
                // 接收循环必须立即返回，否则等待审批时无法处理取消和客户端应答。
                cx.spawn(async move {
                    let result = session.prompt(req.prompt, client, cancel).await;
                    drop(session);
                    let _ = reply.respond_with_result(result.map(PromptResponse::new));
                    Ok(())
                })
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async |req: CancelNotification, _| {
                // 目前子会话不声明独立取消能力，通知只匹配已打开的根会话。
                if let Some(slot) = sessions.lock_routes().open.get(&req.session_id) {
                    slot.cancel.send_replace(());
                    slot.handle.cancel_turn();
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
                if let Err(error) = sessions.handshake.ready() {
                    return reply.respond_with_error(error);
                }
                if let Err(error) = sessions.handshake.require_root(&req.session_id) {
                    return reply.respond_with_error(error);
                }
                let (slot, loading) = {
                    let mut routes = sessions.lock_routes();
                    let slot = routes.open.remove(&req.session_id);
                    let loading = routes.loading.remove(&req.session_id).map(|e| e.stop);
                    if let Some(stop) = &loading {
                        stop.send_replace(());
                    }
                    if let Some(slot) = &slot {
                        slot.cancel.send_replace(());
                        slot.handle.cancel_turn();
                    }
                    (slot, loading)
                };
                cx.spawn(async move {
                    if let Some(stop) = loading {
                        stop.closed().await;
                    }
                    if let Some(slot) = slot {
                        drop(slot.conversation.lock().await);
                        if let Err(error) = slot.handle.close().await.map_err(map_session_error) {
                            let _ = reply.respond_with_error(error);
                            return Ok(());
                        }
                    }
                    let _ = reply.respond(CloseSessionResponse::new());
                    Ok(())
                })
            },
            on_receive_request!(),
        )
        .connect_with(Stdio::new(), async move |cx| {
            // 收到 EOF 后保持任务执行器存活，等待活动轮次完成中断提交并释放会话锁再退出。
            cx.incoming_closed().await;
            drain.shutdown().await;
            Ok(())
        })
        .await;
    sessions.shutdown().await;
    result
}
