//! 日志上传测试。
//! 使用临时目录与本地回环服务。

use super::*;
use flate2::read::GzDecoder;
use std::collections::BTreeMap;
use std::io::Read;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("voxlink-upload-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(path.join("logs")).unwrap();
        fs::write(
            path.join("logs").join(LOG_FILE_LATEST),
            "line-1 voxlink punch sample\n",
        )
        .unwrap();
        Self(path)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct Captured {
    headers: HeaderMap,
    body: Vec<u8>,
    route: String,
}
struct Mock {
    base_url: String,
    requests: Arc<Mutex<Vec<Captured>>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Mock {
    fn new(upload_status: u16, delay: Duration) -> Self {
        Self::with_barriers(upload_status, delay, None, None)
    }
    fn with_barriers(
        upload_status: u16,
        delay: Duration,
        upload_started: Option<Arc<std::sync::Barrier>>,
        release_upload: Option<Arc<std::sync::Barrier>>,
    ) -> Self {
        Self::with_release_first(upload_status, delay, upload_started, release_upload, false)
    }

    fn with_release_first(
        upload_status: u16,
        delay: Duration,
        upload_started: Option<Arc<std::sync::Barrier>>,
        release_upload: Option<Arc<std::sync::Barrier>>,
        release_first_only: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let started = upload_started.clone();
        let release = release_upload.clone();
        let release_first = release_first_only;
        let mut upload_index = 0_u32;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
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
                    if let Some(index) = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n".as_slice())
                    {
                        break Some(index + 4);
                    }
                };
                let Some(header_end) = header_end else {
                    continue;
                };
                let headers_text = String::from_utf8_lossy(&request[..header_end]);
                let mut lines = headers_text.lines();
                let request_line = lines.next().unwrap_or_default();
                let route = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_owned();
                let mut headers = HeaderMap::new();
                let mut content_length = 0;
                for line in lines {
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                        if let (Ok(name), Ok(value)) = (
                            HeaderName::from_bytes(name.as_bytes()),
                            HeaderValue::from_str(value.trim()),
                        ) {
                            headers.insert(name, value);
                        }
                    }
                }
                let mut body = request[header_end..].to_vec();
                while body.len() < content_length {
                    let count = stream.read(&mut buffer).unwrap_or(0);
                    if count == 0 {
                        break;
                    }
                    body.extend_from_slice(&buffer[..count]);
                }
                body.truncate(content_length);
                captured.lock().unwrap().push(Captured {
                    headers,
                    body,
                    route: route.clone(),
                });
                if route.ends_with(LOG_ROUTE_UPLOAD) {
                    upload_index += 1;
                    if let Some(started) = &started {
                        if upload_index == 1 {
                            started.wait();
                        }
                    }
                    if let Some(release) = &release {
                        if !release_first || upload_index == 1 {
                            release.wait();
                        }
                    }
                    std::thread::sleep(delay);
                }
                let (status, body) = if route.ends_with(LOG_ROUTE_UPLOAD) {
                    (
                        upload_status,
                        format!(
                            "{{\"success\":{},\"error\":\"REJECTED\"}}",
                            upload_status == 200
                        ),
                    )
                } else {
                    (
                        200,
                        r#"{"success":true,"data":{"opponent":{"uploaded":false}}}"#.to_owned(),
                    )
                };
                let response = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            stop,
            worker: Some(worker),
        }
    }
    fn last(&self, route: &str) -> Captured {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .rev()
            .find(|request| request.route.ends_with(route))
            .cloned()
            .unwrap()
    }
    fn count(&self, route: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.route.ends_with(route))
            .count()
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.base_url.trim_start_matches("http://"));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
use std::net::TcpStream;

/// 串行锁：这组用例会起真实 TCP Mock 与后台线程。
/// 与异步用例共用 crate 级回环锁，避免与其它真实 socket 用例互抢端口。
fn serial_guard() -> std::sync::MutexGuard<'static, ()> {
    crate::loopback_test_mutex()
}

