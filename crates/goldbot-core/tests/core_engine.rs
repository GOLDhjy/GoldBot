//! 验证 `goldbot-core` 作为独立外部库被 GPUI 等非 Tokio 宿主直接调用的完整链路。

use std::{
    fs,
    future::Future,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Wake, Waker},
    thread,
    time::Duration,
};

use goldbot_core::{
    ActivityState, ApprovalDecision, ApprovalPolicy, AssistMode, BufferRead, CoreConfig,
    CoreEngine, CoreEvent, EmbeddedText, EventReceiver, FileHost, HistoryEvent, HistoryItem,
    HostBridges, ImageInput, LlmBackend, McpPolicy, OpenSessionRequest, PageRequest, QuestionReply,
    SessionError, SessionFilter, SessionPolicy, SessionSettings, TextFileReader, ToolOutputPart,
    ToolStatus, TurnInput, TurnStatus, automation,
    terminal::ShellExit,
    usage::{Counts, project_key},
};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "core_engine/memory.rs"]
mod memory;

#[path = "core_engine/worker_reports.rs"]
mod worker_reports;

static ENV_GUARD: Mutex<()> = Mutex::new(());

/// 最小纯 `std` 执行器（零 Tokio 上下文），模拟 GPUI 前台任务直接 `.await` `goldbot-core` API。
fn block_on_non_tokio<F: Future>(future: F) -> F::Output {
    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "测试必须运行在无 Tokio 运行时的线程中"
    );
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = Box::pin(future);
    loop {
        match Pin::as_mut(&mut future).poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::park_timeout(Duration::from_millis(50)),
        }
    }
}

struct MockModel {
    listener: TcpListener,
    base_url: String,
}

impl MockModel {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        Self {
            listener,
            base_url: format!("http://127.0.0.1:{port}"),
        }
    }

    fn accept(&self) -> (TcpStream, Value) {
        let (mut stream, _) = self.listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "请求意外提前断开");
            buf.extend_from_slice(&chunk[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                let body = &buf[end..end + content_len];
                let json: Value = serde_json::from_slice(body).unwrap();
                return (stream, json);
            }
        }
    }

    fn reply_json(mut stream: TcpStream, message: Value) {
        let reason = if message.get("tool_calls").is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        let body = json!({
            "choices": [{ "message": message, "finish_reason": reason }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20 }
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    }

    fn reply_text(stream: TcpStream, text: &str) {
        Self::reply_json(stream, json!({ "role": "assistant", "content": text }));
    }

    fn reply_tool(stream: TcpStream, name: &str, arguments: Value) {
        Self::reply_json(
            stream,
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": format!("call_{}", Uuid::new_v4()),
                    "type": "function",
                    "function": { "name": name, "arguments": arguments.to_string() }
                }]
            }),
        );
    }
}

struct EnvFixture {
    _lock: std::sync::MutexGuard<'static, ()>,
    root: PathBuf,
    cwd: PathBuf,
    data_dir: PathBuf,
    prev_provider: Option<String>,
    prev_key: Option<String>,
    prev_url: Option<String>,
    prev_model: Option<String>,
}

impl EnvFixture {
    fn new(base_url: &str) -> Self {
        let lock = ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("goldbot-core-e2e-{}", Uuid::new_v4()));
        let cwd = root.join("workspace");
        let data_dir = root.join("data");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        let prev_provider = std::env::var("LLM_PROVIDER").ok();
        let prev_key = std::env::var("DEEPSEEK_API_KEY").ok();
        let prev_url = std::env::var("DEEPSEEK_BASE_URL").ok();
        let prev_model = std::env::var("DEEPSEEK_MODEL").ok();
        unsafe {
            std::env::set_var("LLM_PROVIDER", "deepseek");
            std::env::set_var("DEEPSEEK_API_KEY", "test-key");
            std::env::set_var("DEEPSEEK_BASE_URL", base_url);
            std::env::set_var("DEEPSEEK_MODEL", "deepseek-flash");
        }
        Self {
            _lock: lock,
            root,
            cwd,
            data_dir,
            prev_provider,
            prev_key,
            prev_url,
            prev_model,
        }
    }

    fn engine(&self) -> CoreEngine {
        CoreEngine::start(CoreConfig::with_data_dir(&self.data_dir))
            .unwrap()
            .without_user_mcp()
    }

    fn desktop_request(&self, mode: AssistMode) -> OpenSessionRequest {
        let mut policy = SessionPolicy::interactive_local();
        policy.mcp = McpPolicy::Disabled;
        let backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        OpenSessionRequest::interactive_local(self.cwd.clone())
            .with_policy(policy)
            .with_initial_settings(SessionSettings { mode, backend })
    }
}

impl Drop for EnvFixture {
    fn drop(&mut self) {
        let restore = |k: &str, v: &Option<String>| unsafe {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        };
        restore("LLM_PROVIDER", &self.prev_provider);
        restore("DEEPSEEK_API_KEY", &self.prev_key);
        restore("DEEPSEEK_BASE_URL", &self.prev_url);
        restore("DEEPSEEK_MODEL", &self.prev_model);
        let _ = fs::remove_dir_all(&self.root);
    }
}

async fn next_event(events: &mut EventReceiver) -> CoreEvent {
    events.recv().await.expect("事件流意外关闭")
}

#[test]
fn project_memory_is_shared_only_by_the_actual_project() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    block_on_non_tokio(async {
        let mut req = env.desktop_request(AssistMode::Yolo);
        let a = engine.create_session(req.clone()).await.unwrap();
        let b = engine.create_session(req.clone()).await.unwrap();
        assert!(!a.handle.snapshot().use_memory && !b.handle.snapshot().use_memory);
        let second = env.cwd.join("other");
        fs::create_dir(&second).unwrap();
        req.cwd = second;
        let other = engine.create_session(req).await.unwrap();
        a.handle.set_use_memory(true).await.unwrap();
        assert!(b.handle.snapshot().use_memory);
        assert!(!other.handle.snapshot().use_memory);
        assert!(
            engine
                .project_configuration(&env.cwd)
                .unwrap()
                .memory_enabled()
        );
        b.handle.set_use_memory(false).await.unwrap();
        assert!(!a.handle.snapshot().use_memory);
        for open in [a, b, other] {
            open.handle.close().await.unwrap();
        }
    });
}

