//! 交互动作始终带原请求 ID，过期的按钮无法回答下一条请求。
mod question;

pub(crate) use question::AnswerForm;

use std::path::Path;

use goldbot_core::{
    ApprovalDecision, ApprovalId, ApprovalKind, ApprovalRequest, ExternalFileOp, McpConsentId,
    McpConsentRequest, QuestionId,
};
use gpui_kit::*;

use crate::{Chat, Goldesk, conversation::outputs, style::*};

fn describe(kind: &ApprovalKind) -> String {
    match kind {
        ApprovalKind::WriteFile(path)
        | ApprovalKind::UpdateFile(path)
        | ApprovalKind::ExternalFile { target: path, .. } => {
            goldbot_core::paths::display_path(path)
                .display()
                .to_string()
        }
        ApprovalKind::ShellCommand { command, .. }
        | ApprovalKind::VerificationCommand { command, .. } => command.clone(),
        ApprovalKind::McpTool { name, arguments } => format!("{name}\n{arguments}"),
        ApprovalKind::CreateMcp { summary } => summary.clone(),
        ApprovalKind::WebSearch(query) | ApprovalKind::SaveMemory(query) => query.clone(),
    }
}

// 命令保留换行以便逐行审阅。显式显示控制符，避免伪装路径、命令或按钮文案。
fn approval_text(value: &str, multiline: bool) -> String {
    let mut text = String::new();
    for c in value.chars() {
        if (c.is_control() && !(multiline && c == '\n'))
            || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        {
            text.extend(c.escape_unicode());
        } else {
            text.push(c);
        }
    }
    text
}

fn approval_path(path: &Path) -> String {
    approval_text(
        &goldbot_core::paths::display_path(path).to_string_lossy(),
        false,
    )
}

fn approval_heading(title: String, p: Palette) -> Div {
    row()
        .gap_2()
        .child(icon("shield-question-mark", 17.).text_color(p.warn))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
}

fn approval_field(title: &'static str, value: Div, p: Palette) -> Div {
    row()
        .items_start()
        .gap_3()
        .child(div().flex_shrink_0().text_color(p.muted).child(title))
        .child(value.flex_1().min_w_0())
}

enum CommandChoices {
    RejectOnly,
    Once,
    Standard,
}

fn command_detail(req: &ApprovalRequest, p: Palette) -> Option<(Div, CommandChoices)> {
    let (action, command, cwd, once_only) = match &req.kind {
        ApprovalKind::ShellCommand {
            command,
            cwd,
            once_only,
        } => ("执行 Shell 命令", command, cwd.as_deref(), *once_only),
        ApprovalKind::VerificationCommand {
            command,
            cwd,
            once_only,
        } => ("运行项目验证命令", command, cwd.as_deref(), *once_only),
        _ => return None,
    };
    let cwd = cwd.filter(|path| !path.as_os_str().is_empty());
    let choices = if cwd.is_none() {
        CommandChoices::RejectOnly
    } else if once_only {
        CommandChoices::Once
    } else {
        CommandChoices::Standard
    };
    let cwd = cwd.map_or_else(|| "缺少工作目录，无法批准".to_owned(), approval_path);
    let command = approval_text(command, true);
    let who = if req.worker_id.is_some() {
        "子任务请求"
    } else {
        "请求"
    };
    let title = format!("{who}{action}");
    let mut warning = "命令没有沙箱隔离，将以当前账户权限执行，可能读写项目外文件。".to_owned();
    if matches!(choices, CommandChoices::Standard) {
        warning.push_str("会话授权仅适用于");
        warning.push_str(req.kind.session_scope_label());
        warning.push('。');
    }
    let detail = col()
        .gap_2()
        .flex_shrink_0()
        .child(approval_heading(title.clone(), p))
        .child(
            col()
                .id("command-detail")
                .bg(p.rail)
                .rounded_md()
                .px_3()
                .py_2()
                .gap_1()
                .overflow_y_scroll()
                .overflow_x_scroll()
                .max_h(px(138.))
                .aria_label(format!(
                    "{title}，工作目录 {cwd}，完整命令 {command}\n{warning}"
                ))
                .child(approval_field("工作目录", div().child(cwd), p))
                .child(approval_field(
                    "完整命令",
                    div().font_family(mono()).child(command),
                    p,
                ))
                .test_support(),
        )
        .child(div().text_size(px(12.)).text_color(p.warn).child(warning));
    Some((detail, choices))
}

