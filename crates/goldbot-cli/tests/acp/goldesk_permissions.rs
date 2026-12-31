//! 桌面权限经真正的会话、模型请求和工具回执验证，跨端重开时再由 ACP 核对边界。

use std::{fs, path::Path, process::Command, sync::Arc};

use goldbot_core::{
    ApprovalDecision::{AllowOnce, AllowSession, RejectOnce},
    ApprovalId, ApprovalKind, ApprovalRequest, AssistMode, CoreConfig, CoreEngine, CoreEvent,
    ExternalFileOp, HistoryItem, McpPolicy, OpenSessionRequest, OpenedSession, ToolOutputPart,
    TurnStatus,
    paths::display_path,
};
use serde_json::{Value, json};

use super::{
    Client, agent_receipt, batch_replies, desktop_event, desktop_finished, function_call,
    reply_batch, tool_schema,
};

const A: &str = "\u{feff}技能甲\r\n核对编码 🦀\r\n";
const B: &str = "技能乙\n未公开正文\n";

fn request(cwd: &Path) -> OpenSessionRequest {
    let mut request = OpenSessionRequest::desktop_interactive(cwd);
    request.policy.mcp = McpPolicy::Disabled;
    request
}

// 供应商设置属于整个进程。各用例只在独立进程中读取临时 HOME，使用自己的回环地址。
async fn desktop(
    case: impl AsyncFnOnce(&mut Client, &CoreEngine, &mut OpenedSession, &Path, &Path),
) {
    let thread = std::thread::current();
    let name = thread.name().unwrap();
    if std::env::var("GOLDBOT_ISOLATED_CASE").as_deref() != Ok(name) {
        let home = std::env::temp_dir().join(format!("goldesk-home-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("GOLDBOT_ISOLATED_CASE", name)
            .env("HOME", &home)
            .env("GOLDBOT_MEMORY_DIR", &home)
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("LLM_PROVIDER")
            .env_remove("DEEPSEEK_API_KEY")
            .env_remove("DEEPSEEK_MODEL")
            .env_remove("DEEPSEEK_BASE_URL")
            .output()
            .unwrap();
        fs::remove_dir_all(home).unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let mut c = Client::new();
    let root = display_path(&c.root.canonicalize().unwrap());
    let cwd = root.join("project");
    let a = root.join("alpha/SKILL.md");
    let b = root.join("beta/SKILL.md");
    for dir in [&cwd, a.parent().unwrap(), b.parent().unwrap()] {
        fs::create_dir(dir).unwrap();
    }
    // 阻止技能和项目指令从测试根继续向上发现。
    fs::create_dir(cwd.join(".git")).unwrap();
    fs::write(&a, A).unwrap();
    fs::write(&b, B).unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(c.root.join("home"))).unwrap();
    let url = format!("http://{}", c.model.local_addr().unwrap());
    engine
        .save_provider("DeepSeek", "deepseek-flash", &url, Some("loopback-key"))
        .unwrap();
    let mut session = engine.create_session(request(&cwd)).await.unwrap();
    assert_eq!(session.snapshot.settings.mode, AssistMode::Off);
    case(&mut c, &engine, &mut session, &a, &b).await;
    engine.shutdown().await;
}

async fn next_approval(session: &mut OpenedSession) -> ApprovalRequest {
    loop {
        match desktop_event(&mut session.events).await {
            CoreEvent::ApprovalRequested(req) => return req,
            CoreEvent::TurnFinished { .. } => panic!("未发出预期的审批"),
            _ => {}
        }
    }
}

async fn approval(
    session: &mut OpenedSession,
    op: ExternalFileOp,
    target: &Path,
    worker: bool,
) -> ApprovalId {
    let req = next_approval(session).await;
    assert_eq!(req.worker_id.is_some(), worker);
    assert!(req.tool_call.outputs.is_empty(), "批准前不应展示文件预览");
    let ApprovalKind::ExternalFile {
        operation,
        target: actual,
        directory,
        write,
    } = req.kind
    else {
        panic!("期望外部文件审批，实际为 {:?}", req.kind);
    };
    assert_eq!(operation, op);
    assert_eq!(write, op.is_write());
    let expected = if target.is_dir() {
        target
    } else {
        target.parent().unwrap()
    };
    assert_eq!(display_path(&actual), display_path(target));
    assert_eq!(display_path(&directory), display_path(expected));
    req.id
}

fn body(reply: &Value, success: bool) -> &str {
    assert_eq!(reply["role"], "tool");
    let text = reply["content"].as_str().unwrap();
    let prefix = if success {
        "Tool result (exit=0):"
    } else {
        "Tool result (exit=-1):"
    };
    text.strip_prefix(prefix).expect(text)
}

fn last(messages: &Value, success: bool) -> &str {
    body(messages.as_array().unwrap().last().unwrap(), success)
}

fn update(path: &Path, old: &str, new: &str) -> Value {
    json!({"path": path, "edits":[{"oldText":old, "newText":new}]})
}

#[tokio::test]
async fn plan_reads_and_full_access_edits_both_skills_without_expanding_acp() {
    desktop(async |c, engine, s, a, b| {
        let h = &s.handle;
        h.set_mode(AssistMode::Plan).await.unwrap();
        h.submit_text("分析两个技能").await.unwrap();
        let (stream, plan) = c.accept();
        for name in ["shell", "write", "update", "set_mode"] {
            assert!(tool_schema(&plan, name).is_none());
        }
        let reads = || {
            vec![
                function_call("read", json!({"path":"../alpha/SKILL.md"})),
                function_call("search", json!({"path":b.parent(), "pattern":"技能乙"})),
                function_call("glob", json!({"path":a.parent(), "pattern":"*.md"})),
            ]
        };
        let mut calls = reads();
        calls.push(function_call("update", update(a, "技能甲", "禁止")));
        calls.push(function_call("shell", json!({"command":"echo blocked"})));
        reply_batch(stream, &calls);
        let messages = c.answer("读取完毕");
        let results = batch_replies(&messages, &calls);
        for (reply, expected) in results.iter().zip(["核对编码 🦀", "技能乙", "SKILL.md"])
        {
            assert!(body(reply, true).contains(expected));
        }
        for reply in &results[3..] {
            assert!(body(reply, false).contains("计划模式"));
        }
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(a).unwrap(), A);

        h.set_mode(AssistMode::Yolo).await.unwrap();
        h.submit_text("同步技能").await.unwrap();
        let (stream, full) = c.accept();
        for name in ["read", "search", "glob", "update", "write", "shell"] {
            assert!(tool_schema(&full, name).is_some());
        }
        let added = a.parent().unwrap().join("新建/说明.txt");
        let mut edits = reads();
        edits.push(function_call("read", json!({"path":b})));
        edits.push(function_call("update", update(a, "技能甲", "新技能甲")));
        edits.push(function_call(
            "write",
            json!({"path":b,"content":"新技能乙\n"}),
        ));
        edits.push(function_call(
            "write",
            json!({"path":added,"content":"新文件"}),
        ));
        reply_batch(stream, &edits);
        let messages = c.answer("同步完毕");
        let replies = batch_replies(&messages, &edits);
        for reply in replies {
            body(reply, true);
        }
        assert!(body(&replies[4], true).contains("新技能甲"));
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(
            fs::read_to_string(a).unwrap(),
            A.replace("技能甲", "新技能甲")
        );
        assert_eq!(fs::read_to_string(b).unwrap(), "新技能乙\n");
        assert_eq!(fs::read_to_string(&added).unwrap(), "新文件");
        h.set_mode(AssistMode::Plan).await.unwrap();
        assert!(h.undo_preview().await.is_err());
        assert!(h.undo().await.is_err());
        assert_eq!(fs::read_to_string(&added).unwrap(), "新文件");
        h.set_mode(AssistMode::Yolo).await.unwrap();
        assert_eq!(h.undo_preview().await.unwrap().len(), 3);
        h.undo().await.unwrap();
        assert!(!added.exists());
        assert_eq!(fs::read_to_string(a).unwrap(), A);
        assert_eq!(fs::read_to_string(b).unwrap(), B);

        h.submit_text("复核并写入").await.unwrap();
        c.tool("read", json!({"path":a}));
        let (stream, checked) = c.accept();
        assert!(last(&checked["messages"], true).contains("技能甲"));
        fs::write(a, "其他编辑器已修改").unwrap();
        Client::reply_tool(stream, "write", json!({"path":a,"content":"不能覆盖"}));
        last(&c.answer("版本冲突"), false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(a).unwrap(), "其他编辑器已修改");

        let id = h.id().to_owned();
        let cwd = h.cwd().to_owned();
        h.close().await.unwrap();
        let reopened = engine
            .open_session(
                id.clone(),
                request(&cwd).with_settings_override(Arc::new(|s| s.mode = AssistMode::Yolo)),
            )
            .await
            .unwrap();
        assert_eq!(reopened.snapshot.settings.mode, AssistMode::Off);
        reopened.handle.close().await.unwrap();
        let (settings, _) = c.reload(&id, &cwd);
        assert_eq!(settings["modes"]["currentModeId"], "agent");
        c.prompt(21, &id, "转回编辑器");
        c.tool("read", json!({"path":a}));
        c.status(&c.update("tool_call"), "failed");
        let answer = c.answer("受限");
        assert!(!last(&answer, false).contains("其他编辑器已修改"));
        c.finished(21, "受限");
    })
    .await;
}

#[tokio::test]
async fn an_explicit_source_folder_keeps_the_normal_agent_diff_approval() {
    desktop(async |c, engine, s, a, _| {
        let req = request(s.handle.cwd())
            .with_additional_directories(vec![a.parent().unwrap().to_owned()]);
        let mut project = engine.create_session(req).await.unwrap();
        project
            .handle
            .submit_text("读取并修改附加目录")
            .await
            .unwrap();
        c.tool("read", json!({"path":a}));
        assert!(
            last(&c.tool("update", update(a, "技能甲", "新技能甲")), true).contains("核对编码")
        );
        let edit = next_approval(&mut project).await;
        assert!(matches!(edit.kind, ApprovalKind::UpdateFile(path) if display_path(&path) == a));
        let [ToolOutputPart::Diff(diff)] = &edit.tool_call.outputs[..] else {
            panic!("项目内应保留原生编辑的差异审批");
        };
        assert_eq!(diff.old_text.as_deref(), Some(A));
        assert_eq!(diff.new_text, A.replace("技能甲", "新技能甲"));
        project
            .handle
            .respond_approval(edit.id, RejectOnce)
            .unwrap();
        last(&c.answer("撤回修改"), false);
        desktop_finished(&mut project.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(a).unwrap(), A);
    })
    .await;
}

#[tokio::test]
async fn agent_denial_never_previews_data_or_exposes_a_shell_fallback() {
    desktop(async |c, _, s, a, b| {
        s.handle.submit_text("核对外部请求").await.unwrap();
        let (stream, agent) = c.accept();
        assert!(tool_schema(&agent, "shell").is_some());
        let folder = b.parent().unwrap();
        let calls = [
            function_call("read", json!({"path":b})),
            function_call("search", json!({"path":folder,"pattern":"技能"})),
            function_call("glob", json!({"path":folder,"pattern":"*.txt"})),
            function_call("update", update(b, "技能乙", "不能修改")),
            function_call("shell", json!({"command":"echo blocked"})),
        ];
        fs::write(folder.join("隐藏文件名.txt"), "隐私文本").unwrap();
        reply_batch(stream, &calls);
        for (op, path) in [
            (ExternalFileOp::Read, b),
            (ExternalFileOp::Search, folder),
            (ExternalFileOp::Glob, folder),
            (ExternalFileOp::Update, b),
        ] {
            let id = approval(s, op, path, false).await;
            assert_eq!(fs::read_to_string(b).unwrap(), B);
            s.handle.respond_approval(id, RejectOnce).unwrap();
        }
        // 拒绝在同一轮的下一次模型响应中仍然有效。
        let messages = c.tool("shell", json!({"command":CHECK}));
        last(&c.answer("均未执行"), false);
        assert_eq!(checks(s), 0);
        for reply in batch_replies(&messages, &calls) {
            body(reply, false);
        }
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        let history = format!("{:?}", s.handle.history().await.unwrap());
        for protected in ["未公开正文", "隐藏文件名", "隐私文本"] {
            assert!(!messages.to_string().contains(protected));
            assert!(!history.contains(protected));
        }
        assert_eq!(fs::read_to_string(b).unwrap(), B);

        // 拒绝文件操作后，模型不能在本轮改走命令。下一轮用户明确要求时仍须逐次授权。
        s.handle.submit_text("执行一条无害检查").await.unwrap();
        let command = "echo approved-check";
        c.tool("shell", json!({"command":command}));
        let shell = command_approval(s, command, false, false).await;
        s.handle.respond_approval(shell, AllowOnce).unwrap();
        assert!(last(&c.answer("已运行"), true).contains("approved-check"));
        desktop_finished(&mut s.events, TurnStatus::Completed).await;

        // 访问授权只针对明确目标。取消后不得落盘，旧的答复无法再分发给下一次审批。
        let new = a.parent().unwrap().join("待添加/新文件.txt");
        s.handle.submit_text("取消新建").await.unwrap();
        c.tool("write", json!({"path":new,"content":"不应写入"}));
        let id = approval(s, ExternalFileOp::Write, &new, false).await;
        assert!(!new.parent().unwrap().exists());
        s.handle.cancel_turn();
        desktop_finished(&mut s.events, TurnStatus::Cancelled).await;
        assert!(s.handle.respond_approval(id, AllowSession).is_err());
        assert!(!new.parent().unwrap().exists());
    })
    .await;
}

// 每一次真实命令执行都必须且只能在临时项目中追加一行，便于区分未执行与回执缺失。
const CHECK: &str = if cfg!(windows) {
    "Add-Content -Encoding ascii checks.txt checked"
} else {
    "echo checked >> checks.txt"
};

fn checks(s: &OpenedSession) -> usize {
    let marker = s.handle.cwd().join("checks.txt");
    if !marker.try_exists().unwrap() {
        return 0;
    }
    let text = fs::read_to_string(marker).unwrap();
    assert!(text.lines().all(|line| line == "checked"));
    text.lines().count()
}

async fn command_approval(
    s: &mut OpenedSession,
    command: &str,
    verification: bool,
    worker: bool,
) -> ApprovalId {
    let req = next_approval(s).await;
    let expected_once = s.handle.snapshot().settings.mode == AssistMode::Off;
    let (actual_cmd, actual_cwd, actual_once) = match req.kind {
        ApprovalKind::VerificationCommand {
            command,
            cwd,
            once_only,
        } if verification => (command, cwd, once_only),
        ApprovalKind::ShellCommand {
            command,
            cwd,
            once_only,
        } if !verification => (command, cwd, once_only),
        other => panic!("意外的命令审批类型: {other:?}"),
    };
    assert_eq!(actual_cmd, command);
    assert_eq!(
        actual_cwd.as_deref().map(display_path),
        Some(display_path(s.handle.cwd()))
    );
    assert_eq!(actual_once, expected_once);
    assert_eq!(req.worker_id.is_some(), worker);
    let input = req.tool_call.input.unwrap();
    assert_eq!(input["command"], command);
    assert!(input.get("requiresOneTimeApproval").is_none());
    req.id
}

#[tokio::test]
async fn identical_commands_require_distinct_one_time_approval_even_with_a_directory_grant() {
    desktop(async |c, _, s, a, _| {
        s.handle.submit_text("读取文件并检查两次").await.unwrap();
        let calls = [
            function_call("read", json!({"path":a})),
            function_call("shell", json!({"command":CHECK})),
            function_call("shell", json!({"command":CHECK})),
        ];
        reply_batch(c.accept().0, &calls);
        let read = approval(s, ExternalFileOp::Read, a, false).await;
        s.handle.respond_approval(read, AllowSession).unwrap();
        let first = command_approval(s, CHECK, false, false).await;
        assert_eq!(checks(s), 0);
        s.handle.respond_approval(first, AllowOnce).unwrap();
        let second = command_approval(s, CHECK, false, false).await;
        assert_ne!(first, second);
        assert_eq!(checks(s), 1);
        assert!(s.handle.respond_approval(first, AllowOnce).is_err());
        s.handle.respond_approval(second, RejectOnce).unwrap();
        let messages = c.answer("仅批准第一条");
        let replies = batch_replies(&messages, &calls);
        body(&replies[1], true);
        body(&replies[2], false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(checks(s), 1);

        // 即使旧宿主发来会话级批准，也不能用它放行本次或未来的调用。
        for decision in [AllowSession, AllowOnce] {
            s.handle.submit_text("重新检查一次").await.unwrap();
            c.tool("shell", json!({"command":CHECK}));
            let id = command_approval(s, CHECK, false, false).await;
            let allowed = decision == AllowOnce;
            s.handle.respond_approval(id, decision).unwrap();
            last(&c.answer("检查结束"), allowed);
            desktop_finished(&mut s.events, TurnStatus::Completed).await;
            assert_eq!(checks(s), if allowed { 2 } else { 1 });
        }
    })
    .await;
}

#[tokio::test]
async fn cancelled_and_stale_shell_approvals_cannot_start_processes() {
    desktop(async |c, _, s, _, _| {
        s.handle.submit_text("取消检查").await.unwrap();
        c.tool("shell", json!({"command":CHECK}));
        let pending = command_approval(s, CHECK, false, false).await;
        s.handle.cancel_turn();
        desktop_finished(&mut s.events, TurnStatus::Cancelled).await;
        assert!(s.handle.respond_approval(pending, AllowOnce).is_err());

        s.handle.submit_text("等待下一次确认").await.unwrap();
        c.tool("shell", json!({"command":CHECK}));
        let pending = command_approval(s, CHECK, false, false).await;
        s.handle.set_mode(AssistMode::Plan).await.unwrap();
        loop {
            match desktop_event(&mut s.events).await {
                CoreEvent::ApprovalCancelled { id } => {
                    assert_eq!(id, pending);
                    break;
                }
                CoreEvent::ApprovalRequested(_) | CoreEvent::TurnFinished { .. } => {
                    panic!("应先撤销旧审批")
                }
                _ => {}
            }
        }
        s.handle.set_mode(AssistMode::Off).await.unwrap();
        assert!(s.handle.respond_approval(pending, AllowOnce).is_err());
        last(&c.answer("命令未执行"), false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert!(!s.handle.cwd().join("checks.txt").exists());

        // 仅查询版本的参数没有副作用，命令名仍应触发原有硬拦截。
        for mode in [AssistMode::Off, AssistMode::Yolo] {
            s.handle.set_mode(mode).await.unwrap();
            s.handle.submit_text("检查安全拦截").await.unwrap();
            c.tool("shell", json!({"command":"dd --version"}));
            assert!(last(&c.answer("已拦截"), false).contains("拦截"));
            desktop_finished(&mut s.events, TurnStatus::Completed).await;
        }
    })
    .await;
}

#[tokio::test]
async fn project_checks_require_independent_approval_even_for_identical_shell_commands() {
    desktop(async |c, _, s, _, _| {
        let config = s.handle.cwd().join(".goldbot");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("verify.toml"),
            format!("commands = ['{CHECK}']"),
        )
        .unwrap();

        // 完全访问的普通命令直接执行，项目检查仍单独审批。
        s.handle.set_mode(AssistMode::Yolo).await.unwrap();
        s.handle.submit_text("检查并编辑").await.unwrap();
        c.tool("shell", json!({"command":CHECK}));
        last(
            &c.tool("write", json!({"path":"first.rs","content":"fn a() {}"})),
            true,
        );
        last(&c.answer("已编辑"), true);
        let check = command_approval(s, CHECK, true, false).await;
        assert_eq!(checks(s), 1);
        s.handle.respond_approval(check, AllowSession).unwrap();
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert!(!s.handle.snapshot().verification_failed);
        assert_eq!(checks(s), 2);

        // 切回需要审批，验证不能沿用完全访问时的批准，普通命令也不能替验证授权。
        s.handle.set_mode(AssistMode::Off).await.unwrap();
        s.handle.submit_text("再检查并编辑").await.unwrap();
        c.tool("shell", json!({"command":CHECK}));
        let cmd = command_approval(s, CHECK, false, false).await;
        s.handle.respond_approval(cmd, AllowOnce).unwrap();
        last(
            &c.tool("write", json!({"path":"second.rs","content":"fn b() {}"})),
            true,
        );
        let edit = next_approval(s).await;
        assert!(matches!(edit.kind, ApprovalKind::WriteFile(_)));
        s.handle.respond_approval(edit.id, AllowOnce).unwrap();
        last(&c.answer("第二次编辑完成"), true);
        let check = command_approval(s, CHECK, true, false).await;
        assert_ne!(check, cmd);
        assert_eq!(checks(s), 3);
        s.handle.respond_approval(check, AllowOnce).unwrap();
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert!(!s.handle.snapshot().verification_failed);
        assert_eq!(checks(s), 4);

        s.handle.submit_text("编辑但拒绝项目检查").await.unwrap();
        c.tool("write", json!({"path":"third.rs","content":"fn c() {}"}));
        let edit = next_approval(s).await;
        assert!(matches!(edit.kind, ApprovalKind::WriteFile(_)));
        s.handle.respond_approval(edit.id, AllowOnce).unwrap();
        last(&c.answer("第三次编辑完成"), true);
        let check = command_approval(s, CHECK, true, false).await;
        s.handle.respond_approval(check, RejectOnce).unwrap();
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert!(s.handle.snapshot().verification_failed);
        assert_eq!(checks(s), 4);
    })
    .await;
}

#[tokio::test]
async fn agent_separates_read_and_edit_grants_and_revokes_them_on_mode_change_or_reopen() {
    desktop(async |c, engine, s, a, b| {
        let dir = a.parent().unwrap();
        let nested = dir.join("副本/SKILL.md");
        fs::create_dir(nested.parent().unwrap()).unwrap();
        fs::write(&nested, "副本内容").unwrap();
        for choice in [AllowOnce, AllowSession] {
            s.handle.submit_text("读取甲").await.unwrap();
            c.tool("read", json!({"path":"../alpha/./SKILL.md"}));
            let id = approval(s, ExternalFileOp::Read, a, false).await;
            s.handle.respond_approval(id, choice).unwrap();
            assert!(last(&c.answer("已读"), true).contains("核对编码"));
            desktop_finished(&mut s.events, TurnStatus::Completed).await;
        }
        s.handle.submit_text("读取该目录并同步").await.unwrap();
        let calls = [
            function_call("glob", json!({"path":dir,"pattern":"*.md"})),
            function_call("search", json!({"path":dir,"pattern":"核对"})),
            function_call("read", json!({"path":nested})),
            function_call("update", update(a, "技能甲", "修订甲")),
            function_call("write", json!({"path":nested,"content":"副本更新"})),
            function_call("read", json!({"path":b})),
        ];
        reply_batch(c.accept().0, &calls);
        let change = approval(s, ExternalFileOp::Update, a, false).await;
        assert_eq!(fs::read_to_string(a).unwrap(), A);
        s.handle.respond_approval(change, AllowSession).unwrap();
        let denied = approval(s, ExternalFileOp::Read, b, false).await;
        s.handle.respond_approval(denied, RejectOnce).unwrap();
        let messages = c.answer("仅甲更新");
        let replies = batch_replies(&messages, &calls);
        for (reply, expected) in
            replies
                .iter()
                .zip(["SKILL.md", "核对编码", "副本内容", "修订甲", "副本更新"])
        {
            assert!(body(reply, true).contains(expected));
        }
        assert!(!body(&replies[5], false).contains("未公开正文"));
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(
            fs::read_to_string(a).unwrap(),
            A.replace("技能甲", "修订甲")
        );
        assert_eq!(fs::read_to_string(&nested).unwrap(), "副本更新");
        let history = s.handle.history().await.unwrap();
        assert!(history.last().unwrap().items.iter().any(|item| {
            matches!(item, HistoryItem::ToolUpdate(update)
                if matches!(update.outputs.as_slice(), [ToolOutputPart::Diff(diff)]
                    if diff.old_text.as_deref() == Some(A) && diff.new_text.contains("修订甲")))
        }));
        assert!(s.handle.snapshot().additional_directories.is_empty());

        // 同一个项目、同一个引擎的另一个会话也没有刚才授予的目录权限。
        let mut other = engine
            .create_session(request(s.handle.cwd()))
            .await
            .unwrap();
        other.handle.submit_text("另一个会话").await.unwrap();
        c.tool("read", json!({"path":a}));
        let read = approval(&mut other, ExternalFileOp::Read, a, false).await;
        other.handle.respond_approval(read, RejectOnce).unwrap();
        assert!(!last(&c.answer("拒绝"), false).contains("修订甲"));
        desktop_finished(&mut other.events, TurnStatus::Completed).await;
        other.handle.close().await.unwrap();

        s.handle.submit_text("审批期间切换模式").await.unwrap();
        c.tool("update", update(b, "技能乙", "过期"));
        let pending = approval(s, ExternalFileOp::Update, b, false).await;
        s.handle.set_mode(AssistMode::Plan).await.unwrap();
        loop {
            match desktop_event(&mut s.events).await {
                CoreEvent::ApprovalCancelled { id } => {
                    assert_eq!(id, pending);
                    break;
                }
                CoreEvent::ApprovalRequested(_) => panic!("不应重复审批"),
                _ => {}
            }
        }
        assert!(s.handle.respond_approval(pending, AllowSession).is_err());
        last(&c.answer("已停止修改"), false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(b).unwrap(), B);

        s.handle.set_mode(AssistMode::Off).await.unwrap();
        for choice in [AllowSession, RejectOnce] {
            s.handle.submit_text("重新授权").await.unwrap();
            c.tool("read", json!({"path":a}));
            let read = approval(s, ExternalFileOp::Read, a, false).await;
            let allowed = choice == AllowSession;
            s.handle.respond_approval(read, choice).unwrap();
            let messages = c.tool("update", update(a, "修订甲", "不允许"));
            assert_eq!(last(&messages, allowed).contains("修订甲"), allowed);
            let edit = approval(s, ExternalFileOp::Update, a, false).await;
            s.handle.respond_approval(edit, RejectOnce).unwrap();
            last(&c.answer("编辑未获授权"), false);
            desktop_finished(&mut s.events, TurnStatus::Completed).await;
            assert_eq!(
                fs::read_to_string(a).unwrap(),
                A.replace("技能甲", "修订甲")
            );
            if allowed {
                let id = s.handle.id().to_owned();
                let req = request(s.handle.cwd());
                s.handle.close().await.unwrap();
                *s = engine.open_session(id, req).await.unwrap();
            }
        }
    })
    .await;
}

#[tokio::test]
async fn resumed_worker_uses_the_current_mode_and_cannot_keep_a_directory_grant() {
    desktop(async |c, _, s, a, _| {
        use AssistMode::{Off, Plan, Yolo};

        for (i, mode) in [Off, Yolo, Plan, Off].into_iter().enumerate() {
            s.handle.set_mode(mode).await.unwrap();
            s.handle.submit_text("检查成员权限").await.unwrap();
            if i == 0 {
                c.tool(
                    "spawn_agent",
                    json!({"description":"检查技能","prompt":"读取并更新甲"}),
                );
            } else {
                c.tool("resume_agent", json!({"agent_id":1,"message":"重新检查甲"}));
            }
            let mut requests = [c.accept(), c.accept()];
            requests.sort_by_key(|(_, req)| tool_schema(req, "spawn_agent").is_none());
            let [(parent, request), (worker, model)] = requests;
            assert!(tool_schema(&request, "spawn_agent").is_some());
            assert!(tool_schema(&model, "spawn_agent").is_none());
            assert_eq!(tool_schema(&model, "shell").is_some(), mode != Plan);
            assert_eq!(tool_schema(&model, "update").is_some(), mode != Plan);
            Client::reply_tool(parent, "wait_agent", json!({"agent_id":1}));
            let old = if i < 2 { "技能甲" } else { "已更新" };
            let new = if i == 1 { "已更新" } else { "意外修改" };
            let command = "echo worker-check";
            let calls = [
                function_call("shell", json!({"command":command})),
                function_call("read", json!({"path":a})),
                function_call("update", update(a, old, new)),
            ];
            reply_batch(worker, &calls);
            if mode == Off {
                let shell = command_approval(s, command, false, true).await;
                s.handle
                    .respond_approval(shell, if i == 0 { AllowOnce } else { RejectOnce })
                    .unwrap();
                let read = approval(s, ExternalFileOp::Read, a, true).await;
                s.handle
                    .respond_approval(read, if i == 0 { AllowSession } else { RejectOnce })
                    .unwrap();
                let edit = approval(s, ExternalFileOp::Update, a, true).await;
                s.handle.respond_approval(edit, RejectOnce).unwrap();
            }
            let child = c.answer("已核对");
            let replies = batch_replies(&child, &calls);
            assert_eq!(body(&replies[0], i < 2).contains("worker-check"), i < 2);
            assert_eq!(body(&replies[1], i != 3).contains("核对编码"), i != 3);
            body(&replies[2], mode == Yolo);
            let main = if mode == Off {
                // 子任务文件请求被拒，主代理在同一轮也不能切换命令通道。
                let main = c.tool("shell", json!({"command":CHECK}));
                last(&c.answer("成员完成"), false);
                assert_eq!(checks(s), 0);
                main
            } else {
                c.answer("成员完成")
            };
            let receipt = agent_receipt(main.as_array().unwrap().last().unwrap());
            assert_eq!(receipt["output"], "已核对");
            desktop_finished(&mut s.events, TurnStatus::Completed).await;
            let expected = if i == 0 {
                A.to_owned()
            } else {
                A.replace("技能甲", "已更新")
            };
            assert_eq!(fs::read_to_string(a).unwrap(), expected);
        }
    })
    .await;
}

#[tokio::test]
async fn changed_external_targets_cancel_pending_edits_without_remembering_consent() {
    desktop(async |c, _, s, a, _| {
        s.handle.submit_text("修改一个外部文件").await.unwrap();
        c.tool("update", update(a, "技能甲", "不应写入"));
        let id = approval(s, ExternalFileOp::Update, a, false).await;
        // 原匹配项仍然成立，不能在未展示的另一版本上套用批准。
        let changed = format!("{A}其他编辑器写入的正文");
        fs::write(a, &changed).unwrap();
        s.handle.respond_approval(id, AllowSession).unwrap();
        let response = c.answer("版本变化");
        last(&response, false);
        assert!(!response.to_string().contains("其他编辑器写入的正文"));
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        let new = a.parent().unwrap().join("创建冲突.txt");
        s.handle.submit_text("创建新文件").await.unwrap();
        c.tool("write", json!({"path":new,"content":"不应覆盖"}));
        let id = approval(s, ExternalFileOp::Write, &new, false).await;
        fs::write(&new, "原有文件").unwrap();
        s.handle.respond_approval(id, AllowOnce).unwrap();
        last(&c.answer("创建冲突"), false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(a).unwrap(), changed);
        assert_eq!(fs::read_to_string(new).unwrap(), "原有文件");
    })
    .await;
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn redirected_external_link_is_rejected_even_if_the_original_target_still_exists() {
    desktop(async |c, _, s, a, b| {
        let project = c.root.join("project");
        let alias = project.join("alias");
        let link = |destination: &str| {
            #[cfg(unix)]
            std::os::unix::fs::symlink(project.join(destination), &alias).unwrap();
            // Windows 上的临时目录联接不需要管理员身份或开发者模式。
            #[cfg(windows)]
            assert!(
                Command::new("cmd.exe")
                    .current_dir(&project)
                    .args(["/d", "/c", "mklink", "/J", "alias"])
                    .arg(destination.replace('/', "\\"))
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        let unlink = || {
            #[cfg(unix)]
            fs::remove_file(&alias).unwrap();
            #[cfg(windows)]
            fs::remove_dir(&alias).unwrap();
        };
        link("../alpha");
        let path = alias.join("SKILL.md");
        s.handle.submit_text("在审批期间改指向").await.unwrap();
        c.tool("update", update(&path, "技能甲", "不应写入"));
        let id = approval(s, ExternalFileOp::Update, a, false).await;
        unlink();
        link("../beta");
        s.handle.respond_approval(id, AllowSession).unwrap();
        let reply = c.answer("目标变化");
        last(&reply, false);
        desktop_finished(&mut s.events, TurnStatus::Completed).await;
        assert_eq!(fs::read_to_string(a).unwrap(), A);
        assert_eq!(fs::read_to_string(b).unwrap(), B);
        assert!(!reply.to_string().contains("未公开正文"));
        unlink();
    })
    .await;
}