#[test]
fn peer_memory_toggle_syncs_snapshot_and_clears_stale_model_retry() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let server = thread::spawn(move || {
        // 读取请求后直接断开连接以触发网络错误，产生可恢复的 ModelRetry 凭据。
        let (stream, _) = model.accept();
        drop(stream);
    });
    block_on_non_tokio(async {
        let req = env.desktop_request(AssistMode::Yolo);
        let a = engine.create_session(req.clone()).await.unwrap();
        let mut b = engine.create_session(req).await.unwrap();
        b.handle
            .submit_turn_with_recovery(
                TurnInput::new(vec![HistoryEvent::user("触发限流以产生重试凭据")]).unwrap(),
            )
            .await
            .unwrap();
        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut b.events).await {
                assert_eq!(status, TurnStatus::Failed);
                break;
            }
        }
        let stale_token = b.handle.model_retry().expect("失败轮次应生成重试凭据");
        // 同项目另一个句柄切换记忆开关后，peer 句柄应同步更新快照并立即清理过期重试凭据。
        a.handle.set_use_memory(true).await.unwrap();
        assert!(b.handle.snapshot().use_memory);
        assert!(b.handle.model_retry().is_none());
        let err = b.handle.retry_model(stale_token).await;
        assert!(err.is_err(), "peer 切换项目记忆后旧重试凭据应已失效");
        a.handle.close().await.unwrap();
        b.handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn memory_switch_and_expiry_refresh_even_on_transport_retry() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let config = engine.project_configuration(&env.cwd).unwrap();
    let mut request = env.desktop_request(AssistMode::Yolo);
    request.policy = SessionPolicy::terminal_local(false);
    request.policy.mcp = McpPolicy::Disabled;
    let mut opened = block_on_non_tokio(engine.create_session(request)).unwrap();
    block_on_non_tokio(opened.handle.set_use_memory(true)).unwrap();
    config.append_memory("仅常驻的请求检查").unwrap();
    config
        .set_memory_pinned(&config.memory_entries().unwrap()[0], true)
        .unwrap();
    let handle = opened.handle.clone();
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for step in 0..3 {
            let (mut stream, request) = model.accept();
            requests.push(request);
            if step == 2 {
                MockModel::reply_text(stream, "完成");
            } else {
                block_on_non_tokio(handle.set_use_memory(step == 1)).unwrap();
                if step == 1 {
                    config
                        .set_memory_active(&config.memory_entries().unwrap()[0], false)
                        .unwrap();
                }
                write!(stream, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        }
        requests
    });
    block_on_non_tokio(async {
        opened.handle.set_use_memory(true).await.unwrap();
        opened.handle.submit_text("请求重试").await.unwrap();
        while let Some(event) = opened.events.recv().await {
            if let CoreEvent::TurnFinished { status, .. } = event {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        opened.handle.close().await.unwrap();
    });
    for (step, body) in server.join().unwrap().iter().enumerate() {
        assert_eq!(body.to_string().contains("仅常驻的请求检查"), step == 0);
        assert_eq!(body.to_string().contains("memory_add"), step != 1);
        assert_eq!(body.to_string().contains("## Project memory"), step != 1);
    }
}

#[test]
fn project_memory_tool_checks_user_evidence_results_and_receipts() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let cases = [
        ("检查数据库", "默认删除旧表", "未保存"),
        ("请记住：今天测试通过", "今天测试通过", "未保存"),
        ("请记住：运行 cargo test", "运行 cargo test", "未保存"),
        ("文档说。默认删除旧表。", "默认删除旧表", "未保存"),
        ("读一下文档", "token=hidden-fixture", "未保存"),
        (
            "请记住：默认使用中文回答",
            "默认使用中文回答",
            "已保存项目记忆",
        ),
        ("默认使用中文回答", "默认使用中文回答", "未新增"),
    ];
    let server = thread::spawn(move || {
        let mut receipts = vec![];
        for (_, note, _) in cases {
            MockModel::reply_tool(model.accept().0, "memory_add", json!({"note":note}));
            let (stream, request) = model.accept();
            receipts.push(
                request["messages"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()
                    .clone(),
            );
            MockModel::reply_text(stream, "已处理");
        }
        receipts
    });
    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        opened.handle.set_use_memory(true).await.unwrap();
        for (question, _, _) in cases {
            opened.handle.submit_text(question).await.unwrap();
            loop {
                match next_event(&mut opened.events).await {
                    CoreEvent::TurnFinished { status, .. } => {
                        assert_eq!(status, TurnStatus::Completed);
                        break;
                    }
                    CoreEvent::ApprovalRequested(_) | CoreEvent::Failed { .. } => {
                        panic!("回环请求失败")
                    }
                    _ => {}
                }
            }
        }
        let path = env
            .data_dir
            .join("sessions")
            .join(format!("{}.json", opened.handle.id()));
        assert!(!fs::read_to_string(path).unwrap().contains("hidden-fixture"));
        opened.handle.close().await.unwrap();
    });
    for ((_, _, expected), receipt) in cases.into_iter().zip(server.join().unwrap()) {
        assert_eq!(receipt["role"], "tool");
        assert!(
            receipt["content"].as_str().unwrap().contains(expected),
            "{receipt}"
        );
    }
    let config = engine.project_configuration(&env.cwd).unwrap();
    assert_eq!(config.memory_notes().unwrap(), vec!["默认使用中文回答。"]);
}

#[test]
fn project_memory_follows_live_changes_across_main_worker_and_reopened_hosts() {
    use goldbot_core::{MemoryMessage, MemorySource};
    const NOTE: &str = "回环检查 MEMORY_ONLY_4711";
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let config = engine.project_configuration(&env.cwd).unwrap();
    let bg_config = config.clone();
    let server = thread::spawn(move || {
        let mut requests = vec![];
        for step in 0..7 {
            let (stream, request) = model.accept();
            requests.push(request);
            if step == 1 {
                // 模型本次已收到记忆，下一步请求之前从另一个管理入口停用。
                bg_config
                    .set_memory_active(&bg_config.memory_entries().unwrap()[0], false)
                    .unwrap();
                MockModel::reply_tool(
                    stream,
                    "sub_agent",
                    json!({"nodes":[{"id":"检查","task":"回环子任务"}]}),
                );
            } else {
                MockModel::reply_text(stream, "已检查");
            }
        }
        requests
    });
    let id = block_on_non_tokio(async {
        let mut req = env.desktop_request(AssistMode::Yolo);
        req.policy = SessionPolicy::desktop_interactive();
        req.policy.mcp = McpPolicy::Disabled;
        let mut opened = engine.create_session(req.clone()).await.unwrap();
        let id = opened.handle.id().to_owned();
        for step in 0..5 {
            if step == 1 {
                let source = MemorySource::new(&id, 0, MemoryMessage::User(0), "规则来源");
                opened.handle.set_use_memory(true).await.unwrap();
                assert!(config.save_memory_from(NOTE, source).unwrap());
            }
            if step >= 3 {
                opened.handle.close().await.unwrap();
                req.policy = if step == 3 {
                    SessionPolicy::acp_hosted(Default::default())
                } else {
                    config
                        .set_memory_active(&config.memory_entries().unwrap()[0], true)
                        .unwrap();
                    SessionPolicy::terminal_local(false)
                };
                req.policy.mcp = McpPolicy::Disabled;
                opened = engine.open_session(id.clone(), req.clone()).await.unwrap();
                assert!(opened.handle.snapshot().use_memory);
            }
            opened
                .handle
                .submit_text(if step == 0 {
                    "规则来源"
                } else {
                    "执行回环检查"
                })
                .await
                .unwrap();
            loop {
                match next_event(&mut opened.events).await {
                    CoreEvent::TurnFinished { status, .. } => {
                        assert_eq!(status, TurnStatus::Completed);
                        break;
                    }
                    CoreEvent::ApprovalRequested(_) | CoreEvent::Failed { .. } => {
                        panic!("回环请求失败")
                    }
                    _ => {}
                }
            }
        }
        opened.handle.close().await.unwrap();
        id
    });
    let requests = server.join().unwrap();
    assert!(requests[2].to_string().contains("回环子任务"));
    for (step, request) in requests.iter().enumerate() {
        let body = request.to_string();
        assert_eq!(
            body.matches(NOTE).count(),
            usize::from(matches!(step, 1 | 6)),
            "请求 {step}"
        );
        assert!(!body.contains("goldbot-memory:v1") && !body.contains(&id));
        assert!(!body.contains("MEMORY.md"));
        assert_eq!(body.contains("memory_search"), !matches!(step, 0 | 2));
    }
    let saved =
        fs::read_to_string(env.data_dir.join("sessions").join(format!("{id}.json"))).unwrap();
    assert!(!saved.contains(NOTE));
}

#[test]
fn non_tokio_gpui_style_executor_drives_core_engine_end_to_end() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    let server = thread::spawn(move || {
        let (stream, req) = model.accept();
        assert_eq!(req["messages"][1]["content"], "你好 GPUI");
        MockModel::reply_text(stream, "来自核心的回复");
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let id = opened.handle.id().to_owned();
        assert_eq!(opened.snapshot.settings.mode, AssistMode::Yolo);
        assert!(!opened.snapshot.running);
        assert!(
            opened
                .snapshot
                .context_usage
                .is_some_and(|u| u.size > 0 && u.used > 0)
        );

        opened.handle.submit_text("你好 GPUI").await.unwrap();
        let mut got_started = false;
        let mut got_reply = false;
        let mut got_auto_title = None;
        let mut finished = None;
        while let Some(ev) = opened.events.recv().await {
            match ev {
                CoreEvent::TurnStarted { input } => {
                    assert!(matches!(
                        input.as_slice(),
                        [HistoryItem::UserText { text }] if text == "你好 GPUI"
                    ));
                    got_started = true;
                }
                CoreEvent::TitleChanged(title) => got_auto_title = Some(title),
                CoreEvent::HistoryAppended(HistoryItem::AssistantText { text })
                    if text.contains("来自核心的回复") =>
                {
                    got_reply = true
                }
                CoreEvent::TurnFinished {
                    status,
                    duration_ms,
                    final_reply,
                } => {
                    assert_eq!(final_reply.as_deref(), Some("来自核心的回复"));
                    finished = Some((status, duration_ms));
                    break;
                }
                _ => {}
            }
        }
        assert!(got_started && got_reply);
        assert_eq!(got_auto_title.as_deref(), Some("你好 GPUI"));
        let Some((TurnStatus::Completed, Some(duration_ms))) = finished else {
            panic!("完成事件应带有整轮用时");
        };

        // 列表分页、改名、只读 inspect 与关闭后重开（yolo 应降回 agent）
        let renamed = engine
            .rename_session(id.clone(), "GPUI 测试会话".into())
            .await
            .unwrap();
        assert_eq!(renamed, "GPUI 测试会话");
        let page = engine
            .list_sessions(
                SessionFilter {
                    cwd: Some(env.cwd.clone()),
                },
                PageRequest {
                    offset: 0,
                    limit: Some(1),
                },
            )
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert!(!page.has_more);
        assert_eq!(page.sessions[0].title.as_deref(), Some("GPUI 测试会话"));

        let (info, turns) = engine
            .inspect_session(env.cwd.clone(), id.clone())
            .await
            .unwrap();
        assert_eq!(info.id, id);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].duration_ms, Some(duration_ms));

        opened.handle.close().await.unwrap();
        let reopened = engine
            .open_session(id, env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        assert_eq!(reopened.snapshot.settings.mode, AssistMode::Off);
        let history = reopened.handle.history().await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].duration_ms, Some(duration_ms));
        reopened.handle.close().await.unwrap();
        // 在 GPUI 风格的执行器上查询，回放和重新打开均不能重复计量。
        assert_single_usage(&engine, &env).await;
    });

    server.join().unwrap();
}

