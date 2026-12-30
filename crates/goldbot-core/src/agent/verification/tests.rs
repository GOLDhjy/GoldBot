use super::*;

fn configured(custom: bool, max_repairs: usize) -> Verification {
    Verification::test_configured(custom, max_repairs)
}

fn draft(text: &str) -> Run {
    Run {
        draft: text.into(),
        index: 0,
        interrupted: false,
    }
}

#[test]
fn only_relevant_changes_trigger_default_checks() {
    let root = Path::new(".");
    let mut state = configured(false, 2);
    assert!(!state.needs_checks(root));
    state.record_paths(vec![
        "README.md".into(),
        "target/build.rs".into(),
        ".git/f.rs".into(),
    ]);
    assert!(!state.needs_checks(root));
    assert_eq!(state.files.len(), 1);
    for path in [
        "crates/lib/src/lib.rs",
        "member/Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "rust-toolchain",
    ] {
        assert!(rust_input(Path::new(path)));
    }
    state.record_paths(vec!["src/main.rs".into()]);
    assert!(state.needs_checks(root));
    let mut custom = configured(true, 2);
    custom.record_paths(vec!["app.py".into()]);
    assert!(custom.needs_checks(root));
}

#[test]
fn external_tools_can_create_a_project_and_change_or_delete_inputs() {
    use std::fs;
    let root = std::env::temp_dir().join(format!(
        "goldbot-external-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let mut state = Verification::new(&root);
    state.before_external(&root);
    assert!(state.external.is_none());
    fs::write(root.join("Cargo.toml"), "").unwrap();
    state.after_external(&root);
    assert!(state.needs_checks(&root));
    state.before_external(&root);
    fs::write(root.join("lib.rs"), "pub fn f() {}").unwrap();
    // 主代理的 MCP 调用嵌在后台子任务期间，不能冲掉最初的文件快照。
    state.before_external(&root);
    state.after_external(&root);
    assert!(state.external.is_some());
    state.after_external(&root);
    assert!(state.files.contains(Path::new("lib.rs")));
    state.files.clear();
    state.before_external(&root);
    fs::remove_file(root.join("lib.rs")).unwrap();
    state.after_external(&root);
    assert!(state.needs_checks(&root));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_check_requests_repair_then_only_delivers_new_draft() {
    let mut state = configured(false, 2);
    state.record_paths(vec!["src/lib.rs".into()]);
    assert!(matches!(state.advance(draft("first"), 0, ""), Next::Check));
    let run = state.run.take().unwrap();
    assert_eq!(run.index, 1);
    let Next::Repair { feedback, .. } = state.advance(run, 101, "failure details") else {
        panic!("测试失败应回到模型");
    };
    for expected in ["cargo test", "101", "failure details", "src/lib.rs", "1/2"] {
        assert!(feedback.contains(expected));
    }
    assert!(!state.is_running());
    assert!(matches!(state.advance(draft("fixed"), 0, ""), Next::Check));
    let run = state.run.take().unwrap();
    let Next::Finish {
        draft,
        report,
        passed,
    } = state.advance(run, 0, "")
    else {
        panic!("最后一项通过后应结束");
    };
    assert!(passed);
    assert_eq!(draft, "fixed");
    assert!(report.contains("第 2 轮"));
}

#[test]
fn retry_budget_stops_after_initial_check_plus_repairs() {
    for limit in [0, 1, 2, 5] {
        let mut state = configured(false, limit);
        for _ in 0..limit {
            assert!(matches!(
                state.advance(draft("draft"), 1, "error"),
                Next::Repair { .. }
            ));
        }
        let Next::Finish { passed, report, .. } = state.advance(draft("final"), -1, "timeout")
        else {
            panic!("修复次数耗尽后应结束");
        };
        assert!(!passed);
        assert!(report.contains("timeout"));
        assert_eq!(state.repairs, limit);
    }
}
