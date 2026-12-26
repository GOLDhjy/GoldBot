//! 交互动作始终带原请求 ID，过期的按钮无法回答下一条请求。
use goldbot_core::{
    ApprovalDecision, ApprovalId, ApprovalKind, McpConsentId, QuestionId,
    types::{Question, QuestionReply},
};
use gpui_kit::{component::input::Input, prelude::FluentBuilder, *};

use crate::{Goldesk, conversation::outputs, style::*};

fn describe(kind: &ApprovalKind) -> String {
    match kind {
        ApprovalKind::WriteFile(path) | ApprovalKind::UpdateFile(path) => {
            goldbot_core::paths::display_path(path)
                .display()
                .to_string()
        }
        ApprovalKind::ShellCommand(cmd) | ApprovalKind::VerificationCommand(cmd) => cmd.clone(),
        ApprovalKind::McpTool { name, arguments } => format!("{name}\n{arguments}"),
        ApprovalKind::WebSearch(query) | ApprovalKind::SaveMemory(query) => query.clone(),
    }
}

impl Goldesk {
    fn approve(&mut self, id: ApprovalId, choice: ApprovalDecision, cx: &mut Context<Self>) {
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        if !chat.history.approvals.iter().any(|r| r.id == id) {
            return;
        }
        if let Err(e) = chat.handle.respond_approval(id, choice) {
            chat.history.notice = Some(e.to_string());
        }
        chat.history.approvals.retain(|r| r.id != id);
        cx.notify();
    }

    fn answer(
        &mut self,
        id: QuestionId,
        reply: QuestionReply,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        let Some(pending) = chat.history.question.as_ref().filter(|q| q.id == id) else {
            return;
        };
        if let QuestionReply::Answer(text) = &reply
            && (!Question::valid_answer(text)
                || (!pending.question.allow_custom && !pending.question.options.contains(text)))
        {
            chat.history.notice = Some("请填写有效回答或选择提供的选项".into());
            cx.notify();
            return;
        }
        if let Err(e) = chat.handle.respond_question(id, reply) {
            chat.history.notice = Some(e.to_string());
        }
        chat.history.question = None;
        chat.answer
            .update(cx, |state, cx| state.set_value("", w, cx));
        cx.notify();
    }

    fn consent(&mut self, id: McpConsentId, allow: bool, remember: bool, cx: &mut Context<Self>) {
        let Some(chat) = self.active.as_ref().and_then(|id| self.chats.get_mut(id)) else {
            return;
        };
        if self.loading
            || chat.changing
            || chat.stale
            || !chat.history.consent.as_ref().is_some_and(|r| r.id == id)
        {
            return;
        }
        chat.history.consent = None;
        self.request(cx, move |h| async move {
            h.respond_mcp_consent(id, allow, remember).await?;
            Ok(None)
        });
    }