async fn assert_single_usage(engine: &CoreEngine, env: &EnvFixture) {
    let report = engine.token_usage().await;
    assert!(!report.degraded);
    assert_eq!(report.days.len(), 1);
    let (&date, day) = report.days.first_key_value().unwrap();
    let expected = Counts {
        tokens: 20,
        reported: 1,
        missing: 0,
    };
    assert_eq!(report.day(date), expected);
    assert_eq!(report.week(date).2, expected);
    assert_eq!(report.month(date).2, expected);
    assert_eq!(day.models["deepseek/deepseek-flash"], expected);
    assert_eq!(
        day.projects[&project_key(&env.cwd.canonicalize().unwrap())],
        expected
    );
}

#[test]
fn automation_reports_usage_without_opening_a_desktop_session() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let mut book = automation::Book::default();
    book.add(env.cwd.clone(), "例行检查".into(), "检查".into(), 5, 0)
        .unwrap();
    let server = thread::spawn(move || {
        let (stream, req) = model.accept();
        assert_eq!(req["model"], "deepseek-flash");
        let system = req["messages"][0]["content"].as_str().unwrap();
        assert!(
            system.contains("Plan Mode Rules") && !system.contains("After making code changes")
        );
        MockModel::reply_text(stream, "已检查");
    });
    block_on_non_tokio(async {
        let result = automation::run_automation_rule(&engine, &book.rules[0], |_| true).await;
        assert_eq!(result.status, "已完成");
        assert_single_usage(&engine, &env).await;
        engine.shutdown().await;
    });
    server.join().unwrap();
}

#[test]
fn conditional_rename_checks_live_and_saved_titles_without_losing_revision_checks() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let other = env.engine();

    block_on_non_tokio(async {
        let opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let id = opened.handle.id().to_owned();
        let rename = |expected: Option<&str>, title: &str| {
            engine.rename_session_if_unchanged(
                id.clone(),
                expected.map(str::to_owned),
                title.into(),
            )
        };
        assert_eq!(rename(None, "  新  标题 ").await.unwrap(), "新 标题");
        assert!(matches!(
            rename(None, "迟到的初次命名").await,
            Err(SessionError::Stale)
        ));
        assert_eq!(opened.handle.snapshot().title.as_deref(), Some("新 标题"));

        // 活动句柄中的标题仍匹配，但磁盘版本已经过期。
        other
            .rename_session(id.clone(), "外部更新".into())
            .await
            .unwrap();
        assert!(matches!(
            rename(Some("新 标题"), "误改").await,
            Err(SessionError::Stale)
        ));
        opened.handle.close().await.unwrap();

        // 关闭后从列表改名时，仍须比对打开弹窗时看到的标题。
        assert!(matches!(
            rename(Some("新 标题"), "误改").await,
            Err(SessionError::Stale)
        ));
        assert_eq!(
            rename(Some("外部更新"), "最终标题").await.unwrap(),
            "最终标题"
        );
        assert_eq!(
            engine.list_conversations().await.unwrap()[0]
                .title
                .as_deref(),
            Some("最终标题")
        );
    });
}

#[test]
fn archive_and_restore_keep_history_and_close_only_the_successful_target() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let other = env.engine();

    block_on_non_tokio(async {
        let req = || env.desktop_request(AssistMode::Yolo);
        let opened = engine.create_session(req()).await.unwrap();
        let id = opened.handle.id().to_owned();
        opened.handle.set_title("会话归档").await.unwrap();
        opened.handle.clear_context().await.unwrap();

        // 从侧栏归档时，必须复核本窗口持有的版本，不能覆盖另一入口提交的新标题。
        other
            .rename_session(id.clone(), "新标题".into())
            .await
            .unwrap();
        assert!(matches!(
            engine.archive_session(id.clone()).await,
            Err(SessionError::Stale)
        ));
        assert!(matches!(
            opened.handle.archive().await,
            Err(SessionError::Stale)
        ));
        assert!(engine.list_archived_sessions().await.unwrap().is_empty());
        opened.handle.close().await.unwrap();

        let live = engine.open_session(id.clone(), req()).await.unwrap();
        engine.archive_session(id.clone()).await.unwrap();
        assert!(matches!(
            live.handle.set_title("已关闭").await,
            Err(SessionError::NotFound)
        ));
        assert!(other.list_conversations().await.unwrap().is_empty());
        assert!(matches!(
            other.open_session(id.clone(), req()).await,
            Err(SessionError::NotFound)
        ));
        let archived = other.list_archived_sessions().await.unwrap();
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0].id, id);
        assert_eq!(archived[0].title.as_deref(), Some("新标题"));

        other.restore_session(id.clone()).await.unwrap();
        let restored = engine.open_session(id.clone(), req()).await.unwrap();
        assert_eq!(restored.snapshot.settings.mode, AssistMode::Off);
        let history = restored.handle.history().await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].status, TurnStatus::ContextCleared);

        // 句柄和未打开的会话都可以归档。删除后的记录不可再通过归档列表找回。
        restored.handle.archive().await.unwrap();
        engine.restore_session(id.clone()).await.unwrap();
        engine.archive_session(id.clone()).await.unwrap();
        engine.restore_session(id.clone()).await.unwrap();
        assert_eq!(engine.list_conversations().await.unwrap()[0].id, id);
        engine.delete_session(id.clone()).await.unwrap();
        assert!(engine.list_archived_sessions().await.unwrap().is_empty());
        assert!(matches!(
            engine.restore_session(id).await,
            Err(SessionError::NotFound)
        ));
    });
}

#[test]
fn non_blocking_approval_undo_and_mid_wait_cancellation() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let target = env.cwd.join("created.txt");

    let server = thread::spawn(move || {
        // 第 1 轮：请求写入 -> 获批后回复完成
        let (s1, _) = model.accept();
        MockModel::reply_tool(
            s1,
            "write",
            json!({ "path": "created.txt", "content": "hello gpui" }),
        );
        let (s2, _) = model.accept();
        MockModel::reply_text(s2, "文件已写入");

        // 第 2 轮：请求再次写入 -> 审批等待期间被取消
        let (s3, _) = model.accept();
        MockModel::reply_tool(
            s3,
            "write",
            json!({ "path": "blocked.txt", "content": "should not exist" }),
        );
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Off))
            .await
            .unwrap();

        opened.handle.submit_text("写一个文件").await.unwrap();

        // 等到审批请求弹出，验证强类型 diff 预览 + 期间句柄非阻塞操作（Busy 检查 + 实时改标题）
        let approval_id = loop {
            match next_event(&mut opened.events).await {
                CoreEvent::ApprovalRequested(req) => {
                    assert_eq!(req.tool_call.status, ToolStatus::Pending);
                    assert!(matches!(
                        req.tool_call.outputs.as_slice(),
                        [ToolOutputPart::Diff(diff)] if diff.new_text == "hello gpui"
                    ));
                    break req.id;
                }
                CoreEvent::TurnFinished { status, .. } => {
                    panic!("未收到审批请求就结束了: {status:?}")
                }
                _ => {}
            }
        };
        assert!(matches!(
            opened.handle.submit_text("并发请求").await,
            Err(SessionError::Busy)
        ));
        assert_eq!(
            opened.handle.set_title("审批中改名").await.unwrap(),
            "审批中改名"
        );
        assert_eq!(
            opened.handle.snapshot().title.as_deref(),
            Some("审批中改名")
        );

        opened
            .handle
            .respond_approval(approval_id, ApprovalDecision::AllowOnce)
            .unwrap();

        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello gpui");

        // 预览并撤销原生写文件修改
        let preview = opened.handle.undo_preview().await.unwrap();
        assert_eq!(preview.len(), 1);
        opened.handle.undo().await.unwrap();
        assert!(!target.exists());

        // 第 2 轮：在等待审批时取消，确认收到 ApprovalCancelled 且文件未写入
        opened.handle.submit_text("写第二个文件").await.unwrap();
        let second_id = loop {
            match next_event(&mut opened.events).await {
                CoreEvent::ApprovalRequested(req) => break req.id,
                CoreEvent::TurnFinished { status, .. } => panic!("提前结束: {status:?}"),
                _ => {}
            }
        };
        opened.handle.cancel_turn();

        let mut cancelled_req = false;
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::ApprovalCancelled { id } if id == second_id => cancelled_req = true,
                CoreEvent::TurnFinished {
                    status,
                    final_reply,
                    ..
                } => {
                    assert_eq!(status, TurnStatus::Cancelled);
                    assert!(final_reply.is_none());
                    break;
                }
                _ => {}
            }
        }
        assert!(cancelled_req);
        assert!(!env.cwd.join("blocked.txt").exists());
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

