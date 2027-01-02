//! 共同的模型输入、工具回执和轮次终态必须一致。工作区授权取决于当前宿主。

use std::{fs, io::Write, path::Path, sync::Arc};

use goldbot_core::{
    ApprovalDecision, CoreConfig, CoreEngine, CoreEvent, EventReceiver, HistoryItem, McpPolicy,
    OpenSessionRequest, ServerTransport, SessionError, TurnStatus, types::AssistMode,
};
use serde_json::{Value, json};

use super::{
    Client, function_call,
    session::{
        agent_receipt, batch_replies, reply_batch, terminal_done, terminal_output, worker_report,
    },
    tool_schema,
};

#[path = "goldesk_permissions.rs"]
mod goldesk_permissions;

fn only_session(c: &mut Client, cwd: &Path) -> String {
    c.request(50, "session/list", json!({"cwd":cwd}));
    let listed = c.result(50);
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    sessions[0]["sessionId"].as_str().unwrap().to_owned()
}

pub(super) fn assert_verification_prompt(messages: &Value, executable: bool) {
    let system = messages[0]["content"].as_str().unwrap();
    let guidance = "After making code changes, run the tests needed for those changes.";
    assert_eq!(system.matches(guidance).count(), usize::from(executable));
    assert!(!system.contains("## Verification"));
    assert!(!system.contains("unrun checks"));
    assert!(system.contains("Text without calls is a final answer"));
}

fn assert_no_pending_request(c: &Client) {
    assert_eq!(
        c.model.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

async fn desktop_event(events: &mut EventReceiver) -> CoreEvent {
    tokio::time::timeout(super::WAIT, events.recv())
        .await
        .expect("桌面事件超时")
        .expect("桌面会话意外关闭")
}

async fn desktop_finished(events: &mut EventReceiver, expected: TurnStatus) {
    loop {
        match desktop_event(events).await {
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, expected);
                return;
            }
            CoreEvent::ApprovalRequested(_) | CoreEvent::QuestionRequested(_) => {
                panic!("不应继续请求交互")
            }
            _ => {}
        }
    }
}

