use super::*;
use crate::agent::executor::{ShellExecResult, handle_shell_exec_result, process_llm_result};
use crate::agent::{
    events::EventSink,
    state::{AgentState, test_state},
};

fn configured(custom: bool, max_repairs: usize) -> Verification {
    Verification {
        config: Some(Config {
            commands: vec!["cargo check".into(), "cargo test".into()],
            custom_commands: custom,
            auto_detect_rust: !custom,
            max_repairs,
        }),
        ..Default::default()
    }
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
    assert!(matches!(
        advance(&mut state, draft("first"), 0, ""),
        Next::Check
    ));
    let run = state.run.take().unwrap();
    assert_eq!(run.index, 1);
    let Next::Repair { feedback, .. } = advance(&mut state, run, 101, "failure details") else {
        panic!("测试失败应回到模型");
    };
    for expected in ["cargo test", "101", "failure details", "src/lib.rs", "1/2"] {
        assert!(feedback.contains(expected));
    }
    assert!(!state.is_running());
    assert!(matches!(
        advance(&mut state, draft("fixed"), 0, ""),
        Next::Check
    ));
    let run = state.run.take().unwrap();
    let Next::Finish {
        draft,
        report,
        passed,
    } = advance(&mut state, run, 0, "")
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
                advance(&mut state, draft("draft"), 1, "error"),
                Next::Repair { .. }
            ));
        }
        let Next::Finish { passed, report, .. } =
            advance(&mut state, draft("final"), -1, "timeout")
        else {
            panic!("修复次数耗尽后应结束");
        };
        assert!(!passed);
        assert!(report.contains("timeout"));
        assert_eq!(state.repairs, limit);
    }
}

#[test]
fn custom_checks_require_confirmation_and_restart_at_first_command_after_repair() {
    let (_dir, mut app) = test_state();
    let mut events = std::collections::VecDeque::new();
    app.running = true;
    app.change_mode(&mut events, AssistMode::Yolo);
    app.verification = configured(true, 2);
    let result = |exit_code, changed_paths| ShellExecResult::Command {
        result: Ok(CommandResult {
            exit_code,
            output: "test diagnostic".into(),
            duration_ms: 1,
            timed_out: false,
            changed_paths,
        }),
    };
    // 即使命令失败，只要写过文件也要检查。
    handle_shell_exec_result(&mut app, &mut events, result(1, vec!["app.py".into()]));
    let respond = |app: &mut AgentState, events: &mut dyn EventSink| {
        process_llm_result(
            app,
            events,
            Ok((Message::assistant("draft"), Default::default())),
        );
    };
    respond(&mut app, &mut events);
    assert_eq!(app.pending_confirm.take().as_deref(), Some("cargo check"));
    assert!(!app.shell_task_running && !app.needs_agent_executor);
    handle_shell_exec_result(&mut app, &mut events, result(0, vec![]));
    assert_eq!(app.pending_confirm.take().as_deref(), Some("cargo test"));
    handle_shell_exec_result(
        &mut app,
        &mut events,
        result(1, vec!["generated.lock".into()]),
    );
    assert!(app.needs_agent_executor && app.final_summary.is_none());
    let feedback = &app.messages.last().unwrap().content;
    assert!(feedback.contains("test diagnostic") && feedback.contains("generated.lock"));
    respond(&mut app, &mut events);
    assert_eq!(app.pending_confirm.as_deref(), Some("cargo check"));
    decline_with_note(&mut app);
    assert!(!app.verification.is_running());
    assert!(app.verification.skipped.is_some());
}

#[test]
fn interrupted_command_does_not_launch_checks_or_repair_after_resume() {
    let (_dir, mut app) = test_state();
    let mut events = std::collections::VecDeque::new();
    app.verification = configured(false, 2);
    app.verification.run = Some(draft("stale"));
    app.verification.interrupt();
    app.running = true;
    on_result(&mut app, &mut events, Err("cancelled".into()));
    assert!(!app.verification.is_running());
    assert!(!app.needs_agent_executor && !app.shell_task_running);
    assert!(app.final_summary.is_none());
    assert_eq!(app.verification.repairs, 0);
}

#[test]
fn switching_session_to_plan_mid_turn_skips_next_verification_command() {
    let (_dir, mut app) = test_state();
    let mut events = std::collections::VecDeque::new();
    app.running = true;
    app.verification = configured(false, 1);
    app.verification.record_paths(vec!["src/lib.rs".into()]);
    // 直接更新会话真值，不调用 sync_session_settings，验证不再误读旧 assist_mode 影子字段。
    app.session
        .change(|settings| {
            settings.mode = AssistMode::Plan;
            Ok(())
        })
        .unwrap();
    super::before_finish(&mut app, &mut events, "done".into());
    assert!(!app.shell_task_running && app.pending_confirm.is_none());
    assert!(app.verification_failed);
}
