use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SessionId, SessionUpdate,
};
use goldbot_core::{ApprovalDecision, ApprovalRequest};

use super::{capabilities::Client, history};

pub(super) async fn request(
    client: &Client,
    session_id: &SessionId,
    req: ApprovalRequest,
) -> ApprovalDecision {
    let Ok(SessionUpdate::ToolCall(call)) = history::update_for(req.tool_call.to_history_event())
    else {
        return ApprovalDecision::RejectOnce;
    };
    let label = req.kind.session_scope_label();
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
    let session = client.tool_session(session_id, req.worker_id);
    let request = RequestPermissionRequest::new(session, call.into(), options);
    let response = client.cx.send_request(request).block_task().await;
    if let Ok(RequestPermissionOutcome::Selected(s)) = response.map(|r| r.outcome) {
        match &*s.option_id.0 {
            "allow" => ApprovalDecision::AllowOnce,
            "allow_always" => ApprovalDecision::AllowSession,
            "reject_always" => ApprovalDecision::RejectSession,
            _ => ApprovalDecision::RejectOnce,
        }
    } else {
        ApprovalDecision::RejectOnce
    }
}
