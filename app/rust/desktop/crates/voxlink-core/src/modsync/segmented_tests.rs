//! 分片下载 / 断点续传 / 慢速兜底 / 413 不罚分 的端到端测试（真起本地 HTTP 服务器）。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::modsync::download::DownloadError;
use crate::modsync::segmented::*;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "voxlink-seg-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn body_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn sha512_of(data: &[u8]) -> String {
    use sha1::Digest;
    hex::encode(sha2::Sha512::digest(data))
}

fn sha1_of(data: &[u8]) -> String {
    use sha1::Digest;
    hex::encode(sha1::Sha1::digest(data))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    TooLarge,
    MirrorHash,
}

/// 支持 Range 的测试服务器。
struct RangeServer {
    url: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl RangeServer {
    fn start(body: Vec<u8>, throttle_ms: u64) -> Self {
        Self::start_with(body, throttle_ms, Mode::Normal)
    }

    fn start_with(body: Vec<u8>, throttle_ms: u64, mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_bg = hits.clone();
        let stop_bg = stop.clone();
        thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // accept 继承 listener 的非阻塞属性，必须设回阻塞否则读到 WouldBlock
                        let _ = stream.set_nonblocking(false);
                        let body = body.clone();
                        let hits = hits_bg.clone();
                        thread::spawn(move || {
                            serve_one(&mut stream, &body, throttle_ms, &hits, mode)
                        });
                    }
                    Err(_) => thread::sleep(Duration::from_millis(5)),
                }
            }
        });

        Self { url, hits, stop }
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn serve_one(
    stream: &mut std::net::TcpStream,
    body: &[u8],
    throttle_ms: u64,
    hits: &AtomicUsize,
    mode: Mode,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let Ok(n) = stream.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
    hits.fetch_add(1, Ordering::AcqRel);

    if mode == Mode::TooLarge {
        let _ = stream.write_all(
            b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    if mode == Mode::MirrorHash {
        use sha1::Digest;
        let sha1 = hex::encode(sha1::Sha1::digest(body));
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-bmclapi-hash: {sha1}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        return;
    }

    let range = headers.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case("range") {
            Some(v.trim().to_string())
        } else {
            None
        }
    });

    let (start, end) = match range.as_deref().and_then(|r| r.strip_prefix("bytes=")) {
        Some(spec) => {
            let (a, b) = spec.split_once('-').unwrap_or((spec, ""));
            let s: usize = a.trim().parse().unwrap_or(0);
            let e: usize = if b.trim().is_empty() {
                body.len() - 1
            } else {
                b.trim().parse().unwrap_or(body.len() - 1)
            };
            (s.min(body.len().saturating_sub(1)), e.min(body.len() - 1))
        }
        None => (0, body.len().saturating_sub(1)),
    };

    let partial = range.is_some();
    let len = end.saturating_sub(start) + 1;
    let mut head = String::new();
    head.push_str(if partial {
        "HTTP/1.1 206 Partial Content\r\n"
    } else {
        "HTTP/1.1 200 OK\r\n"
    });
    head.push_str(&format!("Content-Length: {len}\r\n"));
    head.push_str("Content-Type: application/java-archive\r\n");
    head.push_str("Accept-Ranges: bytes\r\n");
    if partial {
        head.push_str(&format!(
            "Content-Range: bytes {start}-{end}/{}\r\n",
            body.len()
        ));
    }
    head.push_str("Connection: close\r\n\r\n");
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }

    let slice = &body[start..=end];
    for chunk in slice.chunks(16 * 1024) {
        if stream.write_all(chunk).is_err() {
            return;
        }
        if throttle_ms > 0 {
            thread::sleep(Duration::from_millis(throttle_ms));
        }
    }
}

fn req_for(url: String, dir: std::path::PathBuf, data: &[u8], name: &str) -> SegmentRequest {
    SegmentRequest {
        url,
        file_name: name.to_string(),
        target_dir: dir,
        expected_sha512: sha512_of(data),
        expected_sha1: String::new(),
        size: data.len() as i64,
        extra_sources: Vec::new(),
        extra_source_max_bytes: 0,
        mirror_prefix: None,
    }
}

fn progress() -> Option<ProgressFn> {
    Some(Arc::new(|_| {}))
}

fn no_abort() -> Arc<dyn Fn() -> bool + Send + Sync> {
    Arc::new(|| false)
}

// ---------- 纯函数 ----------

#[test]
fn compute_step_clamps_to_bounds() {
    assert_eq!(compute_step(512 * 1024), 512 * 1024);
    assert_eq!(compute_step(16 * 1024 * 1024), 1024 * 1024);
    assert_eq!(compute_step(200 * 1024 * 1024), 4 * 1024 * 1024);
}

#[test]
fn segment_count_matches_step() {
    assert_eq!(segment_count(4 * 1024 * 1024, 1024 * 1024), 4);
    assert_eq!(segment_count(1, 1024 * 1024), 1);
}

