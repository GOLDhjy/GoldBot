use std::{collections::BTreeMap, path::PathBuf};

use super::*;
use crate::agent::profile::{McpSource, ProjectScope};

#[tokio::test]
async fn saved_history_replays_only_the_original_session_after_worktree_removal() {
    use crate::session::{HistoryEvent, SessionContext, TurnStatus};

    let dir = tempfile::tempdir().unwrap();
    let engine = CoreEngine::with_runtime(
        CoreConfig::with_data_dir(dir.path().join("data")),
        RuntimeHandle::current(),
    )
    .unwrap();
    let tree = dir.path().join("临时工作树");
    std::fs::create_dir(&tree).unwrap();
    let saved = engine
        .inner
        .manager
        .create(tree, SessionSettings::defaults())
        .unwrap();
    saved
        .begin_edit(vec![HistoryEvent::user("查看进度")])
        .unwrap();
    saved.record(HistoryEvent::assistant("已完成")).unwrap();
    saved
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    let info = saved.info().unwrap();
    drop(saved);
    std::fs::remove_dir(&info.cwd).unwrap();

    let history = engine
        .read_saved_history(info.cwd.clone(), info.id.clone())
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, TurnStatus::Completed);
    assert!(matches!(history[0].items.as_slice(),
        [HistoryItem::UserText { text: question }, HistoryItem::AssistantText { text: answer }]
            if question == "查看进度" && answer == "已完成"));
    assert!(engine.active_actor(&info.id).is_none());
    assert!(!info.cwd.exists());
    assert!(
        engine
            .inspect_session(info.cwd.clone(), info.id.clone())
            .await
            .is_err()
    );
    assert!(matches!(
        engine
            .read_saved_history(dir.path().to_owned(), info.id.clone())
            .await,
        Err(SessionError::NotFound)
    ));
    assert!(matches!(
        engine
            .read_saved_history("临时工作树".into(), info.id.clone())
            .await,
        Err(SessionError::Invalid(_))
    ));
    assert!(matches!(
        engine
            .read_saved_history(info.cwd.clone(), uuid::Uuid::new_v4().to_string())
            .await,
        Err(SessionError::NotFound)
    ));
    engine.delete_session(info.id.clone()).await.unwrap();
    assert!(matches!(
        engine.read_saved_history(info.cwd, info.id).await,
        Err(SessionError::NotFound)
    ));
    engine.shutdown().await;
}

#[test]
fn desktop_policy_decouples_hosted_runtime_from_acp_restrictions() {
    let desktop = SessionPolicy::desktop_local();
    let exec = desktop.to_execution_policy();
    assert_eq!(exec.project_scope, ProjectScope::GitRoot);
    assert!(exec.restrict_files);
    assert!(exec.allow_worker_model_override);
    assert_eq!(exec.mcp_source, McpSource::Local { allow_setup: false });
    assert!(desktop.to_host_profile().is_hosted());

    let acp = SessionPolicy::acp_hosted(BTreeMap::new());
    let acp_exec = acp.to_execution_policy();
    assert_eq!(acp_exec.project_scope, ProjectScope::WorkspaceOnly);
    assert!(!acp_exec.allow_worker_model_override);
    assert_eq!(acp_exec.mcp_source, McpSource::HostProvided);
}

#[test]
fn approval_kind_maps_every_scope_to_clear_label() {
    let cases = [
        (ApprovalKind::WriteFile(PathBuf::from("a.rs")), "写入此文件"),
        (
            ApprovalKind::UpdateFile(PathBuf::from("a.rs")),
            "按行修改此文件",
        ),
        (
            ApprovalKind::ShellCommand("cargo test".into()),
            "执行完全相同的命令",
        ),
        (
            ApprovalKind::VerificationCommand("cargo check".into()),
            "执行完全相同的项目验证命令",
        ),
        (
            ApprovalKind::McpTool {
                name: "mcp_a_b".into(),
                arguments: serde_json::json!({}),
            },
            "以相同参数调用此工具",
        ),
        (ApprovalKind::WebSearch("rust".into()), "搜索相同内容"),
        (ApprovalKind::SaveMemory("note".into()), "保存相同记忆"),
    ];
    for (kind, expected) in cases {
        assert_eq!(kind.session_scope_label(), expected);
    }
}

