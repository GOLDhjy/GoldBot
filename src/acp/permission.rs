use agent_client_protocol::{
    Result,
    v1::schema::{
        PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
        SessionUpdate, ToolCall, ToolCallId,
    },
};

use super::{events::Turn, history};
use crate::{
    agent::approval::{Choice, Reviewer, Scope},
    session::HistoryEvent,
    types::AgentEvent,
};

async fn request(turn: &Turn, call: ToolCall, scope: &Scope) -> Choice {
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
    let request = RequestPermissionRequest::new(turn.id.clone(), call.into(), options);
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
    type Error = agent_client_protocol::Error;

    async fn choose(&mut self, event: HistoryEvent, scope: &Scope) -> Choice {
        let Ok(SessionUpdate::ToolCall(call)) = history::update_for(event) else {
            return Choice::RejectOnce;
        };
        request(self, call, scope).await
    }

    fn terminal(&self, id: &str) -> Option<crate::tools::terminal::Terminal> {
        super::terminal::host(&self.client, &self.id, &ToolCallId::new(id.to_owned()))
    }

    fn present_event(&mut self, event: AgentEvent) -> Result<()> {
        self.send(event)
    }
}
