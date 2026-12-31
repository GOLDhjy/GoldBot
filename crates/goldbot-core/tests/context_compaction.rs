//! 回环模型依次返回空白、过长和有效摘要。通过真实请求及回执核对压缩前后的会话。

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::Command,
    thread,
    time::Duration,
};

use goldbot_core::{
    ActivityState, CompactionReason, CoreConfig, CoreEngine, CoreEvent, HistoryItem, HttpClient,
    McpPolicy, OpenSessionRequest, OpenedSession, RuntimeHandle, SessionError, TurnStatus,
    usage::Counts,
};
use serde_json::{Value, json};

const SUMMARY: &str = "已核对目录，接下来整理输出。";
const PRIVATE: &str = "隐藏推理测试标记";

fn serve(listener: TcpListener, reject_first_two: bool) -> Vec<Value> {
    let mut requests = Vec::new();
    let mut summaries = if reject_first_two { 0 } else { 2 };
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut size = None;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        // 测试结束时用空连接唤醒监听，额外的模型请求仍会被记录。
        let Some(size) = size else { break };
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let (text, prompt) = if body.get("tools").is_none() {
            summaries += 1;
            let summary = match summaries {
                1 => "   ".to_owned(),
                2 => "冗余".repeat(4096),
                _ => SUMMARY.to_owned(),
            };
            (summary, 100)
        } else {
            (
                format!("答复 {}，{}", requests.len(), "检查记录".repeat(32)),
                10,
            )
        };
        requests.push(body);
        let response = json!({
            "choices": [{"finish_reason": "stop", "message": {
                "role": "assistant", "content": text, "reasoning_content": PRIVATE
            }}],
            "usage": {"prompt_tokens": prompt, "completion_tokens": 4, "total_tokens": prompt + 4}
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
            Connection: close\r\nContent-Length: {}\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
    }
    requests
}

async fn turn(session: &mut OpenedSession, text: &str) {
    session.handle.submit_text(text).await.unwrap();
    loop {
        match session.events.recv().await.unwrap() {
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, TurnStatus::Completed);
                return;
            }
            CoreEvent::Failed { message, .. } => panic!("轮次失败：{message}"),
            CoreEvent::ApprovalRequested(_) | CoreEvent::QuestionRequested(_) => {
                panic!("压缩测试不应需要交互")
            }
            _ => {}
        }
    }
}

async fn exercise(engine: &CoreEngine, root: &Path) {
    let cwd = root.join("workspace");
    fs::create_dir(&cwd).unwrap();
    let request = || {
        let mut request = OpenSessionRequest::interactive_local(&cwd);
        request.policy.mcp = McpPolicy::Disabled;
        request
    };
    let mut session = engine.create_session(request()).await.unwrap();
    for i in 0..6 {
        turn(&mut session, &format!("检查目录 {i}")).await;
    }
    let handle = &session.handle;
    let before = handle.snapshot();
    let usage = before.context_usage.unwrap();
    assert!(!usage.should_compact);
    let history = serde_json::to_value(handle.raw_history().await.unwrap()).unwrap();
    for _ in 0..2 {
        // 同时发出的第二条指令必须直接返回忙碌，下一次显式重试仍可执行。
        let (result, duplicate) = tokio::join!(biased; handle.compact(), handle.compact());
        assert!(matches!(duplicate, Err(SessionError::Busy)));
        assert!(matches!(result, Err(SessionError::Operation(_))));
        assert_eq!(handle.snapshot().message_count, before.message_count);
        assert_eq!(handle.snapshot().context_usage, Some(usage));
        assert_eq!(handle.context_summary_preview(), None);
        assert_eq!(
            serde_json::to_value(handle.raw_history().await.unwrap()).unwrap(),
            history
        );
    }
    let (summary, dropped) = handle.compact().await.unwrap().unwrap();
    assert_eq!(summary, SUMMARY);
    assert!(dropped > 1);
    let after = handle.snapshot().context_usage.unwrap().used;
    assert!(after < usage.used);
    assert_eq!(handle.context_summary_preview().as_deref(), Some(SUMMARY));
    // 当前只剩首任务、已生成的摘要与近期保留区，不能再次摘要。
    assert!(handle.compact().await.unwrap().is_none());
    let id = handle.id().to_owned();
    handle.close().await.unwrap();

    let mut reopened = engine.open_session(id, request()).await.unwrap();
    assert_eq!(
        reopened.handle.context_summary_preview().as_deref(),
        Some(SUMMARY)
    );
    let replay = reopened.handle.raw_history().await.unwrap();
    let visible = serde_json::to_string(&replay).unwrap();
    assert!(!visible.contains(SUMMARY) && !visible.contains(PRIVATE));
    let turns = reopened.handle.history().await.unwrap();
    assert!(
        turns
            .iter()
            .flat_map(|turn| &turn.items)
            .any(|item| matches!(
                item,
                HistoryItem::Compaction {
                    state: ActivityState::Completed, details: Some(d), ..
                } if d.reason == CompactionReason::Manual && !d.fallback
                    && d.before == usage.used && d.after == after
            ))
    );
    turn(&mut reopened, "继续").await;
    reopened.handle.clear_context().await.unwrap();
    assert_eq!(reopened.handle.context_summary_preview(), None);
    reopened.handle.close().await.unwrap();

    // 包括两个无收益响应。预览、重开与清空不会消耗模型用量。
    let report = engine.token_usage().await;
    assert!(!report.degraded);
    let mut total = Counts::default();
    for day in report.days.values() {
        assert_eq!(day.total, day.models["deepseek/deepseek-flash"]);
        total.tokens += day.total.tokens;
        total.reported += day.total.reported;
        total.missing += day.total.missing;
    }
    assert_eq!(
        total,
        Counts {
            tokens: 7 * 14 + 3 * 104,
            reported: 10,
            missing: 0
        }
    );
}

