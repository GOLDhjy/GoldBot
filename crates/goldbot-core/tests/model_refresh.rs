use std::{env, fs, net::TcpListener, path::Path, process::Command};

use goldbot_core::{CoreConfig, CoreEngine, HttpClient, ModelRefreshError};

const MODELS_DEV_CACHE: &str = r#"{
  "providers": {
    "xiaomi": {
      "api": "https://api.xiaomimimo.com/v1",
      "models": {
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
async fn mimo_uses_models_dev_cache_across_restarts_and_preserves_it_on_failed_refresh() {
    // 独立子进程只共享临时目录，验证重启后从 models-dev.json 恢复 MiMo 目录，
    // 且未配置密钥时刷新仍走 models.dev（不会要求 MIMO_API_KEY）并在失败时保留旧缓存。
    let Some(dir) = env::var_os("GOLDBOT_TEST_REFRESH_DIR") else {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("models-dev.json"), MODELS_DEV_CACHE).unwrap();
        let mut child = Command::new(env::current_exe().unwrap());
        child.env_clear();
        // Windows 套接字需要通过 SystemRoot 加载网络服务提供程序。
        #[cfg(windows)]
        child.env("SystemRoot", env::var_os("SystemRoot").unwrap());
        let status = child
            .args([
                "--exact",
                "mimo_uses_models_dev_cache_across_restarts_and_preserves_it_on_failed_refresh",
            ])
            .env("GOLDBOT_TEST_REFRESH_DIR", dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    };
    let dir = Path::new(&dir);
    // 绑定后立即释放本地端口作为代理，确保网络刷新立刻离线失败而不访问公网。
    let dead_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let proxy = reqwest::Proxy::all(format!("http://127.0.0.1:{dead_port}")).unwrap();
    let mut config = CoreConfig::with_data_dir(dir).with_dot_env(true);
    config.http_client = Some(HttpClient::builder().proxy(proxy).build().unwrap());
    let engine = CoreEngine::start(config).unwrap();

    let catalog = engine.catalog();
    let discovered = catalog
        .models
        .iter()
        .find(|m| m.id == "mimo/mimo-v3-pro")
        .expect("重启后应从 models-dev.json 恢复 MiMo 新模型");
    assert!(
        !discovered.configured
            && discovered.thought_levels.is_empty()
            && !discovered.supports_images
            && !discovered.is_deprecated()
    );
    assert!(
        !catalog.models.iter().any(|m| m.id == "mimo/mimo-v3-tts"),
        "不支持工具调用的模型不应追加"
    );
    assert!(
        !catalog.models.iter().any(|m| m.id == "mimo/mimo-v2-old"),
        "已废弃的模型不应追加"
    );

    let cache = dir.join("models-dev.json");
    let before = fs::read_to_string(&cache).unwrap();
    let error = engine.refresh_models("Mimo").await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<ModelRefreshError>(),
        Some(&ModelRefreshError::Network),
        "MiMo 与其余内置供应商一致走 models.dev，未配密钥也应返回网络错误：{error:#}"
    );
    assert_eq!(fs::read_to_string(&cache).unwrap(), before);
    assert!(
        engine
            .catalog()
            .models
            .iter()
            .any(|m| m.id == "mimo/mimo-v3-pro")
    );
    assert!(!dir.join("mimo-models.json").exists());

    let unsupported = engine.refresh_models("unknown").await.unwrap_err();
    assert_eq!(
        unsupported.downcast_ref::<ModelRefreshError>(),
        Some(&ModelRefreshError::Unsupported)
    );
    engine.shutdown().await;
}