// ACP 进程、终端子进程与桌面宿主分别持有自己的引擎，只共享本测试的临时数据目录。
#[tokio::test]
async fn desktop_approval_cancel_and_replay_round_trip_through_cli_and_acp() {
    let mut c = Client::new();
    let cwd = c.root.join("desktop");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("Cargo.toml"), "").unwrap();
    let data = c.root.join("home");
    let engine = CoreEngine::start(CoreConfig::with_data_dir(&data))
        .unwrap()
        .without_user_mcp();
    let url = format!("http://{}", c.model.local_addr().unwrap());
    let secret = "local-desktop-provider-key";
    fs::write(data.join(".env"), "EXISTING_FLAG=keep\n").unwrap();
    engine
        .save_provider("Mimo", "demo-model", &url, Some(secret))
        .unwrap();
    assert!(
        engine
            .provider_settings()
            .iter()
            .any(|v| v.name == "Mimo" && v.is_default && v.configured && v.model == "demo-model")
    );
    assert!(
        engine
            .save_provider("DeepSeek", "deepseek-flash", &url, Some("value\nBAD=1"))
            .is_err()
    );
    engine
        .save_provider("DeepSeek", "deepseek-flash", &url, Some(secret))
        .unwrap();
    assert!(!format!("{:?}", engine.provider_settings()).contains(secret));
    assert!(
        fs::read_to_string(data.join(".env"))
            .unwrap()
            .contains("EXISTING_FLAG=keep")
    );
    let terminal = c
        .terminal(&cwd)
        .env_remove("LLM_PROVIDER")
        .env_remove("DEEPSEEK_MODEL")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("DEEPSEEK_BASE_URL")
        .args(["-p", "from terminal"])
        .spawn()
        .unwrap();
    c.answer("terminal answer");
    terminal_done(terminal, "terminal answer");
    let id = only_session(&mut c, &cwd);
    let request = || {
        let mut req = OpenSessionRequest::interactive_local(&cwd);
        req.policy.mcp = McpPolicy::Disabled;
        req
    };
    let mut opened = engine.open_session(id.clone(), request()).await.unwrap();
    let h = &opened.handle;
    assert_eq!(h.snapshot().settings.mode, AssistMode::Off);
    let initial_history = h.history().await.unwrap();
    assert_eq!(initial_history.len(), 1);
    assert!(initial_history[0].duration_ms.is_some());
    assert!(matches!(
        engine.open_session(id.clone(), request()).await,
        Err(SessionError::Busy)
    ));
    let file = cwd.join("note.rs");
    for (decision, allowed) in [
        (ApprovalDecision::RejectOnce, false),
        (ApprovalDecision::AllowOnce, true),
    ] {
        h.submit_text("desktop edit").await.unwrap();
        let messages = c.tool("write", json!({"path":"note.rs","content":"desktop"}));
        assert_verification_prompt(&messages, true);
        assert_eq!(messages[2]["content"], "terminal answer");
        let approval = loop {
            if let CoreEvent::ApprovalRequested(req) = desktop_event(&mut opened.events).await {
                break req;
            }
        };
        assert!(matches!(
            h.submit_text("busy").await,
            Err(SessionError::Busy)
        ));
        assert!(!file.exists());
        h.respond_approval(approval.id, decision.clone()).unwrap();
        assert!(h.respond_approval(approval.id, decision).is_err());
        let replies = c.answer("desktop answer");
        assert_eq!(replies.as_array().unwrap().last().unwrap()["role"], "tool");
        desktop_finished(&mut opened.events, TurnStatus::Completed).await;
        assert_eq!(file.exists(), allowed);
        assert!(!h.snapshot().verification_failed);
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "desktop");
    assert_eq!(h.undo_preview().await.unwrap().len(), 1);
    h.set_title("跨端开发").await.unwrap();
    h.submit_text("cancel me").await.unwrap();
    let pending = c.accept().0;
    let mut parallel = engine.create_session(request()).await.unwrap();
    parallel.handle.submit_text("independent").await.unwrap();
    let other = c.answer("independent answer");
    assert_eq!(other.as_array().unwrap().len(), 2);
    desktop_finished(&mut parallel.events, TurnStatus::Completed).await;
    parallel.handle.close().await.unwrap();
    h.cancel_turn();
    desktop_finished(&mut opened.events, TurnStatus::Cancelled).await;
    drop(pending);
    assert!(!h.has_external_changes().await.unwrap());
    let mut changes = engine.watch_conversations().await.unwrap();
    let cli = c
        .terminal(&cwd)
        .args(["--session", &id, "-p", "back to terminal"])
        .spawn()
        .unwrap();
    let history = c.answer("continued");
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "desktop answer")
    );
    terminal_done(cli, "continued");
    assert!(
        tokio::time::timeout(super::WAIT, changes.recv())
            .await
            .unwrap()
            .unwrap()
            .contains(&id)
    );
    assert!(h.has_external_changes().await.unwrap());
    drop(changes);
    assert!(matches!(
        h.submit_text("stale").await,
        Err(SessionError::Stale)
    ));
    h.close().await.unwrap();
    fs::write(&file, "manual change").unwrap();
    let reloaded = engine.open_session(id.clone(), request()).await.unwrap();
    assert!(reloaded.handle.undo_preview().await.unwrap().is_empty());
    let saved = reloaded.handle.history().await.unwrap();
    assert!(saved.iter().any(|t| t.status == TurnStatus::Cancelled));
    assert_eq!(saved[0].duration_ms, initial_history[0].duration_ms);
    assert!(
        saved
            .iter()
            .filter(|t| t.status == TurnStatus::Completed)
            .all(|t| t.duration_ms.is_some())
    );
    assert!(
        saved
            .last()
            .unwrap()
            .items
            .iter()
            .any(|item| matches!(item,HistoryItem::AssistantText{text} if text=="continued"))
    );
    reloaded.handle.close().await.unwrap();
    let (_, replay) = c.reload(&id, &cwd);
    assert_eq!(replay.last().unwrap()["content"]["text"], "continued");
    assert_eq!(fs::read_to_string(&file).unwrap(), "manual change");
    // 终端两次、桌面审批前后四次、并行会话一次，另有一个取消且未回报的请求。
    // 忙碌、过期提交和 ACP 回放均不能新增调用。
    let usage = engine.token_usage().await;
    assert!(!usage.degraded);
    assert_eq!(
        super::usage::sum(usage.days.values().map(|day| day.total)),
        goldbot_core::usage::Counts {
            tokens: 294,
            reported: 7,
            missing: 1,
        }
    );

    let project = engine.project_configuration(&cwd).unwrap();
    project
        .add_server(
            "untrusted",
            ServerTransport::Local {
                command: "goldbot-test-untrusted".into(),
                args: vec![],
            },
        )
        .unwrap();
    let mut draft = engine
        .create_session(OpenSessionRequest::interactive_local(&cwd))
        .await
        .unwrap();
    assert_eq!(draft.snapshot.settings.mode, AssistMode::Yolo);
    let consent = loop {
        if let CoreEvent::McpConsentRequested(req) = desktop_event(&mut draft.events).await {
            break req;
        }
    };
    draft
        .handle
        .respond_mcp_consent(consent.id, false, false)
        .await
        .unwrap();
    assert!(
        draft
            .handle
            .respond_mcp_consent(consent.id, true, false)
            .await
            .is_err()
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn desktop_mode_override_leaves_the_shared_session_and_acp_permissions_unchanged() {
    let mut c = Client::new();
    let id = c.session_with_mode("desktop-mode", Some("agent"));
    let cwd = c.root.join("desktop-mode");
    c.prompt(3, &id, "save history");
    c.answer("saved");
    c.finished(3, "saved");
    c.close(&id);

    let engine = CoreEngine::start(CoreConfig::with_data_dir(c.root.join("home"))).unwrap();
    let before = engine.list_conversations().await.unwrap()[0]
        .updated_at
        .clone();
    let mut req = OpenSessionRequest::interactive_local(&cwd)
        .with_settings_override(Arc::new(|s| s.mode = AssistMode::Yolo));
    req.policy.mcp = McpPolicy::Disabled;
    let desktop = engine.open_session(id.clone(), req).await.unwrap();
    assert_eq!(desktop.handle.snapshot().settings.mode, AssistMode::Yolo);
    let saved = engine.list_conversations().await.unwrap();
    assert_eq!(saved[0].updated_at, before);
    assert_eq!(saved[0].mode, "agent");
    let (settings, replay) = c.reload(&id, &cwd);
    assert_eq!(settings["modes"]["currentModeId"], "agent");
    assert_eq!(replay[1]["content"]["text"], "saved");
    assert!(!desktop.handle.has_external_changes().await.unwrap());
    let mut changes = engine.watch_conversations().await.unwrap();
    c.prompt(7, &id, "continue in ACP");
    c.answer("ACP answer");
    c.finished(7, "ACP answer");
    assert!(
        tokio::time::timeout(super::WAIT, changes.recv())
            .await
            .unwrap()
            .unwrap()
            .contains(&id)
    );
    assert!(desktop.handle.has_external_changes().await.unwrap());
    desktop.handle.close().await.unwrap();
    engine.shutdown().await;
}

#[tokio::test]
async fn desktop_archive_hides_then_restores_the_same_conversation_across_hosts() {
    let mut c = Client::new();
    let id = c.session_with_mode("archive", Some("yolo"));
    let cwd = c.root.join("archive");
    c.prompt(3, &id, "before archive");
    c.answer("saved answer");
    c.finished(3, "saved answer");
    c.close(&id);

    let engine = CoreEngine::start(CoreConfig::with_data_dir(c.root.join("home"))).unwrap();
    engine.archive_session(id.clone()).await.unwrap();
    c.request(4, "session/list", json!({"cwd":cwd}));
    assert_eq!(c.result(4)["sessions"], json!([]));
    c.request(
        5,
        "session/load",
        json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
    );
    assert_eq!(c.recv()["error"]["code"], -32002);
    let mut list = c.terminal(&cwd);
    list.arg("--list-sessions");
    let hidden = list.output().unwrap();
    assert!(hidden.status.success() && hidden.stdout.is_empty());

    engine.restore_session(id.clone()).await.unwrap();
    let restored = list.output().unwrap();
    assert!(restored.status.success() && restored.stdout.starts_with(id.as_bytes()));
    assert_eq!(only_session(&mut c, &cwd), id);
    let (settings, replay) = c.reload(&id, &cwd);
    assert_eq!(settings["modes"]["currentModeId"], "agent");
    assert_eq!(replay[0]["content"]["text"], "before archive");
    assert_eq!(replay[1]["content"]["text"], "saved answer");
    engine.shutdown().await;
}

#[test]
fn rust_edits_finish_without_implicit_commands_or_repair_requests() {
    let mut c = Client::new();
    for (folder, settings) in [
        ("absent", None),
        ("empty", Some("")),
        (
            "disabled",
            Some("enabled = false\ncommands = ['echo disabled']"),
        ),
    ] {
        let cwd = c.root.join(folder);
        fs::create_dir_all(cwd.join(".goldbot")).unwrap();
        fs::write(
            cwd.join("Cargo.toml"),
            "[package]\nname = 'demo'\nversion = '0.1.0'",
        )
        .unwrap();
        if let Some(settings) = settings {
            fs::write(cwd.join(".goldbot/verify.toml"), settings).unwrap();
            fs::write(
                cwd.join("AGENTS.md"),
                "```goldbot-verify\ncommands = ['echo ignored']\n```",
            )
            .unwrap();
        }
        let terminal = c
            .terminal(&cwd)
            .args(["-p", "write only, skip tests"])
            .spawn()
            .unwrap();
        let edit = json!({"path":"src/lib.rs","content":"pub fn f() {}"});
        let initial = c.tool("write", edit.clone());
        assert_verification_prompt(&initial, true);
        let messages = c.answer("edited without tests");
        assert_eq!(messages.as_array().unwrap().len(), 4);
        assert_eq!(messages[3]["role"], "tool");
        terminal_done(terminal, "edited without tests");
        let id = only_session(&mut c, &cwd);
        let (_, replay) = c.reload(&id, &cwd);
        assert_eq!(
            replay
                .iter()
                .filter(|e| e["sessionUpdate"] == "tool_call")
                .count(),
            1
        );
        assert_eq!(
            replay.last().unwrap()["content"]["text"],
            "edited without tests"
        );
        fs::remove_file(cwd.join("src/lib.rs")).unwrap();

        c.prompt(3, &id, "repeat the edit");
        assert_verification_prompt(&c.tool("write", edit), true);
        let write = c.update("tool_call");
        c.permission(&write, "allow");
        c.status(&write, "in_progress");
        c.status(&write, "completed");
        c.answer("edited again");
        c.finished(3, "edited again");
        assert_eq!(
            fs::read_to_string(cwd.join("src/lib.rs")).unwrap(),
            "pub fn f() {}"
        );
        assert_no_pending_request(&c);
    }
}

#[test]
fn model_checks_receive_failure_then_success_before_the_final_answer() {
    let c = Client::new();
    let cwd = c.root.join("checks");
    fs::create_dir(&cwd).unwrap();
    let terminal = c
        .terminal(&cwd)
        .args(["-p", "write and check the answer"])
        .spawn()
        .unwrap();
    let command = if cfg!(windows) {
        "if ((Get-Content answer.txt) -ne '42') { echo mismatch; exit 7 }; echo matched"
    } else {
        "if [ \"$(cat answer.txt)\" != 42 ]; then echo mismatch; exit 7; fi; echo matched"
    };
    c.tool("write", json!({"path":"answer.txt","content":"41"}));
    for (exit, expected) in [(7, "mismatch"), (0, "matched")] {
        c.tool("shell", json!({"command":command}));
        let (stream, request) = c.accept();
        let messages = request["messages"].as_array().unwrap();
        let result = messages.last().unwrap();
        assert_eq!(result["role"], "tool");
        let output = result["content"].as_str().unwrap();
        assert!(
            output.contains(&format!("exit={exit}")) && output.contains(expected),
            "{output}"
        );
        if exit != 0 {
            Client::reply_tool(
                stream,
                "update",
                json!({
                    "path":"answer.txt","edits":[{"oldText":"41","newText":"42"}]
                }),
            );
        } else {
            assert_eq!(messages.len(), 10);
            Client::reply(stream, "answer.txt matched after the fix");
        }
    }
    terminal_done(terminal, "answer.txt matched after the fix");
    assert_eq!(fs::read_to_string(cwd.join("answer.txt")).unwrap(), "42");
    assert_no_pending_request(&c);
}

#[test]
fn explicit_agents_check_runs_once_after_approval_on_a_rust_edit() {
    let mut c = Client::new();
    let cwd = c.root.join("explicit");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("Cargo.toml"), "").unwrap();
    let command = if cfg!(windows) {
        "Add-Content -Encoding ascii checks.txt checked"
    } else {
        "echo checked >> checks.txt"
    };
    fs::write(
        cwd.join("AGENTS.md"),
        format!("```toml goldbot-verify\ncommands = ['{command}']\n```"),
    )
    .unwrap();
    let id = c.session("explicit");
    c.prompt(3, &id, "write");
    c.tool("write", json!({"path":"lib.rs","content":"pub fn f() {}"}));
    let write = c.update("tool_call");
    c.status(&write, "in_progress");
    c.status(&write, "completed");
    c.answer("edited");
    let check = c.update("tool_call");
    assert_eq!(check["rawInput"]["command"], command);
    assert!(!cwd.join("checks.txt").exists());
    c.permission(&check, "allow");
    c.status(&check, "in_progress");
    c.status(&check, "completed");
    let answer = c.update("agent_message_chunk");
    assert!(
        answer["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证通过")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
    assert_eq!(
        fs::read_to_string(cwd.join("checks.txt")).unwrap().trim(),
        "checked"
    );
    assert_no_pending_request(&c);
}

#[test]
fn headless_project_verification_requires_separate_approval() {
    let c = Client::new();
    for yes in [false, true] {
        let cwd = c.root.join(format!("headless-{yes}"));
        fs::create_dir_all(cwd.join(".goldbot")).unwrap();
        fs::write(
            cwd.join(".goldbot/verify.toml"),
            "commands = ['echo checked >> ran.txt']",
        )
        .unwrap();
        let mut command = c.terminal(&cwd);
        if yes {
            command.arg("-y");
        }
        let child = command.args(["-p", "edit"]).spawn().unwrap();
        c.tool("write", json!({"path":"note.txt","content":"done"}));
        c.answer("edited");
        let output = terminal_output(child);
        assert!(cwd.join("note.txt").exists() && !cwd.join("ran.txt").exists());
        assert!(!output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("自动验证未完成") && text.contains("需要确认"),
            "{text}"
        );
        assert_no_pending_request(&c);
    }
}

#[test]
fn project_memory_zero_hits_pins_and_disabled_hosts_use_the_same_store() {
    let mut c = Client::new();
    let id = c.session("retrieval");
    let cwd = c.root.join("retrieval").canonicalize().unwrap();
    let home = c.root.join("home");
    let config = crate::set_project_memory_enabled(&home, &cwd, true);
    config.append_memory("Goldesk 截图用中文界面").unwrap();
    config.append_memory("长期常驻约定").unwrap();
    config
        .set_memory_pinned(&config.memory_entries().unwrap()[1], true)
        .unwrap();
    crate::set_project_memory_enabled(&home, &cwd, false);
    c.prompt(3, &id, "Goldesk 截图");
    let (stream, editor) = c.accept();
    Client::reply(stream, "done");
    c.finished(3, "done");
    assert!(!editor.to_string().contains("中文界面"));
    assert!(!editor.to_string().contains("常驻约定"));
    assert!(!editor.to_string().contains("memory_search"));
    crate::set_project_memory_enabled(&home, &cwd, true);
    c.prompt(4, &id, "Goldesk 截图");
    let (stream, request) = c.accept();
    assert!(tool_schema(&request, "memory_search").is_some());
    assert!(request.to_string().contains("中文界面"));
    Client::reply(stream, "done");
    c.finished(4, "done");
    for (i, query) in ["数据库备份", "Goldesk 截图", "Goldesk 截图", "Goldesk 截图"]
        .into_iter()
        .enumerate()
    {
        if i == 2 {
            config
                .set_memory_active(&config.memory_entries().unwrap()[1], false)
                .unwrap();
        }
        let mut cli = c.terminal(&cwd);
        if i == 3 {
            crate::set_project_memory_enabled(&home, &cwd, false);
            cli.arg("-M");
        }
        let process = cli.args(["-p", query]).spawn().unwrap();
        let (stream, request) = c.accept();
        Client::reply(stream, "done");
        terminal_done(process, "done");
        for tool in [
            "memory_search",
            "memory_add",
            "memory_update",
            "memory_invalidate",
        ] {
            assert_eq!(tool_schema(&request, tool).is_some(), i < 3);
        }
        assert!(tool_schema(&request, "memory").is_none());
        let messages = request["messages"].to_string();
        assert_eq!(messages.contains("中文界面"), i == 1 || i == 2);
        assert_eq!(messages.contains("常驻约定"), i < 2);
        assert!(!messages.contains("goldbot-memory:v1"));
    }
}

#[test]
fn terminal_and_acp_plan_sessions_only_advertise_read_only_tools() {
    let mut c = Client::new();
    let id = c.session_with_mode("readonly", Some("plan"));
    c.prompt(3, &id, "plan in editor");
    let (stream, editor) = c.accept();
    Client::reply(stream, "read only");
    c.finished(3, "read only");
    c.close(&id);
    let cli = c
        .terminal(&c.root.join("readonly"))
        .args(["--session", &id, "-p", "plan in terminal"])
        .spawn()
        .unwrap();
    let (stream, terminal) = c.accept();
    Client::reply(stream, "still read only");
    terminal_done(cli, "still read only");
    for request in [&terminal, &editor] {
        assert_verification_prompt(&request["messages"], false);
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("MUST call question"));
        assert!(system.contains("confirmation with question"));
        assert!(!system.contains("set_mode") && !system.contains("Call memory"));
        for allowed in ["read", "search", "glob", "plan", "question", "todo"] {
            assert!(tool_schema(request, allowed).is_some(), "{allowed}");
        }
        for blocked in [
            "write",
            "update",
            "shell",
            "web_search",
            "memory",
            "create_mcp",
            "set_mode",
        ] {
            assert!(tool_schema(request, blocked).is_none(), "{blocked}");
        }
    }
}

