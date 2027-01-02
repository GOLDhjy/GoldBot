//! 隔离回环检查实际 HTTP 请求及最终项目文件。测试只在指定路径保存合成数据。
use super::*;

fn check_request(request: &Value, enabled: bool, writable: bool) {
    let names = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .filter(|name| name.starts_with("memory"))
        .collect::<Vec<_>>();
    let mut expected = vec![];
    if enabled {
        expected.push("memory_search");
    }
    if writable {
        expected.extend(["memory_add", "memory_update", "memory_invalidate"]);
    }
    assert_eq!(names, expected);
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert_eq!(system.contains("memory_search"), enabled);
    assert_eq!(system.contains("memory_update"), writable);
    assert!(!system.contains("MEMORY.md"));
    if !enabled {
        let body = request.to_string();
        for marker in [
            "memory_",
            "## Memory",
            "Project Memory",
            "MEMORY.md",
            "STORED_ONLY",
            "FORGED_PAYLOAD",
        ] {
            assert!(!body.contains(marker), "{marker}");
        }
        assert!(!system.to_lowercase().contains("memory"));
    }
}

async fn completed(events: &mut EventReceiver) {
    loop {
        match next_event(events).await {
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, TurnStatus::Completed);
                return;
            }
            CoreEvent::ApprovalRequested(_) | CoreEvent::Failed { .. } => panic!("意外审批或失败"),
            _ => {}
        }
    }
}

fn evidence(name: &str, value: &str) {
    if let Some(dir) = std::env::var_os("GOLDBOT_TEST_MEMORY_EVIDENCE") {
        let dir = PathBuf::from(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), value).unwrap();
    }
}

#[test]
fn memory_tools_follow_actual_wire_and_preserve_source_history() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let config = engine.project_configuration(&env.cwd).unwrap();
    block_on_non_tokio(async {
        let req = env.desktop_request(AssistMode::Yolo);
        let mut opened = engine.create_session(req.clone()).await.unwrap();
        let handle = &opened.handle;
        handle.submit_text("普通聊天应保留").await.unwrap();
        for forged in ["memory", "memory_add"] {
            let (stream, body) = model.accept();
            check_request(&body, false, false);
            evidence(
                &format!("off-{forged}.json"),
                &serde_json::to_string_pretty(&body).unwrap(),
            );
            MockModel::reply_tool(stream, forged, json!({"note":"FORGED_PAYLOAD"}));
        }
        let (stream, body) = model.accept();
        check_request(&body, false, false);
        MockModel::reply_text(stream, "未调用");
        completed(&mut opened.events).await;
        assert!(!env.data_dir.join("memory").exists());
        handle.set_use_memory(true).await.unwrap();
        let old = "模型目录从 models.dev 自动同步";
        handle.submit_text(format!("请记住：{old}")).await.unwrap();
        let (stream, body) = model.accept();
        check_request(&body, true, true);
        evidence("on-add.json", &serde_json::to_string_pretty(&body).unwrap());
        MockModel::reply_tool(stream, "memory_add", json!({"note":old}));
        let (stream, body) = model.accept();
        assert!(body.to_string().contains("已保存项目记忆"));
        MockModel::reply_text(stream, "已记录");
        completed(&mut opened.events).await;
        let usage = handle.snapshot().context_usage.unwrap();
        let sent = usage.last_request.unwrap();
        // 记忆规则、工具和回执仅按当次授权计入请求，普通会话不预加专用定义。
        assert!(sent.tool_definitions > usage.breakdown.tool_definitions);
        assert!(sent.system > usage.breakdown.system);
        assert!(sent.tool_results > 0);
        let original = config.memory_entries().unwrap().remove(0);
        config
            .check_memory_source(original.source.as_ref().unwrap())
            .unwrap();
        config.append_memory("STORED_ONLY 无关约定").unwrap();
        for (i, (input, query, op)) in [
            (
                "将模型目录从 models.dev 改为本地维护",
                "models.dev",
                "memory_update",
            ),
            ("停用：模型目录由本地维护", "本地维护", "memory_invalidate"),
        ]
        .into_iter()
        .enumerate()
        {
            handle.submit_text(input).await.unwrap();
            let (stream, body) = model.accept();
            check_request(&body, true, true);
            assert!(!body.to_string().contains("STORED_ONLY"));
            MockModel::reply_tool(stream, "memory_search", json!({"query":query}));
            let (stream, body) = model.accept();
            let receipt = body["messages"].as_array().unwrap().last().unwrap();
            let rows: Value = serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0].as_object().unwrap().len(), 2);
            assert!(rows[0]["note"].as_str().unwrap().contains(query));
            let mut args = json!({"id":rows[0]["id"]});
            if i == 0 {
                args["note"] = json!("模型目录由本地维护");
            }
            MockModel::reply_tool(stream, op, args);
            let (stream, body) = model.accept();
            evidence(
                &format!("{op}.json"),
                &serde_json::to_string_pretty(&body).unwrap(),
            );
            let receipt = body["messages"].as_array().unwrap().last().unwrap();
            assert!(
                receipt["content"].as_str().unwrap().contains("失效"),
                "{receipt}"
            );
            MockModel::reply_text(stream, "已处理");
            completed(&mut opened.events).await;
        }
        let entries = config.memory_entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert!(!entries[0].active && !entries[2].active);
        assert_eq!(entries[0].source, original.source);
        config
            .check_memory_source(entries[2].source.as_ref().unwrap())
            .unwrap();
        config.set_memory_active(&entries[2], true).unwrap();
        let path = config.memory_path_display();
        let raw = fs::read_to_string(&path).unwrap();
        evidence("saved.md", &raw);
        handle.set_use_memory(false).await.unwrap();
        let id = handle.id().to_owned();
        handle.close().await.unwrap();
        let mut reopened = engine.open_session(id, req).await.unwrap();
        assert!(!reopened.handle.snapshot().use_memory);
        reopened.handle.submit_text("继续工作").await.unwrap();
        let (stream, body) = model.accept();
        check_request(&body, false, false);
        assert!(body.to_string().contains("普通聊天应保留"));
        assert!(!body.to_string().contains("已标记项目记忆失效"));
        evidence(
            "reopened-off.json",
            &serde_json::to_string_pretty(&body).unwrap(),
        );
        MockModel::reply_text(stream, "继续");
        completed(&mut reopened.events).await;
        assert_eq!(raw, fs::read_to_string(&path).unwrap());
        reopened.handle.close().await.unwrap();
    });
}