fn config(temp: &Temp, mock: &Mock) -> LogUploadConfig {
    LogUploadConfig {
        timings: Some(Arc::new(Timings {
            upload_delay: Duration::from_millis(20),
            failure_delay: Duration::from_millis(5),
            retry_delay: Duration::from_millis(5),
            poll_interval: Duration::from_millis(5),
            flush_delay: Duration::from_millis(5),
            immediate_delay: Duration::from_millis(1),
            postpone_delay: Duration::from_millis(5),
            request_timeout: Duration::from_secs(2),
            upload_timeout: Duration::from_secs(2),
        })),
        ..LogUploadConfig::new(temp.0.join("settings.json"))
    }
    .tap(|config| config.server_url = mock.base_url.clone())
}
trait Tap: Sized {
    fn tap(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}
impl<T> Tap for T {}

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    // 并发测试负载下 3s 会假失败
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    condition()
}

#[test]
fn response_and_digest_match_go() {
    for (status, body, ok, code, retry) in [
        (
            200,
            r#"{"success":true,"data":{"saved":true}}"#,
            true,
            "",
            0,
        ),
        (
            200,
            r#"{"success":false,"error":"LOG_HASH_MISMATCH"}"#,
            false,
            "LOG_HASH_MISMATCH",
            0,
        ),
        (200, "not json", false, "PARSE_ERROR", 0),
        (429, r#"{"success":false}"#, false, "RATE_LIMITED", 15),
        (
            500,
            r#"{"success":false,"error":"INTERNAL_ERROR"}"#,
            false,
            "INTERNAL_ERROR",
            0,
        ),
        (500, "<html>oops</html>", false, "SERVER_500", 0),
    ] {
        let parsed = log_upload_parse_response(status, body);
        assert_eq!(parsed.success, ok);
        assert_eq!(parsed.code, code);
        assert_eq!(parsed.retry_after, retry);
    }
    assert_eq!(
        log_upload_sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // 安卓必须与桌面区分开（服务端白名单已放行 "android"）。
    assert_eq!(log_upload_client_type("cli", true), "android");
    assert_eq!(log_upload_client_type("cli", false), "cli");
    assert_eq!(log_upload_client_type("app", false), "app");
}

#[test]
fn tail_gzip_and_default_enabled() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let manager = LogUploadManager::new(LogUploadConfig::new(temp.0.join("settings.json")));
    assert!(manager.is_enabled());
    manager.restore_enabled(None);
    assert!(manager.is_enabled());
    manager.restore_enabled(Some(false));
    assert!(!manager.is_enabled());
    manager.restore_enabled(Some(true));
    let payload = manager.build_payload().unwrap();
    assert_eq!(&payload[..2], &[0x1f, 0x8b]);
    let mut decoded = String::new();
    GzDecoder::new(payload.as_slice())
        .read_to_string(&mut decoded)
        .unwrap();
    assert!(decoded.contains("punch sample"));
    let mut data = Vec::new();
    for index in 0..(LOG_MAX_BYTES / 1000 + 2) {
        data.extend_from_slice(format!("BLK{index:07}").as_bytes());
        data.extend(std::iter::repeat_n(b'x', 990));
    }
    data.extend_from_slice(b"TAIL-MARKER-OK");
    fs::write(manager.log_path(), data).unwrap();
    let tail = manager.read_log_tail().unwrap();
    assert_eq!(tail.len(), LOG_MAX_BYTES as usize);
    assert!(tail.ends_with(b"TAIL-MARKER-OK"));
    manager.shutdown();
}

#[test]
fn arm_upload_headers_callback_and_status_shape() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let callbacks = Arc::new(AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let callback_count = callbacks.clone();
    let event_log = events.clone();
    let mut config = config(&temp, &mock);
    config.player_name = Some(r"DESKTOP\alice".to_owned());
    config.event_sink = Some(Arc::new(move |event, data| {
        event_log.lock().unwrap().push((event.to_owned(), data))
    }));
    let manager = LogUploadManager::new(config);
    manager.set_on_uploaded(Arc::new(move || {
        callback_count.fetch_add(1, Ordering::SeqCst);
    }));
    manager.arm(" ABC123 ", false);
    assert!(manager.in_room());
    assert!(wait_for(|| manager.is_upload_finished()));
    let request = mock.last(LOG_ROUTE_UPLOAD);
    for (name, expected) in [
        ("content-type", "application/octet-stream"),
        ("accept", "application/json"),
        ("x-log-role", "joiner"),
        ("x-log-code", "ABC123"),
        ("x-log-version", crate::APP_VERSION),
        ("x-voxlink-version", crate::APP_VERSION),
        ("x-log-client-type", "app"),
        ("x-log-name", "alice"),
    ] {
        assert_eq!(
            request.headers.get(name).unwrap().to_str().unwrap(),
            expected,
            "{name}"
        );
    }
    assert_eq!(
        request
            .headers
            .get("x-log-sha256")
            .unwrap()
            .to_str()
            .unwrap(),
        log_upload_sha256_hex(&request.body)
    );
    assert!(request.headers.get("x-log-duration-ms").is_some());
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|(event, data)| event == "log:uploaded" && data["role"] == "joiner"));
    let status = manager.status();
    assert!(status.uploaded && status.in_room && status.client_type == "app");
    let status_request = mock.last(LOG_ROUTE_STATUS);
    let body: Value = serde_json::from_slice(&status_request.body).unwrap();
    assert_eq!(body["role"], "joiner");
    assert_eq!(body["enabled"], true);
    assert!(body.get("query").is_none());
    manager.shutdown();
}

