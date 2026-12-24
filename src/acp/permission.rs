use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SessionUpdate, ToolCall,
};
use goldbot_core::{
    agent::approval::{Choice, Reviewer, Scope},
    session::HistoryEvent,
    types::AgentEvent,
};

use super::{AcpError, events::Turn, history};

async fn request(turn: &Turn, call: ToolCall, scope: &Scope, worker: Option<uuid::Uuid>) -> Choice {
    let label = match scope {
        Scope::Write(_) => "写入此文件",
        Scope::Update(_) => "按行修改此文件",
        Scope::Shell(_) => "执行完全相同的命令",
        Scope::Verification(_) => "执行完全相同的项目验证命令",
        Scope::Mcp(..) => "以相同参数调用此工具",
        Scope::Search(_) => "搜索相同内容",
        Scope::Memory(_) => "保存相同记忆",
    };
    let options = vec![
        PermissionOption::new("allow", "允许本次", PermissionOptionKind::AllowOnce),
        PermissionOption::new("reject", "拒绝本次", PermissionOptionKind::RejectOnce),
        PermissionOption::new(
            "allow_always",
            format!("本会话允许{label}"),
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(
            "reject_always",
            format!("本会话拒绝{label}"),
            PermissionOptionKind::RejectAlways,
        ),
    ];
    let session = turn.client.tool_session(&turn.id, worker);
    let request = RequestPermissionRequest::new(session, call.into(), options);
    let response = turn.client.cx.send_request(request).block_task().await;
    if let Ok(RequestPermissionOutcome::Selected(s)) = response.map(|r| r.outcome) {
        match &*s.option_id.0 {
            "allow" => Choice::AllowOnce,
            "allow_always" => Choice::AllowSession,
            "reject_always" => Choice::RejectSession,
            _ => Choice::RejectOnce,
        }
    } else {
        Choice::RejectOnce
    }
}

impl Reviewer for Turn {
    type Error = AcpError;

    async fn choose(
        &mut self,
        event: HistoryEvent,
        scope: &Scope,
        worker: Option<uuid::Uuid>,
    ) -> Choice {
        let Ok(SessionUpdate::ToolCall(call)) = history::update_for(event) else {
            return Choice::RejectOnce;
        };
        request(self, call, scope, worker).await
    }

    fn terminal(
        &self,
        id: &str,
        worker: Option<uuid::Uuid>,
    ) -> Option<goldbot_core::tools::terminal::Terminal> {
        super::terminal::host(&self.client, &self.id, id, worker)
    }

    fn present_event(&mut self, event: AgentEvent) -> std::result::Result<(), AcpError> {
        self.send(event).map_err(Into::into)
    }
}