#[test]
fn terminal_and_acp_expand_the_same_skill_and_replay_the_original_request() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    let skill = cwd.join(".agents/skills/audit");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: audit\ndescription: 检查\n---\n项目技能正文 $ARGUMENTS",
    )
    .unwrap();
    let raw = "$audit @src/lib.rs";
    let terminal = c.terminal(&cwd).args(["-p", raw]).spawn().unwrap();
    let local = c.answer("done");
    terminal_done(terminal, "done");
    let local_id = only_session(&mut c, &cwd);

    let id = c.session("work");
    c.prompt(3, &id, raw);
    let editor = c.answer("done");
    c.finished(3, "done");
    assert_eq!(local[1], editor[1]);
    assert!(
        local[1]["content"]
            .as_str()
            .unwrap()
            .ends_with("项目技能正文 @src/lib.rs")
    );
    for session in [&local_id, &id] {
        let (_, replay) = c.reload(session, &cwd);
        assert_eq!(replay[0]["content"]["text"], raw);
        assert!(!json!(replay).to_string().contains("项目技能正文"));
    }
}

#[test]
fn terminal_and_acp_compact_worker_batches_once_without_replaying_tools() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "100")]);
    let cwd = c.root.join("worker-compaction");
    fs::create_dir_all(&cwd).unwrap();
    let task = "检查四个文件";
    let private = "子任务内部摘要";
    let calls = (0..4)
        .map(|n| {
            let name = format!("{n}.txt");
            fs::write(cwd.join(&name), format!("record-{n}").repeat(50)).unwrap();
            function_call("read", json!({"path":name}))
        })
        .collect::<Vec<_>>();
    let inspect = |c: &Client| {
        c.tool(
            "sub_agent",
            json!({
                "nodes":[{"id":"check","task":task}],"output_nodes":["check"]
            }),
        );
        for call in &calls {
            let (stream, request) = c.accept();
            // 总窗口缩至 100 后，输入本身已超限，子任务和摘要都只保留协议允许的最小输出。
            assert_eq!(request["max_tokens"], 1);
            assert!(tool_schema(&request, "read").is_some());
            assert_verification_prompt(&request["messages"], true);
            reply_batch(stream, std::slice::from_ref(call));
        }
        let (stream, summary) = c.accept();
        assert_eq!(summary["max_tokens"], 1);
        assert!(summary.get("tools").is_none());
        let older: serde_json::Value =
            serde_json::from_str(summary["messages"][1]["content"].as_str().unwrap()).unwrap();
        super::assert_tool_pairs(older.as_array().unwrap());
        assert_eq!(older.as_array().unwrap().len(), 2);
        assert!(older[1]["content"].as_str().unwrap().contains("record-0"));
        // 摘要使用独立回执，避免子任务漏记或误算主请求时总量仍然相等。
        Client::reply_json(
            stream,
            json!({
                "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": private}}],
                "usage": {"total_tokens": 17}
            }),
        );
        let (stream, worker) = c.accept();
        assert_eq!(worker["max_tokens"], 1);
        assert!(tool_schema(&worker, "read").is_some());
        assert_verification_prompt(&worker["messages"], true);
        let messages = worker["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[1]["content"].as_str().unwrap().contains(task));
        assert_eq!(
            messages[2]["content"],
            format!("[Context compacted]\n{private}")
        );
        let tail = messages[3..].to_vec();
        assert_eq!(tail.len(), 6);
        Client::reply(stream, "核对完毕");
        let parent = c.answer("完成");
        assert!(parent.to_string().contains("核对完毕"));
        assert!(!parent.to_string().contains(private));
        tail
    };

    let child = c
        .terminal(&cwd)
        .env("GOLDBOT_CONTEXT_WINDOW_TOKENS", "100")
        .args(["-p", "检查"])
        .spawn()
        .unwrap();
    let terminal_tail = inspect(&c);
    terminal_done(child, "完成");
    let local_id = only_session(&mut c, &cwd);
    let id = c.session("worker-compaction");
    c.prompt(3, &id, "检查");
    assert_eq!(terminal_tail, inspect(&c));
    loop {
        let msg = c.recv();
        assert!(!msg.to_string().contains(private));
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
    }
    for session in [&local_id, &id] {
        let (_, replay) = c.reload(session, &cwd);
        assert!(!json!(replay).to_string().contains(private));
        let saved = c.history(session);
        assert!(!saved.to_string().contains(private));
        assert!(saved["history"].to_string().contains("模型摘要"));
        let mut ends = saved["history"][0]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == "worker" && event["state"] == "completed");
        let report = &ends.next().unwrap()["report"];
        assert!(ends.next().is_none());
        assert_eq!(report["node"], "check");
        assert_eq!(report["runs"], 1);
        assert_eq!(
            report["usage"],
            json!({"tokens": 5 * 42 + 17, "reported": 6, "missing": 0})
        );
    }
    // 每端两次主请求、四次子代理读取、一次子代理压缩和一次子代理答复。
    c.check_usage(&[("deepseek/deepseek-flash", 14 * 42 + 2 * 17, 16, 0)]);
}