#[test]
fn failure_disarm_flush_and_exit_upload() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    manager.on_terminal_failure();
    manager.on_terminal_failure();
    manager.disarm();
    assert!(wait_for(|| manager.is_upload_finished()));
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 1);
    manager.shutdown();

    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    manager.on_terminal_failure();
    manager.on_exit();
    assert!(manager.is_upload_finished());
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 1);
    assert_eq!(
        mock.last(LOG_ROUTE_UPLOAD)
            .headers
            .get("x-log-client-type")
            .unwrap(),
        "app"
    );
    manager.shutdown();
}

#[test]
fn exit_gates_and_disabled_upload() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    manager.on_exit();
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 0);
    manager.on_connected();
    manager.on_terminal_failure();
    manager.on_exit();
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 0);
    manager.shutdown();

    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.set_enabled(false);
    manager.arm("ABC123", false);
    std::thread::sleep(Duration::from_millis(60));
    assert!(!manager.is_upload_finished());
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 0);
    manager.shutdown();
}

#[test]
fn stable_window_postpones_and_silent_link_uploads() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    manager.on_connected();
    {
        let mut shared = manager.shared.lock().unwrap();
        shared.tasks.clear();
        shared.upload.upload_task = None;
    }
    manager.run_upload("ABC123");
    {
        let mut shared = manager.shared.lock().unwrap();
        shared.tasks.clear();
        shared.upload.upload_task = None;
    }
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 0);
    manager.shutdown();

    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    manager.on_link_dead();
    assert!(wait_for(|| manager.is_upload_finished()));
    manager.on_link_dead();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 1);
    manager.shutdown();
}

#[test]
fn abandoned_session_uploads_at_exit() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    {
        let mut shared = manager.shared.lock().unwrap();
        shared.upload.punch_start_ms -= ms(LOG_MIN_AGE_FOR_QUIT) + 1000;
    }
    manager.on_exit();
    assert!(manager.is_upload_finished());
    manager.shutdown();
}

#[test]
fn host_waits_for_punch_and_opponent_status_preserves_query() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(200, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", true);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 0);
    {
        let shared = manager.shared.lock().unwrap();
        assert!(shared.upload.poll_task.is_some() || mock.count(LOG_ROUTE_STATUS) >= 2);
    }
    manager.schedule_punch_upload();
    assert!(wait_for(|| manager.is_upload_finished()));
    assert_eq!(
        mock.last(LOG_ROUTE_UPLOAD)
            .headers
            .get("x-log-role")
            .unwrap(),
        "host"
    );
    manager.shutdown();
}

#[test]
fn single_flight_and_retry_do_not_duplicate_success() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let first_started = Arc::new(std::sync::Barrier::new(2));
    let finish_first = Arc::new(std::sync::Barrier::new(2));
    let mock = Mock::with_release_first(
        200,
        Duration::from_millis(30),
        Some(first_started.clone()),
        Some(finish_first.clone()),
        true,
    );
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    {
        let mut shared = manager.shared.lock().unwrap();
        shared.tasks.clear();
        shared.upload.upload_task = None;
    }
    let manager = Arc::new(manager);
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let first = {
        let manager = manager.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            barrier.wait();
            manager.run_upload("ABC123")
        })
    };
    barrier.wait();
    // 首请求已被服务端扣住（release 未放行），此时 in_flight 必为 true
    first_started.wait();
    manager.run_upload("ABC123");
    // 单飞冲突只登记延迟重试：此刻必须仍只有一次真实上传
    // （Go 的 RETRY_DELAY 是 15s，观察窗内不会再发；这里 config 的 5ms 只是加速测试）
    assert_eq!(mock.count(LOG_ROUTE_UPLOAD), 1, "并发调用不得重复上传");
    finish_first.wait();
    first.join().unwrap();
    assert!(wait_for(|| manager.is_upload_finished()));
    manager.shutdown();
    assert!(manager.status().uploaded);
}

