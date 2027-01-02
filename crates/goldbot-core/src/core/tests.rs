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
fn interactive_local_policy_decouples_hosted_runtime_from_acp_restrictions() {
    let local = SessionPolicy::interactive_local();
    let exec = local.to_execution_policy();
    assert_eq!(exec.project_scope, ProjectScope::GitRoot);
    assert!(exec.restrict_files);
    assert!(exec.allow_worker_model_override);
    assert_eq!(exec.mcp_source, McpSource::Local { allow_setup: false });
    assert!(local.to_host_profile().is_hosted());

    assert_eq!(exec.file_boundary, FileBoundaryPolicy::Standard);
    assert!(!exec.one_time_command_approval);
    assert!(!exec.plan_blocks_shell_and_undo);
    assert!(!local.reset_yolo_on_open);

    let desktop = SessionPolicy::desktop_interactive();
    let desktop_exec = desktop.to_execution_policy();
    assert_eq!(
        desktop_exec.file_boundary,
        FileBoundaryPolicy::ModeManagedExternal
    );
    assert!(desktop_exec.one_time_command_approval);
    assert!(desktop_exec.plan_blocks_shell_and_undo);
    assert!(desktop.reset_yolo_on_open);
    assert!(desktop_exec.restrict_files);

    for other in [
        SessionPolicy::terminal_local(false),
        SessionPolicy::headless(false),
        SessionPolicy::unattended_readonly(),
        SessionPolicy::acp_hosted(BTreeMap::new()),
    ] {
        assert_eq!(other.file_boundary, FileBoundaryPolicy::Standard);
        assert!(!other.one_time_command_approval);
        assert!(!other.plan_blocks_shell_and_undo);
        assert!(!other.reset_yolo_on_open);
    }

    let acp = SessionPolicy::acp_hosted(BTreeMap::new());
    let acp_exec = acp.to_execution_policy();
    assert_eq!(acp_exec.project_scope, ProjectScope::WorkspaceOnly);
    assert!(!acp_exec.allow_worker_model_override);
    assert_eq!(acp_exec.mcp_source, McpSource::HostProvided);
}

#[test]
fn orthogonal_policy_flags_control_plan_shell_and_tool_rules_independently() {
    use crate::agent::profile::ExecutionPolicy;

    let plan_strict = ExecutionPolicy {
        plan_blocks_shell_and_undo: true,
        ..ExecutionPolicy::INTERACTIVE_LOCAL
    };
    assert!(plan_strict.check_shell(AssistMode::Plan).is_err());
    assert!(plan_strict.check_shell(AssistMode::Off).is_ok());
    assert!(
        ExecutionPolicy::INTERACTIVE_LOCAL
            .check_shell(AssistMode::Plan)
            .is_ok()
    );

    // 仅开启 plan_blocks_shell_and_undo 时，计划模式移除 shell 工具但不追加外部文件描述。
    let mut plan_tools = crate::agent::protocol::tools(plan_strict, false);
    crate::agent::protocol::apply_file_rules(&mut plan_tools, plan_strict, AssistMode::Plan);
    assert!(
        !plan_tools
            .iter()
            .any(|t| t["function"]["name"] == crate::ToolName::SHELL)
    );
    let read_desc = plan_tools
        .iter()
        .find(|t| t["function"]["name"] == crate::ToolName::READ)
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(!read_desc.contains("outside the workspace"));

    // 仅开启 one_time_command_approval 时，Off 模式改写 shell 描述但不改变文件边界。
    let one_time = ExecutionPolicy {
        one_time_command_approval: true,
        ..ExecutionPolicy::INTERACTIVE_LOCAL
    };
    let mut off_tools = crate::agent::protocol::tools(one_time, false);
    crate::agent::protocol::apply_file_rules(&mut off_tools, one_time, AssistMode::Off);
    let shell_desc = off_tools
        .iter()
        .find(|t| t["function"]["name"] == crate::ToolName::SHELL)
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(shell_desc.contains("explicit one-time approval"));
    let read_desc = off_tools
        .iter()
        .find(|t| t["function"]["name"] == crate::ToolName::READ)
        .unwrap()["function"]["description"]
        .as_str()
        .unwrap();
    assert!(!read_desc.contains("For outside paths"));
}

