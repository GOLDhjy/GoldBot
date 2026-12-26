use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use goldbot_core::{CoreConfig, CoreEngine, HttpClient};

const KEY: &str = "local-test-secret";
const WAIT: Duration = Duration::from_secs(5);

fn serve(listener: TcpListener) {
    let models = r#"{"data":[
        {"id":"mimo-v3-pro","images":true,"thinking":"toggle"},{"id":"mimo-v3-pro"},
        {"id":"mimo-v3-tts-voiceclone"},{"id":"mimo-v3-asr"},{"id":"mimo-v2.5-pro"},
        {"id":"other-model"},{"id":"mimo-invalid id"}
    ],"extra":"private-body"}"#;
    listener.set_nonblocking(true).unwrap();
    for (status, body) in [("200 OK", models), ("401 Unauthorized", "private-body")] {
        let start = Instant::now();
        let mut socket = loop {
            if let Ok((socket, _)) = listener.accept() {
                break socket;
            }
            assert!(start.elapsed() < WAIT, "模型列表请求超时");
            thread::sleep(Duration::from_millis(5));
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut lines = BufReader::new(&socket).lines().map(Result::unwrap);
        assert_eq!(lines.next().unwrap(), "GET /v1/models HTTP/1.1");
        let mut authorized = false;
        for line in lines.take_while(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                authorized = value.trim() == format!("Bearer {KEY}");
            }
        }
        assert!(authorized);
        write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
}

#[tokio::test]
async fn mimo_refresh_filters_models_and_keeps_the_last_good_cache() {
    // 两个独立进程只共享临时目录，避免读取本机密钥或把内存中的目录误当成磁盘缓存。
    let Some(dir) = env::var_os("GOLDBOT_TEST_REFRESH_DIR") else {
        let dir = tempfile::tempdir().unwrap();
        for phase in ["refresh", "reopen"] {
            let mut child = Command::new(env::current_exe().unwrap());
            child.env_clear();
            // Windows 套接字需要通过 SystemRoot 加载网络服务提供程序。
            #[cfg(windows)]
            child.env("SystemRoot", env::var_os("SystemRoot").unwrap());
            let status = child
                .args([
                    "--exact",
                    "mimo_refresh_filters_models_and_keeps_the_last_good_cache",
                ])
                .env("GOLDBOT_TEST_REFRESH_DIR", dir.path())
                .env("GOLDBOT_TEST_REFRESH_PHASE", phase)
                .status()
                .unwrap();
            assert!(status.success(), "{phase}");
        }
        return;
    };
    let dir = Path::new(&dir);
    let mut config = CoreConfig::with_data_dir(dir).with_dot_env(true);
    config.http_client = Some(HttpClient::builder().no_proxy().build().unwrap());
    let engine = CoreEngine::start(config).unwrap();
    if env::var("GOLDBOT_TEST_REFRESH_PHASE").unwrap() == "refresh" {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        engine
            .save_provider("Mimo", "mimo-v2.6-pro", &url, Some(KEY))
            .unwrap();
        let server = tokio::task::spawn_blocking(move || serve(listener));
        assert_eq!(engine.refresh_models("Mimo").await.unwrap(), 1);
        let cache = dir.join("mimo-models.json");
        let saved = fs::read_to_string(&cache).unwrap();
        assert!(!saved.contains(KEY) && !saved.contains("private-body"));
        let error = engine.refresh_models("Mimo").await.unwrap_err().to_string();
        assert!(error.contains("401") && !error.contains(KEY) && !error.contains("private-body"));
        assert!(fs::read_to_string(cache).unwrap() == saved);
        server.await.unwrap();
    }
    let catalog = engine.catalog();
    let discovered = catalog
        .models
        .iter()
        .find(|m| m.id == "mimo/mimo-v3-pro")
        .unwrap();
    assert!(
        discovered.configured
            && discovered.thought_levels.is_empty()
            && !discovered.supports_images
    );
    engine.shutdown().await;
}
