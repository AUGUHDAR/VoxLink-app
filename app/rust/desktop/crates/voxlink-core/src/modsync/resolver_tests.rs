use super::*;
use serde_json::json;

#[test]
fn quality_gate_and_candidate_match_go() {
    for (query, title, slug, want) in [
        (
            "sophisticatedbackpacks",
            "Evil Seagull",
            "evil-seagull",
            false,
        ),
        ("ironchestsforgemod269j", "Iron Chests", "iron-chests", true),
        ("sodium", "Sodium", "sodium", true),
        ("ab", "Anything", "ab", false),
        ("xaero", "Xaero's Minimap", "xaeros-minimap", true),
        ("", "Whatever", "whatever", false),
    ] {
        assert_eq!(accept_match(query, title, slug), want, "{query}")
    }
    let hits = vec![
        json!({"title":"Other","slug":"other"}),
        json!({"title":"Sodium","slug":"sodium"}),
    ];
    assert_eq!(
        jstr(pick_candidate(&hits, "sodium", "title").unwrap(), "slug"),
        "sodium"
    );
    assert!(pick_candidate(&[], "x", "title").is_none());
    let cf = vec![json!({"name":"Iron Chests","id":1})];
    assert!(pick_candidate(&cf, "iron chests", "name").is_some());
}

#[test]
fn resolver_pure_helpers_match_go() {
    assert_eq!(
        normalize_file_name("Sodium-Fabric-mc1.20.1-0.5.3.jar"),
        "sodium"
    );
    assert_eq!(
        normalize_file_name("Iron-Chests-Mod-1.20.1.jar"),
        "ironchestsmod"
    );
    assert_eq!(strip_jar("x.y.jar"), "x.y");
    assert_eq!(strip_jar(".jar"), ".jar");
    assert_eq!(key_of(&ModSyncEntry::from_file_name("a.jar")), "file:a.jar");
    let mut known = ModSyncEntry::new();
    known.project_id = "P".into();
    assert_eq!(key_of(&known), "id:P");
    assert_eq!(
        required_project_ids(&json!({"dependencies":[
            {"dependency_type":"required","project_id":"P1"},
            {"dependency_type":"REQUIRED","project_id":"P2"},
            {"dependency_type":"optional","project_id":"P3"},
            {"dependency_type":"required","project_id":""}
        ]})),
        ["P1", "P2"]
    );
    assert_eq!(MODSYNC_RESOLVE_POOL_SIZE, 6);
    assert_eq!(MODSYNC_MAX_PER_MINUTE, 240);
    assert_eq!(MODSYNC_MAX_NET_FAILURES, 16);
    assert_eq!(MODSYNC_MAX_DEP_ADD, 24);
    assert_eq!(MODSYNC_MAX_RESOLVE_DEP_DEPTH, 2);
    assert_eq!(
        session_key(&[
            ModSyncEntry::from_file_name("b.jar"),
            ModSyncEntry::from_file_name("a.jar")
        ]),
        session_key(&[
            ModSyncEntry::from_file_name("a.jar"),
            ModSyncEntry::from_file_name("b.jar")
        ])
    );
}

#[tokio::test]
async fn local_mr_resolution_adds_required_dependency_once() {
    use crate::modsync::test_support::{MockResponse, MockServer};

    let server = MockServer::start(vec![
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"id":"Dep","title":"Dependency","slug":"dependency"})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!([{
            "project_id":"Root", "version_number":"1.0", "loaders":["fabric"], "game_versions":["1.20.1"],
            "dependencies":[{"dependency_type":"required","project_id":"Dep"}],
            "files":[{"filename":"root.jar","primary":true,"url":"https://cdn.modrinth.com/root.jar","size":3,"hashes":{"sha1":"r","sha512":"s"}}]
        }])).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!([{
            "project_id":"Dep", "version_number":"2.0", "loaders":["fabric"], "game_versions":["1.20.1"], "dependencies":[],
            "files":[{"filename":"dep.jar","primary":true,"url":"https://cdn.modrinth.com/dep.jar","size":3,"hashes":{"sha1":"d","sha512":"t"}}]
        }])).unwrap() },
    ]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let env = ModSyncEnv::new("fabric", "1.20.1")
        .with_mods_dir(temp.path().to_string_lossy())
        .with_modrinth_api_urls(vec![server.url.clone()])
        .with_curseforge_base_url("http://127.0.0.1:1");
    let mut entry = ModSyncEntry::new();
    entry.project_id = "Root".into();
    entry.title = "Root".into();
    entry.icon_url = "https://example.com/root.png".into();
    entry.file_name = "Root.jar".into();
    let outcome = resolve_with_known(&[entry.clone()], &[], env.clone())
        .await
        .unwrap();
    assert_eq!(outcome.network_failures, 1);
    assert_eq!(outcome.resolved.len(), 1);
    let mut required_hit = ResolvedMod::mr(
        outcome.resolved[0].entry.clone(),
        vec!["Dep".into()],
        Vec::new(),
    );
    required_hit.bucket = MODSYNC_BUCKET_DOWNLOADABLE;
    let retry = MockServer::start(vec![
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"id":"Dep","title":"Dependency","slug":"dependency"})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!([{
            "project_id":"Dep", "version_number":"2.0", "loaders":["fabric"], "game_versions":["1.20.1"], "dependencies":[],
            "files":[{"filename":"dep.jar","primary":true,"url":"https://cdn.modrinth.com/dep.jar","size":3,"hashes":{"sha1":"d","sha512":"t"}}]
        }])).unwrap() },
    ]);
    let dep_env = ModSyncEnv::new("fabric", "1.20.1")
        .with_mods_dir(temp.path().to_string_lossy())
        .with_modrinth_api_urls(vec![retry.url.clone()]);
    let mut context = ResolveContext::new(&[], &[]);
    process_deps(&required_hit, &mut context, &dep_env, 1).await;
    assert_eq!(context.added, 1);
    assert_eq!(context.dependencies[0].entry.file_name, "dep.jar");
    assert_eq!(context.dependencies[0].bucket, MODSYNC_BUCKET_DOWNLOADABLE);
}

