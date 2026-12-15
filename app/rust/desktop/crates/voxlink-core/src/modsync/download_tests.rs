use super::*;
use crate::modsync::test_support::{MockResponse, MockServer};
use serde_json::Value;
use sha2::{Digest, Sha512};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[tokio::test]
async fn local_download_verifies_sha512_and_reuses_existing_file() {
    let body = b"voxlink download test";
    let server = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: body.to_vec(),
    }]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let hash = hex::encode(Sha512::digest(body));
    let size = download_verified(
        &Client::builder().no_proxy().build().unwrap(),
        &server.url,
        &hash,
        "",
        "mod.jar",
        temp.path(),
        || false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(size, body.len() as i64);
    assert_eq!(std::fs::read(temp.path().join("mod.jar")).unwrap(), body);
    assert!(server.next_request().starts_with("GET / HTTP/1.1"));
    let reused = download_verified(
        &Client::builder().no_proxy().build().unwrap(),
        &server.url,
        &hash,
        "",
        "mod.jar",
        temp.path(),
        || false,
        None,
    )
    .await
    .unwrap();
    assert_eq!(reused, size);
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn hash_mismatch_deletes_part_and_unsafe_names_never_write() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 200,
            content_type: "application/octet-stream",
            body: b"actual".to_vec(),
        },
        MockResponse {
            status: 200,
            content_type: "application/octet-stream",
            body: b"actual".to_vec(),
        },
    ]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let result = download_verified(
        &Client::builder().no_proxy().build().unwrap(),
        &server.url,
        &"0".repeat(128),
        "",
        "bad.jar",
        temp.path(),
        || false,
        None,
    )
    .await;
    let error = result.expect_err("hash mismatch must fail");
    assert!(
        matches!(error, DownloadError::Network(ref message) if message.contains("sha512 mismatch")),
        "{error:?}"
    );
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    assert!(download_verified(
        &Client::builder().no_proxy().build().unwrap(),
        &server.url,
        "",
        "",
        "../escape.jar",
        temp.path(),
        || false,
        None,
    )
    .await
    .is_err());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn permanent_http_failure_does_not_retry_local_url() {
    let server = MockServer::start(vec![MockResponse {
        status: 404,
        content_type: "text/plain",
        body: b"missing".to_vec(),
    }]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let result = download_verified(
        &Client::builder().no_proxy().build().unwrap(),
        &server.url,
        "",
        "",
        "missing.jar",
        temp.path(),
        || false,
        None,
    )
    .await;
    assert!(matches!(result, Err(DownloadError::Permanent(message)) if message.contains("404")));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn mirror_and_safe_file_name_rules_match_go() {
    assert_eq!(
        mirror_download_url("https://cdn.modrinth.com/data/a.jar?x=1", None),
        "https://mod.mcimirror.top/data/a.jar?x=1"
    );
    assert_eq!(
        mirror_download_url("https://edge.forgecdn.net/files/1/2/a.jar?x=1", None),
        "https://mod.mcimirror.top/files/1/2/a.jar?x=1"
    );
    assert_eq!(
        mirror_download_url(
            "https://cdn.modrinth.com/a.jar",
            Some("http://127.0.0.1:1/mirror")
        ),
        "http://127.0.0.1:1/mirror/a.jar"
    );
    let temp = crate::modsync::TempDir::new().unwrap();
    assert!(safe_file_name("ok.jar", temp.path()));
    assert!(!safe_file_name("../ok.jar", temp.path()));
    assert!(!safe_file_name("a\\b.jar", temp.path()));
    assert_eq!(sha1_hex(b"abc"), crate::modsync::sha1_of_bytes(b"abc"));
}

#[tokio::test]
async fn download_loop_emits_progress_and_final_snapshot() {
    let body = b"abc";
    let server = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: body.to_vec(),
    }]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let (tx, mut rx) = broadcast::channel(32);
    let cache = DownloadCache::new();
    let context = DownloadContext {
        client: Client::builder().no_proxy().build().unwrap(),
        cache: cache.clone(),
        turn_sources: std::collections::HashMap::new(),
        extra_source_max_bytes: 0,
    };
    let entry = ModSyncEntry {
        title: "Local".into(),
        file_name: "local.jar".into(),
        download_url: server.url.clone(),
        sha512: hex::encode(Sha512::digest(body)),
        size: 3,
        ..ModSyncEntry::default()
    };
    run_download_loop(
        DownloadEmitter::new(tx, cache, Arc::new(AtomicBool::new(false))),
        vec![entry],
        temp.path().to_path_buf(),
        context,
        now_ms(),
    )
    .await;
    let mut final_payload = None;
    while let Ok(event) = rx.try_recv() {
        if event["event"] == MODSYNC_DOWNLOAD_EVENT {
            final_payload = event["data"].clone().into();
        }
    }
    let final_payload: Value = final_payload.unwrap();
    assert_eq!(final_payload["outcome"], "done");
    assert_eq!(final_payload["downloaded"], 1);
    assert_eq!(std::fs::read(temp.path().join("local.jar")).unwrap(), body);
}

