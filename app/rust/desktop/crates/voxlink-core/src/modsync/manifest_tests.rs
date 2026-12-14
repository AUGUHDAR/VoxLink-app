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

#[tokio::test]
async fn manifest_queries_roots_dependencies_and_server_only() {
    let temp = TempDir::new().unwrap();
    let env = ModSyncEnv {
        loader: "fabric".into(),
        game_version: "1.20.1".into(),
        mods_dir: temp.path().to_string_lossy().into_owned(),
        cache_file: temp
            .path()
            .join("cache.json")
            .to_string_lossy()
            .into_owned(),
    };
    let root_version = file_version("Root");
    let client = FakeModrinth {
        versions: BTreeMap::from([("root".into(), root_version.clone())]),
        projects: BTreeMap::from([("Root".into(), json!({"id":"Root","client_side":"required"}))]),
        ..FakeModrinth::default()
    };
    let jar = temp.path().join("Root.jar");
    std::fs::write(&jar, b"abc").unwrap();
    assert_eq!(crate::modsync::sha1_file(&jar).unwrap().len(), 40);
    let root = build_both_manifests_with_client(
        &env,
        "state",
        ModSyncLocalScan {
            jars: vec![jar.to_string_lossy().into_owned()],
            hashes_by_jar: BTreeMap::from([(
                jar.to_string_lossy().into_owned(),
                crate::modsync::sha1_file(&jar).unwrap(),
            )]),
        },
        &client,
    )
    .await;
    assert_eq!(root.jar_count, Some(1));
    assert_eq!(root.required.as_ref().unwrap().mods.len(), 1);
    assert_eq!(root.required.as_ref().unwrap().mods[0].project_id, "Root");
    let requested = client.requested_projects.lock().unwrap();
    assert_eq!(&*requested, &["Root".to_owned()]);
    drop(requested);

    let server = json!({"client_side":"unsupported"});
    assert!(!is_client_required_root(Some(&server), "S"));
    assert!(is_server_only(Some(&server)));
    let legacy = json!({"environment":["server_only"]});
    assert!(is_server_only(Some(&legacy)));
    let dep_version =
        json!({"dependencies":[{"dependency_type":"required","project_id":"Dep"},"bad"]});
    assert_eq!(required_dep_ids(&dep_version), ["Dep"]);
    assert_eq!(
        compute_state_hash_from_hashes(vec!["b".into(), "a".into()]),
        compute_state_hash_from_hashes(vec!["a".into(), "b".into()])
    );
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