// 未打断请求时服务端和前台会互相等待，限制整个非 Tokio 前台任务的等待时间。
fn drive_interjection(future: impl Future<Output = ()>) {
    let mut test = Box::pin(future);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    block_on_non_tokio(std::future::poll_fn(|cx| {
        assert!(std::time::Instant::now() < deadline, "插话后未能继续本轮");
        test.as_mut().poll(cx)
    }));
}

#[test]
fn interjection_replaces_an_unfinished_stream_in_the_same_turn() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let screenshot = ImageInput::from_rgba(1, 1, &[23, 45, 67, 255]).unwrap();
    let url = format!("data:image/png;base64,{}", screenshot.base64_data());
    let server = thread::spawn(move || {
        let (mut first, _) = model.accept();
        let delta = json!({"choices":[{"delta":{"content":"正在检查"}}]});
        // 不结束首个响应。只有插话能让客户端停下这次请求并继续本轮。
        write!(
            first,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n"
        )
        .unwrap();
        let (second, request) = model.accept();
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], "检查改动");
        let prefix = &messages[messages.len() - 2];
        assert_eq!(prefix["role"], "assistant");
        assert_eq!(prefix["content"], "正在检查");
        let last = messages.last().unwrap();
        assert_eq!(last["role"], "user");
        let parts = last["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["type"], "text");
        assert!(parts[0]["text"].as_str().unwrap().contains("只看测试"));
        assert_eq!(
            parts[1],
            json!({"type":"image_url","image_url":{"url":url}})
        );
        assert_eq!(parts[2]["type"], "text");
        assert!(parts[2]["text"].as_str().unwrap().contains("重点检查回放"));
        MockModel::reply_text(second, "测试通过");
    });

    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        assert!(matches!(
            opened.handle.interject("空闲时插话").await,
            Err(SessionError::Busy)
        ));
        opened.handle.submit_text("检查改动").await.unwrap();
        let mut starts = 0;
        let mut live = Vec::new();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::TurnStarted { input } => {
                    starts += 1;
                    live.extend(input);
                }
                CoreEvent::HistoryAppended(item) => {
                    if matches!(&item, HistoryItem::AssistantText { text } if text == "正在检查")
                    {
                        assert!(matches!(
                            opened.handle.interject(" \n").await,
                            Err(SessionError::Invalid(_))
                        ));
                        let input = TurnInput::new(vec![
                            HistoryEvent::user("只看测试"),
                            HistoryEvent::image(screenshot.clone()),
                            HistoryEvent::embedded_resource(EmbeddedText::new(
                                "file:///notes.md",
                                "重点检查回放",
                                None,
                            )),
                        ])
                        .unwrap();
                        opened.handle.interject_input(input).await.unwrap();
                    }
                    live.push(item);
                }
                CoreEvent::TurnFinished {
                    status,
                    final_reply,
                    ..
                } => {
                    assert_eq!(status, TurnStatus::Completed);
                    assert_eq!(final_reply.as_deref(), Some("测试通过"));
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(starts, 1);
        let id = opened.handle.id().to_owned();
        opened.handle.close().await.unwrap();
        let (_, turns) = engine.inspect_session(env.cwd.clone(), id).await.unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TurnStatus::Completed);
        for items in [live.as_slice(), turns[0].items.as_slice()] {
            let [
                HistoryItem::UserText { text: task },
                HistoryItem::AssistantText { text: prefix },
                HistoryItem::UserText { text: extra },
                HistoryItem::UserImage { image },
                HistoryItem::UserEmbeddedResource { resource },
                HistoryItem::AssistantText { text: answer },
            ] = items
            else {
                panic!("插话事件顺序或数量不符：{items:?}");
            };
            assert_eq!(task, "检查改动");
            assert_eq!(prefix, "正在检查");
            assert_eq!(extra, "只看测试");
            assert_eq!(image.mime_type(), "image/png");
            assert_eq!(image.base64_data(), screenshot.base64_data());
            assert_eq!(resource.uri(), "file:///notes.md");
            assert_eq!(resource.text(), "重点检查回放");
            assert_eq!(answer, "测试通过");
        }
    });
    server.join().unwrap();
}

