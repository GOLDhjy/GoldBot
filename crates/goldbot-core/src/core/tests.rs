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
}