#[tokio::test]
async fn local_cf_fallback_and_network_retry_preserve_go_semantics() {
    use crate::modsync::test_support::{MockResponse, MockServer};

    let mr = MockServer::start(
        (0..3)
            .map(|_| MockResponse {
                status: 200,
                content_type: "application/json",
                body: br#"{"hits":[]}"#.to_vec(),
            })
            .collect(),
    );
    let cf = MockServer::start(vec![
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":[{"id":42,"name":"Iron Chests","slug":"iron-chests","latestFilesIndexes":[{"gameVersion":"1.20.1","modLoader":"1","fileId":"1001","releaseType":"1"}]}]})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":[{"id":42,"name":"Iron Chests","slug":"iron-chests","latestFilesIndexes":[{"gameVersion":"1.20.1","modLoader":"1","fileId":"1001","releaseType":"1"}]}]})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":{"fileId":1001,"fileName":"iron.jar","downloadUrl":"https://edge.forgecdn.net/files/1/1/iron.jar","fileLength":3,"dependencies":[],"hashes":[{"algo":"1","value":"cf"}]}})).unwrap() },
    ]);
    let env = ModSyncEnv::new("forge", "1.20.1")
        .with_modrinth_api_urls(vec![mr.url.clone()])
        .with_curseforge_base_url(cf.url.clone());
    let entry = ModSyncEntry::from_file_name("Iron-Chests-1.0.jar");
    let outcome = resolve_entries(&[entry], env).await.unwrap();
    assert_eq!(outcome.len(), 1);
    assert_eq!(outcome[0].found_on, "cf");
    assert_eq!(outcome[0].entry.file_name, "iron.jar");
    assert_eq!(outcome[0].entry.sha1, "cf");
    assert!(outcome[0].entry.sha512.is_empty());

    let retry = MockServer::start(vec![
        MockResponse { status: 500, content_type: "text/plain", body: b"error".to_vec() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!([{
            "project_id":"Root", "version_number":"1.0", "loaders":["fabric"], "game_versions":["1.20.1"], "dependencies":[],
            "files":[{"filename":"root.jar","primary":true,"url":"https://cdn.modrinth.com/root.jar","size":3,"hashes":{}}]
        }])).unwrap() },
    ]);
    let env = ModSyncEnv::new("fabric", "1.20.1").with_modrinth_api_urls(vec![retry.url.clone()]);
    let mut entry = ModSyncEntry::new();
    entry.project_id = "Root".into();
    entry.title = "Root".into();
    entry.icon_url = "icon".into();
    let outcome = resolve_with_known(&[entry], &[], env).await.unwrap();
    assert_eq!(outcome.network_failures, 1);
    assert_eq!(outcome.resolved.len(), 1);
}

#[test]
fn buckets_meta_and_local_coverage_match_go() {
    let mut incompatible = ModSyncEntry::from_file_name("missing.jar");
    assert_eq!(bucket_of(&incompatible, "mr"), MODSYNC_BUCKET_INCOMPATIBLE);
    incompatible.download_url = "https://example.com/a.jar".into();
    assert_eq!(bucket_of(&incompatible, "cf"), MODSYNC_BUCKET_DOWNLOADABLE);
    incompatible.download_url.clear();
    assert_eq!(bucket_of(&incompatible, "cf"), MODSYNC_BUCKET_NOT_FOUND);
    let temp = crate::modsync::TempDir::new().unwrap();
    std::fs::write(temp.path().join("Sodium-Fabric-0.5.3.jar"), b"jar").unwrap();
    let env = ModSyncEnv::new("fabric", "1.20.1").with_mods_dir(temp.path().to_string_lossy());
    let context = ResolveContext::default();
    let dep = ModSyncEntry::from_file_name("Sodium-0.6.0.jar");
    assert!(is_covered(&dep, &context, &env));
    let unknown = ModSyncEntry::from_file_name("other.jar");
    assert!(!is_covered(&unknown, &context, &env));
}
