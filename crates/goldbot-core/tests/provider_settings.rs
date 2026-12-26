use std::sync::Mutex;

use goldbot_core::{CoreConfig, CoreEngine, SessionSettings};

// 保存配置会更新进程内的凭据表，models.toml 声明会替换进程内的通用供应商表；
// 两个测试串行运行以免互相影响。
static LOCK: Mutex<()> = Mutex::new(());

#[test]
fn every_provider_accepts_custom_ids_and_keeps_presets_selectable() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(dir.path())).unwrap();
    let url = "https://gateway.invalid/v1";
    let custom = "Team/Chat-V2:fast";
    let mut session = SessionSettings::defaults();
    let names: Vec<_> = engine
        .provider_settings()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert!(!names.is_empty());
    for name in names {
        let id = engine
            .save_provider(name, custom, url, Some("local-test-key"))
            .unwrap();
        assert_eq!(id, format!("{}/{custom}", name.to_ascii_lowercase()));
        let saved = engine
            .provider_settings()
            .into_iter()
            .find(|p| p.name == name)
            .unwrap();
        assert_eq!(saved.model, custom);
        assert!(saved.is_default && saved.configured && saved.editable);
        assert_eq!(saved.models[0], custom);
        let preset = saved.models.iter().find(|m| *m != custom).unwrap();
        session.set("model", &id).unwrap();
        session.check_ready().unwrap();
        let preset_id = engine.save_provider(name, preset, url, None).unwrap();
        session.set("model", &preset_id).unwrap();
        assert_eq!(session.backend.model_name(), preset);
        assert!(engine.save_provider(name, "bad id", url, None).is_err());
    }
}

#[test]
fn declared_providers_are_listed_read_only() {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("models.toml"),
        r#"
[providers."my-gateway"]
base_url = "https://gateway.invalid/v1"
api_key_env = "MY_GATEWAY_KEY"
models = ["model-a", "model-b"]
context_window_tokens = 32000
"#,
    )
    .unwrap();
    let engine = CoreEngine::start(CoreConfig::with_data_dir(dir.path())).unwrap();
    let list = engine.provider_settings();
    let gateway = list
        .iter()
        .find(|p| p.name == "my-gateway")
        .expect("models.toml 声明的供应商应出现在目录中");
    assert!(!gateway.editable && !gateway.can_refresh && !gateway.configured);
    assert!(!gateway.is_default);
    assert_eq!(gateway.base_url, "https://gateway.invalid/v1");
    assert_eq!(gateway.model, "model-a");
    assert_eq!(gateway.models, ["model-a", "model-b"]);
    assert!(
        list.iter()
            .filter(|p| p.name != "my-gateway")
            .all(|p| p.editable && p.can_refresh)
    );
    // 通用供应商没有环境变量表单，保存时明确指向 models.toml。
    let error = engine
        .save_provider(
            "my-gateway",
            "model-a",
            "https://gateway.invalid/v1",
            Some("k"),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("models.toml"), "{error}");
    assert!(!error.contains("my-gateway"), "错误不回显名称：{error}");
    // 内置供应商仍可保存，且通用供应商不影响它们。
    let id = engine
        .save_provider(
            "GLM",
            "glm-5.4",
            "https://open.bigmodel.cn/api/coding/paas/v4",
            Some("local-test-key"),
        )
        .unwrap();
    assert_eq!(id, "glm/glm-5.4");
    assert!(
        engine
            .provider_settings()
            .iter()
            .find(|p| p.name == "GLM")
            .unwrap()
            .is_default
    );
}