    pub fn interaction(&self, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let chat = self.chat()?;
        let history = &chat.history;
        let card = col()
            .w_full()
            .max_w(px(748.))
            .bg(p.field)
            .rounded_xl()
            .p_3()
            .gap_2()
            .text_size(px(13.))
            .border_1()
            .border_color(p.line)
            .shadow_sm();
        if let Some(req) = history.approvals.first() {
            let id = req.id;
            let mut actions = row().gap_1().flex_wrap().justify_end();
            let scope = describe(&req.kind);
            let preview = outputs(&req.tool_call.outputs);
            // 文件差异的首行通常已经是完整路径，路径不同时仍须显示实际授权范围。
            let detail = if preview.is_empty() {
                scope
            } else if preview.lines().next() == Some(scope.as_str()) {
                preview
            } else {
                format!("{scope}\n{preview}")
            };
            for (idx, (choice, title)) in [
                (ApprovalDecision::RejectSession, "本会话拒绝相同操作"),
                (ApprovalDecision::AllowSession, "本会话允许相同操作"),
                (ApprovalDecision::RejectOnce, "拒绝"),
                (ApprovalDecision::AllowOnce, "允许一次"),
            ]
            .into_iter()
            .enumerate()
            {
                let el = if choice == ApprovalDecision::AllowOnce {
                    primary(("decision", idx), title, p)
                } else {
                    control(("decision", idx), p).child(title)
                };
                actions = actions.child(
                    el.on_click(cx.listener(move |this, _, _, cx| this.approve(id, choice, cx)))
                        .test_support(),
                );
            }
            return Some(
                card.child(
                    row()
                        .gap_2()
                        .child(icon("shield-question-mark", 17.).text_color(p.warn))
                        .child(if req.worker_id.is_some() {
                            "子任务申请权限"
                        } else {
                            "需要你的批准"
                        })
                        .child(
                            div()
                                .text_color(p.muted)
                                .child(req.kind.session_scope_label()),
                        ),
                )
                .child(
                    div()
                        .id("approval-detail")
                        .bg(p.rail)
                        .rounded_md()
                        .px_3()
                        .py_2()
                        .overflow_y_scroll()
                        .max_h(px(138.))
                        .child(req.tool_call.title.clone())
                        .child(div().child(detail)),
                )
                .child(actions),
            );
        }
        if let Some(request) = &history.question {
            let id = request.id;
            let q = &request.question;
            let mut choices = col()
                .id("question-choices")
                .overflow_y_scroll()
                .max_h(px(150.));
            for (i, option) in q.options.iter().enumerate() {
                let value = option.clone();
                choices = choices.child(
                    control(("answer", i), p)
                        .h_auto()
                        .py_1()
                        .child(icon("circle", 13.))
                        .child(value.clone())
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.answer(id, QuestionReply::Answer(value.clone()), w, cx)
                        }))
                        .test_support(),
                );
            }
            let buttons = row()
                .gap_2()
                .child(control("decline", p).child("跳过").on_click(cx.listener(
                    move |this, _, w, cx| this.answer(id, QuestionReply::Declined, w, cx),
                )))
                .when(q.allow_custom, |actions| {
                    actions
                        .child(div().flex_1().child(Input::new(&chat.answer)))
                        .child(
                            primary("custom-answer", "提交回答", p).on_click(cx.listener(
                                move |this, _, w, cx| {
                                    let Some(chat) = this.chat() else { return };
                                    let text = chat.answer.read(cx).value().to_string();
                                    this.answer(id, QuestionReply::Answer(text), w, cx)
                                },
                            )),
                        )
                });
            return Some(
                card.child(div().font_weight(FontWeight::MEDIUM).child(q.text.clone()))
                    .child(choices)
                    .child(buttons),
            );
        }
        if let Some(req) = &history.consent {
            let id = req.id;
            let paths = req
                .config_paths
                .iter()
                .map(|f| goldbot_core::paths::display_path(f).display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return Some(
                card.child(format!(
                    "允许启动项目内的 MCP 服务吗？  {}",
                    req.servers.join("、")
                ))
                .child(
                    div()
                        .id("mcp-paths")
                        .max_h(px(80.))
                        .overflow_y_scroll()
                        .text_color(p.muted)
                        .child(paths),
                )
                .child(
                    row()
                        .gap_1()
                        .justify_end()
                        .child(control("deny-mcp", p).child("不启动").on_click(
                            cx.listener(move |this, _, _, cx| this.consent(id, false, false, cx)),
                        ))
                        .child(control("once-mcp", p).child("仅本次").on_click(
                            cx.listener(move |this, _, _, cx| this.consent(id, true, false, cx)),
                        ))
                        .child(primary("trust-mcp", "信任此配置", p).on_click(
                            cx.listener(move |this, _, _, cx| this.consent(id, true, true, cx)),
                        )),
                ),
            );
        }
        if let Some((question, options)) = chat.handle.snapshot().pending_question {
            return Some(card.child(question).child(div().text_color(p.muted).child(
                if options.is_empty() {
                    "请在下方输入回答".to_string()
                } else {
                    options.join("  ·  ")
                },
            )));
        }
        None
    }
}
