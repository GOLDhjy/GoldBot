//! 只使用合成凭据、临时工作区和回环模型。终端桥每执行一次就追加一条独立的磁盘记录。

use std::{
    collections::HashMap,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

use goldbot_core::{
    ApprovalDecision, AssistMode, CoreConfig, CoreEngine, CoreEvent, EmbeddedText, HistoryEvent,
    HistoryItem, HostBridges, HttpClient, LlmBackend, LlmError, McpPolicy, OpenSessionRequest,
    OpenedSession, QuestionReply, RuntimeHandle, SessionError, SessionSettings, ToolStatus,
    TurnInput, TurnStatus, terminal::ShellExit,
};
use serde_json::{Value, json};
use tokio::time::timeout;

const KEY: &str = "synthetic-loopback-key";
const TOOL_CASES: [&str; 3] = ["tool-ok", "tool-same-id", "tool-new-id"];

fn read_request(stream: &TcpStream) -> Option<Value> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut size = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            size = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; size.unwrap()];
    reader.read_exact(&mut body).unwrap();
    Some(serde_json::from_slice(&body).unwrap())
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {
        "role": "assistant", "content": null, "tool_calls": [{
            "id": id, "type": "function", "function": {
                "name": name, "arguments": arguments.to_string()
            }
        }]
    }}]})
}

fn respond(mut stream: TcpStream, case: &str, attempt: usize) {
    let shell_call = |id| tool_call(id, "shell", json!({"command": "echo fixture"}));
    let (status, extra, body) = match (case, attempt) {
        ("key", _) => (401, "", json!({"error": {"message": KEY}})),
        ("model", _) => (404, "", json!({"error": {"code": "model_not_found"}})),
        ("context", _) | ("summary", 1) => (413, "", json!({"error": {"message": "too large"}})),
        ("limited", _) => (429, "Retry-After: 180\r\n", json!({})),
        ("no-wait", _) => (429, "", json!({})),
        ("partial" | "eof", _) => {
            // 已送达前缀后中断真实的 SSE 响应，不能把它当成可透明重试的首包失败。
            let chunk = json!({"choices": [{"delta": {"content": "半段文字"}}]});
            let length = if case == "partial" {
                "Content-Length: 4096\r\n"
            } else {
                ""
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Connection: close\r\n{length}\r\ndata: {chunk}\n\n"
            )
            .unwrap();
            return;
        }
        // 读完请求即断开。工具场景只在收到回执的下一步断开。
        ("retry-fails", _) | ("plain" | "stale", 1) => return,
        ("stale", 2) => (200, "", shell_call("pending")),
        ("stale", 3) => (
            200,
            "",
            tool_call(
                "ask",
                "question",
                json!({
                    "text": "选择方案", "options": ["甲", "乙"]
                }),
            ),
        ),
        (name, 1) if TOOL_CASES.contains(&name) => (200, "", shell_call("call-1")),
        (name, 2) if TOOL_CASES.contains(&name) => return,
        ("tool-same-id", 3) => (200, "", shell_call("call-1")),
        ("tool-new-id", 3) => (200, "", shell_call("call-2")),
        _ => (
            200,
            "",
            json!({"choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": "已收到"
            }}]}),
        ),
    };
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nConnection: close\r\n\
         X-Request-Id: fixture\r\n{extra}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

type RequestLog = HashMap<String, Vec<Value>>;

fn serve(listener: TcpListener) -> RequestLog {
    let mut log = RequestLog::new();
    for stream in listener.incoming() {
        let stream = stream.unwrap();
        let Some(body) = read_request(&stream) else {
            break;
        };
        let messages = body["messages"].as_array().unwrap();
        let user = messages.iter().find(|m| m["role"] == "user").unwrap();
        let text = user["content"].as_str().unwrap();
        let case = if serde_json::from_str::<Vec<Value>>(text).is_ok() {
            "summary"
        } else if messages.last().unwrap()["content"] == "too-large" {
            "context"
        } else {
            text.lines().next().unwrap()
        };
        let calls = log.entry(case.to_owned()).or_default();
        respond(stream, case, calls.len() + 1);
        calls.push(body);
    }
    log
}