#[test]
fn rejected_upload_retries_three_times() {
    // 用例共用回环 Mock 与线程池，串行避免互相干扰
    let _serial = serial_guard();
    let temp = Temp::new();
    let mock = Mock::new(500, Duration::ZERO);
    let manager = LogUploadManager::new(config(&temp, &mock));
    manager.arm("ABC123", false);
    // 摘掉 arm 排的调度任务，避免与显式调用并发
    {
        let mut shared = manager.shared.lock().unwrap();
        shared.tasks.clear();
        shared.upload.upload_task = None;
    }
    manager.run_upload("ABC123");
    let ok = wait_for(|| mock.count(LOG_ROUTE_UPLOAD) == 3);
    assert!(ok, "实际请求数={}", mock.count(LOG_ROUTE_UPLOAD));
    assert!(!manager.is_upload_finished());
    manager.shutdown();
}

#[test]
fn log_literals_are_sanitized_and_stable() {
    let map: BTreeMap<&str, usize> = [("info", 0), ("warn", 0), ("debug", 0)]
        .into_iter()
        .collect();
    assert_eq!(map.len(), 3);
    for literal in [
        "log_upload_armed role=joiner",
        "log_upload_terminal_failure_upload_in_5s",
        "log_upload_link_dead_upload_now",
        "log_upload_uploaded role=host bytes=20480",
        "log_upload_shutdown_ok cause=failed bytes=20480",
        "log_upload_shutdown_rejected http=413",
    ] {
        assert_eq!(sanitize_net_log_message(literal), literal);
    }
    assert!(!sanitize_net_log_message("dial tcp 192.0.2.9:443 timeout").contains("192.0.2.9"));
}

/// 线上实测：Windows 中文环境 latest.log 是 GBK，直接上传会让服务端页面显示乱码，
/// 导致日志里最有价值的中文状态行无法检索。锁住"GBK 必须转成可读 UTF-8"。
#[test]
fn gbk_log_bytes_are_transcoded_to_utf8() {
    // "已连接" 的 GBK 编码 = D2 D1 C1 AC BD D3
    let gbk = vec![0xD2u8, 0xD1, 0xC1, 0xAC, 0xBD, 0xD3];
    assert!(
        std::str::from_utf8(&gbk).is_err(),
        "前提：这段字节不是合法 UTF-8"
    );
    let out = normalize_log_bytes_to_utf8(gbk);
    let text = std::str::from_utf8(&out).expect("转码后必须是合法 UTF-8");
    assert_eq!(text, "已连接", "GBK 中文必须还原成可读文本");
}

/// 已经是 UTF-8 的内容必须原样保留，不能二次转换破坏。
#[test]
fn utf8_log_bytes_pass_through_unchanged() {
    let raw = "已连接 OK\n".as_bytes().to_vec();
    let out = normalize_log_bytes_to_utf8(raw.clone());
    assert_eq!(out, raw, "合法 UTF-8 不应被改写");
}

/// 生产 Go 服务端只从 `?route=`（或 `/api/v1/`）解析路由：裸路径 `/log/status` 会 404。
#[test]
fn route_url_uses_query_route() {
    assert_eq!(
        route_url("https://link.voxdev.top/", LOG_ROUTE_STATUS),
        "https://link.voxdev.top/?route=/log/status"
    );
    assert_eq!(
        route_url("http://127.0.0.1:1145", LOG_ROUTE_UPLOAD),
        "http://127.0.0.1:1145/?route=/log/upload"
    );
    let mut config = LogUploadConfig::new(std::path::PathBuf::from("settings.json"));
    config.server_url = "https://link.voxdev.top".to_owned();
    assert_eq!(
        route(&config, LOG_ROUTE_STATUS),
        "https://link.voxdev.top/?route=/log/status"
    );
}
