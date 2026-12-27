//! 仅协商了表单能力的客户端接收原生问题。旧客户端继续使用可跨端恢复的文本提问。

use agent_client_protocol::{
    ErrorCode,
    v1::schema::{
        CreateElicitationRequest, ElicitationAction, ElicitationContentValue, ElicitationFormMode,
        ElicitationSchema, ElicitationSessionScope, SessionId, StringPropertySchema,
    },
};

use super::capabilities::Client;
use goldbot_core::{Question, QuestionReply};

pub(super) async fn ask(
    client: &Client,
    session_id: &SessionId,
    question: &Question,
) -> QuestionReply {
    let capabilities = &client.capabilities;
    if capabilities
        .elicitation
        .as_ref()
        .is_none_or(|e| e.form.is_none())
    {
        return QuestionReply::AwaitText;
    }
    let choices = &question.options;
    let custom = question.allow_custom;
    let mut answer = StringPropertySchema::new()
        .title("选择")
        .enum_values(choices.to_vec());
    if let Some(recommended) = question.recommended_option() {
        answer = answer.description(format!("推荐：{recommended}"));
        // 允许自定义输入时不预填下拉默认值，避免同时提交 answer 与 custom 产生冲突。
        if !custom {
            answer = answer.default_value(recommended.to_owned());
        }
    }
    let mut schema = ElicitationSchema::new().property("answer", answer, !custom);
    if custom {
        schema = schema.property(
            "custom",
            StringPropertySchema::new()
                .title("或自定义回答")
                .description("回答会保存在会话中。请勿输入密码、密钥或支付信息。")
                .max_length(Question::MAX_ANSWER_CHARS),
            false,
        );
    }
    let mode = ElicitationFormMode::new(ElicitationSessionScope::new(session_id.clone()), schema);
    let request = CreateElicitationRequest::new(mode, &question.text);
    let response = client.cx.send_request(request).block_task().await;
    match response.map(|r| r.action) {
        Ok(ElicitationAction::Accept(accepted)) => {
            let Some(mut fields) = accepted.content else {
                return QuestionReply::AwaitText;
            };
            let choice = fields.remove("answer");
            let input = if custom {
                fields.remove("custom").filter(
                    |v| !matches!(v, ElicitationContentValue::String(s) if s.trim().is_empty()),
                )
            } else {
                None
            };
            if !fields.is_empty() {
                return QuestionReply::AwaitText;
            }
            // 不把未知选项、额外字段或矛盾的回答当作用户输入传给模型。
            match (choice, input) {
                (Some(ElicitationContentValue::String(s)), None) if choices.contains(&s) => {
                    QuestionReply::Answer(s)
                }
                (None, Some(ElicitationContentValue::String(s)))
                    if custom && Question::valid_answer(&s) =>
                {
                    QuestionReply::Answer(s)
                }
                _ => QuestionReply::AwaitText,
            }
        }
        Ok(ElicitationAction::Decline) => QuestionReply::Declined,
        Ok(ElicitationAction::Cancel) => QuestionReply::Cancelled,
        Err(e) if e.code == ErrorCode::REQUEST_CANCELLED => QuestionReply::Cancelled,
        _ => QuestionReply::AwaitText,
    }
}