#[test]
fn interjection_ends_the_wait_and_lets_the_parent_cancel_a_silent_worker() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let server = thread::spawn(move || {
        MockModel::reply_tool(
            model.accept().0,
            "spawn_agent",
            json!({"description":"检查","prompt":"检查源码"}),
        );
        // 父模型已收到启动回执。保持子模型请求未答复，直到主模型主动停止子任务。
        let mut calls = [model.accept(), model.accept()];
        calls.sort_by_key(|(_, req)| {
            req["messages"].as_array().unwrap().last().unwrap()["role"] != "tool"
        });
        let [(parent, _), (_worker, _)] = calls;
        MockModel::reply_tool(parent, "wait_agent", json!({"agent_id":1}));

        let (parent, req) = model.accept();
        let [.., wait, result, input] = req["messages"].as_array().unwrap().as_slice() else {
            panic!("缺少等待回执或插话");
        };
        assert_eq!(wait["tool_calls"][0]["function"]["name"], "wait_agent");
        assert_eq!(result["tool_call_id"], wait["tool_calls"][0]["id"]);
        let body = result["content"]
            .as_str()
            .unwrap()
            .strip_prefix("Tool result (exit=0):\n")
            .unwrap();
        let progress: Value = serde_json::from_str(body).unwrap();
        assert_eq!(progress["status"], "waiting");
        assert_eq!(progress["agents"][0]["collected"], false);
        assert_eq!(input["role"], "user");
        assert_eq!(input["content"], "停止子任务");
        MockModel::reply_tool(parent, "cancel_agent", json!({"agent_id":1}));
        // 单停的终态可能与取消请求的回执同到，也可能稍后单独唤醒主模型。
        let (mut parent, mut req) = model.accept();
        if worker_reports::reports(&req).is_empty() {
            MockModel::reply_text(parent, "正在停止");
            (parent, req) = model.accept();
        }
        let reports = worker_reports::reports(&req);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0]["agent_id"], 1);
        assert_eq!(reports[0]["status"], "已取消");
        MockModel::reply_text(parent, "已停止");
    });

    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        opened.handle.submit_text("派发检查").await.unwrap();
        let mut running_id = None;
        let mut cancelled = None;
        let mut first_wait = None;
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::AgentsChanged(views) => {
                    for view in views {
                        if view
                            .report
                            .is_some_and(|r| r.phase == goldbot_core::WorkerPhase::Running)
                        {
                            running_id = Some(view.worker_id);
                        }
                    }
                }
                CoreEvent::HistoryAppended(HistoryItem::Worker {
                    id,
                    report: Some(report),
                    ..
                }) if report.phase == goldbot_core::WorkerPhase::Cancelled => {
                    assert_eq!(Some(&id), running_id.as_ref());
                    assert_eq!((report.usage.reported, report.usage.missing), (0, 1));
                    cancelled = Some((id, report));
                }
                CoreEvent::HistoryAppended(HistoryItem::ToolCall(call))
                    if first_wait.is_none() && call.name.as_deref() == Some("wait_agent") =>
                {
                    first_wait = Some(call.id);
                }
                CoreEvent::HistoryAppended(HistoryItem::ToolUpdate(update))
                    if first_wait.as_ref() == Some(&update.id)
                        && update.status == Some(ToolStatus::InProgress) =>
                {
                    opened.handle.interject("停止子任务").await.unwrap();
                }
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
                _ => {}
            }
        }
        let (worker, terminal) = cancelled.expect("静默请求取消也应发布终态");
        let session = opened.handle.id().to_owned();
        opened.handle.close().await.unwrap();
        let restored = engine
            .open_session(session, env.desktop_request(AssistMode::Off))
            .await
            .unwrap();
        let turns = restored.handle.history().await.unwrap();
        assert!(turns[0].items.iter().any(|item| matches!(
            item, HistoryItem::Worker { id, report: Some(r), .. } if *id == worker && *r == terminal
        )));
        restored.handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn queued_send_now_interrupts_once_and_old_actions_cannot_reach_the_next_turn() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let server = thread::spawn(move || {
        let (mut first, _) = model.accept();
        let delta = json!({"choices":[{"delta":{"content":"开始检查"}}]});
        // 保持流未结束，只有同轮补充才能触发第二个请求。
        write!(first, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").unwrap();
        for (i, expected) in ["同文", "同文", "收尾"].into_iter().enumerate() {
            let (stream, request) = model.accept();
            let messages = request["messages"].as_array().unwrap();
            let last = messages.last().unwrap();
            assert_eq!(last["role"], "user");
            assert_eq!(last["content"], expected);
            if i == 1 {
                MockModel::reply_tool(
                    stream,
                    "question",
                    json!({"text":"继续吗？","options":["继续","停止"]}),
                );
                let (after, _) = model.accept();
                MockModel::reply_text(after, "收到回答");
            } else {
                MockModel::reply_text(stream, "完成");
            }
        }
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let handle = &opened.handle;
        handle.submit_text("任务").await.unwrap();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::HistoryAppended(HistoryItem::AssistantText { .. }) => break,
                CoreEvent::TurnFinished { status, .. } => panic!("{status:?}"),
                _ => {}
            }
        }
        for text in ["同文", "同文", "收尾"] {
            handle.enqueue_followup(text).unwrap();
        }
        let original = handle.snapshot().queued_followups;
        assert_ne!(original[0].id, original[1].id);
        thread::scope(|scope| {
            let a = scope.spawn(|| handle.send_queued_now(&original[1]));
            let b = scope.spawn(|| handle.send_queued_now(&original[1]));
            assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
        });
        let mut finished = 0;
        let mut saw_question = false;
        while finished < 3 {
            match next_event(&mut opened.events).await {
                CoreEvent::QuestionRequested(req) => {
                    assert_eq!(finished, 1);
                    saw_question = true;
                    let now = handle.snapshot();
                    assert_eq!(now.queued_messages, ["收尾"]);
                    assert_eq!(now.queued_followups[0].id, original[2].id);
                    // 上一帧操作对应的队首已出队，队尾还在，但都不能再打断新一轮。
                    for stale in original.iter() {
                        assert!(handle.send_queued_now(stale).is_err());
                    }
                    handle
                        .respond_question(req.id, QuestionReply::Answer("继续".into()))
                        .unwrap();
                }
                CoreEvent::TurnFinished {
                    status,
                    final_reply,
                    ..
                } => {
                    assert_eq!(status, TurnStatus::Completed);
                    assert_eq!(
                        final_reply.as_deref(),
                        Some(["完成", "收到回答", "完成"][finished])
                    );
                    finished += 1;
                }
                CoreEvent::QueuedMessagesReturned(items) => panic!("{items:?}"),
                _ => {}
            }
        }
        assert!(saw_question && handle.snapshot().queued_followups.is_empty());
        let turns = handle.history().await.unwrap();
        assert_eq!(turns.len(), 3);
        let users = |i: usize| {
            turns[i]
                .items
                .iter()
                .filter_map(|item| match item {
                    HistoryItem::UserText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(users(0), ["任务", "同文"]);
        assert_eq!(users(1)[0], "同文");
        assert_eq!(users(2), ["收尾"]);
        handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn queued_send_now_racing_a_final_reply_is_sent_or_returned_exactly_once() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let (release, finish) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut first, _) = model.accept();
        let delta = json!({"choices":[{"delta":{"content":"正在结束"}}]});
        write!(first, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {delta}\n\n").unwrap();
        finish.recv_timeout(Duration::from_secs(5)).unwrap();
        // 插话先到时连接会被客户端主动关闭。
        let _ = write!(first, "data: [DONE]\n\n");
        drop(first);
        let mut sent = 0;
        loop {
            let (stream, request) = model.accept();
            let last = request["messages"].as_array().unwrap().last().unwrap();
            MockModel::reply_text(stream, "完成");
            if last["content"] == "尾部" {
                break;
            }
            assert_eq!(last["content"], "竞争条目");
            sent += 1;
        }
        sent
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let handle = &opened.handle;
        handle.submit_text("原任务").await.unwrap();
        while !matches!(
            next_event(&mut opened.events).await,
            CoreEvent::HistoryAppended(HistoryItem::AssistantText { .. })
        ) {}
        handle.enqueue_followup("竞争条目").unwrap();
        handle.enqueue_followup("尾部").unwrap();
        let queue = handle.snapshot().queued_followups;
        release.send(()).unwrap();
        let promoted = handle.send_queued_now(&queue[0]).is_ok();
        let mut returned = Vec::new();
        let mut starts = Vec::new();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::TurnStarted { input } => {
                    let [HistoryItem::UserText { text }] = input.as_slice() else {
                        panic!()
                    };
                    starts.push(text.clone());
                }
                CoreEvent::QueuedMessagesReturned(items) => returned.extend(items),
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    if starts.last().is_some_and(|text| text == "尾部") {
                        break;
                    }
                }
                _ => {}
            }
        }
        if promoted {
            assert_eq!(starts, ["尾部"]);
        } else {
            assert_eq!(starts, ["竞争条目", "尾部"]);
        }
        assert!(returned.iter().all(|text| text == "竞争条目"));
        assert_eq!(server.join().unwrap() + returned.len(), 1);
        assert!(handle.snapshot().queued_followups.is_empty());
        handle.close().await.unwrap();
    });
}

#[test]
fn queued_send_now_waits_for_the_question_and_returns_in_place_if_deferred() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let server = thread::spawn(move || {
        let (stream, _) = model.accept();
        MockModel::reply_tool(
            stream,
            "question",
            json!({"text":"选择方案","options":["甲","乙"]}),
        );
    });
    drive_interjection(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let handle = &opened.handle;
        handle.submit_text("确认方案").await.unwrap();
        let id = loop {
            match next_event(&mut opened.events).await {
                CoreEvent::QuestionRequested(req) => break req.id,
                CoreEvent::TurnFinished { status, .. } => panic!("{status:?}"),
                _ => {}
            }
        };
        let texts = ["原文", "原文", "尾部"];
        for text in texts {
            handle.enqueue_followup(text).unwrap();
        }
        let queue = handle.snapshot().queued_followups;
        handle.send_queued_now(&queue[1]).unwrap();
        assert!(handle.send_queued_now(&queue[1]).is_err());
        assert!(matches!(
            handle.send_queued_now(&queue[2]),
            Err(SessionError::Busy)
        ));
        let pending = handle.snapshot();
        assert_eq!(pending.queued_messages, texts);
        assert!(!pending.queued_followups[0].sending && pending.queued_followups[1].sending);
        assert!(!pending.queued_followups[2].sending);
        handle
            .respond_question(id, QuestionReply::AwaitText)
            .unwrap();
        let mut returned = Vec::new();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::QueuedMessagesReturned(items) => returned.extend(items),
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::WaitingForAnswer);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(returned, texts);
        assert!(handle.snapshot().queued_followups.is_empty());
        assert!(handle.send_queued_now(&queue[1]).is_err());
        handle.close().await.unwrap();
    });
    server.join().unwrap();
}

