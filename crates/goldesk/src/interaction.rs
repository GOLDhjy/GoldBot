//! 交互动作始终带原请求 ID，过期的按钮无法回答下一条请求。
mod question;

pub(crate) use question::AnswerForm;

use goldbot_core::{ApprovalDecision, ApprovalId, ApprovalKind, McpConsentId, QuestionId};
use gpui_kit::*;

use crate::{Chat, Goldesk, conversation::outputs, style::*};

fn describe(kind: &ApprovalKind) -> String {
    match kind {
        ApprovalKind::WriteFile(path) | ApprovalKind::UpdateFile(path) => {
            goldbot_core::paths::display_path(path)
                .display()
                .to_string()
        }
        ApprovalKind::ShellCommand(cmd) | ApprovalKind::VerificationCommand(cmd) => cmd.clone(),
        ApprovalKind::McpTool { name, arguments } => format!("{name}\n{arguments}"),
        ApprovalKind::CreateMcp { summary } => summary.clone(),
        ApprovalKind::WebSearch(query) | ApprovalKind::SaveMemory(query) => query.clone(),
    }
}

impl Chat {
    pub(crate) fn respond_approval(&mut self, id: ApprovalId, choice: ApprovalDecision) -> bool {
        if !self.history.approvals.iter().any(|r| r.id == id) {
            return false;
        }
        if let Err(e) = self.handle.respond_approval(id, choice) {
            self.history.notice = Some(e.to_string());
        }
        self.history.approvals.retain(|r| r.id != id);
        true
    }
}

impl Goldesk {
    pub(crate) fn sync_question(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        question::sync_question(self, key, w, cx);
    }

    pub(crate) fn question_keys(&self, cx: &App) -> Option<QuestionId> {
        question::question_keys(self, cx)
    }

    pub(crate) fn question_field(&self, id: QuestionId, field: Div, cx: &mut Context<Self>) -> Div {
        question::question_field(id, field, cx)
    }

    fn approve(&mut self, id: ApprovalId, choice: ApprovalDecision, cx: &mut Context<Self>) {
        if let Some(chat) = self.active_chat_mut()
            && chat.respond_approval(id, choice)
        {
            cx.notify();
        }
    }

    fn consent(&mut self, id: McpConsentId, allow: bool, remember: bool, cx: &mut Context<Self>) {
        if self.workspace.loading {
            return;
        }
        let Some(chat) = self.active_chat_mut() else {
            return;
        };
        if chat.changing || chat.stale || !chat.history.consent.as_ref().is_some_and(|r| r.id == id)
        {
            return;
        }
        chat.history.consent = None;
        self.request(cx, move |h| async move {
            h.respond_mcp_consent(id, allow, remember).await?;
            Ok(None)
        });
    }

    pub fn interaction(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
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
                    el.on_click(
                        cx.listener(move |this, _, _, cx| this.approve(id, choice.clone(), cx)),
                    )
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
        if let (Some(request), Some(form)) = (&history.question, &chat.answer) {
            return Some(question::render_card(self, request, form, card, w, p, cx));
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
        if let Some((question, mut options)) = chat.handle.snapshot().pending_question {
            options.retain(|option| option != "<user_input>");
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