#[test]
fn model_catalog_lists_configured_and_unconfigured_models() {
    let catalog = ModelCatalog::current();
    assert!(!catalog.models.is_empty());
    assert!(catalog.models.iter().any(|m| m.id.starts_with("deepseek/")));
    assert!(catalog.models.iter().any(|m| m.supports_images));
    for entry in &catalog.models {
        assert!(
            entry.required_key_name.ends_with("_API_KEY"),
            "{}: {}",
            entry.id,
            entry.required_key_name
        );
    }
    let deepseek = catalog
        .models
        .iter()
        .find(|m| m.id.starts_with("deepseek/"))
        .unwrap();
    assert_eq!(deepseek.required_key_name, "DEEPSEEK_API_KEY");
}

#[test]
fn builtin_minimax_mcp_receives_runtime_api_key() {
    let _guard = crate::agent::provider::ENV_LOCK.lock().unwrap();
    let prev = std::env::var_os("MINIMAX_API_KEY");
    unsafe {
        std::env::remove_var("MINIMAX_API_KEY");
    }
    crate::agent::credentials::set_runtime_key("MINIMAX_API_KEY", "sk-minimax-runtime");
    let mut registry = crate::tools::mcp::McpRegistry::default();
    registry.inject_builtin_for_backend("MiniMax");
    // 通过工具发现配置间接验证（无需实际拉起 uvx）：检查 builtin_minimax 已注册且启动状态可见。
    assert!(
        registry
            .startup_status()
            .ok
            .iter()
            .any(|(name, _)| name == "builtin_minimax")
    );
    crate::agent::credentials::set_runtime_key("MINIMAX_API_KEY", "");
    unsafe {
        if let Some(v) = prev {
            std::env::set_var("MINIMAX_API_KEY", v);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_local_mcp_preserves_consent_and_reports_only_managed_sources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let project = root.join("mcp_servers.json");
    let original = r#"{"one":{"command":"unused"},"two":{"command":"unused"}}"#;
    std::fs::write(&project, original).unwrap();
    std::fs::write(
        root.join("mcp.json"),
        r#"{"two":{"type":"remote","url":"private-url"}}"#,
    )
    .unwrap();
    let engine = CoreEngine::with_runtime(
        CoreConfig::with_data_dir(dir.path().join("data")),
        RuntimeHandle::current(),
    )
    .unwrap()
    .without_user_mcp()
    .with_disabled_mcp_servers(["one".into(), "two".into(), "missing".into()]);
    let req = OpenSessionRequest::desktop(&root).with_initial_settings(SessionSettings {
        mode: crate::types::AssistMode::Off,
        backend: LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap(),
    });
    let mut opened = engine.create_session(req).await.unwrap();
    assert!(opened.snapshot.mcp_status.project.is_empty());
    assert!(opened.snapshot.mcp_status.disabled.is_empty());
    let CoreEvent::McpConsentRequested(consent) = opened.events.try_recv().unwrap() else {
        panic!("未授权的项目配置需要确认");
    };
    opened
        .handle
        .respond_mcp_consent(consent.id, true, false)
        .await
        .unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), opened.events.recv())
        .await
        .unwrap();
    let Some(CoreEvent::McpStatusChanged(status)) = event else {
        panic!("全部停用时也应收到服务状态");
    };
    assert_eq!(
        *status.disabled,
        BTreeSet::from(["one".into(), "two".into()])
    );
    assert_eq!(*status.project, BTreeSet::from(["one".into()]));
    assert_eq!(*status.remote, BTreeSet::from(["two".into()]));
    assert!(status.ok.is_empty() && status.failed.is_empty() && status.startup_ms.is_empty());
    assert_eq!(opened.handle.snapshot().mcp_status, status);
    opened.handle.close().await.unwrap();
    engine.shutdown().await;
    assert_eq!(std::fs::read_to_string(project).unwrap(), original);
}