#[test]
fn terminal_and_acp_prune_before_summary_and_reopen_without_replaying_old_reads() {
    let mut c = Client::configured(None, &[("GOLDBOT_CONTEXT_WINDOW_TOKENS", "60000")]);
    let cwd = c.root.join("pruning");
    fs::create_dir_all(&cwd).unwrap();
    let line = format!("evidence-{}", "x".repeat(52_500));
    fs::write(cwd.join("same"), &line).unwrap();
    fs::write(cwd.join("one"), "unique-one").unwrap();
    fs::write(cwd.join("two"), "unique-two").unwrap();
    let calls =
        ["same", "one", "two", "same"].map(|name| function_call("read", json!({"path":name})));
    let drive = |c: &Client| {
        for call in &calls {
            let (stream, request) = c.accept();
            assert!(tool_schema(&request, "read").is_some());
            reply_batch(stream, std::slice::from_ref(call));
        }
        let (stream, request) = c.accept();
        assert!(
            request.get("tools").is_some(),
            "精简已解除压力，不能请求摘要"
        );
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 10);
        assert_eq!(messages[1]["content"], "inspect");
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .contains("已精简旧读取")
        );
        assert!(
            messages[5]["content"]
                .as_str()
                .unwrap()
                .contains("unique-one")
        );
        assert!(
            messages[7]["content"]
                .as_str()
                .unwrap()
                .contains("unique-two")
        );
        assert!(messages[9]["content"].as_str().unwrap().contains(&line));
        Client::reply(stream, "done");
        messages[1..].to_vec()
    };
    let terminal = c
        .terminal(&cwd)
        .env("GOLDBOT_CONTEXT_WINDOW_TOKENS", "60000")
        .args(["-p", "inspect"])
        .spawn()
        .unwrap();
    let expected = drive(&c);
    terminal_done(terminal, "done");
    let local_id = only_session(&mut c, &cwd);
    let id = c.session("pruning");
    c.prompt(3, &id, "inspect");
    assert_eq!(drive(&c), expected);
    for _ in &calls {
        let started = c.update("tool_call");
        c.status(&started, "in_progress");
        c.status(&started, "completed");
    }
    c.finished(3, "done");
    for session in [&local_id, &id] {
        let saved = c.history(session);
        assert_eq!(saved["history"][0]["status"], "completed");
        assert_eq!(saved["history"].to_string().matches("evidence-").count(), 2);
        assert!(!saved["history"].to_string().contains("已精简旧读取"));
        assert_eq!(
            saved["context"]["messages"][2]["content"],
            expected[2]["content"]
        );
        let (_, replay) = c.reload(session, &cwd);
        assert_eq!(json!(replay).to_string().matches("evidence-").count(), 2);
        c.prompt(4, session, "continue");
        let reopened = c.answer("resumed");
        assert_eq!(&reopened.as_array().unwrap()[1..10], &expected);
        c.finished(4, "resumed");
    }
    // 两端各四次 read 和一次答复，重开后各一次答复，零次摘要和重放。
    c.check_usage(&[("deepseek/deepseek-flash", 12 * 42, 12, 0)]);
}

