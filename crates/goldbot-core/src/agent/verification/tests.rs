use std::fs;

use super::*;

fn draft(text: &str) -> Run {
    Run {
        draft: text.into(),
        index: 0,
        interrupted: false,
    }
}

#[test]
fn inactive_rules_never_track_changes_or_hold_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".goldbot")).unwrap();
    for settings in [
        None,
        Some(""),
        Some("enabled = false\ncommands = ['disabled']"),
    ] {
        if let Some(settings) = settings {
            fs::write(root.join(".goldbot/verify.toml"), settings).unwrap();
        }
        let mut state = Verification::new(root);
        state.before_external(root);
        assert!(state.external.is_none());
        assert_eq!(state.external_depth, 0);
        fs::write(root.join("Cargo.toml"), "").unwrap();
        // 本轮新增的项目命令不能被同一任务加载执行。
        fs::write(root.join(".goldbot/verify.toml"), "commands = ['later']").unwrap();
        state.after_external(root);
        state.record_paths(vec!["src/main.rs".into(), "Cargo.toml".into()]);
        assert!(state.files.is_empty() && state.can_stream_answer());
        assert!(matches!(
            state.begin("done".into(), || panic!("不应复核磁盘")),
            StartOutcome::PassThrough(answer) if answer == "done"
        ));
    }
    assert!(Verification::new(root).tracks_changes());
}

#[test]
fn invalid_config_reports_only_after_edits_and_never_runs_commands() {
    let mut state = Verification::from_config(Err(anyhow::anyhow!("配置错误")));
    state.record_paths(vec!["target/build.rs".into(), ".git/f.rs".into()]);
    assert!(matches!(
        state.begin("done".into(), || panic!()),
        StartOutcome::PassThrough(_)
    ));
    state.record_paths(vec!["README.md".into()]);
    assert!(matches!(
        state.begin("done".into(), || panic!()),
        StartOutcome::Skip { report, .. } if report.contains("配置错误")
    ));
    assert!(!state.is_running());
}

#[test]
fn explicit_checks_track_external_changes_and_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut state = Verification::test_configured(2);
    assert!(matches!(
        state.begin("done".into(), || panic!()),
        StartOutcome::PassThrough(_)
    ));
    state.before_external(root);
    fs::write(root.join("note.txt"), "changed").unwrap();
    // 主代理的 MCP 调用嵌在后台子任务期间，不能冲掉最初的文件快照。
    state.before_external(root);
    state.after_external(root);
    assert!(state.external.is_some());
    state.after_external(root);
    assert!(state.files.contains(Path::new("note.txt")));
    assert!(!state.can_stream_answer());
    state.files.clear();
    state.before_external(root);
    fs::remove_file(root.join("note.txt")).unwrap();
    state.after_external(root);
    assert!(matches!(
        state.begin("done".into(), || false),
        StartOutcome::Started
    ));
}

#[test]
fn failed_check_requests_repair_then_only_delivers_new_draft() {
    let mut state = Verification::test_configured(2);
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
        let mut state = Verification::test_configured(limit);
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