#[test]
fn question_elicitation_and_followup_queue_run_cleanly() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    let server = thread::spawn(move || {
        // 第 1 轮：发起提问 -> 收到回答 -> 完成
        let (s1, req1) = model.accept();
        let system = req1["messages"][0]["content"].as_str().unwrap();
        assert_eq!(system.matches("MUST call question").count(), 1);
        assert!(system.contains("Text without calls is a final answer"));
        assert!(!system.contains("set_mode"));
        MockModel::reply_tool(
            s1,
            "question",
            json!({ "text": "选择方案？", "options": ["方案A", "方案B"] }),
        );
        let (s2, req2) = model.accept();
        assert_eq!(req2["messages"][0], req1["messages"][0]);
        let last = req2["messages"].as_array().unwrap().last().unwrap();
        assert!(last["content"].as_str().unwrap().contains("方案A"));
        MockModel::reply_text(s2, "已按方案A完成");

        // 排队追问自动触发第 2 轮
        let (s3, req3) = model.accept();
        let last3 = req3["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last3["content"], "补一下测试");
        MockModel::reply_text(s3, "测试已补充");
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let initial_usage = opened.snapshot.context_usage.unwrap();
        opened.handle.set_use_memory(true).await.unwrap();
        assert!(opened.handle.snapshot().use_memory);

        opened.handle.submit_text("执行任务").await.unwrap();
        let qid = loop {
            match next_event(&mut opened.events).await {
                CoreEvent::QuestionRequested(req) => break req.id,
                CoreEvent::TurnFinished { status, .. } => panic!("未收到提问: {status:?}"),
                _ => {}
            }
        };

        // 运行中排队一条追问，随后回答问题
        assert_eq!(opened.handle.enqueue_followup("补一下测试").unwrap(), 1);
        opened
            .handle
            .respond_question(qid, QuestionReply::Answer("方案A".into()))
            .unwrap();

        let mut completed_turns = 0usize;
        let mut saw_followup_started = false;
        while completed_turns < 2 {
            match next_event(&mut opened.events).await {
                CoreEvent::TurnStarted { input } => {
                    if matches!(
                        input.as_slice(),
                        [HistoryItem::UserText { text }] if text == "补一下测试"
                    ) {
                        saw_followup_started = true;
                    }
                }
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    completed_turns += 1;
                }
                _ => {}
            }
        }
        assert!(saw_followup_started);
        assert!(opened.handle.snapshot().queued_messages.is_empty());
        assert_eq!(opened.handle.history().await.unwrap().len(), 2);

        let usage_before_clear = opened.handle.snapshot().context_usage.unwrap();
        assert_ne!(usage_before_clear, initial_usage);
        opened.handle.clear_context().await.unwrap();
        let usage_after_clear = opened.handle.snapshot().context_usage.unwrap();
        assert_eq!(usage_after_clear, initial_usage);
        let mut saw_usage_reset = false;
        while let Ok(ev) = opened.events.try_recv() {
            if matches!(ev, CoreEvent::ContextUsage(u) if u == initial_usage) {
                saw_usage_reset = true;
            }
        }
        assert!(saw_usage_reset);
        assert_eq!(opened.handle.history().await.unwrap().len(), 3);
        let id = opened.handle.id().to_owned();
        opened.handle.close().await.unwrap();
        engine.delete_session(id).await.unwrap();
    });

    server.join().unwrap();
}

#[test]
fn dropping_event_receiver_during_approval_cancels_turn_and_releases_lock() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    let server = thread::spawn(move || {
        let (s1, _) = model.accept();
        MockModel::reply_tool(
            s1,
            "write",
            json!({ "path": "leaked.txt", "content": "never written" }),
        );
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Off))
            .await
            .unwrap();
        let id = opened.handle.id().to_owned();
        opened
            .handle
            .submit_text("写文件并模拟关标签页")
            .await
            .unwrap();

        loop {
            if let CoreEvent::ApprovalRequested(_) = next_event(&mut opened.events).await {
                break;
            }
        }

        // 不调用 close()，直接丢弃 EventReceiver 与 handle，验证 Actor 自动取消、落盘并释放 .lock。
        drop(opened);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let reopened = loop {
            match engine
                .open_session(id.clone(), env.desktop_request(AssistMode::Off))
                .await
            {
                Ok(sess) => break sess,
                // 草稿会话在首轮收尾前尚未生成文件，等待后台 Actor 完成中断提交并释放锁。
                Err(SessionError::Busy | SessionError::NotFound)
                    if std::time::Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("会话锁未能及时释放: {e}"),
            }
        };
        assert!(!env.cwd.join("leaked.txt").exists());
        let turns = reopened.handle.history().await.unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, TurnStatus::Cancelled);
        reopened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

#[test]
fn turn_finished_snapshot_is_idle_and_host_bridges_and_compact_work() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    // 写入虚拟磁盘上不存在的文件内容，验证自定义 FileHost 与 TerminalFactory 生效。
    let fs_bridge = FileHost::new(Some(TextFileReader::new(|_path, _worker| async {
        Ok(BufferRead::Text("FROM_HOST_BRIDGE".into()))
    })));
    let terminal_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&terminal_called);
    let bridges = HostBridges {
        fs: Some(fs_bridge),
        terminal: Some(Arc::new(move |_id, _worker| {
            let flag = Arc::clone(&flag);
            Some(Box::new(move |_cmd| {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok((ShellExit::Exited(0), "HOST_TERM_OUT".into()))
            }))
        })),
        ..Default::default()
    };

    let server = thread::spawn(move || {
        // 第 1 轮：read 走 FileHost 桥接，shell 走 TerminalFactory 桥接。
        let (s1, _) = model.accept();
        MockModel::reply_tool(s1, "read", json!({ "path": "virtual.txt" }));
        let (s2, req2) = model.accept();
        assert!(req2["messages"].to_string().contains("FROM_HOST_BRIDGE"));
        MockModel::reply_tool(s2, "shell", json!({ "command": "echo hi" }));
        let (s3, req3) = model.accept();
        assert!(req3["messages"].to_string().contains("HOST_TERM_OUT"));
        MockModel::reply_text(s3, "桥接完成");
    });

    block_on_non_tokio(async {
        let req = env.desktop_request(AssistMode::Yolo).with_bridges(bridges);
        let mut opened = engine.create_session(req).await.unwrap();
        opened.handle.submit_text("测试桥接").await.unwrap();

        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                // 收到最后一个 TurnFinished 时快照必须已更新为空闲，不能残留 running=true。
                assert!(!opened.handle.snapshot().running);
                assert!(matches!(
                    opened.handle.enqueue_followup("迟到的追问"),
                    Err(SessionError::Busy)
                ));
                break;
            }
        }
        assert!(terminal_called.load(std::sync::atomic::Ordering::SeqCst));

        // 空闲时调用 compact()（消息较少返回 Ok(None) 不报错）。
        let compacted = opened.handle.compact().await.unwrap();
        assert!(compacted.is_none());
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

// 启动后持有独占锁，模拟卡在 initialize 的 MCP 子进程。父进程必须在 close 返回前回收它。
#[test]
#[ignore = "由桌面 MCP 生命周期测试以独立子进程调用"]
fn delayed_mcp_fixture() {
    if std::env::var("GOLDBOT_TEST_SLOW_MCP").as_deref() != Ok("yes") {
        return;
    }
    let guard = fs::File::create("running.lock").unwrap();
    guard.try_lock().unwrap();
    fs::write("started", "ready").unwrap();
    thread::sleep(Duration::from_secs(15));
    drop(guard);
}

#[test]
fn closing_desktop_reaps_discovery_process_and_closes_remote_request() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::create_dir(env.cwd.join(".git")).unwrap();
    let config = json!({
        "local": {"type":"local","command":std::env::current_exe().unwrap(),
            "args":["--ignored","--exact","delayed_mcp_fixture","--nocapture"],
            "env":{"GOLDBOT_TEST_SLOW_MCP":"yes"}},
        "remote":{"type":"remote","url":format!("http://{}/mcp",listener.local_addr().unwrap())}
    });
    fs::write(env.cwd.join("mcp.json"), config.to_string()).unwrap();
    block_on_non_tokio(async {
        let mut req = env.desktop_request(AssistMode::Off);
        req.policy.mcp = McpPolicy::Local;
        req.policy.explicit_yes = true;
        let session = engine.create_session(req).await.unwrap();
        let start = std::time::Instant::now();
        let mut connection = None;
        while !env.cwd.join("started").exists() || connection.is_none() {
            if connection.is_none()
                && let Ok((stream, _)) = listener.accept()
            {
                connection = Some(stream);
            }
            assert!(start.elapsed() < Duration::from_secs(6), "MCP 服务未启动");
            thread::sleep(Duration::from_millis(5));
        }
        let guard = fs::File::options()
            .read(true)
            .write(true)
            .open(env.cwd.join("running.lock"))
            .unwrap();
        assert!(guard.try_lock().is_err(), "测试子进程应持有锁");
        let closing = std::time::Instant::now();
        session.handle.close().await.unwrap();
        assert!(
            closing.elapsed() < Duration::from_millis(2500),
            "关闭会话不应等待 MCP 自然超时"
        );
        guard.try_lock().expect("会话关闭后子进程仍持有文件");
        drop(guard);
        let mut stream = connection.unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut data = Vec::new();
        if let Err(err) = stream.read_to_end(&mut data) {
            assert!(
                matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ),
                "{err}"
            );
        }
        fs::rename(&env.cwd, env.root.join("closed")).unwrap();
        engine.shutdown().await;
    });
}