async fn exercise_model_switches(engine: &CoreEngine, root: &Path) {
    let request = || {
        let mut request = OpenSessionRequest::interactive_local(root);
        request.policy.mcp = McpPolicy::Disabled;
        request
    };
    let mut session = engine.create_session(request()).await.unwrap();
    session
        .handle
        .set_model("deepseek/Team/Wide")
        .await
        .unwrap();
    for i in 0..6 {
        turn(&mut session, &format!("检查目录 {i} {}", "a".repeat(8_000))).await;
    }
    let unknown = engine
        .save_provider(
            "DeepSeek",
            "Team/Next",
            &env::var("DEEPSEEK_BASE_URL").unwrap(),
            None,
        )
        .unwrap();
    assert_eq!(unknown, "deepseek/Team/Next");
    // 用同一份已提交历史换模，检查运行中的快照和从磁盘重开的首份快照。
    let mut original = None;
    for (model, window, input, compact) in [
        ("Team/Tight", 64_000, 64_000, true),
        ("Team/Wide", 128_000, 128_000, false),
        ("Team/SmallOutput", 64_000, 64_000, false),
        ("Team/SoftCap", 64_000, 53_000, false),
        ("Team/InputCap", 64_000, 14_000, true),
        ("Team/Tight", 64_000, 64_000, true),
        ("Team/Next", 128_000, 128_000, false),
        ("Team/Tight", 64_000, 64_000, true),
    ] {
        let key = format!("deepseek/{model}");
        session.handle.set_model(key.clone()).await.unwrap();
        loop {
            let usage = session.handle.snapshot().context_usage.unwrap();
            if (usage.size, usage.should_compact) == (window, compact)
                && usage.left == u32::saturating_sub(input, usage.used)
            {
                break;
            }
            session.events.recv().await.unwrap();
        }
        let id = session.handle.id().to_owned();
        session.handle.close().await.unwrap();
        session = engine.open_session(id, request()).await.unwrap();
        assert_eq!(session.snapshot.settings.model_id(), key);
        let usage = session.snapshot.context_usage.unwrap();
        assert_eq!((usage.size, usage.should_compact), (window, compact));
        assert_eq!(usage.left, input.saturating_sub(usage.used));
        assert_eq!(*original.get_or_insert(usage.used), usage.used);
        if model == "Team/Next" {
            assert_eq!(session.snapshot.settings.backend.max_output_tokens(), None);
        }
    }
    turn(&mut session, "继续").await;
    assert_eq!(
        session.handle.context_summary_preview().as_deref(),
        Some(SUMMARY)
    );
    assert!(session.handle.history().await.unwrap().iter().flat_map(|turn| &turn.items).any(|item| matches!(
        item, HistoryItem::Compaction { state: ActivityState::Completed, details: Some(d), .. }
            if d.reason == CompactionReason::Budget && !d.fallback && d.after < d.before
    )));
    session.handle.close().await.unwrap();
}

