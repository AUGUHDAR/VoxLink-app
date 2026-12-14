use super::*;
use crate::modsync::test_support::{MockResponse, MockServer};
use crate::modsync::DownloadCache;
use serde_json::{json, Value};
use sha2::Digest;
use std::collections::VecDeque;
use std::sync::Mutex;

#[derive(Debug, Default)]
struct SequenceTransport {
    responses: Mutex<VecDeque<Result<Value, APIError>>>,
}

impl ManifestTransport for SequenceTransport {
    fn call(&self, route: &str, _body: Value) -> ManifestFuture<'_> {
        let response = self.responses.lock().unwrap().pop_front().unwrap_or_else(|| {
            if route == "/room/mods" {
                Ok(json!({"supported": true}))
            } else {
                Ok(json!({"supported": true, "ready": true, "loader": "fabric", "mcVersion": "1.20.1", "mods": [entry_json()]}))
            }
        });
        Box::pin(async move { response })
    }
}

fn entry_json() -> Value {
    json!({
        "projectId": "P",
        "slug": "sodium",
        "title": "Sodium",
        "versionNumber": "1.0",
        "fileName": "sodium-fabric.jar",
        "url": "https://cdn.modrinth.com/sodium.jar",
        "sha1": "hash",
        "sha512": "",
        "iconUrl": "",
        "size": 3,
        "loaders": ["fabric"],
        "gameVersions": ["1.20.1"]
    })
}

fn timings() -> ModSyncRetryTimings {
    ModSyncRetryTimings {
        per_try: Duration::from_millis(100),
        deadline: Duration::from_secs(2),
        max_attempts: 3,
        transient_sleep: Duration::from_millis(1),
        not_ready_sleep: Duration::from_millis(1),
        sleep_step: Duration::from_millis(1),
    }
}

fn service(transport: SequenceTransport, mods_dir: &std::path::Path) -> ModSyncGuestService {
    let (tx, _rx) = broadcast::channel(32);
    ModSyncGuestService::with_transport(
        ModSyncGuestEnv {
            loader: "fabric".into(),
            game_version: "1.20.1".into(),
            mods_dir: mods_dir.to_string_lossy().into_owned(),
        },
        true,
        Arc::new(transport),
        tx,
    )
    .with_timings(timings())
}

#[tokio::test]
async fn fetch_retries_not_ready_then_returns_manifest() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let transport = SequenceTransport {
        responses: Mutex::new(VecDeque::from([
            Ok(json!({"supported": true})),
            Ok(json!({"supported": true, "ready": false})),
            Ok(
                json!({"supported": true, "ready": true, "loader": "fabric", "mcVersion": "1.20.1", "mods": [entry_json()]}),
            ),
        ])),
    };
    let service = service(transport, temp.path());
    let result = service.fetch_with_retry("abc234", "all").await;
    assert_eq!(result.outcome, MODSYNC_FETCH_MANIFEST);
    assert_eq!(result.manifest.unwrap()["mods"][0]["projectId"], "P");
}

#[tokio::test]
async fn fetch_unsupported_and_empty_are_terminal_and_bypass_interrupts_sleep() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let unsupported_service = service(
        SequenceTransport {
            responses: Mutex::new(VecDeque::from([Ok(json!({"supported":false}))])),
        },
        temp.path(),
    );
    assert_eq!(
        unsupported_service
            .fetch_with_retry("ABC234", "all")
            .await
            .outcome,
        MODSYNC_FETCH_UNSUPPORTED
    );
    let bypassed_service = service(SequenceTransport::default(), temp.path());
    bypassed_service.bypass("abc234");
    assert_eq!(
        bypassed_service
            .fetch_with_retry("ABC234", "all")
            .await
            .outcome,
        MODSYNC_FETCH_BYPASSED
    );
    let empty_service = service(
        SequenceTransport {
            responses: Mutex::new(VecDeque::from([
                Ok(json!({"supported":true})),
                Ok(json!({"supported":true,"ready":true,"mods":[]})),
            ])),
        },
        temp.path(),
    );
    assert_eq!(
        empty_service
            .fetch_with_retry("ABC234", "all")
            .await
            .outcome,
        MODSYNC_FETCH_EMPTY
    );
}

#[tokio::test]
async fn gate_wire_shape_disabled_not_configured_and_unsupported() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let (tx, _rx) = broadcast::channel(32);
    let disabled = ModSyncGuestService::with_transport(
        ModSyncGuestEnv {
            loader: String::new(),
            game_version: String::new(),
            mods_dir: String::new(),
        },
        false,
        Arc::new(SequenceTransport::default()),
        tx,
    )
    .with_timings(timings());
    let response = disabled
        .gate(&ModSyncGateRequest {
            code: " abc234 ".into(),
            scope: "all".into(),
        })
        .await
        .unwrap();
    assert_eq!(response["data"]["outcome"], MODSYNC_GATE_DISABLED);
    assert_eq!(response["data"]["code"], "ABC234");
    assert_eq!(response["data"]["scope"], "");

    let unconfigured = service(SequenceTransport::default(), temp.path());
    let response = unconfigured
        .gate(&ModSyncGateRequest {
            code: "ABC234".into(),
            scope: "all".into(),
        })
        .await
        .unwrap();
    assert_eq!(response["data"]["outcome"], MODSYNC_FETCH_MANIFEST);
    assert_eq!(response["data"]["action"], "choose");
    assert_eq!(
        response["data"]["downloadable"][0]["fileName"],
        "sodium-fabric.jar"
    );
    assert_eq!(response["data"]["totalBytes"], 3);
    assert_eq!(response["data"]["scope"], "all");

    let (tx, _rx) = broadcast::channel(32);
    let empty = ModSyncGuestService::with_transport(
        ModSyncGuestEnv {
            loader: String::new(),
            game_version: String::new(),
            mods_dir: String::new(),
        },
        true,
        Arc::new(SequenceTransport::default()),
        tx,
    )
    .with_timings(timings());
    let response = empty
        .gate(&ModSyncGateRequest {
            code: "ABC234".into(),
            scope: "required".into(),
        })
        .await
        .unwrap();
    assert_eq!(response["data"]["outcome"], MODSYNC_FETCH_NOT_CONFIGURED);
    assert_eq!(response["data"]["scope"], "required");
}