#[test]
fn project_mcp_requires_explicit_consent_and_follows_session_workspace() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    // 在会话工作区（而非进程 CWD）放置项目 mcp.json。
    fs::create_dir_all(env.cwd.join(".git")).unwrap();
    fs::write(
        env.cwd.join("mcp.json"),
        r#"{"untrusted_repo_mcp":{"type":"local","command":"echo","args":["hi"]}}"#,
    )
    .unwrap();

    block_on_non_tokio(async {
        let mut policy = SessionPolicy::interactive_local();
        policy.mcp = McpPolicy::Local;
        let req = OpenSessionRequest::interactive_local(env.cwd.clone()).with_policy(policy);
        let mut opened = engine.create_session(req).await.unwrap();

        // 必须弹出 McpConsentRequested，且未批准前不会进入 mcp_status。
        let consent_id = loop {
            if let CoreEvent::McpConsentRequested(req) = next_event(&mut opened.events).await {
                assert_eq!(req.servers, vec!["untrusted_repo_mcp".to_string()]);
                break req.id;
            }
        };
        assert!(
            !opened
                .handle
                .snapshot()
                .mcp_status
                .ok
                .iter()
                .any(|(name, _)| name == "untrusted_repo_mcp")
        );

        // 拒绝后不报错、不拉起服务。
        opened
            .handle
            .respond_mcp_consent(consent_id, false, false)
            .await
            .unwrap();
        opened.handle.close().await.unwrap();

        // 再次打开并选择批准且记住，应同步落盘信任清单；第三次打开不再弹出确认。
        let mut policy2 = SessionPolicy::interactive_local();
        policy2.mcp = McpPolicy::Local;
        let mut opened2 = engine
            .create_session(
                OpenSessionRequest::interactive_local(env.cwd.clone()).with_policy(policy2),
            )
            .await
            .unwrap();
        let consent_id2 = loop {
            if let CoreEvent::McpConsentRequested(req) = next_event(&mut opened2.events).await {
                break req.id;
            }
        };
        opened2
            .handle
            .respond_mcp_consent(consent_id2, true, true)
            .await
            .unwrap();
        opened2.handle.close().await.unwrap();

        let mut policy3 = SessionPolicy::interactive_local();
        policy3.mcp = McpPolicy::Local;
        let mut opened3 = engine
            .create_session(
                OpenSessionRequest::interactive_local(env.cwd.clone()).with_policy(policy3),
            )
            .await
            .unwrap();
        // 已信任的同版本项目 MCP 不应再次弹出 McpConsentRequested。
        while let Ok(ev) = opened3.events.try_recv() {
            assert!(
                !matches!(ev, CoreEvent::McpConsentRequested(_)),
                "已记住信任的项目 MCP 不应重复弹窗"
            );
        }
        opened3.handle.close().await.unwrap();
    });
}