#[test]
fn build_candidates_excludes_oversize_relay() {
    let data = body_bytes(9 * 1024 * 1024);
    let mut req = req_for(
        "http://origin/a.jar".into(),
        std::env::temp_dir(),
        &data,
        "a.jar",
    );
    req.extra_sources = vec!["http://relay/a.jar".into()];
    req.extra_source_max_bytes = 4 * 1024 * 1024;

    let got = build_candidates(&req);
    assert!(
        !got.iter().any(|u| u.contains("relay")),
        "超限中继必须被排除，实际 {got:?}"
    );
    assert!(got.iter().any(|u| u.contains("origin")), "原址必须保留");
}

#[test]
fn build_candidates_keeps_relay_when_within_cap() {
    let data = body_bytes(2 * 1024 * 1024);
    let mut req = req_for(
        "http://origin/a.jar".into(),
        std::env::temp_dir(),
        &data,
        "a.jar",
    );
    req.extra_sources = vec!["http://relay/a.jar".into()];
    req.extra_source_max_bytes = 4 * 1024 * 1024;

    let got = build_candidates(&req);
    assert!(
        got.iter().any(|u| u.contains("relay")),
        "未超限中继必须保留"
    );
}

#[test]
fn slow_policy_stops_switching_after_cap() {
    let policy = SlowPolicy::default();
    assert!(policy.can_switch(0, true), "未超上限且有备用源可以切");
    assert!(
        !policy.can_switch(policy.max_switches + 1, true),
        "超上限必须停止切源（兜底慢也下完）"
    );
    assert!(!policy.can_switch(0, false), "无备用源不能切");
}

#[test]
fn is_incapable_ignores_abort() {
    assert!(!is_incapable(&DownloadError::Aborted("x".into())));
}

#[test]
fn slow_policy_thresholds_split_large_and_small() {
    let policy = SlowPolicy::default();
    // 大文件：8s 窗口，低于 256KB/s 视为慢
    assert!(policy.is_slow(200 * 1024, SLOW_WINDOW_MS, SEGMENT_MIN_BYTES));
    assert!(policy.is_slow(512 * 1024, SLOW_WINDOW_MS, SEGMENT_MIN_BYTES));
    assert!(!policy.is_slow(4 * 1024 * 1024, SLOW_WINDOW_MS, SEGMENT_MIN_BYTES));
    // 小文件：4s 窗口，低于 32KB/s 视为慢
    assert!(policy.is_slow(64 * 1024, SLOW_SMALL_WINDOW_MS, 512 * 1024));
    assert!(!policy.is_slow(256 * 1024, SLOW_SMALL_WINDOW_MS, 512 * 1024));
    // 窗口为 0 时不判慢
    assert!(!policy.is_slow(1, 0, SEGMENT_MIN_BYTES));
}

#[test]
fn candidate_order_is_relay_mirror_origin() {
    let req = SegmentRequest {
        url: "https://cdn.modrinth.com/data/x/mod.jar".into(),
        file_name: "mod.jar".into(),
        target_dir: std::env::temp_dir(),
        expected_sha512: "a".repeat(128),
        expected_sha1: String::new(),
        size: 1024,
        extra_sources: vec!["http://relay/mods/x".into()],
        extra_source_max_bytes: 0,
        mirror_prefix: Some("https://mod.mcimirror.top".into()),
    };
    let list = build_candidates(&req);
    assert_eq!(list[0], "http://relay/mods/x");
    assert!(list[1].starts_with("https://mod.mcimirror.top"));
    assert!(list.iter().any(|u| u == &req.url));
    // 去重
    let mut unique = list.clone();
    unique.dedup();
    assert_eq!(unique.len(), list.len());
}

// ---------- 端到端 ----------

#[tokio::test]
async fn segmented_download_completes_and_verifies() {
    let data = body_bytes(6 * 1024 * 1024);
    let dir = temp_dir("ok");
    let server = RangeServer::start(data.clone(), 0);
    let req = req_for(
        format!("{}/file.jar", server.url),
        dir.clone(),
        &data,
        "seg.jar",
    );

    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None)
        .await
        .expect("下载应成功");

    assert_eq!(got, data.len() as i64);
    assert_eq!(
        std::fs::read(dir.join("seg.jar")).unwrap(),
        data,
        "内容必须一致"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn segmented_rejects_bad_hash() {
    let data = body_bytes(3 * 1024 * 1024);
    let dir = temp_dir("bad");
    let server = RangeServer::start(data.clone(), 0);
    let mut req = req_for(
        format!("{}/file.jar", server.url),
        dir.clone(),
        &data,
        "bad.jar",
    );
    req.expected_sha512 = "0".repeat(128);

    let client = reqwest::Client::new();
    let err = download_file(&client, &req, no_abort(), progress(), None).await;
    assert!(err.is_err(), "哈希不符必须失败");
    assert!(!dir.join("bad.jar").exists(), "坏文件不得落盘");
    let _ = std::fs::remove_dir_all(&dir);
}

// 铁律：慢但能下必须下完（单源、无备用）。
#[tokio::test]
async fn slow_single_source_must_finish() {
    let data = body_bytes(1024 * 1024);
    let dir = temp_dir("slow");
    let server = RangeServer::start(data.clone(), 20);
    let mut req = req_for(
        format!("{}/file.jar", server.url),
        dir.clone(),
        &data,
        "slow.jar",
    );
    req.expected_sha512 = String::new();
    req.expected_sha1 = sha1_of(&data);

    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None).await;
    assert!(got.is_ok(), "慢速单源必须下完，不能因慢失败");
    assert_eq!(std::fs::read(dir.join("slow.jar")).unwrap(), data);
    let _ = std::fs::remove_dir_all(&dir);
}