#[tokio::test]
async fn model_switch_and_restore_apply_output_limits_before_real_requests() {
    let requests = run_case(
        "model_switch_and_restore_apply_output_limits_before_real_requests",
        false,
    )
    .await;
    let Some(requests) = requests else { return };
    assert_eq!(requests.len(), 8);
    for request in &requests[..6] {
        assert_eq!(request["model"], "Team/Wide");
        assert_eq!(request["max_tokens"], 50_000);
        assert!(request.get("tools").is_some());
    }
    for request in &requests[6..] {
        assert_eq!(request["model"], "Team/Tight");
        assert!((1..=50_000).contains(&request["max_tokens"].as_u64().unwrap()));
        assert!(request.get("max_completion_tokens").is_none());
    }
    // 首任务和近期六条消息受保护，压缩后仍超过 14,000 的目标，必须降低输出。
    assert!(requests[7]["max_tokens"].as_u64().unwrap() < 50_000);
    assert!(requests[6].get("tools").is_none());
    assert!(requests[7].get("tools").is_some());
    assert!(requests[7]["messages"].to_string().contains(SUMMARY));
}

async fn run_case(name: &str, manual: bool) -> Option<Vec<Value>> {
    if let Some(root) = env::var_os("GOLDBOT_TEST_COMPACTION_DIR") {
        assert_eq!(env::var("LLM_PROVIDER").unwrap(), "deepseek");
        assert!(
            env::var("DEEPSEEK_BASE_URL")
                .unwrap()
                .starts_with("http://127.0.0.1:")
        );
        let root = Path::new(&root);
        if !manual {
            fs::create_dir_all(root.join("data")).unwrap();
            fs::write(
                root.join("data/models.toml"),
                r#"
                ["deepseek/Team/Wide"]
                context_window_tokens = 128000
                max_output_tokens = 50000
                ["deepseek/Team/Tight"]
                context_window_tokens = 64000
                max_output_tokens = 50000
                ["deepseek/Team/SmallOutput"]
                context_window_tokens = 64000
                max_output_tokens = 10000
                ["deepseek/Team/SoftCap"]
                context_window_tokens = 64000
                max_input_tokens = 53000
                max_output_tokens = 10000
                ["deepseek/Team/InputCap"]
                context_window_tokens = 64000
                max_input_tokens = 14000
                max_output_tokens = 10000
            "#,
            )
            .unwrap();
        }
        let mut config = CoreConfig::with_data_dir(root.join("data"));
        config.http_client = Some(HttpClient::builder().no_proxy().build().unwrap());
        let engine = CoreEngine::with_runtime(config, RuntimeHandle::current())
            .unwrap()
            .without_user_mcp();
        tokio::time::timeout(Duration::from_secs(30), async {
            if manual {
                exercise(&engine, root).await
            } else {
                exercise_model_switches(&engine, root).await
            }
        })
        .await
        .unwrap();
        engine.shutdown().await;
        return None;
    }
    // 独立进程避免继承用户凭据、代理和配置。所有模型调用都指向本机监听端口。
    let temp = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || serve(listener, manual));
    let mut child = Command::new(env::current_exe().unwrap());
    child.env_clear();
    #[cfg(windows)]
    child.env("SystemRoot", env::var_os("SystemRoot").unwrap());
    let status = child
        .args(["--exact", name])
        .current_dir(temp.path())
        .env("HOME", temp.path())
        .env("GOLDBOT_TEST_COMPACTION_DIR", temp.path())
        .env("GOLDBOT_MEMORY_DIR", temp.path().join("data"))
        .env("LLM_PROVIDER", "deepseek")
        .env("DEEPSEEK_API_KEY", "synthetic-key")
        .env("DEEPSEEK_BASE_URL", format!("http://{addr}"))
        .status()
        .unwrap();
    drop(TcpStream::connect(addr).unwrap());
    let requests = server.join().unwrap();
    assert!(status.success());
    Some(requests)
}

#[tokio::test]
async fn manual_compaction_preserves_context_and_meters_each_response() {
    let Some(requests) = run_case(
        "manual_compaction_preserves_context_and_meters_each_response",
        true,
    )
    .await
    else {
        return;
    };
    assert_eq!(requests.len(), 10);
    let input = &requests[6]["messages"];
    assert_eq!(input, &requests[7]["messages"]);
    assert_eq!(input, &requests[8]["messages"]);
    assert!(!input.to_string().contains(PRIVATE));
    let next = requests[9]["messages"].as_array().unwrap();
    assert_eq!(next[0]["role"], "system");
    assert_eq!(next[1]["content"], "检查目录 0");
    assert!(next[2]["content"].as_str().unwrap().contains(SUMMARY));
    let recent = &next[next.len() - 7..next.len() - 1];
    for (i, pair) in recent.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(pair[0]["content"], format!("检查目录 {}", i + 3));
        assert!(
            pair[1]["content"]
                .as_str()
                .unwrap()
                .starts_with(&format!("答复 {}，", i + 3))
        );
    }
}