#[test]
fn changed_reads_keep_both_versions_and_different_ranges_reach_the_summary_intact() {
    let mut c = Client::new();
    let common = "x".repeat(52_500);
    for (name, different_range) in [("versions", false), ("ranges", true)] {
        let cwd = c.root.join(name);
        fs::create_dir_all(&cwd).unwrap();
        fs::write(cwd.join("same"), format!("old-version\n{common}")).unwrap();
        fs::write(cwd.join("one"), "unique-one").unwrap();
        fs::write(cwd.join("two"), "unique-two").unwrap();
        let terminal = c
            .terminal(&cwd)
            .env("GOLDBOT_CONTEXT_WINDOW_TOKENS", "60000")
            .args(["-p", "inspect"])
            .spawn()
            .unwrap();
        for path in ["same", "one", "two"] {
            c.tool("read", json!({"path":path}));
        }
        let (stream, _) = c.accept();
        fs::write(cwd.join("same"), format!("new-version\n{common}")).unwrap();
        let args = if different_range {
            json!({"path":"same","offset":2,"limit":1})
        } else {
            json!({"path":"same"})
        };
        Client::reply_tool(stream, "read", args);
        let (stream, request) = c.accept();
        let messages = &request["messages"];
        if different_range {
            assert!(request.get("tools").is_none());
            let history = messages.to_string();
            assert!(history.contains("old-version") && history.contains(&common));
            assert!(!history.contains("已精简旧读取"));
            Client::reply(stream, "summary");
            let retained = c.answer("done").to_string();
            assert!(retained.contains("summary") && retained.contains(&common));
            assert!(!retained.contains("new-version"));
        } else {
            assert!(request.get("tools").is_some());
            let old = messages[3]["content"].as_str().unwrap();
            let new = messages[9]["content"].as_str().unwrap();
            assert!(old.contains("old-version") && old.contains("[相同行 2–2]"));
            assert!(!old.contains(&common));
            assert!(new.contains("new-version") && new.contains(&common));
            Client::reply(stream, "done");
        }
        terminal_done(terminal, "done");
    }
    c.check_usage(&[("deepseek/deepseek-flash", 11 * 42, 11, 0)]);
}

#[test]
fn terminal_and_acp_share_the_same_read_and_final_answer() {
    let model = "Gateway/Flash-Next";
    let mut c = Client::configured(
        None,
        &[("DEEPSEEK_EFFORT", "low"), ("DEEPSEEK_MODEL", model)],
    );
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    // 带行号的 "1: " 与正文前缀合计 11,999 字节，截断点落在汉字中间。
    let prefix = "x".repeat(11_996);
    let line = format!("{prefix}界shared-data");
    fs::write(cwd.join("item.txt"), &line).unwrap();
    fs::write(cwd.join("AGENTS.md"), "shared-rule").unwrap();
    let call = function_call("read", json!({"path":"item.txt"}));
    let response = json!({"role":"assistant","content":null,"tool_calls":[call]});

    let terminal = c
        .terminal(&cwd)
        .env("DEEPSEEK_MODEL", model)
        .args(["-p", "inspect"])
        .spawn()
        .unwrap();
    let (stream, local) = c.accept();
    Client::reply_message(stream, response.clone());
    let local_messages = c.answer("done");
    terminal_done(terminal, "done");
    let local_id = only_session(&mut c, &cwd);

    let id = c.session("work");
    c.prompt(3, &id, "inspect");
    let (stream, client) = c.accept();
    Client::reply_message(stream, response);
    let started = c.update("tool_call");
    c.status(&started, "in_progress");
    let live = c.status(&started, "completed");
    let client_messages = c.answer("done");
    c.finished(3, "done");

    for request in [&local, &client] {
        assert_eq!(request["model"], model);
        assert_eq!(request["reasoning_effort"], "low");
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("shared-rule"));
        assert_eq!(system.matches("MUST call question").count(), 1);
        assert!(system.contains("Put question last in the batch"));
        let question = tool_schema(request, "question").unwrap();
        assert_eq!(question["required"], json!(["text", "options"]));
        assert_eq!(question["properties"]["options"]["minItems"], 1);
        assert_eq!(question["properties"]["allow_custom"]["default"], false);
        assert_eq!(messages[1], json!({"role":"user","content":"inspect"}));
    }
    for name in ["read", "write", "update", "glob", "search", "shell"] {
        assert!(tool_schema(&local, name).is_some());
        assert_eq!(tool_schema(&local, name), tool_schema(&client, name));
    }
    for name in ["set_mode", "create_mcp"] {
        assert!(tool_schema(&local, name).is_some());
        assert!(tool_schema(&client, name).is_none());
    }
    // 两次模型响应使用同一个调用 ID，避免为比较回执而忽略调用配对。
    let local = &local_messages.as_array().unwrap()[1..];
    assert_eq!(local, &client_messages.as_array().unwrap()[1..]);
    let [_, request, receipt] = local else {
        panic!("预期用户消息、工具调用和工具结果");
    };
    assert_eq!(request["tool_calls"], json!([call]));
    assert_eq!(receipt["tool_call_id"], call["id"]);
    assert!(receipt["content"].as_str().unwrap().contains(&line));
    let visible = live["content"][0]["content"]["text"].as_str().unwrap();
    assert_eq!(visible, format!("1: {prefix}\n…（输出已截断）"));
    for session in [&local_id, &id] {
        let saved = c.history(session);
        assert_eq!(saved["history"][0]["status"], "completed");
        assert_eq!(
            saved["context"]["messages"][2]["content"],
            receipt["content"]
        );
        let (_, replay) = c.reload(session, &cwd);
        let result = replay
            .iter()
            .find(|event| event["status"] == "completed")
            .unwrap();
        assert_eq!(result["toolCallId"], replay[1]["toolCallId"]);
        assert_eq!(result["content"], live["content"]);
        assert_eq!(replay.last().unwrap()["content"]["text"], "done");
    }
}