#[tokio::test]
async fn reset_yolo_on_open_downgrades_yolo_independently_of_other_policy_flags() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine = CoreEngine::with_runtime(
        CoreConfig::with_data_dir(dir.path().join("data")),
        RuntimeHandle::current(),
    )
    .unwrap();

    // 仅开启 reset_yolo_on_open（保持 Standard 文件边界与普通命令策略）。
    let mut reset_policy = SessionPolicy::interactive_local();
    reset_policy.mcp = McpPolicy::Disabled;
    reset_policy.reset_yolo_on_open = true;

    let yolo_settings = SessionSettings {
        mode: AssistMode::Yolo,
        ..SessionSettings::defaults()
    };
    let opened = engine
        .create_session(
            OpenSessionRequest::interactive_local(&project)
                .with_policy(reset_policy.clone())
                .with_initial_settings(yolo_settings.clone()),
        )
        .await
        .unwrap();
    assert_eq!(opened.snapshot.settings.mode, AssistMode::Off);
    opened.handle.close().await.unwrap();

    // Plan 模式在 reset_yolo_on_open 下仍完整保留。
    let plan_settings = SessionSettings {
        mode: AssistMode::Plan,
        ..SessionSettings::defaults()
    };
    let plan_opened = engine
        .create_session(
            OpenSessionRequest::interactive_local(&project)
                .with_policy(reset_policy)
                .with_initial_settings(plan_settings),
        )
        .await
        .unwrap();
    assert_eq!(plan_opened.snapshot.settings.mode, AssistMode::Plan);
    plan_opened.handle.close().await.unwrap();

    // 未开启 reset_yolo_on_open 时保留显式 Yolo 初始设置。
    let mut keep_policy = SessionPolicy::interactive_local();
    keep_policy.mcp = McpPolicy::Disabled;
    let kept = engine
        .create_session(
            OpenSessionRequest::interactive_local(&project)
                .with_policy(keep_policy)
                .with_initial_settings(yolo_settings),
        )
        .await
        .unwrap();
    assert_eq!(kept.snapshot.settings.mode, AssistMode::Yolo);
    kept.handle.close().await.unwrap();
    engine.shutdown().await;
}