// 铁律：413 视为「源没能力」，回退下一源且不判死。
#[tokio::test]
async fn all_slow_sources_still_finish_via_fallback() {
    // 两个源都可下但都慢：切源次数超限后必须进入兜底把数据下完。
    let data = body_bytes(1024 * 1024);
    let dir = temp_dir("fallback");
    let slow_a = RangeServer::start(data.clone(), 25);
    let slow_b = RangeServer::start(data.clone(), 25);

    let mut req = req_for(
        format!("{}/file.jar", slow_a.url),
        dir.clone(),
        &data,
        "fallback.jar",
    );
    req.extra_sources = vec![format!("{}/file.jar", slow_b.url)];
    req.expected_sha512 = String::new();
    req.expected_sha1 = sha1_of(&data);

    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None).await;
    assert!(got.is_ok(), "两源都慢也必须下完，不能候选耗尽失败: {got:?}");
    assert_eq!(std::fs::read(dir.join("fallback.jar")).unwrap(), data);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn incapable_relay_falls_back_without_failure() {
    let data = body_bytes(2 * 1024 * 1024);
    let dir = temp_dir("cap413");
    let relay = RangeServer::start_with(data.clone(), 0, Mode::TooLarge);
    let origin = RangeServer::start(data.clone(), 0);

    let mut req = req_for(
        format!("{}/file.jar", origin.url),
        dir.clone(),
        &data,
        "mix.jar",
    );
    req.extra_sources = vec![format!("{}/file.jar", relay.url)];
    req.extra_source_max_bytes = 0;

    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None).await;
    assert!(got.is_ok(), "中继 413 后必须回退官方源成功");
    assert_eq!(std::fs::read(dir.join("mix.jar")).unwrap(), data);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn already_verified_file_is_reused() {
    let data = body_bytes(2 * 1024 * 1024);
    let dir = temp_dir("reuse");
    std::fs::write(dir.join("have.jar"), &data).unwrap();

    let req = req_for(
        "http://127.0.0.1:1/none.jar".into(),
        dir.clone(),
        &data,
        "have.jar",
    );
    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None)
        .await
        .expect("已存在且校验通过应零传输");
    assert_eq!(got, data.len() as i64);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mirror_hash_header_skips_body_transfer() {
    let data = body_bytes(512 * 1024);
    let dir = temp_dir("mirrorhash");
    std::fs::write(dir.join("m.jar"), &data).unwrap();
    let server = RangeServer::start_with(data.clone(), 0, Mode::MirrorHash);

    // 期望 sha512 故意写错：本地校验不过，但镜像头 sha1 与本地一致 → 应跳过正文
    let mut req = req_for(format!("{}/m.jar", server.url), dir.clone(), &data, "m.jar");
    req.size = 0;
    req.expected_sha512 = "0".repeat(128);

    let client = reqwest::Client::new();
    let got = download_file(&client, &req, no_abort(), progress(), None)
        .await
        .expect("镜像头命中本地同文件应直接成功");
    assert_eq!(got, data.len() as i64);
    assert_eq!(
        server.hits.load(Ordering::Acquire),
        1,
        "只发一次头请求，不下载正文"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn abort_flag_stops_download() {
    let data = body_bytes(8 * 1024 * 1024);
    let dir = temp_dir("abort");
    let server = RangeServer::start(data.clone(), 30);
    let req = req_for(
        format!("{}/file.jar", server.url),
        dir.clone(),
        &data,
        "abort.jar",
    );

    let flag = Arc::new(AtomicBool::new(false));
    let f = flag.clone();
    let abort: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || f.load(Ordering::Acquire));
    let client = reqwest::Client::new();

    let task =
        tokio::spawn(async move { download_file(&client, &req, abort, progress(), None).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    flag.store(true, Ordering::Release);

    let result = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("取消后必须及时返回")
        .expect("任务不应 panic");
    match result {
        Err(DownloadError::Aborted(_)) => {}
        Ok(_) => {}
        Err(e) => panic!("取消应上抛 Aborted，实际 {e:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