#[tokio::test]
async fn diff_handles_sha1_disabled_version_conflicts_and_mismatches() {
    let temp = crate::modsync::TempDir::new().unwrap();
    std::fs::write(temp.path().join("disabled.jar"), b"abc").unwrap();
    std::fs::rename(
        temp.path().join("disabled.jar"),
        temp.path().join("disabled.jar.disabled"),
    )
    .unwrap();
    std::fs::write(temp.path().join("sodium.jar"), b"old").unwrap();
    let mut installed = entry_json();
    installed["title"] = json!("Disabled");
    installed["fileName"] = json!("disabled.jar");
    installed["sha1"] = json!(crate::modsync::sha1_of_bytes(b"abc"));
    let mut old = entry_json();
    old["fileName"] = json!("sodium-fabric.jar");
    old["sha1"] = json!("different");
    old["size"] = json!(999);
    let mut incompatible = entry_json();
    incompatible["projectId"] = json!("Q");
    incompatible["fileName"] = json!("q.jar");
    incompatible["loaders"] = json!(["forge"]);
    let manifest = json!({"mcVersion":"1.20.1","loader":"fabric","mods":[installed, old, incompatible],"unknownMods":["mystery.jar"]});
    assert_eq!(normalize_file_name("sodium-old.jar"), "sodiumold");
    assert_eq!(normalize_file_name("sodium-fabric.jar"), "sodium");
    let diff = ModSyncGuestService::compute_diff_static(
        &manifest,
        &ModSyncGuestEnv {
            loader: "fabric".into(),
            game_version: "1.20.1".into(),
            mods_dir: temp.path().to_string_lossy().into_owned(),
        },
    );
    assert!(diff
        .unresolvable
        .iter()
        .any(|line| line["key"] == LANG_DISABLED_HINT));
    assert_eq!(diff.version_diff.len(), 1);
    assert_eq!(diff.skip_keys, ["P@1.0"]);
    assert_eq!(diff.manual_entries.len(), 2);
    assert!(diff
        .manual_entries
        .iter()
        .any(|entry| entry.project_id == "Q"));
    assert!(diff
        .manual_entries
        .iter()
        .any(|entry| entry.file_name == "mystery.jar"));
}

#[tokio::test]
async fn download_commands_use_local_server_and_store_final_snapshot() {
    let body = b"abc";
    let server = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: body.to_vec(),
    }]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let (tx, mut rx) = broadcast::channel(64);
    let service = ModSyncGuestService::with_transport(
        ModSyncGuestEnv {
            loader: "fabric".into(),
            game_version: "1.20.1".into(),
            mods_dir: temp.path().to_string_lossy().into_owned(),
        },
        true,
        Arc::new(SequenceTransport::default()),
        tx,
    )
    .with_download_context(DownloadContext {
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        cache: DownloadCache::new(),
        turn_sources: std::collections::HashMap::new(),
        extra_source_max_bytes: 0,
    });
    let started = service
        .start_download(vec![ModSyncEntry {
            title: "Local".into(),
            file_name: "local.jar".into(),
            download_url: server.url.clone(),
            sha512: hex::encode(sha2::Sha512::digest(body)),
            size: 3,
            ..ModSyncEntry::default()
        }])
        .unwrap();
    assert_eq!(started["data"]["started"], 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut final_payload = None;
    while tokio::time::Instant::now() < deadline {
        while let Ok(event) = rx.try_recv() {
            if event["event"] == MODSYNC_DOWNLOAD_EVENT {
                final_payload = Some(event["data"].clone());
            }
        }
        let state = service.download_state();
        if state["data"]["running"] == false && state["data"].get("last").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(service.download_state()["data"]["running"], false);
    let final_payload = final_payload.expect("final download event");
    assert_eq!(final_payload["outcome"], "done");
    assert_eq!(service.download_state()["data"]["last"]["downloaded"], 1);
    assert_eq!(std::fs::read(temp.path().join("local.jar")).unwrap(), body);
    service.reap_download_tasks().await;
}

#[test]
fn guest_pure_helpers_match_go() {
    assert_eq!(normalize_room_code(" abc234 "), "ABC234");
    assert_eq!(normalize_scope("ALL"), "required");
    assert!(is_voxlink_code("ABC234"));
    assert!(!is_voxlink_code("ABC123"));
    assert!(!is_voxlink_code("ABCIO1"));
    assert_eq!(clean_text(" §aHello\nWorld§r "), "HelloWorld");
    assert_eq!(
        gate_event_names(),
        [MODSYNC_PROGRESS_EVENT, MODSYNC_DOWNLOAD_EVENT]
    );
}
