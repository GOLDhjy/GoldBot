use std::{env, fs, net::TcpListener, path::Path, process::Command};

use goldbot_core::{CoreConfig, CoreEngine, HttpClient};

const MODELS_DEV_CACHE: &str = r#"{
  "providers": {
    "xiaomi": {
      "api": "https://api.xiaomimimo.com/v1",
      "models": {
        "mimo-v2.6-pro": { "context_window_tokens": 100, "max_output_tokens": 5, "tool_call": true, "deprecated": true },
        "mimo-v3-pro": {
          "context_window_tokens": 512000,
          "max_output_tokens": 65536,
          "tool_call": true,
          "deprecated": false
        },
        "mimo-v3-tts": {
          "tool_call": false,
          "deprecated": false
        },
        "mimo-v2-old": {
          "tool_call": true,
          "deprecated": true
        }
      }
    }
  }
}"#;

#[tokio::test]
async fn offline_catalog_ignores_old_cache_and_preserves_manual_ids() {
    // 隔离真实环境、模拟重启，确保本地目录和手填 ID 均可用。
    let Some(dir) = env::var_os("GOLDBOT_TEST_CATALOG_DIR") else {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("models-dev.json"), MODELS_DEV_CACHE).unwrap();
        fs::write(
            dir.path().join(".env"),
            "LLM_PROVIDER=mimo\nMIMO_MODEL=Team/Next\nMIMO_MODELS=Team/Fast\n",
        )
        .unwrap();
        // 第一轮只加载旧缓存。后两轮分别叠加供应商、模型级、全局覆盖。
        for pass in 0..3 {
            let mut child = Command::new(env::current_exe().unwrap());
            child.env_clear();
            #[cfg(windows)]
            child.env("SystemRoot", env::var_os("SystemRoot").unwrap());
            if pass > 0 {
                child.env("MIMO_CONTEXT_WINDOW_TOKENS", "96000");
                fs::write(
                    dir.path().join("models.toml"),
                    "[\"mimo/mimo-v2-6-pro\"]\ncontext_window_tokens = 86000\n",
                )
                .unwrap();
            }
            if pass == 2 {
                child.env("GOLDBOT_CONTEXT_WINDOW_TOKENS", "64000");
            }
            let status = child
                .args([
                    "--exact",
                    "offline_catalog_ignores_old_cache_and_preserves_manual_ids",
                ])
                .env("GOLDBOT_TEST_CATALOG_DIR", dir.path())
                .env("GOLDBOT_TEST_CATALOG_PASS", pass.to_string())
                .status()
                .unwrap();
            assert!(status.success());
        }
        return;
    };
    let dir = Path::new(&dir);
    let (custom_window, known_window) =
        match env::var("GOLDBOT_TEST_CATALOG_PASS").unwrap().as_str() {
            "0" => (128_000, 1_048_576),
            "1" => (96_000, 86_000),
            "2" => (64_000, 64_000),
            _ => unreachable!(),
        };
    // 绑定后立即释放本地端口作为代理，确保意外网络请求也无法访问公网。
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{dead_port}")).unwrap();
    let mut config = CoreConfig::with_data_dir(dir).with_dot_env(true);
    config.http_client = Some(HttpClient::builder().proxy(proxy).build().unwrap());
    let engine = CoreEngine::start(config).unwrap();

    let catalog = engine.catalog();
    let model = catalog
        .models
        .iter()
        .find(|m| m.id == "mimo/mimo-v2.6-pro")
        .unwrap();
    assert!(model.supports_images && !model.is_deprecated());
    assert!(catalog.models.iter().any(|m| m.id == "mimo/Team/Fast"));
    assert!(!catalog.models.iter().any(|m| m.id == "mimo/mimo-v3-pro"));
    let settings = engine
        .provider_settings()
        .into_iter()
        .find(|p| p.name == "Mimo")
        .unwrap();
    assert_eq!(settings.model, "Team/Next");
    assert_eq!(
        fs::read_to_string(dir.join("models-dev.json")).unwrap(),
        MODELS_DEV_CACHE
    );
    let opened = engine
        .create_session(goldbot_core::OpenSessionRequest::interactive_local(dir))
        .await
        .unwrap();
    assert_eq!(opened.snapshot.context_usage.unwrap().size, custom_window);
    opened
        .handle
        .select_catalog_model("mimo/mimo-v2.6-pro", None)
        .await
        .unwrap();
    let id = opened.handle.id().to_owned();
    opened.handle.close().await.unwrap();
    let reopened = engine
        .open_session(id, goldbot_core::OpenSessionRequest::interactive_local(dir))
        .await
        .unwrap();
    assert_eq!(reopened.snapshot.context_usage.unwrap().size, known_window);
    reopened.handle.close().await.unwrap();
    engine.shutdown().await;
}