fn request(root: &Path, name: &str) -> OpenSessionRequest {
    let workspace = root.join(name);
    fs::create_dir(&workspace).unwrap();
    let mut req = OpenSessionRequest::interactive_local(&workspace);
    req.policy.mcp = McpPolicy::Disabled;
    if name == "stale" {
        req.initial_settings = Some(SessionSettings {
            mode: AssistMode::Off,
            ..SessionSettings::defaults()
        });
    }
    req.bridges = HostBridges {
        terminal: Some(Arc::new(move |_, _| {
            let counter = workspace.join("counter");
            Some(Box::new(move |_| {
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(counter)?;
                writeln!(file, "run")?;
                Ok((ShellExit::Exited(0), "fixture-result".into()))
            }))
        })),
        ..Default::default()
    };
    req
}

async fn finish(session: &mut OpenedSession, expected: TurnStatus) -> Option<LlmError> {
    let mut error = None;
    while let Some(event) = session.events.recv().await {
        match event {
            CoreEvent::Failed { message, llm_error } => {
                assert!(!message.contains(KEY));
                error = llm_error;
            }
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, expected);
                assert!(!session.handle.snapshot().running);
                return error;
            }
            CoreEvent::ApprovalRequested(_) | CoreEvent::QuestionRequested(_) => {
                panic!("合成请求不应触发交互")
            }
            _ => {}
        }
    }
    panic!("未收到轮次终态")
}

async fn check_preflight(engine: &CoreEngine, root: &Path) {
    for (label, model) in [("DeepSeek", "deepseek-flash"), ("GLM", "removed-model")] {
        let req = request(root, label).with_initial_settings(SessionSettings {
            mode: AssistMode::Yolo,
            backend: LlmBackend::from_label(label, model).unwrap(),
        });
        let mut session = engine.create_session(req).await.unwrap();
        let input = TurnInput::new(vec![HistoryEvent::user("preflight")]).unwrap();
        let err = session
            .handle
            .submit_turn_with_recovery(input)
            .await
            .unwrap_err();
        let diagnostic = loop {
            if let CoreEvent::Failed { llm_error, .. } = session.events.recv().await.unwrap() {
                break llm_error.unwrap();
            }
        };
        match (err, diagnostic) {
            (SessionError::NotReady(_), LlmError::MissingCredential { provider, .. }) => {
                assert_eq!(provider, "DeepSeek");
            }
            (SessionError::Invalid(_), LlmError::UnknownModel { provider, .. }) => {
                assert_eq!(provider, "GLM");
            }
            other => panic!("预检错误类型不符，收到 {other:?}"),
        }
        assert!(session.handle.history().await.unwrap().is_empty());
        assert!(session.handle.model_retry().is_none());
    }
}

async fn check_compaction(engine: &CoreEngine, root: &Path) {
    let mut session = engine
        .create_session(request(root, "compact"))
        .await
        .unwrap();
    let handle = session.handle.clone();
    for index in 0..6 {
        handle
            .submit_text(format!("compact\n第 {index} 轮积累的历史内容"))
            .await
            .unwrap();
        finish(&mut session, TurnStatus::Completed).await;
    }
    handle.submit_text("too-large").await.unwrap();
    assert!(matches!(
        finish(&mut session, TurnStatus::Failed).await,
        Some(LlmError::ContextWindowExceeded { .. })
    ));
    let before = handle.snapshot().message_count;
    let history = serde_json::to_value(handle.raw_history().await.unwrap()).unwrap();
    assert!(handle.compact_for_recovery().await.is_err());
    assert_eq!(handle.snapshot().message_count, before);
    assert_eq!(
        serde_json::to_value(handle.raw_history().await.unwrap()).unwrap(),
        history
    );
    let (summary, dropped) = handle.compact_for_recovery().await.unwrap().unwrap();
    assert_eq!(summary, "已收到");
    assert!(dropped > 1 && handle.snapshot().message_count < before);
}