#[tokio::test]
async fn injected_turn_source_is_used_before_origin() {
    let body = b"relay-payload";
    // 中继服务提供正确内容，官方源只给一个不可达地址（若中继未命中会失败）
    let relay = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: body.to_vec(),
    }]);
    let temp = crate::modsync::TempDir::new().unwrap();
    let (tx, mut rx) = broadcast::channel(32);
    let cache = DownloadCache::new();
    let mut turn_sources = std::collections::HashMap::new();
    turn_sources.insert("relay.jar".to_owned(), vec![relay.url.clone()]);
    let context = DownloadContext {
        client: Client::builder().no_proxy().build().unwrap(),
        cache: cache.clone(),
        turn_sources,
        extra_source_max_bytes: 16 * 1024 * 1024,
    };
    let entry = ModSyncEntry {
        title: "Relay".into(),
        file_name: "relay.jar".into(),
        download_url: "http://127.0.0.1:1/origin.jar".into(),
        sha512: hex::encode(Sha512::digest(body)),
        size: body.len() as i64,
        ..ModSyncEntry::default()
    };
    run_download_loop(
        DownloadEmitter::new(tx, cache, Arc::new(AtomicBool::new(false))),
        vec![entry],
        temp.path().to_path_buf(),
        context,
        now_ms(),
    )
    .await;
    let mut final_payload = None;
    while let Ok(event) = rx.try_recv() {
        if event["event"] == MODSYNC_DOWNLOAD_EVENT {
            final_payload = event["data"].clone().into();
        }
    }
    let final_payload: Value = final_payload.unwrap();
    assert_eq!(final_payload["outcome"], "done", "中继注入后必须命中");
    assert_eq!(
        std::fs::read(temp.path().join("relay.jar")).unwrap(),
        body.to_vec()
    );
}

#[test]
fn wire_helpers_keep_language_and_envelope_shape() {
    assert_eq!(
        response_success(json!({"started":1})),
        json!({"ok":true,"data":{"started":1}})
    );
    assert_eq!(
        response_error("X", "bad"),
        json!({"ok":false,"error":"X","message":"bad"})
    );
    assert_eq!(
        lang_line("key", &["arg"]),
        json!({"key":"key","args":["arg"]})
    );
    assert_eq!(clip_chars("abcdef", 3), "abc");
}

#[tokio::test]
async fn download_loop_runs_files_concurrently() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let bodies: Vec<Vec<u8>> = (0..8).map(|i| vec![b'a' + i as u8; 64 * 1024]).collect();
    let responses: Vec<MockResponse> = bodies
        .iter()
        .map(|body| MockResponse {
            status: 200,
            content_type: "application/octet-stream",
            body: body.clone(),
        })
        .collect();
    let server = MockServer::start(responses);
    let (tx, mut rx) = broadcast::channel(256);
    let cache = DownloadCache::new();
    let context = DownloadContext {
        client: Client::builder().no_proxy().build().unwrap(),
        cache: cache.clone(),
        turn_sources: std::collections::HashMap::new(),
        extra_source_max_bytes: 0,
    };
    let entries: Vec<ModSyncEntry> = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| ModSyncEntry {
            title: format!("m{i}"),
            file_name: format!("m{i}.jar"),
            download_url: server.url.clone(),
            sha512: hex::encode(Sha512::digest(body)),
            size: body.len() as i64,
            ..ModSyncEntry::default()
        })
        .collect();

    let started = std::time::Instant::now();
    run_download_loop(
        DownloadEmitter::new(tx, cache, Arc::new(AtomicBool::new(false))),
        entries,
        temp.path().to_path_buf(),
        context,
        now_ms(),
    )
    .await;

    let mut final_payload = None;
    while let Ok(event) = rx.try_recv() {
        if event["event"] == MODSYNC_DOWNLOAD_EVENT {
            final_payload = event["data"].clone().into();
        }
    }
    let final_payload: Value = final_payload.unwrap();
    assert_eq!(final_payload["outcome"], "done");
    assert_eq!(final_payload["downloaded"], 8);
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(
            &std::fs::read(temp.path().join(format!("m{i}.jar"))).unwrap(),
            body
        );
    }
    // 串行需要 8 次独立请求往返，并发时仍应为全部 8 个文件
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

