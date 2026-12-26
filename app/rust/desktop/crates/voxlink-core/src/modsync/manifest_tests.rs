use super::*;
use crate::modsync::{ModSyncEntry, TempDir};
use serde_json::json;
use std::sync::Mutex;

#[derive(Default)]
struct FakeModrinth {
    versions: BTreeMap<String, Value>,
    projects: BTreeMap<String, Value>,
    requested_projects: Mutex<Vec<String>>,
}

impl ModSyncModrinthClient for FakeModrinth {
    fn versions_from_sha1<'a>(
        &'a self,
        _sha1_list: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async { self.versions.clone() })
    }

    fn projects_by_ids<'a>(
        &'a self,
        ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async move {
            self.requested_projects
                .lock()
                .unwrap()
                .extend(ids.iter().cloned());
            self.projects.clone()
        })
    }
}

fn file_version(project: &str) -> Value {
    json!({
        "project_id": project,
        "version_number": "1.0",
        "loaders": ["fabric"],
        "game_versions": ["1.20.1"],
        "dependencies": [],
        "files": [{"filename": format!("{project}.jar"), "primary": true, "url": format!("https://cdn.modrinth.com/{project}.jar"), "size": 3, "hashes": {"sha1": project, "sha512": ""}}]
    })
}

fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let size = data.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn fabric_jar(temp: &TempDir, file: &str, json: &str) -> (String, String) {
    let path = temp.path().join(file);
    std::fs::write(&path, stored_zip(&[("fabric.mod.json", json.as_bytes())])).unwrap();
    let sha1 = crate::modsync::sha1_file(&path).unwrap();
    (path.to_string_lossy().into_owned(), sha1)
}

fn env_for(temp: &TempDir) -> ModSyncEnv {
    ModSyncEnv {
        loader: "fabric".into(),
        game_version: "1.20.1".into(),
        mods_dir: temp.path().to_string_lossy().into_owned(),
        cache_file: temp
            .path()
            .join("cache.json")
            .to_string_lossy()
            .into_owned(),
    }
}

