use super::*;
use crate::modsync::TempDir;
use serde_json::json;

#[test]
fn missing_switch_keys_default_to_true_like_go() {
    let settings = ModSyncEnvState::read_settings_str("{}");
    assert!(settings.join_required_mods, "缺键必须保持 true");
    assert!(settings.host_mod_sync_publish, "缺键必须保持 true");
    let explicit = ModSyncEnvState::read_settings_str(
        r#"{"joinRequiredModsCheck":false,"hostModSyncPublish":false}"#,
    );
    assert!(!explicit.join_required_mods);
    assert!(!explicit.host_mod_sync_publish);
    let nulled = ModSyncEnvState::read_settings_str(
        r#"{"joinRequiredModsCheck":null,"hostModSyncPublish":null}"#,
    );
    assert!(nulled.join_required_mods);
    assert!(nulled.host_mod_sync_publish);
}

#[test]
fn settings_round_trip_and_cache_paths_are_isolated() {
    let temp = TempDir::new().unwrap();
    let mut state = ModSyncEnvState::new(temp.path()).with_default_detection(false);
    state.settings_mut().instances.push(ModSyncInstance {
        name: "A/B".into(),
        loader: " forge ".into(),
        game_version: " 1.20.1 ".into(),
        mods_dir: " C:/game/mods ".into(),
    });
    state.settings_mut().active_instance = "A/B".into();
    state.save().unwrap();
    let mut loaded = ModSyncEnvState::new(temp.path()).with_default_detection(false);
    loaded.load().unwrap();
    let env = loaded.env();
    assert_eq!(env.loader, "forge");
    assert_eq!(env.game_version, "1.20.1");
    assert_eq!(env.mods_dir, "C:/game/mods");
    assert!(
        env.cache_file.ends_with("voxlink/modsync_cache.json")
            || env.cache_file.ends_with("voxlink\\modsync_cache.json")
    );
    assert_eq!(
        Path::new(&modsync_cache_file_for_dir(
            Some(temp.path()),
            "C:/game/mods",
            ""
        )),
        Path::new("C:/game/voxlink/modsync_cache.json")
    );
}

#[test]
fn detection_prefers_override_then_largest_isolated_instance() {
    let temp = TempDir::new().unwrap();
    let game = temp.path().join(".minecraft");
    let root_mods = game.join("mods");
    let small = game.join("versions/Small/mods");
    let large = game.join("versions/Large/mods");
    fs::create_dir_all(&root_mods).unwrap();
    fs::create_dir_all(&small).unwrap();
    fs::create_dir_all(&large).unwrap();
    fs::write(root_mods.join("root.jar"), b"x").unwrap();
    fs::write(small.join("small-fabric-mc1.20.1.jar"), b"x").unwrap();
    fs::write(large.join("large-neoforge-mc1.21.1.jar"), b"x").unwrap();
    fs::write(large.join("large2.jar"), b"x").unwrap();
    let candidates = vec![root_mods.clone()];
    let picked = detect_default_instance_with(&candidates, Some(large.to_str().unwrap())).unwrap();
    assert_eq!(Path::new(&picked.mods_dir), large);
    assert_eq!(picked.loader, "neoforge");
    assert_eq!(picked.game_version, "1.21.1");
    let picked = detect_default_instance_with(&candidates, None).unwrap();
    assert_eq!(Path::new(&picked.mods_dir), large);
    assert!(detect_default_instance_with(&[], None).is_none());
}

#[test]
fn version_inference_and_settings_view_match_go() {
    let temp = TempDir::new().unwrap();
    let version_json = temp.path().join("1.20.1.json");
    fs::write(
        &version_json,
        serde_json::to_vec(&json!({"libraries":[{"name":"net.fabricmc:intermediary:1.20.1"}]}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        infer_from_version_json(version_json),
        ("fabric".into(), "1.20.1".into())
    );
    assert_eq!(version_from_jar_name("forge-47.2.0.jar"), "");
    assert_eq!(version_from_jar_name("mod-mc1.20.1-fabric.jar"), "1.20.1");
    assert_eq!(neoforge_version_to_mc("21.1.72"), "1.21.1");
    assert!(version_better("1.21", "1.20.1"));
    let mut state = ModSyncEnvState::default().with_default_detection(false);
    state.apply_settings_view(ModSyncSettings {
        active_instance: "missing".into(),
        instances: vec![
            ModSyncInstance {
                name: " ".into(),
                loader: String::new(),
                game_version: String::new(),
                mods_dir: String::new(),
            },
            ModSyncInstance {
                name: " ok ".into(),
                loader: " fabric ".into(),
                game_version: " 1.20.1 ".into(),
                mods_dir: " /mods ".into(),
            },
        ],
        ..ModSyncSettings::default()
    });
    assert_eq!(state.settings().instances.len(), 1);
    assert_eq!(state.settings().instances[0].name, "ok");
    assert_eq!(state.settings().active_instance, "");
}
