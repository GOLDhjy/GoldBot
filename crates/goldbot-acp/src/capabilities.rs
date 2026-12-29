//! 能力属于当前连接。实时事件和历史回放按本次协商结果展示，快照不保存客户端偏好。

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, OnceLock},
};

use agent_client_protocol::{
    Error, Result,
    schema::ProtocolVersion,
    v1::schema::{
        AgentCapabilities, ClientCapabilities, ContentBlock, ContentChunk, Implementation,
        InitializeRequest, InitializeResponse, McpCapabilities, Notice, NoticeSeverity, PlanUpdate,
        PlanUpdateContent, PromptCapabilities, SessionAdditionalDirectoriesCapabilities,
        SessionCapabilities, SessionCloseCapabilities, SessionDeleteCapabilities, SessionId,
        SessionListCapabilities, SessionNotification, SessionOptionsCapabilities,
        SessionResumeCapabilities, SessionSystemPromptCapabilities, SessionTitleCapabilities,
        SessionUpdate, TextContent,
    },
};

use goldbot_core::ModelCatalog;

use super::{Connection, invalid};

#[derive(Default)]
pub(super) struct Handshake {
    capabilities: OnceLock<Arc<ClientCapabilities>>,
    children: Arc<Mutex<HashSet<SessionId>>>,
}

impl Handshake {
    pub fn initialize(
        &self,
        req: InitializeRequest,
        catalog: &ModelCatalog,
    ) -> Result<InitializeResponse> {
        self.capabilities
            .set(Arc::new(req.client_capabilities))
            .map_err(|_| Error::new(-32600, "此连接已初始化"))?;
        let images = catalog
            .models
            .iter()
            .any(|model| model.configured && model.supports_images);
        let capabilities = AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(
                PromptCapabilities::new()
                    .embedded_context(true)
                    .image(images),
            )
            .mcp_capabilities(McpCapabilities::new().http(true))
            .session_capabilities(
                SessionCapabilities::new()
                    .additional_directories(SessionAdditionalDirectoriesCapabilities::new())
                    .system_prompt(SessionSystemPromptCapabilities::new())
                    .resume(SessionResumeCapabilities::new())
                    .title(SessionTitleCapabilities::new())
                    .options(SessionOptionsCapabilities::new())
                    .close(SessionCloseCapabilities::new())
                    .delete(SessionDeleteCapabilities::new())
                    .list(SessionListCapabilities::new()),
            );
        Ok(InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(Implementation::new("goldbot", env!("CARGO_PKG_VERSION")))
            .agent_capabilities(capabilities))
    }

    pub fn ready(&self) -> Result<&Arc<ClientCapabilities>> {
        self.capabilities
            .get()
            .ok_or_else(|| Error::new(-32600, "请先调用 initialize"))
    }

    /// 子会话即使已停止工作也归父会话所有。未知 ID 仍交给各方法按原语义处理。
    pub fn require_root(&self, id: &SessionId) -> Result<()> {
        if self
            .children
            .lock()
            .map_err(|_| Error::internal_error())?
            .contains(id)
        {
            return Err(invalid("此操作只能用于根会话"));
        }
        Ok(())
    }

    pub fn client(&self, cx: &Connection) -> Result<Client> {
        Ok(Client {
            cx: cx.clone(),
            capabilities: Arc::clone(self.ready()?),
            children: self.children.clone(),
        })
    }
}

#[derive(Clone)]
pub(super) struct Client {
    pub cx: Connection,
    pub capabilities: Arc<ClientCapabilities>,
    children: Arc<Mutex<HashSet<SessionId>>>,
}

impl Client {
    /// 文件、审批和终端请求使用同一会话。未协商子会话能力的客户端只认识父会话。
    pub fn tool_session(&self, parent: &SessionId, worker: Option<uuid::Uuid>) -> SessionId {
        worker
            .filter(|_| self.capabilities.subagents.is_some())
            .map_or_else(|| parent.clone(), |id| SessionId::new(id.to_string()))
    }

    pub fn send(&self, id: &SessionId, update: SessionUpdate) -> Result<()> {
        let update = match update {
            SessionUpdate::CompactionUpdate(_)
                if self
                    .capabilities
                    .session
                    .as_ref()
                    .is_none_or(|s| s.compaction.is_none()) =>
            {
                return Ok(());
            }
            SessionUpdate::SubagentUpdate(child) => {
                if self.capabilities.subagents.is_none() {
                    return Ok(());
                }
                // 回放与实时公告共用本连接的登记表，公告入队和登记之间不能插入客户端操作。
                let child_id = child.session_id.clone();
                let mut children = self.children.lock().map_err(|_| Error::internal_error())?;
                self.cx.send_notification(SessionNotification::new(
                    id.clone(),
                    SessionUpdate::SubagentUpdate(child),
                ))?;
                children.insert(child_id);
                return Ok(());
            }
            // GoldBot 每个会话维护一份待办清单，客户端按相同标识整体替换。
            SessionUpdate::Plan(plan) if self.capabilities.plan.is_some() => {
                SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::items(
                    "todo",
                    plan.entries,
                )))
            }
            other => other,
        };
        self.cx
            .send_notification(SessionNotification::new(id.clone(), update))?;
        Ok(())
    }

    fn notices(&self) -> bool {
        self.capabilities
            .session
            .as_ref()
            .is_some_and(|s| s.notices.is_some())
    }

    pub fn warning(&self, id: &SessionId, warning: Option<String>) -> Result<()> {
        if let Some(message) = warning {
            if self.notices() {
                self.send(
                    id,
                    SessionUpdate::Notice(Notice::new(NoticeSeverity::Warning, message)),
                )?;
            } else {
                eprintln!("[mcp] {message}");
            }
        }
        Ok(())
    }

    pub fn worker_progress(&self, id: &SessionId, message: String) -> Result<()> {
        // 已按子会话 ID 更新状态的客户端无需再把同一条进度拼到最终答复。
        if self.capabilities.subagents.is_some() {
            return Ok(());
        }
        let update = if self.notices() {
            SessionUpdate::Notice(Notice::new(NoticeSeverity::Info, message))
        } else {
            // 旧客户端仍能看到实时进度，但不把临时状态记作助手回复。
            let text = TextContent::new(format!("{message}\n\n"));
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(text)))
        };
        self.send(id, update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn handshake_retains_the_full_capabilities_for_this_connection_only() {
        let first = Handshake::default();
        assert!(first.ready().is_err());
        let request: InitializeRequest = serde_json::from_value(json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": {"readTextFile":true},
                "terminal":true, "plan":{}, "subagents":{},
                "session":{"compaction":{}, "notices":{}}
            }
        }))
        .unwrap();
        let empty_catalog = ModelCatalog { models: Vec::new() };
        let expected = request.client_capabilities.clone();
        first.initialize(request, &empty_catalog).unwrap();
        assert!(
            first
                .initialize(InitializeRequest::new(ProtocolVersion::V1), &empty_catalog)
                .is_err()
        );
        assert_eq!(first.ready().unwrap().as_ref(), &expected);
        let second = Handshake::default();
        second
            .initialize(InitializeRequest::new(ProtocolVersion::V1), &empty_catalog)
            .unwrap();
        assert_eq!(
            second.ready().unwrap().as_ref(),
            &ClientCapabilities::default()
        );
    }
}
