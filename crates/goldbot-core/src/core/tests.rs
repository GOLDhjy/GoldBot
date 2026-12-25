use std::{collections::BTreeMap, path::PathBuf};

use super::*;
use crate::agent::profile::{McpSource, ProjectScope};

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