#[tokio::test]
async fn required_closure_comes_from_jar_metadata_not_mr() {
    let temp = TempDir::new().unwrap();
    let env = env_for(&temp);
    let (content_path, content_sha) = fabric_jar(
        &temp,
        "content.jar",
        r#"{"id":"contentmod","environment":"*","depends":{"libmod":"*","fabric-api":"*"}}"#,
    );
    let (lib_path, lib_sha) = fabric_jar(
        &temp,
        "lib.jar",
        r#"{"id":"libmod","environment":"*","depends":{"subdep":"*"}}"#,
    );
    let (sub_path, sub_sha) = fabric_jar(&temp, "sub.jar", r#"{"id":"subdep","environment":"*"}"#);
    let (hud_path, hud_sha) = fabric_jar(
        &temp,
        "hud.jar",
        r#"{"id":"hudmod","environment":"client"}"#,
    );
    let (srv_path, srv_sha) = fabric_jar(
        &temp,
        "srv.jar",
        r#"{"id":"serverutil","environment":"server"}"#,
    );
    let (opt_path, opt_sha) = fabric_jar(&temp, "jei.jar", r#"{"id":"jeimod","environment":"*"}"#);
    let (unknown_req_path, unknown_req_sha) = fabric_jar(
        &temp,
        "secretlib.jar",
        r#"{"id":"secretlib","name":"Secret Lib","environment":"*"}"#,
    );
    let (unknown_hud_path, unknown_hud_sha) = fabric_jar(
        &temp,
        "hudsecret.jar",
        r#"{"id":"hudsecret","environment":"client"}"#,
    );
    let (unknown_srv_path, unknown_srv_sha) = fabric_jar(
        &temp,
        "srvsecret.jar",
        r#"{"id":"srvsecret","environment":"server"}"#,
    );

    let jars = vec![
        content_path.clone(),
        lib_path.clone(),
        sub_path.clone(),
        hud_path.clone(),
        srv_path.clone(),
        opt_path.clone(),
        unknown_req_path.clone(),
        unknown_hud_path.clone(),
        unknown_srv_path.clone(),
    ];
    let hashes_by_jar = BTreeMap::from([
        (content_path, content_sha.clone()),
        (lib_path, lib_sha.clone()),
        (sub_path, sub_sha.clone()),
        (hud_path, hud_sha.clone()),
        (srv_path, srv_sha.clone()),
        (opt_path, opt_sha.clone()),
        (unknown_req_path, unknown_req_sha.clone()),
        (unknown_hud_path, unknown_hud_sha.clone()),
        (unknown_srv_path, unknown_srv_sha.clone()),
    ]);
    // MR 版本对象故意不带 dependencies（证明依赖闭包来自 jar 元数据而非 API）
    let client = FakeModrinth {
        versions: BTreeMap::from([
            (content_sha, file_version("Content")),
            (lib_sha, file_version("Lib")),
            (sub_sha, file_version("Sub")),
            (hud_sha, file_version("Hud")),
            (srv_sha, file_version("Srv")),
            (opt_sha, file_version("Opt")),
        ]),
        projects: BTreeMap::from([
            (
                "Content".into(),
                json!({"id":"Content","client_side":"required"}),
            ),
            ("Lib".into(), json!({"id":"Lib","client_side":"required"})),
            ("Sub".into(), json!({"id":"Sub","client_side":"required"})),
            ("Hud".into(), json!({"id":"Hud","client_side":"required"})),
            (
                "Srv".into(),
                json!({"id":"Srv","client_side":"unsupported"}),
            ),
            ("Opt".into(), json!({"id":"Opt","client_side":"optional"})),
        ]),
        ..FakeModrinth::default()
    };

    let root = build_both_manifests_with_client(
        &env,
        "state",
        ModSyncLocalScan {
            jars,
            hashes_by_jar,
        },
        &client,
    )
    .await;
    assert_eq!(root.jar_count, Some(9));

    let required = root.required.as_ref().unwrap();
    let required_ids: Vec<&str> = required
        .mods
        .iter()
        .map(|entry| entry.project_id.as_str())
        .collect();
    // Hud 虽 jar environment=client，仍入必装；Opt 的 jar environment=* 优先于 MR optional
    assert_eq!(required_ids, vec!["Content", "Lib", "Sub", "Hud", "Opt"]);
    let required_unknown: Vec<&str> = required
        .unknown_mods
        .as_ref()
        .unwrap()
        .iter()
        .map(|u| u.file_name.as_str())
        .collect();
    // 未知 jar 回退 jar environment：client 入必装，server 不入
    assert_eq!(required_unknown, vec!["secretlib.jar", "hudsecret.jar"]);

    let all = root.all.as_ref().unwrap();
    let all_ids: Vec<&str> = all
        .mods
        .iter()
        .map(|entry| entry.project_id.as_str())
        .collect();
    assert_eq!(all_ids, vec!["Content", "Hud", "Lib", "Opt", "Sub"]);
    let all_unknown: Vec<&str> = all
        .unknown_mods
        .as_ref()
        .unwrap()
        .iter()
        .map(|u| u.file_name.as_str())
        .collect();
    assert_eq!(
        all_unknown,
        vec!["secretlib.jar", "hudsecret.jar", "srvsecret.jar"]
    );

    let requested = client.requested_projects.lock().unwrap();
    assert_eq!(&*requested, &["Content", "Hud", "Lib", "Opt", "Srv", "Sub"]);
    drop(requested);
    assert_eq!(
        compute_state_hash_from_hashes(vec!["b".into(), "a".into()]),
        compute_state_hash_from_hashes(vec!["a".into(), "b".into()])
    );
}

#[tokio::test]
async fn mixed_loader_forces_connector_into_required() {
    let temp = TempDir::new().unwrap();
    let mut env = env_for(&temp);
    env.loader = "neoforge".into();
    env.game_version = "1.21.11".into();

    let fabric_path = temp.path().join("fabmod.jar");
    std::fs::write(
        &fabric_path,
        stored_zip(&[(
            "fabric.mod.json",
            br#"{"id":"fabmod","environment":"*"}"# as &[u8],
        )]),
    )
    .unwrap();
    let connector_path = temp.path().join("connector.jar");
    std::fs::write(
        &connector_path,
        stored_zip(&[(
            "META-INF/neoforge.mods.toml",
            b"[[mods]]\nmodId=\"connector\"\n[[dependencies.connector]]\nmodId=\"launchpad\"\ntype=\"required\"\nside=\"BOTH\"\n"
                as &[u8],
        )]),
    )
    .unwrap();
    let launchpad_path = temp.path().join("launchpad.jar");
    std::fs::write(
        &launchpad_path,
        stored_zip(&[(
            "META-INF/neoforge.mods.toml",
            b"[[mods]]\nmodId=\"launchpad\"\n" as &[u8],
        )]),
    )
    .unwrap();
    let other_path = temp.path().join("other.jar");
    std::fs::write(
        &other_path,
        stored_zip(&[(
            "META-INF/neoforge.mods.toml",
            b"[[mods]]\nmodId=\"othermod\"\n" as &[u8],
        )]),
    )
    .unwrap();

    let mut jars = Vec::new();
    let mut hashes_by_jar = BTreeMap::new();
    let mut sha1s = Vec::new();
    for path in [&fabric_path, &connector_path, &launchpad_path, &other_path] {
        let path = path.to_string_lossy().into_owned();
        let sha1 = crate::modsync::sha1_file(Path::new(&path)).unwrap();
        hashes_by_jar.insert(path.clone(), sha1.clone());
        jars.push(path);
        sha1s.push(sha1);
    }
    let client = FakeModrinth {
        versions: BTreeMap::from([
            (sha1s[0].clone(), file_version("FabMod")),
            (sha1s[1].clone(), file_version("Connector")),
            (sha1s[2].clone(), file_version("Launchpad")),
            (sha1s[3].clone(), file_version("Other")),
        ]),
        projects: BTreeMap::from([
            (
                "FabMod".into(),
                json!({"id":"FabMod","slug":"fabmod","client_side":"required"}),
            ),
            (
                "Connector".into(),
                json!({"id":"Connector","slug":"connector","client_side":"optional"}),
            ),
            (
                "Launchpad".into(),
                json!({"id":"Launchpad","slug":"launchpad","client_side":"optional"}),
            ),
            (
                "Other".into(),
                json!({"id":"Other","slug":"othermod","client_side":"optional"}),
            ),
        ]),
        ..FakeModrinth::default()
    };
    let root = build_both_manifests_with_client(
        &env,
        "state",
        ModSyncLocalScan {
            jars,
            hashes_by_jar,
        },
        &client,
    )
    .await;
    let required = root.required.as_ref().unwrap();
    let ids: Vec<&str> = required
        .mods
        .iter()
        .map(|entry| entry.project_id.as_str())
        .collect();
    // connector / launchpad 的 MR client_side 都是 optional，但混装（存在 Fabric 格式 jar）→ 强制必装
    assert_eq!(ids, vec!["FabMod", "Connector", "Launchpad"]);
    let all = root.all.as_ref().unwrap();
    let all_ids: Vec<&str> = all
        .mods
        .iter()
        .map(|entry| entry.project_id.as_str())
        .collect();
    assert_eq!(all_ids, vec!["Connector", "FabMod", "Launchpad", "Other"]);
}

#[tokio::test]
async fn disk_cache_round_trip_and_zero_hit_guards() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join("nested/cache.json");
    let env = ModSyncEnv {
        loader: "fabric".into(),
        game_version: "1.20.1".into(),
        mods_dir: temp.path().to_string_lossy().into_owned(),
        cache_file: file.to_string_lossy().into_owned(),
    };
    let mut root = ModSyncCacheRoot {
        required: Some(ModSyncScopeManifest::empty(&env)),
        all: Some(ModSyncScopeManifest::empty(&env)),
        jar_count: Some(1),
        ..ModSyncCacheRoot::default()
    };
    root.all.as_mut().unwrap().mods.push(ModSyncEntry {
        project_id: "P".into(),
        download_url: "https://cdn.modrinth.com/P.jar".into(),
        ..ModSyncEntry::default()
    });
    root.state_hash = "state-1".into();
    let serialized = serde_json::to_value(&root).unwrap();
    let serialized = serialized.as_object().cloned().unwrap();
    assert_eq!(serialized.get("jarCount"), Some(&json!(1)));
    assert_eq!(serialized.get("stateHash"), Some(&json!("state-1")));
    assert_eq!(serialized.get("gen"), Some(&json!(MODSYNC_CACHE_GEN)));
    let mut required = serialized.clone();
    required.insert(
        "required".into(),
        serde_json::to_value(ModSyncScopeManifest::empty(&env)).unwrap(),
    );
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, serde_json::to_vec(&json!(required)).unwrap()).unwrap();
    assert!(!Path::new(&format!("{}.tmp", env.cache_file)).exists());
    let hit = read_disk_cache(&env.cache_file, "state-1").unwrap();
    assert_eq!(hit.required.as_ref().unwrap().mods.len(), 0);
    assert_eq!(hit.all.as_ref().unwrap().mods.len(), 1);
    assert!(read_disk_cache(&env.cache_file, "state-2").is_none());

    // 旧代际缓存（无 gen / gen=1）必须被拒绝重建
    let mut legacy = required.clone();
    legacy.remove("gen");
    std::fs::write(&file, serde_json::to_vec(&json!(legacy)).unwrap()).unwrap();
    assert!(read_disk_cache(&env.cache_file, "state-1").is_none());
    legacy.insert("gen".into(), json!(1));
    std::fs::write(&file, serde_json::to_vec(&json!(legacy)).unwrap()).unwrap();
    assert!(read_disk_cache(&env.cache_file, "state-1").is_none());

    let empty = ModSyncCacheRoot {
        required: Some(ModSyncScopeManifest::empty(&env)),
        all: Some(ModSyncScopeManifest::empty(&env)),
        jar_count: Some(2),
        ..ModSyncCacheRoot::default()
    };
    let mut serialized_empty = serde_json::to_value(&empty).unwrap();
    let serialized_empty = serialized_empty.as_object_mut().unwrap();
    serialized_empty.insert(
        "required".into(),
        serde_json::to_value(ModSyncScopeManifest::empty(&env)).unwrap(),
    );
    serialized_empty.insert(
        "all".into(),
        serde_json::to_value(ModSyncScopeManifest::empty(&env)).unwrap(),
    );
    serialized_empty.insert("stateHash".into(), json!("empty-state"));
    assert!(serialized_empty.get("required").unwrap().is_object());
    std::fs::write(&file, serde_json::to_vec(&json!(serialized_empty)).unwrap()).unwrap();
    assert!(read_disk_cache(&env.cache_file, "empty-state").is_none());
    assert!(empty.has_zero_hit());
    std::fs::write(&file, "{").unwrap();
    assert!(read_disk_cache(&env.cache_file, "empty-state").is_none());
}

#[tokio::test]
async fn cache_memory_hit_skips_client_calls() {
    let temp = TempDir::new().unwrap();
    let env = ModSyncEnv {
        loader: "fabric".into(),
        game_version: "1.20.1".into(),
        mods_dir: temp.path().to_string_lossy().into_owned(),
        cache_file: String::new(),
    };
    let client = FakeModrinth::default();
    let mut cache = ModSyncManifestCache::default();
    let first = cache
        .ensure_cache_with_scan(&env, "same", ModSyncLocalScan::new(Vec::new()), &client)
        .await;
    let second = cache
        .ensure_cache_with_scan(&env, "same", ModSyncLocalScan::new(Vec::new()), &client)
        .await;
    assert_eq!(first, second);
    assert!(client.requested_projects.lock().unwrap().is_empty());
    assert_eq!(normalize_scope("all"), "all");
    assert_eq!(normalize_scope("ALL"), "required");
}