fn external_detail(req: &ApprovalRequest, p: Palette) -> Option<Div> {
    let ApprovalKind::ExternalFile {
        operation,
        target,
        directory,
        write,
    } = &req.kind
    else {
        return None;
    };
    let action = match operation {
        ExternalFileOp::Read => "读取文件",
        ExternalFileOp::Search => "搜索文件内容",
        ExternalFileOp::Glob => "列举文件",
        ExternalFileOp::Write => "写入文件",
        ExternalFileOp::Update => "修改文件",
    };
    let who = if req.worker_id.is_some() {
        "子任务请求"
    } else {
        "请求"
    };
    let title = format!("{who}在工作区外{action}");
    let note = if *write {
        "允许目录后，可在该目录及子目录内写入和修改文件。切换模式、模型、思考等级或重开会话后失效。"
    } else {
        "允许目录后，可在该目录及子目录内读取、搜索和列举文件，不能写入。切换模式、模型、思考等级或重开会话后失效。"
    };
    // 获得许可前不展示文件内容或差异，操作与范围均以本次请求为准。
    Some(
        col()
            .gap_2()
            .flex_shrink_0()
            .child(approval_heading(title, p))
            .child(
                col()
                    .id("external-paths")
                    .bg(p.rail)
                    .rounded_md()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .overflow_y_scroll()
                    .max_h(px(138.))
                    .aria_label(format!(
                        "本次目标 {}，授权目录 {}",
                        approval_path(target),
                        approval_path(directory)
                    ))
                    .child(approval_field(
                        "本次目标",
                        div().child(approval_path(target)),
                        p,
                    ))
                    .child(approval_field(
                        "授权目录",
                        div().child(approval_path(directory)),
                        p,
                    ))
                    .test_support(),
            )
            .child(div().text_size(px(12.)).text_color(p.muted).child(note)),
    )
}

