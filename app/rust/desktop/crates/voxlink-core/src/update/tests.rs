//! 更新测试。
//! 仅监听回环地址，不执行替换脚本。

use super::*;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::Instant;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("voxlink-update-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Mock {
    base_url: String,
    uploads: Arc<AtomicUsize>,
    github_hits: Arc<AtomicUsize>,
    gitee_hits: Arc<AtomicUsize>,
    asset_name: String,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Mock {
    fn new(payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let payload = Arc::new(payload);
        let uploads = Arc::new(AtomicUsize::new(0));
        let github_hits = Arc::new(AtomicUsize::new(0));
        let gitee_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let payload = payload.clone();
            let uploads = uploads.clone();
            let github_hits = github_hits.clone();
            let gitee_hits = gitee_hits.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    let header_end = loop {
                        let count = stream.read(&mut buffer).unwrap_or(0);
                        if count == 0 {
                            break None;
                        }
                        request.extend_from_slice(&buffer[..count]);
                        if let Some(index) =
                            request.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            break Some(index + 4);
                        }
                    };
                    let Some(header_end) = header_end else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let path = headers
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_owned();
                    if path == "/github" || path == "/gitee" {
                        if path == "/github" {
                            github_hits.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(40));
                        } else {
                            gitee_hits.fetch_add(1, Ordering::SeqCst);
                        }
                        let digest = hex::encode(Sha256::digest(payload.as_ref()));
                        let body = serde_json::json!({
                            "tag_name": "v9.0.0", "body": "notes",
                            "assets": [
                                {"name": "VoxLink-UI-windows-amd64.exe", "browser_download_url": format!("http://{address}/download"), "size": payload.len(), "sha256": digest},
                                {"name": "VoxLink-UI-linux-arm64", "browser_download_url": format!("http://{address}/download-linux"), "size": payload.len()}
                            ]
                        }).to_string();
                        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = stream.write_all(response.as_bytes());
                        continue;
                    }
                    if path == "/download" {
                        uploads.fetch_add(1, Ordering::SeqCst);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(payload.as_ref());
                        let _ = stream.flush();
                        continue;
                    }
                    let body = "{}";
                    let _ = stream.write_all(format!("HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
                }
            })
        };
        Self {
            base_url: format!("http://{address}"),
            uploads,
            github_hits,
            gitee_hits,
            asset_name: "VoxLink-UI-windows-amd64.exe".to_owned(),
            stop,
            worker: Some(worker),
        }
    }
    fn config(&self, current: &str) -> UpdateConfig {
        UpdateConfig {
            current_version: current.to_owned(),
            target: PlatformTarget {
                os: "windows",
                arch: "amd64",
            },
            github_api: format!("{}/github", self.base_url),
            gitee_api: format!("{}/gitee", self.base_url),
            total_timeout: Duration::from_secs(2),
            download_timeout: Duration::from_secs(2),
            ..UpdateConfig::default()
        }
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn wait_for<F, Fut>(mut condition: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if condition().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    condition().await
}

#[test]
fn semver_matches_go_tolerance() {
    assert_eq!(parse_semver(" v1.0.2 "), [1, 0, 2]);
    assert_eq!(parse_semver("2.0"), [2, 0, 0]);
    assert_eq!(parse_semver("1.2.3-beta.1"), [1, 2, 3]);
    assert_eq!(parse_semver("1.x.4"), [1, 0, 4]);
    assert!(version_newer("1.0.10", "1.0.2"));
    assert!(!version_newer("v1.0.2", "1.0.2"));
    assert!(version_newer("2.0.0", "1.99.99"));
}

#[test]
fn asset_selection_prefers_exact_platform_name() {
    let assets = vec![
        ReleaseAsset {
            name: "VoxLink-UI-windows-amd64-backup.exe".to_owned(),
            url: "backup".to_owned(),
            ..ReleaseAsset::default()
        },
        ReleaseAsset {
            name: "VoxLink-UI-windows-amd64.exe".to_owned(),
            url: "exact".to_owned(),
            ..ReleaseAsset::default()
        },
    ];
    assert_eq!(
        pick_asset(
            &assets,
            PlatformTarget {
                os: "windows",
                arch: "amd64"
            }
        )
        .unwrap()
        .url,
        "exact"
    );
    assert!(pick_asset(
        &assets,
        PlatformTarget {
            os: "linux",
            arch: "arm64"
        }
    )
    .is_none());
    assert!(normalize_sha256(&"A".repeat(64)).is_some());
    assert!(normalize_sha256("xyz").is_none());
}

#[test]
fn release_parses_digest_and_checksum_manifest() {
    let digest = "a".repeat(64);
    let value = serde_json::json!({
        "tag_name": "v2.0.0", "body": "notes",
        "assets": [{"name": "asset.exe", "browser_download_url": "http://127.0.0.1/asset", "size": 12, "digest": format!("sha256:{digest}")}]
    });
    let release = release_from_value(&value, "github").unwrap();
    assert_eq!(release.assets[0].sha256.as_deref(), Some(digest.as_str()));
    let checksum = format!("{digest}  asset.exe\n");
    let value = serde_json::json!({
        "tag_name": "v2.0.0", "files": [{"name": "SHA256SUMS.txt", "sha256": "b".repeat(64)}],
        "assets": [{"name": "asset.exe", "browser_download_url": "http://127.0.0.1/asset"}]
    });
    let mut value = value;
    value["files"][0]["content"] = serde_json::Value::String(checksum);
    let release = release_from_value(&value, "gitee").unwrap();
    assert_eq!(release.assets[0].sha256.as_deref(), Some(digest.as_str()));
}

#[tokio::test]
async fn check_races_both_sources_and_preserves_info_fields() {
    let payload = b"new executable".to_vec();
    let mock = Mock::new(payload);
    let manager = UpdateManager::new(mock.config("1.0.0"));
    let info = manager.check_update().await;
    assert!(info.available);
    assert_eq!(info.version, "v9.0.0");
    assert_eq!(info.current, "1.0.0");
    assert!(info.source == "github" || info.source == "gitee");
    assert_eq!(info.asset_name, mock.asset_name);
    assert_eq!(info.download_url, format!("{}/download", mock.base_url));
    assert_eq!(info.notes, "notes");
    assert!(info.checked_at > 0);
    assert!(info.expected_sha256.is_some());
    assert_eq!(mock.github_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock.gitee_hits.load(Ordering::SeqCst), 1);
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(value["assetName"], "VoxLink-UI-windows-amd64.exe");
    assert_eq!(value["downloadUrl"], format!("{}/download", mock.base_url));
    assert_eq!(value["checkedAt"], info.checked_at);
}

#[tokio::test]
async fn source_failure_does_not_hide_other_source() {
    let mock = Mock::new(b"binary".to_vec());
    let mut config = mock.config("1.0.0");
    config.github_api = format!("{}/missing", mock.base_url);
    let manager = UpdateManager::new(config);
    assert!(manager.check_update().await.available);
}

#[tokio::test]
async fn android_returns_manual_update_message_without_network() {
    let mock = Mock::new(b"binary".to_vec());
    let mut config = mock.config("1.0.0");
    config.android = true;
    let manager = UpdateManager::new(config);
    let info = manager.check_update().await;
    assert!(!info.available);
    assert!(info.error.unwrap().contains("安卓"));
    assert_eq!(mock.github_hits.load(Ordering::SeqCst), 0);
    assert_eq!(mock.gitee_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn download_verifies_sha_and_stages_without_restart() {
    let temp = Temp::new();
    let mock = Mock::new(b"new executable".to_vec());
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old executable").unwrap();
    let restarted = Arc::new(AtomicBool::new(false));
    let restart_flag = restarted.clone();
    let manager = UpdateManager::new(mock.config("1.0.0")).with_executable(current.clone());
    manager
        .set_restart_callback(Arc::new(move || {
            restart_flag.store(true, Ordering::SeqCst);
        }))
        .await;
    manager.check_update().await;
    manager.start_update_download().await.unwrap();
    assert!(wait_for(|| async { manager.snapshot().await.phase == UpdatePhase::Ready }).await);
    assert_eq!(
        fs::read(current.with_extension("exe.new")).unwrap(),
        b"new executable"
    );
    assert_eq!(fs::read(&current).unwrap(), b"old executable");
    assert!(!restarted.load(Ordering::SeqCst));
    let script = manager.schedule_replace().await.unwrap();
    assert!(script.exists());
    let script_text = fs::read_to_string(script).unwrap();
    assert!(script_text.contains("app.exe"));
    assert!(script_text.contains(".new"));
    assert!(script_text.contains(".bak"));
    assert!(manager.start_update_download().await.is_ok());
}

#[tokio::test]
async fn corrupted_download_fails_and_never_stages() {
    let temp = Temp::new();
    let payload = b"new executable".to_vec();
    let mock = Mock::new(payload.clone());
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old executable").unwrap();
    let manager = UpdateManager::new(mock.config("1.0.0")).with_executable(current.clone());
    let mut info = manager.check_update().await;
    info.expected_sha256 = Some("0".repeat(64));
    manager.state.lock().await.info = info;
    manager.start_update_download().await.unwrap();
    assert!(wait_for(|| async { manager.snapshot().await.phase == UpdatePhase::Failed }).await);
    assert!(!PathBuf::from(format!("{}.new", current.to_string_lossy())).exists());
    assert_eq!(fs::read(current).unwrap(), b"old executable");
    let snapshot = manager.snapshot().await;
    assert!(snapshot.info.error.unwrap().contains("SHA256"));
}

#[tokio::test]
async fn missing_digest_refuses_download() {
    let temp = Temp::new();
    let mock = Mock::new(b"new executable".to_vec());
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old executable").unwrap();
    let manager = UpdateManager::new(mock.config("1.0.0")).with_executable(current.clone());
    let mut info = manager.check_update().await;
    info.expected_sha256 = None;
    manager.state.lock().await.info = info;
    manager.start_update_download().await.unwrap();
    assert!(wait_for(|| async { manager.snapshot().await.phase == UpdatePhase::Failed }).await);
    assert_eq!(mock.uploads.load(Ordering::SeqCst), 0);
    assert!(manager
        .snapshot()
        .await
        .info
        .error
        .unwrap()
        .contains("SHA256"));
}

#[tokio::test]
async fn no_update_and_busy_states_are_explicit() {
    let mock = Mock::new(b"binary".to_vec());
    let manager = UpdateManager::new(mock.config("99.0.0"));
    assert!(!manager.check_update().await.available);
    let (code, _) = manager.start_update_download().await.unwrap_err();
    assert_eq!(code, "NO_UPDATE");
    let info = UpdateInfo {
        available: true,
        download_url: format!("{}/download", mock.base_url),
        ..UpdateInfo::default()
    };
    manager.state.lock().await.info = info;
    *manager.downloading.lock().await = true;
    let (code, _) = manager.start_update_download().await.unwrap_err();
    assert_eq!(code, "BUSY");
}

#[tokio::test]
async fn apply_requires_explicit_ready_confirmation() {
    let temp = Temp::new();
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old").unwrap();
    let restarted = Arc::new(AtomicBool::new(false));
    let flag = restarted.clone();
    let manager = UpdateManager::new(UpdateConfig::default())
        .with_executable(current)
        .with_script_launcher(Arc::new(|_| Ok(())));
    manager
        .set_restart_callback(Arc::new(move || flag.store(true, Ordering::SeqCst)))
        .await;
    assert_eq!(manager.apply_update().await.unwrap_err().0, "NOT_READY");
    assert!(!restarted.load(Ordering::SeqCst));
}

#[test]
fn tampered_stage_refuses_script_and_preserves_current() {
    let temp = Temp::new();
    let current = temp.0.join("app.exe");
    let staged = temp.0.join("app.exe.new");
    fs::write(&current, b"old").unwrap();
    fs::write(&staged, b"tampered").unwrap();
    let error = prepare_verified_update_script(&current, &staged, &"0".repeat(64)).unwrap_err();
    assert!(error.contains("SHA256"));
    assert_eq!(fs::read(&current).unwrap(), b"old");
    assert_eq!(fs::read(&staged).unwrap(), b"tampered");
    assert!(!temp.0.join("voxlink-update.cmd").exists());
}

#[tokio::test]
async fn confirmed_apply_launches_verified_script_and_requests_restart() {
    let temp = Temp::new();
    let payload = b"new executable".to_vec();
    let mock = Mock::new(payload);
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old executable").unwrap();
    let launched = Arc::new(AtomicUsize::new(0));
    let launch_count = launched.clone();
    let restarted = Arc::new(AtomicBool::new(false));
    let restart_flag = restarted.clone();
    let manager = UpdateManager::new(mock.config("1.0.0"))
        .with_executable(current.clone())
        .with_script_launcher(Arc::new(move |script| {
            if !script.exists() {
                return Err("script missing".to_owned());
            }
            launch_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
    manager
        .set_restart_callback(Arc::new(move || restart_flag.store(true, Ordering::SeqCst)))
        .await;
    manager.check_update().await;
    manager.start_update_download().await.unwrap();
    assert!(wait_for(|| async { manager.snapshot().await.phase == UpdatePhase::Ready }).await);
    assert_eq!(launched.load(Ordering::SeqCst), 0);
    assert!(!restarted.load(Ordering::SeqCst));
    manager.apply_update().await.unwrap();
    assert_eq!(launched.load(Ordering::SeqCst), 1);
    assert!(wait_for(|| async { restarted.load(Ordering::SeqCst) }).await);
    assert_eq!(fs::read(&current).unwrap(), b"old executable");
}

#[tokio::test]
async fn confirmed_apply_failure_keeps_ready_for_retry() {
    let temp = Temp::new();
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old executable").unwrap();
    let staged = temp.0.join("app.exe.new");
    fs::write(&staged, b"new executable").unwrap();
    let expected = hex::encode(Sha256::digest(b"new executable"));
    let manager = UpdateManager::new(UpdateConfig::default())
        .with_executable(current.clone())
        .with_script_launcher(Arc::new(|_| Err("launcher denied".to_owned())));
    {
        let mut state = manager.state.lock().await;
        state.phase = UpdatePhase::Ready;
        state.staged = Some(staged);
        state.info = UpdateInfo {
            version: "v9.0.0".to_owned(),
            expected_sha256: Some(expected),
            ..UpdateInfo::default()
        };
    }
    let error = manager.apply_update().await.unwrap_err();
    assert_eq!(error.0, "LAUNCH");
    assert_eq!(manager.snapshot().await.phase, UpdatePhase::Ready);
    assert!(manager
        .snapshot()
        .await
        .info
        .error
        .unwrap()
        .contains("launcher denied"));
    assert_eq!(fs::read(&current).unwrap(), b"old executable");
}

#[test]
fn missing_staged_update_preserves_current() {
    let temp = Temp::new();
    let current = temp.0.join("app.exe");
    fs::write(&current, b"old").unwrap();
    let error = schedule_replace_and_restart(&current, &temp.0.join("missing.new")).unwrap_err();
    assert!(error.contains("更新包不存在"));
    assert_eq!(fs::read(&current).unwrap(), b"old");
}

#[tokio::test]
async fn both_sources_timeout_returns_error() {
    let mock = Mock::new(b"binary".to_vec());
    let mut config = mock.config("1.0.0");
    config.total_timeout = Duration::from_millis(10);
    let manager = UpdateManager::new(config);
    assert!(manager.check_update().await.error.is_some());
}

#[tokio::test]
async fn ready_script_is_only_generated_not_launched() {
    let temp = Temp::new();
    let current = temp.0.join("app.exe");
    let staged = temp.0.join("app.exe.new");
    fs::write(&current, b"old").unwrap();
    fs::write(&staged, b"new").unwrap();
    let script = schedule_replace_and_restart(&current, &staged).unwrap();
    assert!(script.exists());
    assert_eq!(fs::read(&current).unwrap(), b"old");
    assert_eq!(fs::read(&staged).unwrap(), b"new");
    assert!(!StdMutex::new(()).is_poisoned());
}
