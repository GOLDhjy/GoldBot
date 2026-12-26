use goldbot_core::{CoreConfig, CoreEngine, SessionSettings};

// 保存配置会更新进程内的凭据表，单独运行以免影响其他会话测试。
#[test]
fn every_provider_accepts_custom_ids_and_keeps_presets_selectable() {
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
        assert!(saved.is_default && saved.configured);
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
