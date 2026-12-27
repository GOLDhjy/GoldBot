use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

#[tokio::test]
async fn standalone_handshake_and_eof_use_only_json_rpc() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_goldbot-acp"))
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("GOLDBOT_MEMORY_DIR", home.path())
        .env("GOLDBOT_TASK", "协议进程不应执行终端任务")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}
    });
    timeout(Duration::from_secs(15), async {
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let line = output.next_line().await.unwrap().unwrap();
        let response: Value = serde_json::from_str(&line).expect("标准输出只能包含 JSON-RPC");
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], 1);
        let result = &response["result"];
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentInfo"]["name"], "goldbot");
        assert_eq!(result["agentInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        drop(input);
        assert!(output.next_line().await.unwrap().is_none());
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .expect("独立 ACP 进程未在规定时间内完成握手和退出");
    assert!(home.path().join(".env").is_file());
}