impl Chat {
    pub(crate) fn respond_approval(&mut self, id: ApprovalId, choice: ApprovalDecision) -> bool {
        if self.stale || !self.history.approvals.iter().any(|r| r.id == id) {
            return false;
        }
        if let Err(e) = self.handle.respond_approval(id, choice) {
            self.history.notice = Some(e.to_string());
        }
        self.activity.touch();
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

    fn approve(
        &mut self,
        key: &str,
        id: ApprovalId,
        choice: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        if self.can_interact(key)
            && let Some(chat) = self.chats.get_mut(key)
            && chat.respond_approval(id, choice)
        {
            self.dismiss_expired(cx);
            cx.notify();
        }
    }

    fn can_interact(&self, key: &str) -> bool {
        !self.workspace.loading
            && self.ui.settings.is_none()
            && !self.automations.visible
            && self.ui.overlay.is_none()
            && self.ui.image_preview.is_none()
            && (self.ui.activity || self.active.as_deref() == Some(key))
            && self.chats.get(key).is_some_and(|chat| !chat.stale)
    }

    fn consent(
        &mut self,
        key: &str,
        id: McpConsentId,
        allow: bool,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.loading || !self.can_interact(key) {
            return;
        }
        let Some(chat) = self.chats.get_mut(key) else {
            return;
        };
        if chat.changing
            || chat.history.submitting
            || chat.stale
            || !chat.history.consent.as_ref().is_some_and(|r| r.id == id)
        {
            return;
        }
        chat.history.consent = None;
        chat.activity.touch();
        self.dismiss_expired(cx);
        self.request_for(key, cx, move |h| async move {
            h.respond_mcp_consent(id, allow, remember).await?;
            Ok(None)
        });
    }

    pub fn interaction(&self, w: &Window, p: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let chat = self.chat()?;
        self.interaction_cards(chat, w, p, cx)
            .into_iter()
            .next()
            .map(|(_, card)| card)
    }

    pub(crate) fn interaction_cards(
        &self,
        chat: &Chat,
        w: &Window,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Vec<(uuid::Uuid, Div)> {
        let mut cards = Vec::new();
        let key = chat.handle.id();
        for req in &chat.history.approvals {
            cards.push((req.id.0, Self::approval_card(key, req, p, cx)));
            if !self.ui.activity {
                return cards;
            }
        }
        if let Some(form) = &chat.answer {
            if let Some(request) = &chat.history.question
                && form.matches_live(request.id)
            {
                cards.push((
                    request.id.0,
                    question::render_card(self, &request.question, form, Self::card(p), w, p, cx),
                ));
            } else if let Some(saved) = chat.saved_pending_question()
                && form.matches_saved(&saved)
            {
                cards.push((
                    form.id().0,
                    question::render_card(self, &saved, form, Self::card(p), w, p, cx),
                ));
            }
        }
        if let Some(req) = &chat.history.consent {
            cards.push((req.id.0, Self::consent_card(key, req, p, cx)));
        }
        cards
    }

    fn card(p: Palette) -> Div {
        col()
            .w_full()
            .max_w(px(748.))
            .bg(p.field)
            .rounded_xl()
            .p_3()
            .gap_2()
            .text_size(px(13.))
            .border_1()
            .border_color(p.line)
            .shadow_sm()
    }

    fn approval_card(key: &str, req: &ApprovalRequest, p: Palette, cx: &mut Context<Self>) -> Div {
        let id = req.id;
        let mut actions = row().gap_1().flex_wrap().justify_end();
        let external = external_detail(req, p);
        let command = command_detail(req, p);
        let decisions = if matches!(command, Some((_, CommandChoices::RejectOnly))) {
            &[(ApprovalDecision::RejectOnce, "拒绝")][..]
        } else if matches!(command, Some((_, CommandChoices::Once))) {
            &[
                (ApprovalDecision::RejectOnce, "拒绝"),
                (ApprovalDecision::AllowOnce, "仅本次执行"),
            ][..]
        } else if external.is_some() {
            &[
                (ApprovalDecision::RejectOnce, "拒绝"),
                (ApprovalDecision::AllowSession, "本会话允许该目录"),
                (ApprovalDecision::AllowOnce, "仅本次"),
            ][..]
        } else {
            &[
                (ApprovalDecision::RejectSession, "本会话拒绝相同操作"),
                (ApprovalDecision::AllowSession, "本会话允许相同操作"),
                (ApprovalDecision::RejectOnce, "拒绝"),
                (ApprovalDecision::AllowOnce, "允许一次"),
            ][..]
        };
        for (idx, (choice, title)) in decisions.iter().cloned().enumerate() {
            let el = if choice == ApprovalDecision::AllowOnce {
                primary(("decision", idx), title, p)
            } else {
                control(("decision", idx), p).child(title)
            };
            let key = key.to_owned();
            actions = actions.child(
                el.on_click(
                    cx.listener(move |this, _, _, cx| this.approve(&key, id, choice.clone(), cx)),
                )
                .test_support(),
            );
        }
        if let Some(detail) = external.or_else(|| command.map(|(detail, _)| detail)) {
            return Self::card(p).child(detail).child(actions);
        }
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
        Self::card(p)
            .child(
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
            .child(actions)
    }

    fn consent_card(key: &str, req: &McpConsentRequest, p: Palette, cx: &mut Context<Self>) -> Div {
        let [deny, once, trust] = std::array::from_fn(|_| key.to_owned());
        let id = req.id;
        let paths = req
            .config_paths
            .iter()
            .map(|f| goldbot_core::paths::display_path(f).display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        Self::card(p)
            .child(format!(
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
                        cx.listener(move |this, _, _, cx| {
                            this.consent(&deny, id, false, false, cx)
                        }),
                    ))
                    .child(
                        control("once-mcp", p)
                            .child("仅本次")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.consent(&once, id, true, false, cx)
                            }))
                            .test_support(),
                    )
                    .child(primary("trust-mcp", "信任此配置", p).on_click(
                        cx.listener(move |this, _, _, cx| this.consent(&trust, id, true, true, cx)),
                    )),
            )
    }
}
