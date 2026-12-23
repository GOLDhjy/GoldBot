//! 模拟真实命令在审批后分段写入两个管道，检查实时更新和最终回放。

use std::fs;

use serde_json::{Value, json};

use super::Client;

fn approve(c: &mut Client) -> Value {
    let call = c.update("tool_call");
    c.permission(&call, "allow");
    c.status(&call, "in_progress");
    call
}

fn text(update: &Value) -> &str {
    update["content"][0]["content"]["text"].as_str().unwrap()
}

#[test]
fn shell_streams_replaceable_snapshots_and_replays_only_the_final_result() {
    let mut c = Client::new();
    let id = c.agent_session("stream");
    let cwd = c.root.join("stream");
    // 等收到快照才放行下一步，避免依靠休眠时间判断流式输出。等待次数有上限。
    let command = if cfg!(windows) {
        r#"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::Out.WriteLine('开始')
for ($i=0; $i -lt 150 -and !(Test-Path gate1); $i++) { Start-Sleep -Milliseconds 40 }
[Console]::Error.WriteLine('诊断')
for ($i=0; $i -lt 150 -and !(Test-Path gate2); $i++) { Start-Sleep -Milliseconds 40 }
[Console]::Out.WriteLine('收尾')
exit 7"#
    } else {
        r#"echo 开始
for i in {1..150}; do test -f gate1 && break; sleep 0.04; done
echo 诊断 >&2
for i in {1..150}; do test -f gate2 && break; sleep 0.04; done
echo 收尾
exit 7"#
    };
    c.prompt(3, &id, "运行");
    c.tool("shell", json!({"command":command}));
    let call = approve(&mut c);
    let first = c.status(&call, "in_progress");
    assert_eq!(text(&first).trim(), "开始");
    fs::write(cwd.join("gate1"), "").unwrap();
    let second = c.status(&call, "in_progress");
    assert_eq!(text(&second).lines().collect::<Vec<_>>(), ["开始", "诊断"]);
    fs::write(cwd.join("gate2"), "").unwrap();
    let final_update = c.status(&call, "failed");
    let raw = &final_update["rawOutput"];
    assert_eq!(raw["exitCode"], 7);
    assert_eq!(raw["timedOut"], false);
    assert!(raw["durationMs"].as_u64().unwrap() > 0);
    for part in ["开始", "诊断", "收尾"] {
        assert_eq!(text(&final_update).matches(part).count(), 1);
    }
    let messages = c.answer("执行失败");
    let last = messages.as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    assert_eq!(last["content"].as_str().unwrap().matches("收尾").count(), 1);
    c.finished(3, "执行失败");

    let (_, replay) = c.reload(&id, &cwd);
    let updates: Vec<_> = replay
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0]["status"], "in_progress");
    assert_eq!(updates[1], &final_update);
}

#[test]
fn command_timeout_reports_partial_output_and_duration() {
    let mut c = Client::configured(None, &[("GOLDBOT_CMD_TIMEOUT", "2")]);
    let id = c.agent_session("timed");
    let command = if cfg!(windows) {
        "[Console]::Out.WriteLine('ready'); Start-Sleep -Seconds 12"
    } else {
        "echo ready; exec sleep 12"
    };
    c.prompt(3, &id, "运行");
    c.tool("shell", json!({"command":command}));
    let call = approve(&mut c);
    assert_eq!(text(&c.status(&call, "in_progress")).trim(), "ready");
    let result = c.status(&call, "failed");
    assert!(text(&result).contains("ready"));
    assert_eq!(result["rawOutput"]["exitCode"], -1);
    assert_eq!(result["rawOutput"]["timedOut"], true);
    assert!(result["rawOutput"]["durationMs"].as_u64().unwrap() >= 2000);
    c.answer("超时");
    c.finished(3, "超时");
}

#[test]
fn cancel_during_live_output_closes_the_call_before_another_turn() {
    let mut c = Client::new();
    let id = c.agent_session("cancel");
    let command = if cfg!(windows) {
        "[Console]::Out.WriteLine('ready'); Start-Sleep -Seconds 12"
    } else {
        "echo ready; exec sleep 12"
    };
    c.prompt(3, &id, "运行");
    c.tool("shell", json!({"command":command}));
    let call = approve(&mut c);
    assert_eq!(text(&c.status(&call, "in_progress")).trim(), "ready");
    c.cancel(&id);
    let result = c.status(&call, "failed");
    assert_eq!(result["rawOutput"]["interrupted"], true);
    assert!(result["rawOutput"]["exitCode"].is_null());
    assert!(result["rawOutput"]["durationMs"].as_u64().unwrap() > 0);
    assert_eq!(c.result(3)["stopReason"], "cancelled");
    c.prompt(4, &id, "继续");
    c.answer("已恢复");
    c.finished(4, "已恢复");
}

#[test]
fn verification_streams_outputs_with_the_same_command_metadata() {
    let mut c = Client::new();
    let id = c.agent_session("checks");
    let config = c.root.join("checks/.goldbot");
    fs::create_dir_all(&config).unwrap();
    let command = if cfg!(windows) {
        "[Console]::Out.WriteLine('checking'); Start-Sleep -Seconds 1; echo verified"
    } else {
        "echo checking; sleep 1; echo verified"
    };
    fs::write(
        config.join("verify.toml"),
        format!("commands = [\"{command}\"]"),
    )
    .unwrap();
    c.prompt(3, &id, "写入");
    c.tool("write", json!({"path":"note.txt","content":"ok"}));
    let edit = approve(&mut c);
    c.status(&edit, "completed");
    c.answer("完成");
    let check = approve(&mut c);
    assert_eq!(text(&c.status(&check, "in_progress")).trim(), "checking");
    let done = c.status(&check, "completed");
    assert!(text(&done).contains("verified"));
    assert_eq!(done["rawOutput"]["exitCode"], 0);
    assert_eq!(done["rawOutput"]["timedOut"], false);
    assert!(done["rawOutput"]["durationMs"].as_u64().unwrap() >= 900);
    let response = c.update("agent_message_chunk");
    assert!(
        response["content"]["text"]
            .as_str()
            .unwrap()
            .contains("自动验证通过")
    );
    assert_eq!(c.result(3)["stopReason"], "end_turn");
}