#[test]
fn memory_approval_cannot_survive_disable_or_borrow_old_consent() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    let config = engine.project_configuration(&env.cwd).unwrap();
    block_on_non_tokio(async {
        let mut opened = engine
            .create_session(env.desktop_request(AssistMode::Off))
            .await
            .unwrap();
        let handle = &opened.handle;
        handle.set_use_memory(true).await.unwrap();
        let note = "默认使用中文回答";
        for step in 0..5 {
            if step == 4 {
                // 第四次的有效会话许可也不能跨越关闭和重开。
                handle.set_use_memory(false).await.unwrap();
                handle.set_use_memory(true).await.unwrap();
            }
            handle.submit_text(note).await.unwrap();
            let (stream, body) = model.accept();
            check_request(&body, true, true);
            MockModel::reply_tool(stream, "memory_add", json!({"note":note}));
            let approval = loop {
                match next_event(&mut opened.events).await {
                    CoreEvent::ApprovalRequested(req) => break req.id,
                    CoreEvent::TurnFinished { .. } | CoreEvent::Failed { .. } => panic!("缺少审批"),
                    _ => {}
                }
            };
            if step == 0 || step == 1 {
                handle.set_use_memory(false).await.unwrap();
                if step == 1 {
                    handle.set_use_memory(true).await.unwrap();
                }
            }
            let choice = if step == 2 || step == 4 {
                ApprovalDecision::RejectOnce
            } else {
                ApprovalDecision::AllowSession
            };
            handle.respond_approval(approval, choice).unwrap();
            let (stream, body) = model.accept();
            check_request(&body, step > 0, step > 0);
            if step <= 1 {
                assert!(!body.to_string().contains("授权已变更"));
            }
            MockModel::reply_text(stream, "结束");
            completed(&mut opened.events).await;
            if step == 0 {
                handle.set_use_memory(true).await.unwrap();
            }
            assert_eq!(
                config.memory_entries().unwrap().len(),
                usize::from(step >= 3)
            );
        }
        handle.set_use_memory(false).await.unwrap();
        handle.set_use_memory(true).await.unwrap();
        handle.set_mode(AssistMode::Plan).await.unwrap();
        handle.submit_text("计划模式检查").await.unwrap();
        let (stream, body) = model.accept();
        check_request(&body, true, false);
        MockModel::reply_tool(stream, "memory_search", json!({"query":"中文回答"}));
        let (stream, body) = model.accept();
        check_request(&body, true, false);
        let result = body["messages"].as_array().unwrap().last().unwrap();
        assert!(result["content"].as_str().unwrap().contains(note));
        MockModel::reply_tool(stream, "memory_add", json!({"note":"禁止写入"}));
        let (stream, body) = model.accept();
        check_request(&body, true, false);
        MockModel::reply_text(stream, "只读");
        completed(&mut opened.events).await;
        assert_eq!(config.memory_entries().unwrap().len(), 1);
        handle.close().await.unwrap();
    });
}

#[test]
fn memory_search_receipt_is_withdrawn_before_next_transport_attempt() {
    let model = MockModel::start();
    let env = EnvFixture::new(&model.base_url);
    let engine = env.engine();
    block_on_non_tokio(async {
        let mut req = env.desktop_request(AssistMode::Yolo);
        req.policy = SessionPolicy::terminal_local(false);
        req.policy.mcp = McpPolicy::Disabled;
        let mut opened = engine.create_session(req).await.unwrap();
        opened.handle.set_use_memory(true).await.unwrap();
        let config = engine.project_configuration(&env.cwd).unwrap();
        config.append_memory("STORED_ONLY 服务部署约定").unwrap();
        opened.handle.submit_text("检查服务部署约定").await.unwrap();
        let (stream, body) = model.accept();
        check_request(&body, true, true);
        MockModel::reply_tool(stream, "memory_search", json!({"query":"服务部署"}));
        let (mut stream, body) = model.accept();
        assert!(body.to_string().contains("STORED_ONLY"));
        assert_eq!(
            body["messages"].as_array().unwrap().last().unwrap()["role"],
            "tool"
        );
        opened.handle.set_use_memory(false).await.unwrap();
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        drop(stream);
        let (stream, body) = model.accept();
        check_request(&body, false, false);
        evidence(
            "retry-off.json",
            &serde_json::to_string_pretty(&body).unwrap(),
        );
        MockModel::reply_text(stream, "已停止");
        completed(&mut opened.events).await;
        let usage = opened.handle.snapshot().context_usage.unwrap();
        let sent = usage.last_request.unwrap();
        assert_eq!(sent.tool_calls, 0);
        assert_eq!(sent.tool_results, 0);
        assert_eq!(sent.tool_definitions, usage.breakdown.tool_definitions);
        opened.handle.close().await.unwrap();
    });
}