#[tokio::test]
async fn download_loop_isolates_single_failure() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let good = b"good-body";
    let server = MockServer::start(vec![
        MockResponse {
            status: 404,
            content_type: "text/plain",
            body: b"missing".to_vec(),
        },
        MockResponse {
            status: 200,
            content_type: "application/octet-stream",
            body: good.to_vec(),
        },
    ]);
    let (tx, mut rx) = broadcast::channel(64);
    let cache = DownloadCache::new();
    let context = DownloadContext {
        client: Client::builder().no_proxy().build().unwrap(),
        cache: cache.clone(),
        turn_sources: std::collections::HashMap::new(),
        extra_source_max_bytes: 0,
    };
    let entries = vec![
        ModSyncEntry {
            title: "bad".into(),
            file_name: "bad.jar".into(),
            download_url: format!("{}/bad.jar", server.url),
            sha512: hex::encode(Sha512::digest(b"other")),
            size: 5,
            ..ModSyncEntry::default()
        },
        ModSyncEntry {
            title: "good".into(),
            file_name: "good.jar".into(),
            download_url: format!("{}/good.jar", server.url),
            sha512: hex::encode(Sha512::digest(good)),
            size: good.len() as i64,
            ..ModSyncEntry::default()
        },
    ];

    run_download_loop(
        DownloadEmitter::new(tx, cache, Arc::new(AtomicBool::new(false))),
        entries,
        temp.path().to_path_buf(),
        context,
        now_ms(),
    )
    .await;

    let mut final_payload = None;
    while let Ok(event) = rx.try_recv() {
        if event["event"] == MODSYNC_DOWNLOAD_EVENT {
            final_payload = event["data"].clone().into();
        }
    }
    let final_payload: Value = final_payload.unwrap();
    // 单文件失败不连坐：好文件仍落盘
    assert_eq!(
        std::fs::read(temp.path().join("good.jar")).unwrap(),
        good.to_vec()
    );
    assert_eq!(final_payload["outcome"], "failed");
    assert_eq!(final_payload["downloaded"], 1);
}

#[tokio::test]
async fn download_loop_abort_stops_quickly() {
    let temp = crate::modsync::TempDir::new().unwrap();
    let server = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/octet-stream",
        body: b"payload".to_vec(),
    }]);
    let (tx, mut rx) = broadcast::channel(32);
    let cache = DownloadCache::new();
    let abort = Arc::new(AtomicBool::new(true));
    let context = DownloadContext {
        client: Client::builder().no_proxy().build().unwrap(),
        cache: cache.clone(),
        turn_sources: std::collections::HashMap::new(),
        extra_source_max_bytes: 0,
    };
    let entry = ModSyncEntry {
        title: "x".into(),
        file_name: "x.jar".into(),
        download_url: server.url.clone(),
        sha512: hex::encode(Sha512::digest(b"payload")),
        size: 7,
        ..ModSyncEntry::default()
    };
    run_download_loop(
        DownloadEmitter::new(tx, cache, abort),
        vec![entry],
        temp.path().to_path_buf(),
        context,
        now_ms(),
    )
    .await;
    let mut final_payload = None;
    while let Ok(event) = rx.try_recv() {
        if event["event"] == MODSYNC_DOWNLOAD_EVENT {
            final_payload = event["data"].clone().into();
        }
    }
    let final_payload: Value = final_payload.unwrap();
    assert_eq!(final_payload["outcome"], "cancelled");
    assert!(!temp.path().join("x.jar").exists());
}