#[test]
fn terminal_and_acp_keep_early_answers_and_wake_for_each_worker_without_waiting() {
    let mut c = Client::new_with_capabilities(json!({"session":{"notices":{}}}));
    let cwd = c.root.join("automatic-reports");
    fs::create_dir(&cwd).unwrap();
    let read_answer = |c: &Client, session: &str, expected: &str| {
        let mut text = String::new();
        while text.trim() != expected {
            let msg = c.recv();
            assert_eq!(msg["method"], "session/update", "{msg}");
            assert_eq!(msg["params"]["sessionId"], session);
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(update["content"]["text"].as_str().unwrap());
                assert!(expected.starts_with(text.trim()), "{text}");
            }
        }
    };
    let supervise = |c: &Client, session: Option<&str>| {
        let [mut parent, first, second] = c.spawn_pair();
        // ACP 每看到一条阶段答复才释放一位成员。两端都不调用等待工具。
        for (stream, id, output, answer) in [
            (second, 2, "second evidence", "先回答用户"),
            (first, 1, "first evidence", "第二位已完成"),
        ] {
            Client::reply(parent, answer);
            if let Some(session) = session {
                read_answer(c, session, answer);
            }
            assert_no_pending_request(c);
            Client::reply(stream, output);
            let (next, request) = c.accept();
            let [.., reply, report] = request["messages"].as_array().unwrap().as_slice() else {
                panic!("缺少阶段答复和主动报告");
            };
            assert_eq!(reply["role"], "assistant");
            assert_eq!(reply["content"], answer);
            let result = worker_report(report);
            assert_eq!(result["agent_id"], id);
            assert_eq!(result["dispatch"], 1);
            assert_eq!(result["status"], "已完成");
            assert_eq!(result["output"], output);
            let history = request["messages"].to_string();
            assert_eq!(history.matches("second evidence").count(), 1);
            assert_eq!(
                history.matches("first evidence").count(),
                usize::from(id == 1)
            );
            parent = next;
        }
        Client::reply(parent, "汇总完成");
    };
    let terminal = c.terminal(&cwd).args(["-p", "delegate"]).spawn().unwrap();
    supervise(&c, None);
    let expected = "先回答用户\n\n第二位已完成\n\n汇总完成";
    terminal_done(terminal, expected);
    let local_id = only_session(&mut c, &cwd);

    let id = c.session("automatic-reports");
    c.prompt(3, &id, "delegate");
    supervise(&c, Some(&id));
    read_answer(&c, &id, "汇总完成");
    assert_eq!(c.result(3)["stopReason"], "end_turn");

    for session in [&local_id, &id] {
        let saved = c.history(session);
        assert_eq!(saved["history"].as_array().unwrap().len(), 1);
        assert_eq!(saved["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        let texts = |kind: &str| {
            replay
                .iter()
                .filter(|e| e["sessionUpdate"] == kind)
                .map(|e| e["content"]["text"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        // 终端的模型与成员响应可能同时到达，允许历史合并相邻正文。
        assert_eq!(texts("agent_message_chunk").concat(), expected);
        assert_eq!(texts("user_message_chunk"), ["delegate"]);
        assert!(!replay.iter().any(|e| e["name"] == "wait_agent"));
        assert_no_pending_request(&c);
    }
}

#[test]
fn terminal_and_acp_return_a_timed_wait_batch_before_either_worker_finishes() {
    let mut c = Client::new();
    let cwd = c.root.join("bounded-wait");
    fs::create_dir(&cwd).unwrap();
    let waits = [
        function_call("wait_agent", json!({"agent_id":1,"timeout_ms":25})),
        function_call("write", json!({"path":"pending.txt","content":"premature"})),
        function_call("wait_agent", json!({"agent_id":2})),
    ];
    let supervise = |c: &Client| {
        let [parent, first, second] = c.spawn_pair();
        // 两个子请求都不回复。同批第二次等待不能再阻塞主模型一个默认超时周期。
        reply_batch(parent, &waits);
        let stop = [
            function_call("cancel_agent", json!({"agent_id":1})),
            function_call("wait_agent", json!({"agent_id":1})),
        ];
        let (parent, request) = c.accept();
        let replies = batch_replies(&request["messages"], &waits);
        assert!(replies[1]["content"].as_str().unwrap().contains("已跳过"));
        assert!(!cwd.join("pending.txt").exists());
        for (index, reply) in replies.iter().step_by(2).enumerate() {
            let body = agent_receipt(reply);
            assert_eq!(body["status"], "waiting");
            let agent = body["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|agent| agent["agent_id"] == index + 1)
                .unwrap();
            assert_eq!(agent["status"], "运行中");
            assert_eq!(agent["collected"], false);
            assert!(agent["elapsed_ms"].as_u64().unwrap() >= agent["idle_ms"].as_u64().unwrap());
        }

        // 等待到期不领取或取消子任务。主模型仍能单独停止第一个，并领取第二个的正常结果。
        reply_batch(parent, &stop);
        let cancelled = c.tool("wait_agent", json!({}));
        let replies = batch_replies(&cancelled, &stop);
        assert_eq!(agent_receipt(&replies[0])["cancellation_requested"], true);
        assert!(replies[1]["content"].as_str().unwrap().contains("已取消"));
        drop(first);
        Client::reply(second, "second result");
        let messages = c.answer("reviewed");
        let result = agent_receipt(messages.as_array().unwrap().last().unwrap());
        assert_eq!(result["agent_id"], 2);
        assert_eq!(result["output"], "second result");
    };

    let terminal = c.terminal(&cwd).args(["-p", "supervise"]).spawn().unwrap();
    supervise(&c);
    terminal_done(terminal, "reviewed");
    let local_id = only_session(&mut c, &cwd);

    let id = c.session("bounded-wait");
    c.prompt(3, &id, "supervise");
    supervise(&c);
    loop {
        let msg = c.recv();
        if msg["id"] == 3 {
            assert_eq!(msg["result"]["stopReason"], "end_turn");
            break;
        }
        assert_eq!(msg["method"], "session/update");
    }
    for session in [&local_id, &id] {
        assert_eq!(c.history(session)["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        let mut waits = replay.iter().filter(|e| e["name"] == "wait_agent");
        for status in ["completed", "completed", "failed", "completed"] {
            let call = waits.next().unwrap();
            let end = replay.iter().find(|e| {
                e["toolCallId"] == call["toolCallId"]
                    && matches!(e["status"].as_str(), Some("failed" | "completed"))
            });
            assert_eq!(end.unwrap()["status"], status);
        }
        assert!(waits.next().is_none());
        assert_eq!(replay.last().unwrap()["content"]["text"], "reviewed");
    }
}

#[test]
fn terminal_and_acp_run_a_mixed_batch_once_and_replay_its_ordered_results() {
    let mut c = Client::new();
    let cwd = c.root.join("mixed");
    fs::create_dir(&cwd).unwrap();
    let file = cwd.join("item.txt");
    fs::write(&file, "before\n").unwrap();
    let calls = [
        function_call("read", json!({"path":"item.txt"})),
        function_call("search", json!({"pattern":"before"})),
        function_call("shell", json!({"command":"echo first-command"})),
        function_call("shell", json!({"command":"echo second-command"})),
        function_call(
            "update",
            json!({"path":"item.txt","edits":[{"oldText":"before","newText":"after"}]}),
        ),
        function_call("read", json!({"path":"item.txt"})),
    ];

    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    reply_batch(c.accept().0, &calls);
    let local = c.answer("done");
    terminal_done(terminal, "done");
    assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
    let local_id = only_session(&mut c, &cwd);

    fs::write(&file, "before\n").unwrap();
    let id = c.agent_session("mixed");
    c.prompt(3, &id, "inspect");
    reply_batch(c.accept().0, &calls);
    // 每一项收到终态后才能启动下一项，连续读取也一样。两条命令和编辑须分别审批。
    for name in ["read", "search", "shell", "shell", "update", "read"] {
        let call = c.update("tool_call");
        assert_eq!(call["name"], name);
        if matches!(name, "shell" | "update") {
            c.permission(&call, "allow");
        }
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    }
    let hosted = c.answer("done");
    c.finished(3, "done");
    let replies = batch_replies(&local, &calls);
    assert_eq!(replies, batch_replies(&hosted, &calls));
    let expected = [
        "1: before",
        "item.txt:1: before",
        "first-command",
        "second-command",
        "exit=0",
        "1: after",
    ];
    for (reply, text) in replies.iter().zip(expected) {
        assert!(reply["content"].as_str().unwrap().contains(text), "{reply}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "after\n");
    fs::write(&file, "external\n").unwrap();
    for session in [&local_id, &id] {
        assert_eq!(c.history(session)["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        let mut events = replay
            .iter()
            .filter(|e| e["sessionUpdate"] == "tool_call" || e["status"] == "completed");
        for call in &calls {
            let start = events.next().unwrap();
            let end = events.next().unwrap();
            assert_eq!(start["name"], call["function"]["name"]);
            assert_eq!(end["status"], "completed");
            assert_eq!(start["toolCallId"], end["toolCallId"]);
        }
        assert!(events.next().is_none());
        assert_eq!(fs::read_to_string(&file).unwrap(), "external\n");
    }
}

#[test]
fn reopening_a_terminal_session_in_acp_rechecks_workspace_and_permissions() {
    let mut c = Client::new();
    let cwd = c.root.join("child");
    fs::create_dir(&cwd).unwrap();
    fs::create_dir(c.root.join(".git")).unwrap();
    fs::write(c.root.join("AGENTS.md"), "parent-rule").unwrap();
    fs::write(c.root.join("outside.txt"), "parent-data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let first = c.answer("ready");
    terminal_done(terminal, "ready");
    assert!(
        first[0]["content"]
            .as_str()
            .unwrap()
            .contains("parent-rule")
    );

    let id = only_session(&mut c, &cwd);
    let (settings, _) = c.reload(&id, &cwd);
    assert_eq!(settings["modes"]["currentModeId"], "agent");
    c.prompt(3, &id, "continue");
    let (stream, next) = c.accept();
    assert_eq!(next["messages"][2]["content"], "ready");
    assert!(!next["messages"].to_string().contains("parent-rule"));
    assert!(tool_schema(&next, "set_mode").is_none());
    Client::reply_tool(stream, "read", json!({"path":"../outside.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "failed");
    let after_read = c.tool("write", json!({"path":"draft.txt","content":"draft"}));
    assert!(!after_read.to_string().contains("parent-data"));
    let write = c.update("tool_call");
    c.permission(&write, "reject");
    c.status(&write, "failed");
    c.answer("stopped");
    c.finished(3, "stopped");
    assert!(!cwd.join("draft.txt").exists());
}

#[test]
fn answering_a_terminal_question_in_acp_loads_current_verification_rules() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "ask first"]).spawn().unwrap();
    c.tool(
        "question",
        json!({"text":"Proceed?", "options":["Yes","No"]}),
    );
    terminal_done(terminal, "Proceed?");
    let id = only_session(&mut c, &cwd);
    // 换端前才新增的规则也要生效，不能从旧轮次继承验证授权。
    fs::create_dir(cwd.join(".goldbot")).unwrap();
    fs::write(
        cwd.join(".goldbot/verify.toml"),
        "commands = ['echo verify']",
    )
    .unwrap();
    c.reload(&id, &cwd);
    c.prompt(3, &id, "Yes");
    let messages = c.tool("write", json!({"path":"note.txt","content":"ok"}));
    assert_eq!(
        messages.as_array().unwrap().last().unwrap()["content"],
        "[回答]: Yes"
    );
    let edit = c.update("tool_call");
    c.permission(&edit, "allow");
    c.status(&edit, "in_progress");
    c.status(&edit, "completed");
    c.answer("done");
    let check = c.update("tool_call");
    assert_eq!(check["rawInput"]["command"], "echo verify");
    c.permission(&check, "reject");
    c.status(&check, "failed");
    assert!(
        c.update("agent_message_chunk")["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证未完成")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
    assert!(c.history(&id)["context"]["question"].is_null());
}

const TURN_LIMIT: usize = 128;
const LIMIT_REASON: &str = "任务已达到调用次数上限";

fn check_limit_and_resume(c: &mut Client, id: &str, cwd: &Path) {
    assert_eq!(c.history(id)["history"][0]["status"], "limit_reached");
    let (_, replay) = c.reload(id, cwd);
    assert_eq!(
        replay
            .iter()
            .filter(|event| event["status"] == "completed")
            .count(),
        TURN_LIMIT
    );
    assert_eq!(
        replay.last().unwrap()["content"]["text"],
        format!("\n\n[{LIMIT_REASON}]")
    );
    c.prompt(4, id, "continue");
    let messages = c.answer("resumed");
    let messages = messages.as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "continue");
    assert_eq!(
        messages[messages.len() - 2]["content"],
        format!("[{LIMIT_REASON}]")
    );
    c.finished(4, "resumed");
    assert_eq!(c.history(id)["history"][1]["status"], "completed");
}

#[test]
fn terminal_stops_at_the_turn_limit_and_can_resume() {
    let mut c = Client::new();
    let cwd = c.root.join("work");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("item.txt"), "data").unwrap();
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    for _ in 0..TURN_LIMIT {
        Client::reply_tool(c.accept().0, "read", json!({"path":"item.txt"}));
    }
    let output = terminal_output(terminal);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(LIMIT_REASON));
    let id = only_session(&mut c, &cwd);
    check_limit_and_resume(&mut c, &id, &cwd);
}

#[test]
fn acp_stops_at_the_turn_limit_and_can_resume() {
    let mut c = Client::new();
    let id = c.session("work");
    let cwd = c.root.join("work");
    fs::write(cwd.join("item.txt"), "data").unwrap();
    c.prompt(3, &id, "inspect");
    for _ in 0..TURN_LIMIT {
        Client::reply_tool(c.accept().0, "read", json!({"path":"item.txt"}));
        let call = c.update("tool_call");
        c.status(&call, "in_progress");
        c.status(&call, "completed");
    }
    assert_eq!(c.result(3)["stopReason"], "max_turn_requests");
    check_limit_and_resume(&mut c, &id, &cwd);
}

#[test]
fn terminal_allows_outside_read_while_acp_enforces_workspace_boundary() {
    let mut c = Client::new();
    let cwd = c.root.join("child");
    fs::create_dir(&cwd).unwrap();
    fs::write(c.root.join("outside.txt"), "outside-secret").unwrap();

    // 终端本地模式（restrict_files=false）在非 Plan 模式下允许读取工作区外文件（用于项目记忆等本机路径）。
    let terminal = c
        .terminal(&cwd)
        .args(["-p", "read outside"])
        .spawn()
        .unwrap();
    Client::reply_tool(c.accept().0, "read", json!({"path":"../outside.txt"}));
    let local_msgs = c.answer("local-ok");
    terminal_done(terminal, "local-ok");
    assert!(
        local_msgs.as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("outside-secret")
    );

    // 同一工作区下 ACP（restrict_files=true）拒绝访问工作区外路径。
    let id = only_session(&mut c, &cwd);
    c.reload(&id, &cwd);
    c.prompt(3, &id, "read outside again");
    Client::reply_tool(c.accept().0, "read", json!({"path":"../outside.txt"}));
    let read = c.update("tool_call");
    c.status(&read, "failed");
    let acp_msgs = c.answer("acp-blocked");
    c.finished(3, "acp-blocked");
    assert!(
        !acp_msgs.as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("outside-secret")
    );
}

#[test]
fn terminal_and_acp_persist_only_latest_todo_snapshot_and_share_it_on_reopen() {
    let mut c = Client::new();
    let cwd = c.root.join("todos");
    fs::create_dir(&cwd).unwrap();

    // 终端轮次内连续更新两次待办，磁盘仅保留最后一份且以 `todo` 领域事件持久化。
    let terminal = c
        .terminal(&cwd)
        .args(["-p", "track progress"])
        .spawn()
        .unwrap();
    Client::reply_tool(
        c.accept().0,
        "todo",
        json!({"items":[
            {"label":"读取代码","status":"running"},
            {"label":"补齐测试","status":"pending"}
        ]}),
    );
    Client::reply_tool(
        c.accept().0,
        "todo",
        json!({"items":[
            {"label":"读取代码","status":"done"},
            {"label":"补齐测试","status":"done"}
        ]}),
    );
    c.answer("all done");
    terminal_done(terminal, "all done");

    let id = only_session(&mut c, &cwd);
    let stored = c.history(&id);
    let todos: Vec<_> = stored["history"][0]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["event"] == "todo")
        .collect();
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0]["items"].as_array().unwrap().len(), 2);
    assert_eq!(todos[0]["items"][0]["status"], "done");
    assert_eq!(todos[0]["items"][1]["status"], "done");

    // 换端由 ACP 重新加载，仅回放这份最新状态并映射为 ACP `plan`。
    let (_, replay) = c.reload(&id, &cwd);
    let plans: Vec<_> = replay
        .iter()
        .filter(|update| update["sessionUpdate"] == "plan")
        .collect();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0]["entries"][0]["content"], "读取代码");
    assert_eq!(plans[0]["entries"][0]["status"], "completed");
    assert_eq!(plans[0]["entries"][1]["content"], "补齐测试");
    assert_eq!(plans[0]["entries"][1]["status"], "completed");
}

#[test]
fn terminal_and_acp_recover_equally_from_streamed_preface_before_duplicate_tool_field() {
    let mut c = Client::new();
    let cwd = c.root.join("stream-retry-parity");
    fs::create_dir(&cwd).unwrap();
    fs::write(cwd.join("sample.txt"), "ok\n").unwrap();
    let preface = "先核对文件，再刷新版本。";
    let send_streamed_duplicate = |mut stream: std::net::TcpStream| {
        let mut bad = function_call("shell", json!({}));
        bad["index"] = json!(0);
        bad["function"]["arguments"] = json!(r#"{"command":"echo a","#);
        let text = json!({"choices":[{"delta":{"content":preface}}]});
        let start = json!({"choices":[{"delta":{"tool_calls":[bad]}}]});
        let end = json!({"choices":[{"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":r#""command":"echo b"}"#}}
        ]},"finish_reason":"tool_calls"}]});
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {text}\n\ndata: {start}\n\ndata: {end}\n\ndata: [DONE]\n\n"
        )
        .unwrap();
    };
    let good_call = function_call("read", json!({"path":"sample.txt"}));
    let good_reply = json!({"role":"assistant","content":"","tool_calls":[good_call]});

    // 终端 `-p` 与 ACP 共用 CoreEngine，已流出前言后遇工具参数重复键时须一致恢复。
    let terminal = c.terminal(&cwd).args(["-p", "inspect"]).spawn().unwrap();
    let (stream, _) = c.accept();
    send_streamed_duplicate(stream);
    let (stream, local_retry) = c.accept();
    assert_eq!(local_retry["stream"], false);
    Client::reply_message(stream, good_reply.clone());
    let local_after = c.answer("done");
    terminal_done(terminal, "done");
    let local_id = only_session(&mut c, &cwd);

    let acp_id = c.session("stream-retry-parity");
    c.prompt(3, &acp_id, "inspect");
    let (stream, _) = c.accept();
    send_streamed_duplicate(stream);
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], preface);
    assert_eq!(c.update("agent_message_chunk")["content"]["text"], "\n\n");
    let (stream, acp_retry) = c.accept();
    assert_eq!(acp_retry["stream"], false);
    Client::reply_message(stream, good_reply);
    let call = c.update("tool_call");
    c.status(&call, "in_progress");
    c.status(&call, "completed");
    let acp_after = c.answer("done");
    c.finished(3, "done");

    assert_eq!(
        &local_retry["messages"].as_array().unwrap()[1..],
        &acp_retry["messages"].as_array().unwrap()[1..]
    );
    assert_eq!(
        &local_after.as_array().unwrap()[1..],
        &acp_after.as_array().unwrap()[1..]
    );
    for session in [&local_id, &acp_id] {
        let saved = c.history(session);
        assert_eq!(saved["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        let texts: Vec<_> = replay
            .iter()
            .filter(|e| e["sessionUpdate"] == "agent_message_chunk")
            .map(|e| e["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, vec![format!("{preface}\n\n"), "done".into()]);
    }
}

#[test]
fn terminal_and_acp_apply_unread_batch_update_with_parity() {
    let mut c = Client::new();
    let cwd = c.root.join("unread-update-parity");
    fs::create_dir(&cwd).unwrap();
    let file = cwd.join("item.txt");
    let original = "\u{feff}alpha\r\n“beta” — old  \r\ngamma\n";
    let expected = "\u{feff}ALPHA\r\nreplaced\r\ngamma\n";
    // 不提前调用 read，单次 update 同时做精确替换与模糊匹配替换，并保留 BOM 与原始换行符。
    let call = function_call(
        "update",
        json!({
            "path": "item.txt",
            "edits": [
                {"oldText": "\"beta\" - old", "newText": "replaced"},
                {"oldText": "alpha", "newText": "ALPHA"}
            ]
        }),
    );

    fs::write(&file, original).unwrap();
    let terminal = c
        .terminal(&cwd)
        .args(["-p", "edit directly"])
        .spawn()
        .unwrap();
    reply_batch(c.accept().0, std::slice::from_ref(&call));
    let local = c.answer("done");
    terminal_done(terminal, "done");
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    let local_id = only_session(&mut c, &cwd);

    fs::write(&file, original).unwrap();
    let id = c.agent_session("unread-update-parity");
    c.prompt(3, &id, "edit directly");
    reply_batch(c.accept().0, std::slice::from_ref(&call));
    let tool = c.update("tool_call");
    assert_eq!(tool["name"], "update");
    assert_eq!(tool["content"][0]["oldText"], original);
    assert_eq!(tool["content"][0]["newText"], expected);
    c.permission(&tool, "allow");
    c.status(&tool, "in_progress");
    c.status(&tool, "completed");
    let hosted = c.answer("done");
    c.finished(3, "done");
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);

    let local_replies = batch_replies(&local, std::slice::from_ref(&call));
    let hosted_replies = batch_replies(&hosted, std::slice::from_ref(&call));
    assert_eq!(local_replies, hosted_replies);
    assert!(
        local_replies[0]["content"]
            .as_str()
            .unwrap()
            .contains("Successfully replaced 2 block(s) in item.txt.")
    );
    for session in [&local_id, &id] {
        assert_eq!(c.history(session)["history"][0]["status"], "completed");
        let (_, replay) = c.reload(session, &cwd);
        assert!(replay.iter().any(|e| e["status"] == "completed"));
    }
}