async fn check_stale(session: &mut OpenedSession) {
    let handle = &session.handle;
    let token = handle.model_retry().unwrap();
    handle.submit_text("新任务").await.unwrap();
    let mut returned = None;
    loop {
        match session.events.recv().await.unwrap() {
            CoreEvent::ApprovalRequested(req) => {
                handle.enqueue_followup("未发送").unwrap();
                assert!(handle.retry_model(token).await.is_err());
                assert_eq!(handle.snapshot().queued_messages, ["未发送"]);
                handle
                    .respond_approval(req.id, ApprovalDecision::RejectOnce)
                    .unwrap();
            }
            CoreEvent::QuestionRequested(req) => {
                assert!(handle.retry_model(token).await.is_err());
                handle
                    .respond_question(req.id, QuestionReply::AwaitText)
                    .unwrap();
            }
            CoreEvent::QueuedMessagesReturned(items) => returned = Some(items),
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, TurnStatus::WaitingForAnswer);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(returned.unwrap(), ["未发送"]);
    assert!(handle.retry_model(token).await.is_err());
    assert_eq!(handle.snapshot().pending_question.unwrap().text, "选择方案");
    assert!(!handle.cwd().join("counter").exists());
}

async fn exercise(engine: &CoreEngine, root: &Path) {
    check_preflight(engine, root).await;
    check_compaction(engine, root).await;

    // 同时保留多个失败的会话，确保不同句柄的重试资格互不通用。
    let mut sessions = HashMap::new();
    for name in TOOL_CASES.into_iter().chain([
        "plain",
        "retry-fails",
        "stale",
        "key",
        "model",
        "context",
        "partial",
        "eof",
        "limited",
        "no-wait",
    ]) {
        let opened = engine.create_session(request(root, name)).await.unwrap();
        let input = TurnInput::new(vec![
            HistoryEvent::user(name),
            HistoryEvent::embedded_resource(EmbeddedText::new("file:///fixture", "附件原文", None)),
        ])
        .unwrap();
        opened
            .handle
            .submit_turn_with_recovery(input)
            .await
            .unwrap();
        sessions.insert(name, opened);
    }
    for (&name, session) in &mut sessions {
        let error = finish(session, TurnStatus::Failed).await.expect(name);
        let retryable = matches!(error, LlmError::Transport { .. });
        assert_eq!(session.handle.model_retry().is_some(), retryable, "{name}");
        match (name, error) {
            ("key", LlmError::InvalidCredential { provider, detail }) => {
                assert_eq!(provider, "GLM");
                assert!(!detail.contains(KEY));
            }
            ("model", LlmError::UnknownModel { .. })
            | ("partial" | "eof", LlmError::StreamRead { .. }) => {}
            ("context", LlmError::ContextWindowExceeded { .. }) => {
                assert!(
                    session
                        .handle
                        .compact_for_recovery()
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            (
                "limited" | "no-wait",
                LlmError::RateLimited {
                    retry_after,
                    request_id,
                    ..
                },
            ) => {
                assert_eq!(
                    retry_after,
                    (name == "limited").then_some(Duration::from_secs(180))
                );
                assert_eq!(request_id.as_deref(), Some("fixture"));
            }
            (_, LlmError::Transport { .. })
                if TOOL_CASES.contains(&name)
                    || matches!(name, "plain" | "retry-fails" | "stale") => {}
            (_, other) => panic!("{name} 错误类型不符，收到 {other:?}"),
        }
    }

    let cross_session = sessions["plain"].handle.model_retry().unwrap();
    assert!(
        sessions["tool-ok"]
            .handle
            .retry_model(cross_session)
            .await
            .is_err()
    );
    check_stale(sessions.get_mut("stale").unwrap()).await;

    for name in TOOL_CASES.into_iter().chain(["plain", "retry-fails"]) {
        check_retry(sessions.get_mut(name).unwrap(), name).await;
    }
}

async fn check_retry(session: &mut OpenedSession, name: &str) {
    let handle = &session.handle;
    let token = handle.model_retry().unwrap();
    let has_tool = TOOL_CASES.contains(&name);
    assert_eq!(token.text_only(), has_tool);
    let counter = handle.cwd().join("counter");
    if has_tool {
        assert_eq!(fs::read_to_string(&counter).unwrap(), "run\n");
    }
    let (first, second) = tokio::join!(handle.retry_model(token), handle.retry_model(token));
    assert_ne!(first.is_ok(), second.is_ok(), "{name} 应只接受一次");
    let expected = match name {
        "plain" | "tool-ok" => TurnStatus::Completed,
        _ => TurnStatus::Failed,
    };
    finish(session, expected).await;
    assert!(session.handle.retry_model(token).await.is_err());
    let turns = session.handle.history().await.unwrap();
    let items = turns.iter().flat_map(|turn| &turn.items);
    let count = |test: fn(&HistoryItem) -> bool| items.clone().filter(|i| test(i)).count();
    assert_eq!(count(|i| matches!(i, HistoryItem::UserText { .. })), 1);
    assert_eq!(
        count(|i| matches!(i, HistoryItem::UserEmbeddedResource { .. })),
        1
    );
    if has_tool {
        assert_eq!(fs::read_to_string(counter).unwrap(), "run\n");
        assert_eq!(count(|i| matches!(i, HistoryItem::ToolCall(_))), 1);
        let completed = count(
            |i| matches!(i, HistoryItem::ToolUpdate(t) if t.status == Some(ToolStatus::Completed)),
        );
        assert_eq!(completed, 1);
    }
}

#[tokio::test]
async fn isolated_model_recovery() {
    // 和 model_refresh 一样使用独立子进程，避免真实环境变量覆盖测试配置。
    let Some(root) = env::var_os("GOLDBOT_TEST_RECOVERY_DIR") else {
        let temp = tempfile::tempdir().unwrap();
        let mut child = Command::new(env::current_exe().unwrap());
        child.env_clear();
        #[cfg(windows)]
        child.env("SystemRoot", env::var_os("SystemRoot").unwrap());
        let status = child
            .args(["--exact", "isolated_model_recovery"])
            .current_dir(temp.path())
            .env("HOME", temp.path())
            .env("GOLDBOT_TEST_RECOVERY_DIR", temp.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let root = Path::new(&root);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || serve(listener));
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    let dotenv = format!(
        "LLM_PROVIDER=glm\nBIGMODEL_API_KEY={KEY}\n\
        BIGMODEL_CODING_BASE_URL=http://{addr}\nDEEPSEEK_BASE_URL=http://{addr}\n"
    );
    fs::write(data.join(".env"), dotenv).unwrap();
    let mut config = CoreConfig::with_data_dir(data).with_dot_env(true);
    config.http_client = Some(HttpClient::builder().no_proxy().build().unwrap());
    let engine = CoreEngine::with_runtime(config, RuntimeHandle::current())
        .unwrap()
        .without_user_mcp();
    timeout(Duration::from_secs(45), exercise(&engine, root))
        .await
        .unwrap();
    engine.shutdown().await;
    drop(TcpStream::connect(addr).unwrap());
    let log = server.join().unwrap();
    assert!(!log.contains_key("preflight"));
    assert_eq!(log["stale"].len(), 3);
    assert_eq!(log["summary"].len(), 2);
    assert_eq!(log["summary"][0]["messages"], log["summary"][1]["messages"]);
    for name in ["limited", "no-wait", "partial", "eof"] {
        assert_eq!(log[name].len(), 1);
    }
    for name in TOOL_CASES.into_iter().chain(["plain", "retry-fails"]) {
        let requests = &log[name];
        let has_tool = TOOL_CASES.contains(&name);
        assert_eq!(requests.len(), if has_tool { 3 } else { 2 }, "{name}");
        let original = requests[requests.len() - 2]["messages"].as_array().unwrap();
        let recovery = requests.last().unwrap();
        let retry = recovery["messages"].as_array().unwrap();
        assert_eq!(
            retry
                .iter()
                .filter(
                    |m| m["role"] == "user" && m["content"].as_str().unwrap().contains("附件原文")
                )
                .count(),
            1
        );
        assert_eq!(&retry[1..original.len()], &original[1..], "{name}");
        if has_tool {
            assert!(recovery.get("tools").is_none());
            let receipt = original.last().unwrap();
            assert_eq!(receipt["role"], "tool");
            assert_eq!(receipt["tool_call_id"], "call-1");
            assert!(
                receipt["content"]
                    .as_str()
                    .unwrap()
                    .contains("fixture-result")
            );
        }
    }
}