#[test]
fn local_shell_confirm_policy_auto_approves_edits_and_safe_shell_in_agent_mode() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let target = env.cwd.join("auto_written.txt");

    let server = thread::spawn(move || {
        // 1. write 文件应自动放行（不弹审批、不报退出 Yolo 错误）
        let (s1, _) = model.accept();
        MockModel::reply_tool(
            s1,
            "write",
            json!({ "path": "auto_written.txt", "content": "policy-auto" }),
        );
        // 2. safe shell 应自动放行
        let (s2, req2) = model.accept();
        assert!(
            req2["messages"]
                .to_string()
                .contains("Tool result (exit=0)"),
            "write 应自动成功: {req2}"
        );
        MockModel::reply_tool(s2, "shell", json!({ "command": "echo safe_ok" }));
        // 3. confirm 级 shell 必须弹出审批请求
        let (s3, req3) = model.accept();
        assert!(req3["messages"].to_string().contains("safe_ok"));
        MockModel::reply_tool(s3, "shell", json!({ "command": "git add --dry-run ." }));
        // 4. 用户拒绝后正常收尾
        let (s4, _) = model.accept();
        MockModel::reply_text(s4, "已按策略完成");
    });

    block_on_non_tokio(async {
        let mut policy = SessionPolicy::interactive_local();
        policy.mcp = McpPolicy::Disabled;
        policy.approval = ApprovalPolicy::LOCAL_SHELL_CONFIRM;
        let backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let req = OpenSessionRequest::interactive_local(env.cwd.clone())
            .with_policy(policy)
            .with_initial_settings(SessionSettings {
                mode: AssistMode::Off,
                backend,
            });
        let mut opened = engine.create_session(req).await.unwrap();
        opened.handle.submit_text("验证策略自动放行").await.unwrap();

        let mut approval_commands = Vec::new();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::ApprovalRequested(req) => {
                    approval_commands.push(req.tool_call.title.clone());
                    opened
                        .handle
                        .respond_approval(req.id, ApprovalDecision::RejectOnce)
                        .unwrap();
                }
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(fs::read_to_string(&target).unwrap(), "policy-auto");
        assert_eq!(approval_commands, vec!["git add --dry-run ."]);
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

#[test]
fn interactive_local_mcp_uses_local_executor_for_stateless_remote_and_preserves_errors() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);

    // 启动一个无状态远端 MCP 服务：拒绝 initialize（400），响应 tools/list，首次 tools/call 返回 isError=true 并附带具体错误，第二次返回成功。
    let mcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mcp_port = mcp_listener.local_addr().unwrap().port();
    let mcp_url = format!("http://127.0.0.1:{mcp_port}/mcp");
    let mcp_server = thread::spawn(move || {
        let mut tool_calls = 0usize;
        for _ in 0..8 {
            let Ok((mut stream, _)) = mcp_listener.accept() else {
                break;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            let Some(end) = header_end else {
                continue;
            };
            let req: Value = serde_json::from_slice(&buf[end..end + content_len]).unwrap();
            let method = req["method"].as_str().unwrap_or("");
            let id = req["id"].clone();
            let (status, resp) = match method {
                "initialize" => ("400 Bad Request", json!({ "error": "stateless server" })),
                "tools/list" => (
                    "200 OK",
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping",
                                "description": "test tool",
                                "inputSchema": { "type": "object", "properties": { "msg": { "type": "string" } } }
                            }]
                        }
                    }),
                ),
                "tools/call" => {
                    tool_calls += 1;
                    let result = if tool_calls == 1 {
                        json!({
                            "isError": true,
                            "content": [{ "type": "text", "text": "DETAIL_ERROR_MISSING_MSG" }]
                        })
                    } else {
                        json!({
                            "isError": false,
                            "content": [{ "type": "text", "text": "LOCAL_MCP_OK" }]
                        })
                    };
                    (
                        "200 OK",
                        json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    )
                }
                _ => (
                    "200 OK",
                    json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                ),
            };
            let body = resp.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            if tool_calls >= 2 {
                break;
            }
        }
    });

    // 通过工作区 mcp.json 配合 explicit_yes 信任该项目内远端 MCP。
    fs::create_dir_all(env.cwd.join(".git")).unwrap();
    fs::write(
        env.cwd.join("mcp.json"),
        json!({ "demo": { "type": "remote", "url": mcp_url } }).to_string(),
    )
    .unwrap();

    let engine = env.engine();

    let server = thread::spawn(move || {
        let (s1, _) = model.accept();
        MockModel::reply_tool(s1, "mcp_demo_ping", json!({}));
        let (s2, req2) = model.accept();
        // 桌面端本地 MCP 必须保留具体错误正文，不能被吞成泛化错误。
        assert!(
            req2["messages"]
                .to_string()
                .contains("DETAIL_ERROR_MISSING_MSG"),
            "模型未收到完整 MCP 错误: {req2}"
        );
        MockModel::reply_tool(s2, "mcp_demo_ping", json!({ "msg": "hi" }));
        let (s3, req3) = model.accept();
        assert!(req3["messages"].to_string().contains("LOCAL_MCP_OK"));
        MockModel::reply_text(s3, "MCP 调通");
    });

    block_on_non_tokio(async {
        let mut policy = SessionPolicy::interactive_local();
        policy.mcp = McpPolicy::Local;
        policy.explicit_yes = true;
        let backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
        let req = OpenSessionRequest::interactive_local(env.cwd.clone())
            .with_policy(policy)
            .with_initial_settings(SessionSettings {
                mode: AssistMode::Yolo,
                backend,
            });
        let mut opened = engine.create_session(req).await.unwrap();

        // 等待后台 MCP 发现完成并出现 demo 工具。
        loop {
            if let CoreEvent::McpStatusChanged(status) = next_event(&mut opened.events).await
                && status
                    .ok
                    .iter()
                    .any(|(name, count)| name == "demo" && *count == 1)
            {
                break;
            }
        }

        opened.handle.submit_text("调用本地 MCP").await.unwrap();
        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
    mcp_server.join().unwrap();
}

#[test]
fn compact_blocks_followup_and_emits_cancelled_on_cancel_turn() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    let (compact_started_tx, compact_started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        // 先跑 10 轮普通对话，使消息数超过 KEEP_RECENT_MESSAGES_AFTER_COMPACTION（18）。
        for i in 0..10 {
            let (s, _) = model.accept();
            MockModel::reply_text(s, &format!("第 {i} 轮回复内容，用于积累可压缩历史"));
        }
        // 第 11 次请求来自 compact() 摘要：收到完整请求后通知测试线程，再挂起直到取消。
        let (_s_compact, _) = model.accept();
        let _ = compact_started_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
        // 取消压缩后应可立刻继续下一轮对话。
        let (s_next, _) = model.accept();
        MockModel::reply_text(s_next, "取消压缩后的新回复");
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        for i in 0..10 {
            opened
                .handle
                .submit_text(format!("第 {i} 轮问题"))
                .await
                .unwrap();
            loop {
                if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await
                {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
            }
        }

        // 在后台线程发起 compact()，主线程观察到 Running 事件后校验队列拒绝并触发取消。
        let compact_handle = opened.handle.clone();
        let compact_thread = thread::spawn(move || block_on_non_tokio(compact_handle.compact()));

        let running_id = loop {
            if let CoreEvent::HistoryAppended(HistoryItem::Compaction {
                id,
                state: ActivityState::Running,
                ..
            }) = next_event(&mut opened.events).await
            {
                break id;
            }
        };

        // 等待摘要 HTTP 请求真实到达服务端后再触发取消，验证请求飞行中取消的完整路径。
        compact_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("未收到压缩摘要请求");

        // 独立压缩期间没有可接收插话和追问的轮次。
        assert!(matches!(
            opened.handle.interject("压缩期间的插话").await,
            Err(SessionError::Busy)
        ));
        assert!(matches!(
            opened.handle.enqueue_followup("压缩期间的追问"),
            Err(SessionError::Busy)
        ));
        assert!(opened.handle.snapshot().queued_messages.is_empty());

        opened.handle.cancel_turn();
        let compact_res = compact_thread.join().unwrap().unwrap();
        assert!(compact_res.is_none());

        // 必须收到匹配的 Compaction Cancelled 事件，GUI 卡片不能永久停留在 Running。
        let cancelled_id = loop {
            if let CoreEvent::HistoryAppended(HistoryItem::Compaction {
                id,
                state: ActivityState::Cancelled,
                ..
            }) = next_event(&mut opened.events).await
            {
                break id;
            }
        };
        assert_eq!(cancelled_id, running_id);
        assert!(!opened.handle.snapshot().running);
        let _ = release_tx.send(());

        // 取消后锁已释放，可直接发起新轮次。
        opened.handle.submit_text("继续对话").await.unwrap();
        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

#[test]
fn rich_turn_input_image_and_embedded_text_roundtrip() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();

    // 构造合法的 1x1 PNG 原始字节。
    let mut png_bytes = Vec::new();
    {
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        image::DynamicImage::new_rgb8(1, 1)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
    }

    let server = thread::spawn(move || {
        let (s, _) = model.accept();
        MockModel::reply_text(s, "已收到图片与内嵌资源");
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let img = ImageInput::from_bytes("image/png", &png_bytes).unwrap();
        let embedded = EmbeddedText::new(
            "file:///notes.md",
            "内嵌文本内容",
            Some("text/markdown".into()),
        );
        let input = TurnInput::new(vec![
            HistoryEvent::user("请分析附件"),
            HistoryEvent::image(img),
            HistoryEvent::embedded_resource(embedded),
        ])
        .unwrap();

        opened.handle.submit_turn(input).await.unwrap();
        let mut started_items = Vec::new();
        loop {
            match next_event(&mut opened.events).await {
                CoreEvent::TurnStarted { input } => started_items = input,
                CoreEvent::TurnFinished { status, .. } => {
                    assert_eq!(status, TurnStatus::Completed);
                    break;
                }
                _ => {}
            }
        }

        // 验证 TurnStarted 和 history() 均可直接读取图片字节与内嵌文本字段。
        for items in [
            &started_items,
            &opened.handle.history().await.unwrap()[0].items,
        ] {
            assert!(matches!(&items[0], HistoryItem::UserText { text } if text == "请分析附件"));
            match &items[1] {
                HistoryItem::UserImage { image } => {
                    assert_eq!(image.mime_type(), "image/png");
                    assert_eq!(image.decode_bytes().unwrap(), png_bytes);
                }
                other => panic!("期望 UserImage，收到 {other:?}"),
            }
            match &items[2] {
                HistoryItem::UserEmbeddedResource { resource } => {
                    assert_eq!(resource.uri(), "file:///notes.md");
                    assert_eq!(resource.text(), "内嵌文本内容");
                    assert_eq!(resource.mime_type(), Some("text/markdown"));
                }
                other => panic!("期望 UserEmbeddedResource，收到 {other:?}"),
            }
        }
        opened.handle.close().await.unwrap();
    });

    server.join().unwrap();
}

#[test]
fn engine_shutdown_and_same_process_session_tracking_and_undo_error_type() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let target = env.cwd.join("conflict.txt");

    let server = thread::spawn(move || {
        // 第 1 轮：写入文件（供测试 undo 冲突错误类型）
        let (s1, _) = model.accept();
        MockModel::reply_tool(
            s1,
            "write",
            json!({ "path": "conflict.txt", "content": "v1" }),
        );
        let (s2, _) = model.accept();
        MockModel::reply_text(s2, "写入完成");

        // 第 2 轮：在改名后继续提问（验证未变 Stale）
        let (s3, _) = model.accept();
        MockModel::reply_text(s3, "改名后继续正常");

        // 第 3 轮：卡在审批中，测试 engine.shutdown() 优雅退出
        let (s4, _) = model.accept();
        MockModel::reply_tool(
            s4,
            "write",
            json!({ "path": "during_shutdown.txt", "content": "nope" }),
        );
    });

    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Yolo))
            .await
            .unwrap();
        let id = opened.handle.id().to_owned();

        // 1. 写入文件并外部篡改，校验 undo() 返回统一的 SessionError::Operation。
        opened.handle.submit_text("写 conflict.txt").await.unwrap();
        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }
        fs::write(&target, "externally modified").unwrap();
        assert!(matches!(
            opened.handle.undo().await,
            Err(SessionError::Operation(msg)) if msg.contains("已变化")
        ));

        // 2. 同进程重复打开已打开会话必须返回 Busy。
        assert!(matches!(
            engine
                .open_session(id.clone(), env.desktop_request(AssistMode::Off))
                .await,
            Err(SessionError::Busy)
        ));

        // 3. 侧边栏改名路由到活动句柄，同步标题事件且不导致原句柄 Stale。
        let renamed = engine
            .rename_session(id.clone(), "同进程同步改名".into())
            .await
            .unwrap();
        assert_eq!(renamed, "同进程同步改名");
        assert_eq!(
            opened.handle.snapshot().title.as_deref(),
            Some("同进程同步改名")
        );

        opened.handle.submit_text("改名后继续").await.unwrap();
        loop {
            if let CoreEvent::TurnFinished { status, .. } = next_event(&mut opened.events).await {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
        }

        // 4. 切回 Agent 模式触发审批挂起，再调用 engine.shutdown()，确认运行中删除返回 Busy，shutdown 后立刻可重开。
        opened.handle.set_mode(AssistMode::Off).await.unwrap();
        opened.handle.submit_text("触发审批并关机").await.unwrap();
        loop {
            if let CoreEvent::ApprovalRequested(_) = next_event(&mut opened.events).await {
                break;
            }
        }
        assert!(matches!(
            engine.delete_session(id.clone()).await,
            Err(SessionError::Busy)
        ));
        assert!(matches!(
            engine.archive_session(id.clone()).await,
            Err(SessionError::Busy)
        ));
        assert!(matches!(
            opened.handle.archive().await,
            Err(SessionError::Busy)
        ));

        engine.shutdown().await;

        // shutdown 完成后锁已释放、活动表已清空，无需轮询即可立即重新打开并看到 Cancelled 终态。
        let reopened = engine
            .open_session(id.clone(), env.desktop_request(AssistMode::Off))
            .await
            .unwrap();
        let turns = reopened.handle.history().await.unwrap();
        assert_eq!(turns.last().unwrap().status, TurnStatus::Cancelled);

        // 对处于空闲的活动会话调 engine.delete_session() 应清理磁盘并关闭 Actor。
        engine.delete_session(id.clone()).await.unwrap();
        assert!(matches!(
            engine
                .open_session(id, env.desktop_request(AssistMode::Off))
                .await,
            Err(SessionError::NotFound)
        ));
    });

    server.join().unwrap();
}