#[test]
fn approval_kind_maps_every_scope_to_clear_label() {
    let cases = [
        (
            ApprovalKind::ExternalFile {
                operation: ExternalFileOp::Read,
                target: PathBuf::from("ext/a.rs"),
                directory: PathBuf::from("ext"),
                write: false,
            },
            "读取此目录及子目录中的文件",
        ),
        (
            ApprovalKind::ExternalFile {
                operation: ExternalFileOp::Update,
                target: PathBuf::from("ext/a.rs"),
                directory: PathBuf::from("ext"),
                write: true,
            },
            "修改此目录及子目录中的文件",
        ),
        (ApprovalKind::WriteFile(PathBuf::from("a.rs")), "写入此文件"),
        (
            ApprovalKind::UpdateFile(PathBuf::from("a.rs")),
            "修改此文件",
        ),
        (
            ApprovalKind::ShellCommand {
                command: "cargo test".into(),
                cwd: Some(PathBuf::from("demo")),
                once_only: true,
            },
            "执行完全相同的命令",
        ),
        (
            ApprovalKind::VerificationCommand {
                command: "cargo check".into(),
                cwd: Some(PathBuf::from("demo")),
                once_only: false,
            },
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
        (ApprovalKind::SaveMemory("note".into()), "相同的记忆操作"),
    ];
    for (kind, expected) in cases {
        assert_eq!(kind.session_scope_label(), expected);
    }
}

#[test]
fn approval_kind_from_scope_preserves_command_metadata_and_external_file_op() {
    use crate::agent::approval::{ApprovalScope, CommandApproval};

    let cwd = PathBuf::from("workspace");
    let once = CommandApproval {
        cwd: cwd.clone(),
        once_only: true,
    };
    let reusable = CommandApproval {
        cwd: cwd.clone(),
        once_only: false,
    };

    assert_eq!(
        ApprovalKind::from_scope(&ApprovalScope::Shell("cargo test".into()), Some(&once)),
        ApprovalKind::ShellCommand {
            command: "cargo test".into(),
            cwd: Some(cwd.clone()),
            once_only: true,
        }
    );
    assert_eq!(
        ApprovalKind::from_scope(
            &ApprovalScope::Verification("cargo check".into()),
            Some(&reusable)
        ),
        ApprovalKind::VerificationCommand {
            command: "cargo check".into(),
            cwd: Some(cwd),
            once_only: false,
        }
    );
    assert_eq!(
        ApprovalKind::from_scope(&ApprovalScope::Shell("echo hi".into()), None),
        ApprovalKind::ShellCommand {
            command: "echo hi".into(),
            cwd: None,
            once_only: false,
        }
    );
    for op in [
        ExternalFileOp::Read,
        ExternalFileOp::Search,
        ExternalFileOp::Glob,
        ExternalFileOp::Write,
        ExternalFileOp::Update,
    ] {
        let scope = ApprovalScope::ExternalFile {
            operation: op,
            target: PathBuf::from("outside/file.txt"),
            directory: PathBuf::from("outside"),
            write: op.is_write(),
        };
        assert_eq!(
            ApprovalKind::from_scope(&scope, None),
            ApprovalKind::ExternalFile {
                operation: op,
                target: PathBuf::from("outside/file.txt"),
                directory: PathBuf::from("outside"),
                write: op.is_write(),
            }
        );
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
    crate::credentials::set_runtime_key("MINIMAX_API_KEY", "sk-minimax-runtime");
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
    crate::credentials::set_runtime_key("MINIMAX_API_KEY", "");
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
    let req = OpenSessionRequest::interactive_local(&root).with_initial_settings(SessionSettings {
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

#[test]
fn unattended_readonly_preset_enforces_plan_workspace_and_no_mcp() {
    let policy = SessionPolicy::unattended_readonly();
    let exec = policy.to_execution_policy();
    assert_eq!(exec.project_scope, ProjectScope::WorkspaceOnly);
    assert!(exec.restrict_files);
    assert!(!exec.allow_model_mode_change);
    assert!(!exec.allow_worker_model_override);
    assert_eq!(exec.mcp_source, McpSource::HostProvided);
    assert!(policy.non_interactive);
    assert!(!policy.explicit_yes);
    assert!(matches!(policy.mcp, McpPolicy::Disabled));

    let req = OpenSessionRequest::unattended_readonly(PathBuf::from("demo"));
    assert_eq!(
        req.initial_settings.as_ref().map(|s| s.mode),
        Some(crate::types::AssistMode::Plan)
    );
    assert!(req.policy.non_interactive);
    assert_eq!(req.policy.project_scope, ProjectScope::WorkspaceOnly);
    assert!(matches!(req.policy.mcp, McpPolicy::Disabled));
}

#[test]
fn file_diff_generates_unified_patch_and_line_stats() {
    let added = FileDiff {
        path: PathBuf::from("new.txt"),
        old_text: None,
        new_text: "first\nsecond\n".into(),
    };
    assert_eq!(added.line_stats(), Some((2, 0)));
    assert!(added.unified_diff().contains("+first"));

    let edited = FileDiff {
        path: PathBuf::from("edit.txt"),
        old_text: Some("a\nb\nc\n".into()),
        new_text: "a\nx\ny\nc\n".into(),
    };
    assert_eq!(edited.line_stats(), Some((2, 1)));
    let patch = edited.unified_diff();
    assert!(patch.contains("-b") && patch.contains("+x") && patch.contains("+y"));

    let unchanged = FileDiff {
        path: PathBuf::from("same.txt"),
        old_text: Some("keep\n".into()),
        new_text: "keep\n".into(),
    };
    assert_eq!(unchanged.line_stats(), Some((0, 0)));
    assert!(unchanged.unified_diff().is_empty());

    let huge = FileDiff {
        path: PathBuf::from("huge.txt"),
        old_text: None,
        new_text: "a".repeat(256 * 1024 + 1),
    };
    assert_eq!(huge.line_stats(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_discovery_failure_emits_structured_notice_kind() {
    assert_eq!(NoticeKind::default(), NoticeKind::General);

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("mcp.json"), "{").unwrap();
    std::fs::write(
        root.join("mcp_servers.json"),
        r#"{"broken":{"type":"remote","url":"private-invalid-url"}}"#,
    )
    .unwrap();

    let engine = CoreEngine::with_runtime(
        CoreConfig::with_data_dir(dir.path().join("data")),
        RuntimeHandle::current(),
    )
    .unwrap()
    .without_user_mcp();
    let req = OpenSessionRequest::interactive_local(&root).with_initial_settings(SessionSettings {
        mode: crate::types::AssistMode::Off,
        backend: LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap(),
    });
    let mut opened = engine.create_session(req).await.unwrap();

    let mut saw_config_notice = false;
    let mut consent = None;
    while let Ok(event) = opened.events.try_recv() {
        match event {
            CoreEvent::Notice {
                level: NoticeLevel::Warning,
                kind: NoticeKind::General,
                ..
            } => saw_config_notice = true,
            CoreEvent::McpConsentRequested(req) => consent = Some(req),
            _ => {}
        }
    }
    assert!(
        saw_config_notice,
        "无效配置告警应标记为 NoticeKind::General"
    );
    let consent = consent.expect("未信任项目 MCP 应先请求确认");
    opened
        .handle
        .respond_mcp_consent(consent.id, true, false)
        .await
        .unwrap();

    let mut saw_status = false;
    let mut saw_discovery_notice = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !(saw_status && saw_discovery_notice) {
        let event = tokio::time::timeout_at(deadline, opened.events.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            CoreEvent::McpStatusChanged(status) => {
                assert_eq!(status.failed, ["broken"]);
                saw_status = true;
            }
            CoreEvent::Notice {
                level: NoticeLevel::Warning,
                kind: NoticeKind::McpDiscoveryFailed,
                message,
            } => {
                assert!(message.contains("broken"));
                saw_discovery_notice = true;
            }
            _ => {}
        }
    }

    opened.handle.close().await.unwrap();
    engine.shutdown().await;
}

#[test]
fn model_display_names_are_consistent() {
    assert_eq!(
        crate::agent::provider::model_display_name("DeepSeek", "deepseek-flash"),
        "DeepSeek-V4.1-Flash"
    );
    assert_eq!(
        crate::agent::provider::model_display_name("DeepSeek", "deepseek-v4-pro"),
        "DeepSeek-V4-Pro"
    );
    assert_eq!(
        crate::agent::provider::model_display_name("GLM", "glm-5.4"),
        "glm-5.4"
    );
    let backend = LlmBackend::from_label("DeepSeek", "deepseek-flash").unwrap();
    assert_eq!(backend.display_name(), "DeepSeek-V4.1-Flash");
    let catalog = ModelCatalog::current();
    let flash = catalog
        .models
        .iter()
        .find(|m| m.id == "deepseek/deepseek-flash")
        .unwrap();
    assert_eq!(flash.display_name(), "DeepSeek-V4.1-Flash");
}

#[test]
fn external_codex_server_filter_distinguishes_imported_project_builtin_and_skipped() {
    let status = McpStatusSummary {
        ok: vec![
            ("imported".into(), 2),
            ("proj".into(), 1),
            ("builtin_minimax".into(), 3),
        ],
        failed: vec!["failed_local".into()],
        disabled: std::sync::Arc::new(BTreeSet::from(["disabled_local".into()])),
        project: std::sync::Arc::new(BTreeSet::from(["proj".into()])),
        builtin: std::sync::Arc::new(BTreeSet::from(["builtin_minimax".into()])),
        ..Default::default()
    };
    assert!(status.is_project_server_linked("proj"));
    assert!(!status.is_project_server_linked("imported"));

    let codex = vec![
        CodexServerInfo {
            name: "imported".into(),
            remote: false,
            enabled: true,
        },
        CodexServerInfo {
            name: "failed_local".into(),
            remote: false,
            enabled: true,
        },
        CodexServerInfo {
            name: "disabled_local".into(),
            remote: false,
            enabled: true,
        },
        CodexServerInfo {
            name: "remote_srv".into(),
            remote: true,
            enabled: true,
        },
        CodexServerInfo {
            name: "off_srv".into(),
            remote: false,
            enabled: false,
        },
        CodexServerInfo {
            name: "unloaded".into(),
            remote: false,
            enabled: true,
        },
        CodexServerInfo {
            name: "proj".into(),
            remote: false,
            enabled: true,
        },
        CodexServerInfo {
            name: "builtin_minimax".into(),
            remote: false,
            enabled: true,
        },
    ];
    let external: Vec<&str> = status
        .external_codex_servers(&codex)
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(
        external,
        [
            "remote_srv",
            "off_srv",
            "unloaded",
            "proj",
            "builtin_minimax"
        ]
    );
}

#[tokio::test]
async fn delete_session_cleans_up_new_and_legacy_auto_approval_files() {
    use crate::session::{HistoryEvent, SessionContext, TurnStatus};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let engine =
        CoreEngine::with_runtime(CoreConfig::with_data_dir(&data), RuntimeHandle::current())
            .unwrap();

    // 1. 通过 CoreEngine::delete_session 删除已提交会话，自动清理 session-modes 与旧 goldesk-modes。
    let saved = engine
        .inner
        .manager
        .create(project.clone(), SessionSettings::defaults())
        .unwrap();
    saved.begin_edit(vec![HistoryEvent::user("hello")]).unwrap();
    saved
        .finish(TurnStatus::Completed, SessionContext::default())
        .unwrap();
    let id = saved.id().to_owned();
    drop(saved);

    let mode_file = data.join("session-modes").join(format!("{id}.json"));
    let legacy = data.join("goldesk-modes").join(format!("{id}.json"));
    std::fs::create_dir_all(mode_file.parent().unwrap()).unwrap();
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&mode_file, br#"{"cwd":"x","additional_directories":[]}"#).unwrap();
    std::fs::write(&legacy, br#"{"cwd":"x","additional_directories":[]}"#).unwrap();
    assert!(mode_file.is_file());
    assert!(legacy.is_file());

    engine.delete_session(id.clone()).await.unwrap();
    assert!(!mode_file.exists());
    assert!(!legacy.exists());

    // 2. 通过活动句柄 SessionHandle::delete 删除会话，同样自动清理模式记录。
    let opened = engine
        .create_session(OpenSessionRequest::interactive_local(&project))
        .await
        .unwrap();
    let active_id = opened.handle.id().to_owned();
    let active_mode_file = data.join("session-modes").join(format!("{active_id}.json"));
    let active_legacy = data.join("goldesk-modes").join(format!("{active_id}.json"));
    std::fs::write(
        &active_mode_file,
        br#"{"cwd":"x","additional_directories":[]}"#,
    )
    .unwrap();
    std::fs::write(
        &active_legacy,
        br#"{"cwd":"x","additional_directories":[]}"#,
    )
    .unwrap();
    assert!(active_mode_file.is_file());
    assert!(active_legacy.is_file());
    opened.handle.delete().await.unwrap();
    assert!(!active_mode_file.exists());
    assert!(!active_legacy.exists());
}

#[test]
fn tool_call_record_preserves_structured_origin_and_falls_back_for_legacy_history() {
    use crate::session::HistoryEvent;
    use crate::types::ToolCategory;

    // 1. 结构化 MCP 工具即使标题不含 "MCP " 前缀，也能被准确识别并往返序列化。
    let event = HistoryEvent::pending_tool("custom_tool", ToolCategory::Read, "自定义标题".into())
        .with_origin(ToolOrigin::Mcp);
    let HistoryItem::ToolCall(record) = HistoryItem::from_event(&event) else {
        panic!("expected ToolCall");
    };
    assert_eq!(record.origin, ToolOrigin::Mcp);
    assert!(record.is_mcp());

    let roundtrip = HistoryItem::from_event(&record.to_history_event());
    let HistoryItem::ToolCall(parsed) = roundtrip else {
        panic!("expected ToolCall");
    };
    assert_eq!(parsed.origin, ToolOrigin::Mcp);
    assert!(parsed.is_mcp());

    // 2. 内置工具默认 Builtin，即使后续未显式写入 origin。
    let builtin = HistoryEvent::pending_tool("read", ToolCategory::Read, "读取 main.rs".into());
    let HistoryItem::ToolCall(builtin_record) = HistoryItem::from_event(&builtin) else {
        panic!("expected ToolCall");
    };
    assert_eq!(builtin_record.origin, ToolOrigin::Builtin);
    assert!(!builtin_record.is_mcp());

    // 3. 兼容旧会话 JSON 快照（缺少 origin 字段时仍安全回退识别旧版 MCP 记录）。
    let legacy_mcp: HistoryEvent = serde_json::from_value(serde_json::json!({
        "event": "tool",
        "toolCallId": "legacy-1",
        "title": "MCP docs / search",
        "status": "completed",
        "kind": "read"
    }))
    .unwrap();
    let HistoryItem::ToolCall(legacy_record) = HistoryItem::from_event(&legacy_mcp) else {
        panic!("expected ToolCall");
    };
    assert_eq!(legacy_record.origin, ToolOrigin::Mcp);
    assert!(legacy_record.is_mcp());
}

// 全程持锁：避免其他测试在请求完成前修改进程内 .env 凭据覆盖。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn core_event_failed_preserves_structured_llm_error_and_fallback_message() {
    use std::io::{Read, Write};

    use crate::agent::provider::{ENV_LOCK, LlmError};
    use crate::session::TurnStatus;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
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
            let body = r#"{"error":{"message":"Invalid API key provided"}}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\nx-request-id: req-core-401\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let workspace = dir.path().join("work");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let env_text = format!(
        "LLM_PROVIDER=glm\nBIGMODEL_API_KEY=test-key-123456\nBIGMODEL_CODING_BASE_URL=http://{addr}\n"
    );
    std::fs::write(data.join(".env"), env_text).unwrap();

    let mut config = CoreConfig::with_data_dir(&data).with_dot_env(true);
    config.http_client = Some(reqwest::Client::builder().no_proxy().build().unwrap());
    let engine = CoreEngine::with_runtime(config, RuntimeHandle::current()).unwrap();
    let mut opened = engine
        .create_session(OpenSessionRequest::interactive_local(workspace))
        .await
        .unwrap();

    opened.handle.submit_text("hello").await.unwrap();
    let mut failed = None;
    while let Some(event) = opened.events.recv().await {
        match event {
            CoreEvent::Failed { message, llm_error } => {
                failed = Some((message, llm_error));
            }
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, TurnStatus::Failed);
                break;
            }
            _ => {}
        }
    }
    let _ = server.join();
    engine.shutdown().await;
    // 清理进程内 .env 覆盖，避免污染同进程其余用例。
    let empty_env = dir.path().join("empty.env");
    std::fs::write(&empty_env, "").unwrap();
    crate::credentials::load_dotenv(&empty_env);

    let (message, llm_error) = failed.expect("应收到 CoreEvent::Failed");
    assert!(!message.is_empty(), "应保留字符串错误兜底文案");
    assert!(
        matches!(
            llm_error,
            Some(LlmError::InvalidCredential { ref provider, .. }) if provider == "GLM"
        ),
        "应透传结构化 LlmError，实际：{llm_error:?}"
    );
}

// 全程持锁：避免其他测试在请求完成前修改进程内 .env 凭据覆盖。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn interactive_session_streams_clean_answer_and_emits_transient_followup() {
    use std::io::{Read, Write};

    use crate::agent::provider::ENV_LOCK;
    use crate::core::history::HistoryItem;
    use crate::session::TurnStatus;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let sse_chunks = [
        "已完成重构",
        "。\n\n<goldbot_",
        "followup>帮我跑一下全量测试</gold",
        "bot_followup>\n",
    ];
    let server = std::thread::spawn(move || {
        // 服务两次请求：第一次交互式本地会话，第二次 ACP 宿主会话。
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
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
            let mut body = String::new();
            for piece in sse_chunks {
                let data = serde_json::json!({
                    "choices": [{"delta": {"content": piece}, "finish_reason": null}]
                });
                body.push_str(&format!("data: {data}\n\n"));
            }
            body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
            body.push_str("data: [DONE]\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let workspace = dir.path().join("work");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let env_text = format!(
        "LLM_PROVIDER=glm\nBIGMODEL_API_KEY=test-key-123456\nBIGMODEL_CODING_BASE_URL=http://{addr}\n"
    );
    std::fs::write(data.join(".env"), env_text).unwrap();

    let mut config = CoreConfig::with_data_dir(&data).with_dot_env(true);
    config.http_client = Some(reqwest::Client::builder().no_proxy().build().unwrap());
    let engine = CoreEngine::with_runtime(config, RuntimeHandle::current())
        .unwrap()
        .without_user_mcp();

    // 1. 交互式本地会话：剥离标签并下发 FollowUpSuggestion，历史保持干净。
    let mut req = OpenSessionRequest::interactive_local(&workspace);
    req.policy.mcp = McpPolicy::Disabled;
    let mut opened = engine.create_session(req).await.unwrap();
    let id = opened.handle.id().to_owned();
    opened.handle.submit_text("整理一下模块").await.unwrap();
    let mut streamed = String::new();
    let mut followup = None;
    while let Some(event) = opened.events.recv().await {
        match event {
            CoreEvent::HistoryAppended(HistoryItem::AssistantText { text }) => {
                assert!(!text.contains("<goldbot_followup>"));
                streamed.push_str(&text);
            }
            CoreEvent::FollowUpSuggestion(text) => followup = text,
            CoreEvent::TurnFinished {
                status,
                final_reply,
                ..
            } => {
                assert_eq!(status, TurnStatus::Completed);
                assert_eq!(final_reply.as_deref(), Some("已完成重构。"));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(streamed, "已完成重构。");
    assert_eq!(followup.as_deref(), Some("帮我跑一下全量测试"));

    // 持久化历史中不包含建议标签。
    let turns = opened.handle.history().await.unwrap();
    let assistant_texts: Vec<_> = turns
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|item| match item {
            HistoryItem::AssistantText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_texts, vec!["已完成重构。"]);

    // 清空上下文应主动清除建议。
    opened.handle.clear_context().await.unwrap();
    let mut cleared = false;
    while let Ok(event) = opened.events.try_recv() {
        if matches!(event, CoreEvent::FollowUpSuggestion(None)) {
            cleared = true;
        }
    }
    assert!(cleared);
    opened.handle.close().await.unwrap();

    // 重新打开会话只从磁盘回放历史，不恢复内存追问建议。
    let mut reopen_req = OpenSessionRequest::interactive_local(&workspace);
    reopen_req.policy.mcp = McpPolicy::Disabled;
    let mut reopened = engine.open_session(id, reopen_req).await.unwrap();
    assert!(reopened.events.try_recv().is_err());
    reopened.handle.close().await.unwrap();

    // 2. ACP 宿主关闭 suggest_followup，不下发追问建议。
    let mut acp_req = OpenSessionRequest::interactive_local(&workspace);
    acp_req.policy = SessionPolicy::acp_hosted(std::collections::BTreeMap::new());
    let mut acp_opened = engine.create_session(acp_req).await.unwrap();
    acp_opened.handle.submit_text("整理一下模块").await.unwrap();
    let mut acp_followup = None;
    while let Some(event) = acp_opened.events.recv().await {
        match event {
            CoreEvent::FollowUpSuggestion(text) => acp_followup = text,
            CoreEvent::TurnFinished { status, .. } => {
                assert_eq!(status, TurnStatus::Completed);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(acp_followup, None);

    let _ = server.join();
    engine.shutdown().await;
    let empty_env = dir.path().join("empty.env");
    std::fs::write(&empty_env, "").unwrap();
    crate::credentials::load_dotenv(&empty_env);
}

// 全程持锁：避免其他测试在请求与退出清理期间修改进程内 .env 或环境变量。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn core_engine_shutdown_cleans_only_own_debug_log_across_dotenv_and_isolated_dirs() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};

    use crate::session::TurnStatus;

    let _guard = crate::agent::provider::ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let prev_env = std::env::var_os("GOLDBOT_DEBUG_LOG");
    let dir = tempfile::tempdir().unwrap();
    let empty_env = dir.path().join("empty.env");
    std::fs::write(&empty_env, "").unwrap();

    struct CleanupGuard {
        prev_env: Option<std::ffi::OsString>,
        empty_env: std::path::PathBuf,
    }
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            crate::credentials::load_dotenv(&self.empty_env);
            unsafe {
                if let Some(val) = &self.prev_env {
                    std::env::set_var("GOLDBOT_DEBUG_LOG", val);
                } else {
                    std::env::remove_var("GOLDBOT_DEBUG_LOG");
                }
            }
        }
    }
    let _cleanup = CleanupGuard {
        prev_env,
        empty_env: empty_env.clone(),
    };

    unsafe {
        std::env::remove_var("GOLDBOT_DEBUG_LOG");
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            // 完整读取 HTTP 请求头与全部 Content-Length 请求体，避免未读缓冲区触发 Windows TCP RST。
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            let mut content_len = 0usize;
            while let Ok(n) = stream.read(&mut chunk) {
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
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"调试日志已写入\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Write);
        }
    });

    let data_a = dir.path().join("data_a");
    let data_b = dir.path().join("data_b");
    let workspace = dir.path().join("work");
    std::fs::create_dir_all(&data_a).unwrap();
    std::fs::create_dir_all(&data_b).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    // 1. 仅在 data_a/.env 中开启 GOLDBOT_DEBUG_LOG：写入与 shutdown 清理均归属 data_a，不误删 data_b。
    let env_text = format!(
        "LLM_PROVIDER=glm\nBIGMODEL_API_KEY=test-key-debug-log\nBIGMODEL_CODING_BASE_URL=http://{addr}\nGOLDBOT_DEBUG_LOG=1\n"
    );
    std::fs::write(data_a.join(".env"), env_text).unwrap();
    let sibling_log = data_b.join("llm_context.log");
    std::fs::write(&sibling_log, "keep-sibling").unwrap();

    let mut config_a = CoreConfig::with_data_dir(&data_a).with_dot_env(true);
    config_a.http_client = Some(reqwest::Client::builder().no_proxy().build().unwrap());
    let engine_a = CoreEngine::with_runtime(config_a, RuntimeHandle::current()).unwrap();
    let mut req = OpenSessionRequest::interactive_local(&workspace);
    req.policy.mcp = McpPolicy::Disabled;
    let mut opened = engine_a.create_session(req).await.unwrap();
    opened.handle.submit_text("验证隔离调试日志").await.unwrap();
    while let Some(event) = opened.events.recv().await {
        if let CoreEvent::TurnFinished { status, .. } = event {
            assert_eq!(status, TurnStatus::Completed);
            break;
        }
    }
    let _ = server.join();

    let log_a = data_a.join("llm_context.log");
    assert!(log_a.is_file(), "开启 .env 调试日志后应写入实例 data_dir");
    assert!(
        std::fs::read_to_string(&log_a)
            .unwrap()
            .contains("验证隔离调试日志")
    );

    engine_a.shutdown().await;
    assert!(
        !log_a.exists(),
        "CoreEngine::shutdown 应按 .env 开关清理本实例调试日志"
    );
    assert_eq!(
        std::fs::read_to_string(&sibling_log).unwrap(),
        "keep-sibling",
        "不应误删其他隔离数据目录中的调试日志"
    );

    // 2. 未启用 GOLDBOT_DEBUG_LOG 时，shutdown 不删除该目录中已有的同名文件。
    crate::credentials::load_dotenv(&empty_env);
    let data_c = dir.path().join("data_c");
    std::fs::create_dir_all(&data_c).unwrap();
    let log_c = data_c.join("llm_context.log");
    std::fs::write(&log_c, "manual-file").unwrap();
    let engine_c =
        CoreEngine::with_runtime(CoreConfig::with_data_dir(&data_c), RuntimeHandle::current())
            .unwrap();
    engine_c.shutdown().await;
    assert_eq!(std::fs::read_to_string(&log_c).unwrap(), "manual-file");
}
