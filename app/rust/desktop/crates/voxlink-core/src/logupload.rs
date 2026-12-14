//! 日志上传状态机。
//! 对照 logupload.go，单工作线程串行调度。

use crate::logfile::{sanitize_net_log_message, LogFiles, LOG_FILE_LATEST};
use flate2::write::GzEncoder;
use flate2::Compression;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LOG_UPLOAD_DELAY: Duration = Duration::from_secs(90);
pub const LOG_STABLE_WINDOW: Duration = Duration::from_secs(120);

/// 成功样本采样率：稳定连接后正常退出，每 N 次才上传一次。
///
/// 失败样本必须全量上传（那是排障依据），成功样本只需少量用于对照，
/// 否则成功样本会淹没失败样本，也会给服务端和玩家带宽增加无谓负担。
pub const STABLE_SUCCESS_SAMPLE_EVERY: u32 = 5;
static STABLE_SUCCESS_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub const LOG_ACTIVITY_TIMEOUT: Duration = Duration::from_secs(15);
pub const LOG_HOST_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
pub const LOG_FAILURE_DELAY: Duration = Duration::from_secs(5);
pub const LOG_MIN_AGE_FOR_QUIT: Duration = Duration::from_secs(30);
pub const LOG_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(6);
pub const LOG_SHUTDOWN_CONNECT: Duration = Duration::from_secs(4);
pub const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const LOG_MAX_ATTEMPTS: u32 = 3;
pub const LOG_RETRY_DELAY: Duration = Duration::from_secs(15);
pub const LOG_ROUTE_STATUS: &str = "/log/status";
pub const LOG_ROUTE_UPLOAD: &str = "/log/upload";
pub const LOG_POLL_INTERVAL: Duration = Duration::from_secs(5);
pub const LOG_UPLOAD_OR_TIMEOUT: Duration = Duration::from_secs(90);
pub const LOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
pub const LOG_ACTIVITY_THROTTLE: Duration = Duration::from_secs(1);
pub const LOG_POSTPONE_INTERVAL: Duration = Duration::from_secs(15);
pub const LOG_FLUSH_ON_DISARM_DELAY: Duration = Duration::from_millis(200);
pub const LOG_IMMEDIATE_DELAY: Duration = Duration::from_millis(1);
pub const LOG_RATE_LIMITED_RETRY_SEC: u32 = 15;
pub const LOG_MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;

pub type LogFilesProvider = dyn Fn() -> Option<LogFiles> + Send + Sync;
pub type LogSink = dyn Fn(&str, &str) + Send + Sync;
pub type EventSink = dyn Fn(&str, Value) + Send + Sync;
pub type UploadedCallback = dyn Fn() + Send + Sync;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogApiResponse {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(rename = "retryAfter", default)]
    pub retry_after: u32,
}

impl LogApiResponse {
    pub fn opponent_uploaded(&self) -> bool {
        self.success
            && self
                .data
                .as_ref()
                .and_then(|d| d.get("opponent"))
                .and_then(|o| o.get("uploaded"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }
}

pub fn log_upload_sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn log_upload_client_type(client_type: &str, android: bool) -> String {
    // 安卓必须与桌面区分开：后台来源占比与问题定位都依赖这一点。
    // 服务端白名单已同步放行 "android"（loguploader.go normalizeLogClientTypeValue）。
    if android {
        "android".to_owned()
    } else {
        client_type.to_owned()
    }
}

pub fn log_upload_parse_response(status: u16, body: &str) -> LogApiResponse {
    if status == 200 {
        return log_upload_from_http_body(body);
    }
    if status == 429 {
        return LogApiResponse {
            success: false,
            code: "RATE_LIMITED".to_owned(),
            message: "RATE_LIMITED".to_owned(),
            retry_after: LOG_RATE_LIMITED_RETRY_SEC,
            ..LogApiResponse::default()
        };
    }
    log_upload_try_parse_error(body).unwrap_or_else(|| {
        let code = format!("SERVER_{status}");
        LogApiResponse {
            code: code.clone(),
            message: code,
            ..LogApiResponse::default()
        }
    })
}

pub fn log_upload_from_http_body(body: &str) -> LogApiResponse {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(map)) => log_upload_from_map(map),
        _ => LogApiResponse {
            code: "PARSE_ERROR".to_owned(),
            message: "响应解析失败".to_owned(),
            ..LogApiResponse::default()
        },
    }
}

pub fn log_upload_from_map(map: serde_json::Map<String, Value>) -> LogApiResponse {
    LogApiResponse {
        success: map.get("success").and_then(Value::as_bool).unwrap_or(false),
        code: map
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        message: map
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        data: map.get("data").filter(|v| v.is_object()).cloned(),
        retry_after: map
            .get("retryAfter")
            .and_then(Value::as_f64)
            .map(|v| v as u32)
            .unwrap_or(0),
    }
}

pub fn log_upload_try_parse_error(body: &str) -> Option<LogApiResponse> {
    match serde_json::from_str::<Value>(body).ok()? {
        Value::Object(map) if map.contains_key("success") => Some(log_upload_from_map(map)),
        _ => None,
    }
}

#[derive(Clone)]
pub struct LogUploadConfig {
    pub settings_path: PathBuf,
    pub server_url: String,
    pub client_type: String,
    pub version: String,
    pub android: bool,
    pub log_files: Option<Arc<LogFilesProvider>>,
    pub log_sink: Option<Arc<LogSink>>,
    pub event_sink: Option<Arc<EventSink>>,
    pub player_name: Option<String>,
    pub timings: Option<Arc<Timings>>,
}

impl std::fmt::Debug for LogUploadConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogUploadConfig")
            .field("settings_path", &self.settings_path)
            .field("server_url", &self.server_url)
            .field("client_type", &self.client_type)
            .field("version", &self.version)
            .field("android", &self.android)
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Timings {
    pub upload_delay: Duration,
    pub failure_delay: Duration,
    pub retry_delay: Duration,
    pub poll_interval: Duration,
    pub flush_delay: Duration,
    pub immediate_delay: Duration,
    pub postpone_delay: Duration,
    pub request_timeout: Duration,
    pub upload_timeout: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            upload_delay: LOG_UPLOAD_DELAY,
            failure_delay: LOG_FAILURE_DELAY,
            retry_delay: LOG_RETRY_DELAY,
            poll_interval: LOG_POLL_INTERVAL,
            flush_delay: LOG_FLUSH_ON_DISARM_DELAY,
            immediate_delay: LOG_IMMEDIATE_DELAY,
            postpone_delay: LOG_POSTPONE_INTERVAL,
            request_timeout: LOG_REQUEST_TIMEOUT,
            upload_timeout: LOG_UPLOAD_OR_TIMEOUT,
        }
    }
}

impl LogUploadConfig {
    pub fn new(settings_path: impl Into<PathBuf>) -> Self {
        Self {
            settings_path: settings_path.into(),
            server_url: crate::DEFAULT_SERVER_URL.to_owned(),
            // 桌面 app / CLI cli（由 VOXLINK_CLIENT_TYPE 指定）/ 安卓 android。
            // 三端必须能区分，否则后台来源占比与问题定位全糊在一起。
            client_type: std::env::var("VOXLINK_CLIENT_TYPE")
                .ok()
                .filter(|v| matches!(v.as_str(), "app" | "cli" | "mod"))
                .unwrap_or_else(|| "app".to_owned()),
            version: crate::APP_VERSION.to_owned(),
            android: cfg!(target_os = "android"),
            log_files: None,
            log_sink: None,
            event_sink: None,
            player_name: None,
            timings: None,
        }
    }

    pub fn with_log_files(mut self, provider: Arc<LogFilesProvider>) -> Self {
        self.log_files = Some(provider);
        self
    }

    pub fn with_event_sink(mut self, sink: Arc<EventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    pub fn with_log_sink(mut self, sink: Arc<LogSink>) -> Self {
        self.log_sink = Some(sink);
        self
    }

    /// 覆盖上报的客户端类型（桌面 app / CLI cli）。
    /// 安卓恒为 android，与桌面区分开，便于后台按平台定位问题。
    pub fn with_client_type(mut self, client_type: impl Into<String>) -> Self {
        self.client_type = client_type.into();
        self
    }
}

#[derive(Debug, Default)]
pub struct LogUploadStatus {
    pub enabled: bool,
    pub uploaded: bool,
    pub in_room: bool,
    pub client_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Upload,
    Poll,
}

/// `upload_gate` 的三种结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadGate {
    /// 该传了。
    Proceed,
    /// 已重新排期，本次不传。
    Postpone,
    /// 成功会话，不该传。
    Skip,
}

#[derive(Debug, Clone)]
struct Task {
    id: u64,
    kind: TaskKind,
    code: String,
    attempts_left: u32,
    deadline: Instant,
}

#[derive(Default)]
struct UploadState {
    active_code: Option<String>,
    active_is_host: bool,
    punch_start_ms: i64,
    connected_ms: i64,
    last_active_ms: i64,
    last_report_ms: i64,
    role: String,
    failure_armed: bool,
    uploaded: bool,
    in_flight: bool,
    upload_task: Option<u64>,
    poll_task: Option<u64>,
    on_uploaded: Option<Arc<UploadedCallback>>,
}

struct Shared {
    worker_enabled: AtomicBool,
    upload: UploadState,
    tasks: VecDeque<Task>,
    next_id: u64,
    stopping: bool,
}

use std::collections::VecDeque;

impl Default for Shared {
    fn default() -> Self {
        Self {
            worker_enabled: AtomicBool::new(true),
            upload: UploadState::default(),
            tasks: VecDeque::new(),
            next_id: 0,
            stopping: false,
        }
    }
}

pub struct LogUploadManager {
    config: LogUploadConfig,
    _client: reqwest::Client,
    enabled: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    commands: mpsc::Sender<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Clone for LogUploadManager {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            _client: self._client.clone(),
            enabled: Arc::clone(&self.enabled),
            shared: Arc::clone(&self.shared),
            commands: self.commands.clone(),
            worker: Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for LogUploadManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogUploadManager")
            .field("status", &self.status())
            .finish()
    }
}

impl LogUploadManager {
    pub fn new(config: LogUploadConfig) -> Self {
        let timings = *config.timings.as_deref().unwrap_or(&Timings::default());
        let client = reqwest::Client::builder()
            .timeout(timings.upload_timeout.min(timings.request_timeout))
            .connect_timeout(timings.request_timeout)
            .http1_only()
            .build()
            .unwrap();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (commands, receiver) = mpsc::channel();
        let manager = Self {
            config,
            _client: client,
            enabled: Arc::new(AtomicBool::new(true)),
            shared,
            commands,
            worker: Mutex::new(None),
        };
        let worker_shared = Arc::downgrade(&manager.shared);
        let worker_config = manager.config.clone();
        let worker_client = manager._client.clone();
        let worker_enabled = manager.worker_enabled();
        let worker = thread::Builder::new()
            .name("voxlink-log-upload".to_owned())
            .spawn(move || {
                run_worker(
                    receiver,
                    worker_shared,
                    worker_config,
                    worker_client,
                    worker_enabled,
                )
            })
            .expect("无法启动日志上传线程");
        *manager.worker.lock().unwrap() = Some(worker);
        manager
    }

    fn worker_enabled(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.enabled)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        self.shared
            .lock()
            .unwrap()
            .worker_enabled
            .store(enabled, Ordering::SeqCst);
        self.log("info", &format!("log_upload_enabled={enabled}"));
    }

    pub fn restore_enabled(&self, value: Option<bool>) {
        self.set_enabled(value.unwrap_or(true));
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn status(&self) -> LogUploadStatus {
        let shared = self.shared.lock().unwrap();
        LogUploadStatus {
            enabled: self.is_enabled(),
            uploaded: shared.upload.uploaded,
            in_room: shared.upload.active_code.is_some(),
            client_type: self.client_type(),
        }
    }

    pub fn in_room(&self) -> bool {
        self.shared.lock().unwrap().upload.active_code.is_some()
    }
    pub fn is_upload_finished(&self) -> bool {
        self.shared.lock().unwrap().upload.uploaded
    }

    pub fn set_on_uploaded(&self, callback: Arc<UploadedCallback>) {
        self.shared.lock().unwrap().upload.on_uploaded = Some(callback);
    }

    pub fn arm(&self, code: &str, is_host: bool) {
        let code = code.trim();
        if code.is_empty() {
            return;
        }
        let now = now_ms();
        let role = if is_host { "host" } else { "joiner" };
        let mut shared = self.shared.lock().unwrap();
        cancel_all(&mut shared);
        let callback = shared.upload.on_uploaded.take();
        shared.upload = UploadState {
            active_code: Some(code.to_owned()),
            active_is_host: is_host,
            punch_start_ms: now,
            role: role.to_owned(),
            on_uploaded: callback,
            ..UploadState::default()
        };
        if is_host {
            let poll = schedule(
                &mut shared,
                TaskKind::Poll,
                code.to_owned(),
                self.timings().poll_interval,
                0,
            );
            shared.upload.poll_task = Some(poll);
        } else {
            let upload = schedule(
                &mut shared,
                TaskKind::Upload,
                code.to_owned(),
                self.timings().upload_delay,
                LOG_MAX_ATTEMPTS,
            );
            shared.upload.upload_task = Some(upload);
        }
        drop(shared);
        self.notify_worker();
        self.log("info", &format!("log_upload_armed role={role}"));
        let config = self.config.clone();
        let client = self._client.clone();
        let code = code.to_owned();
        let role = role.to_owned();
        // 玩家可能早已关掉上传开关；登记状态必须如实上报，否则服务端会以为本端会传。
        let enabled_flag = self.is_enabled();
        let _ = thread::Builder::new()
            .name("voxlink-log-status".to_owned())
            .spawn(move || {
                report_status_request(&config, &client, &code, &role, false, enabled_flag);
            });
    }

    pub fn schedule_punch_upload(&self) {
        let now = now_ms();
        let mut shared = self.shared.lock().unwrap();
        if !shared.upload.active_is_host || shared.upload.uploaded {
            return;
        }
        // 房主自身仍在稳定连接中时，新玩家进房打洞不得重置上传计时器。
        //
        // 旧实现只在「已稳定 120s 后」就拦截，于是房主连上但不足 2 分钟时
        // 来个新玩家就会把计时器重置，把这段本来成功的会话当成失败样本上传。
        // 判据改成"当下是否仍在稳定连接"：只要还连着且链路仍在活动，
        // 就与本次打洞无关。与模组 LogUploadManager.schedulePunchUpload 同源。
        if shared.upload.connected_ms > 0
            && now - shared.upload.connected_ms >= ms(LOG_STABLE_WINDOW)
            && now - shared.upload.last_active_ms <= ms(LOG_ACTIVITY_TIMEOUT)
        {
            return;
        }
        let Some(code) = shared.upload.active_code.clone() else {
            return;
        };
        let old = shared.upload.upload_task;
        cancel_task(&mut shared, old);
        shared.upload.punch_start_ms = now;
        let upload = schedule(
            &mut shared,
            TaskKind::Upload,
            code.clone(),
            self.timings().upload_delay,
            LOG_MAX_ATTEMPTS,
        );
        shared.upload.upload_task = Some(upload);
        let old = shared.upload.poll_task;
        cancel_task(&mut shared, old);
        let poll = schedule(
            &mut shared,
            TaskKind::Poll,
            code,
            self.timings().poll_interval,
            0,
        );
        shared.upload.poll_task = Some(poll);
        drop(shared);
        self.notify_worker();
        self.log("info", "log_upload_host_punch_timer_rearmed");
    }

    pub fn on_connected(&self) {
        let now = now_ms();
        let mut shared = self.shared.lock().unwrap();
        shared.upload.connected_ms = now;
        shared.upload.last_active_ms = now;
    }

    pub fn on_transport_activity(&self) {
        let now = now_ms();
        let mut shared = self.shared.lock().unwrap();
        if now - shared.upload.last_report_ms >= ms(LOG_ACTIVITY_THROTTLE) {
            shared.upload.last_report_ms = now;
            shared.upload.last_active_ms = now;
        }
    }

    pub fn on_disconnected(&self) {
        let mut shared = self.shared.lock().unwrap();
        let (dropped, stable, armed, code) = {
            let up = &shared.upload;
            let connected = up.connected_ms;
            let now = crate::relay::system_now_ms();
            let stayed = if connected > 0 { now - connected } else { 0 };
            (
                connected > 0 && !up.uploaded,
                stayed >= ms(LOG_STABLE_WINDOW),
                up.failure_armed,
                up.active_code.clone(),
            )
        };
        // 坏的必传、好的少量采样（与模组端同一策略）。
        //
        // 稳定连接后**正常**退出才算成功样本，按 1/5 采样上传；
        // 若已由 on_terminal_failure/on_link_dead 判定为链路异常（failure_armed），
        // 即使已过稳定窗也必须当失败样本立即上传——那正是"稳定后崩"的唯一证据。
        let mut sample_skip = false;
        if dropped && stable && !armed {
            let n = STABLE_SUCCESS_COUNTER.fetch_add(1, Ordering::SeqCst) + 1;
            if n % STABLE_SUCCESS_SAMPLE_EVERY != 0 {
                sample_skip = true;
            }
        }
        if dropped && !sample_skip {
            if let Some(code) = code {
                let old = shared.upload.upload_task;
                cancel_task(&mut shared, old);
                let upload = schedule(
                    &mut shared,
                    TaskKind::Upload,
                    code,
                    self.timings().immediate_delay,
                    LOG_MAX_ATTEMPTS,
                );
                shared.upload.upload_task = Some(upload);
            }
        }
        shared.upload.connected_ms = 0;
        drop(shared);
        if dropped && !sample_skip {
            self.notify_worker();
            if armed && stable {
                self.log("info", "log_upload_stable_session_link_dead_upload_now");
            } else {
                self.log(
                    "info",
                    "log_upload_link_dropped_inside_stable_window_upload_now",
                );
            }
        }
    }

    pub fn on_link_dead(&self) {
        let mut shared = self.shared.lock().unwrap();
        if shared.upload.active_code.is_none() || shared.upload.uploaded {
            return;
        }
        let code = shared.upload.active_code.clone().unwrap();
        let old = shared.upload.upload_task;
        cancel_task(&mut shared, old);
        let upload = schedule(
            &mut shared,
            TaskKind::Upload,
            code,
            self.timings().immediate_delay,
            LOG_MAX_ATTEMPTS,
        );
        shared.upload.upload_task = Some(upload);
        drop(shared);
        self.notify_worker();
        self.log("info", "log_upload_link_dead_upload_now");
    }

    pub fn on_terminal_failure(&self) {
        let mut shared = self.shared.lock().unwrap();
        if shared.upload.active_code.is_none()
            || shared.upload.uploaded
            || shared.upload.failure_armed
        {
            return;
        }
        shared.upload.failure_armed = true;
        let code = shared.upload.active_code.clone().unwrap();
        let old = shared.upload.upload_task;
        cancel_task(&mut shared, old);
        let upload = schedule(
            &mut shared,
            TaskKind::Upload,
            code,
            self.timings().failure_delay,
            LOG_MAX_ATTEMPTS,
        );
        shared.upload.upload_task = Some(upload);
        drop(shared);
        self.notify_worker();
        self.log("info", "log_upload_terminal_failure_upload_in_5s");
    }

    pub fn disarm(&self) {
        let mut shared = self.shared.lock().unwrap();
        let flush = shared.upload.failure_armed
            && !shared.upload.uploaded
            && shared.upload.active_code.is_some();
        let code = shared.upload.active_code.clone();
        cancel_all(&mut shared);
        if flush && self.is_enabled() {
            shared.upload.active_code = code.clone();
            let upload = schedule(
                &mut shared,
                TaskKind::Upload,
                code.unwrap(),
                self.timings().flush_delay,
                LOG_MAX_ATTEMPTS,
            );
            shared.upload.upload_task = Some(upload);
        } else {
            shared.upload.active_code = None;
        }
        drop(shared);
        if flush {
            self.notify_worker();
            self.log("info", "log_upload_left_room_after_terminal_failure_flush");
        }
    }

    /// 必须在清理会话前调用。
    pub fn on_exit(&self) {
        let (code, connected, start, failed) = {
            let s = self.shared.lock().unwrap();
            (
                s.upload.active_code.clone().unwrap_or_default(),
                s.upload.connected_ms,
                s.upload.punch_start_ms,
                s.upload.failure_armed,
            )
        };
        if code.is_empty() || !self.is_enabled() {
            return;
        }
        {
            let s = self.shared.lock().unwrap();
            if s.upload.uploaded || s.upload.in_flight {
                return;
            }
        }
        if connected > 0 {
            return;
        }
        let abandoned = now_ms() - start >= ms(LOG_MIN_AGE_FOR_QUIT);
        if !failed && !abandoned {
            return;
        }
        let Some(payload) = self.build_payload() else {
            return;
        };
        let (role, duration) = {
            let s = self.shared.lock().unwrap();
            (
                s.upload.role.clone(),
                (now_ms() - s.upload.punch_start_ms).max(0) as u64,
            )
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            self._client
                .post(self.route(LOG_ROUTE_UPLOAD))
                .headers(upload_headers(
                    &self.config,
                    &payload,
                    &code,
                    &role,
                    duration,
                ))
                .body(payload.clone())
                .timeout(LOG_SHUTDOWN_TIMEOUT)
                .send()
                .await
        });
        match result {
            Ok(response) if response.status().is_success() => {
                self.mark_uploaded();
                let cause = if failed { "failed" } else { "unfinished" };
                self.log(
                    "info",
                    &format!(
                        "log_upload_shutdown_ok cause={cause} bytes={}",
                        payload.len()
                    ),
                );
            }
            Ok(response) => self.log(
                "warn",
                &format!(
                    "log_upload_shutdown_rejected http={}",
                    response.status().as_u16()
                ),
            ),
            Err(_) => self.log("warn", "log_upload_shutdown_failed err=network"),
        }
    }

    pub fn shutdown(&self) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.stopping = true;
            shared.tasks.clear();
        }
        self.notify_worker();
        if let Some(worker) = self.worker.lock().unwrap().take() {
            let _ = worker.join();
        }
    }

    pub fn log_path(&self) -> PathBuf {
        self.config
            .settings_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("logs")
            .join(LOG_FILE_LATEST)
    }

    pub fn read_log_tail(&self) -> Option<Vec<u8>> {
        let path = self.log_path();
        let metadata = match fs::metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => {
                self.log("info", "log_upload_latest_log_missing_skip");
                return None;
            }
        };
        if metadata.len() == 0 {
            return Some(Vec::new());
        }
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(_) => {
                self.log("warn", "log_upload_read_latest_log_failed err=open");
                return None;
            }
        };
        let length = metadata.len();
        let count = length.min(LOG_MAX_BYTES);
        if file.seek(SeekFrom::Start(length - count)).is_err() {
            self.log("warn", "log_upload_read_latest_log_failed err=seek");
            return None;
        }
        let mut data = vec![0; count as usize];
        if file.read_exact(&mut data).is_err() {
            self.log("warn", "log_upload_read_latest_log_failed err=read");
            return None;
        }
        Some(normalize_log_bytes_to_utf8(data))
    }

    pub fn build_payload(&self) -> Option<Vec<u8>> {
        let raw = self.read_log_tail()?;
        if raw.is_empty() {
            self.log("info", "log_upload_no_log_content_skip");
            return None;
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw).ok()?;
        encoder.finish().ok()
    }

    fn timings(&self) -> Timings {
        *self
            .config
            .timings
            .as_deref()
            .unwrap_or(&Timings::default())
    }
    fn client_type(&self) -> String {
        log_upload_client_type(&self.config.client_type, self.config.android)
    }
    fn route(&self, route: &str) -> String {
        format!(
            "{}/{}",
            self.config.server_url.trim_end_matches('/'),
            route.trim_start_matches('/')
        )
    }
    fn notify_worker(&self) {
        let _ = self.commands.send(());
    }

    fn log(&self, level: &str, message: &str) {
        let clean = sanitize_net_log_message(message);
        if let Some(sink) = &self.config.log_sink {
            sink(level, &clean);
        }
    }

    /// 生产路径的"是否该在此时上传"判据（对齐 Java `LogUploadManager.runUpload`）。
    ///
    /// 三种结局：
    /// - `Proceed`：该传了（链路已静默，或从未建立过连接）
    /// - `Postpone`：连接还不满稳定窗，推迟到 `postpone_delay` 后再判
    /// - `Skip`：连接已稳定超过 120s，这是成功会话，不该占失败样本池
    fn upload_gate(&self, code: &str) -> UploadGate {
        upload_gate_for(code, &self.config, &self.shared)
    }

    #[cfg(test)]
    fn run_upload(&self, code: &str) {
        if self.shared.lock().unwrap().upload.active_code.as_deref() != Some(code) {
            return;
        }
        if !self.is_enabled() {
            self.log("info", "log_upload_skipped_disabled_by_player");
            return;
        }
        if self.is_upload_finished() {
            return;
        }
        {
            let mut shared = self.shared.lock().unwrap();
            let connected = shared.upload.connected_ms;
            let last_active = shared.upload.last_active_ms;
            let now = now_ms();
            if connected > 0 {
                if now - last_active > ms(LOG_ACTIVITY_TIMEOUT) {
                    self.log("info", "log_upload_transport_silent_upload_now");
                } else if now - connected < ms(LOG_STABLE_WINDOW) {
                    let old = shared.upload.upload_task;
                    cancel_task(&mut shared, old);
                    let upload = schedule(
                        &mut shared,
                        TaskKind::Upload,
                        code.to_owned(),
                        self.timings().postpone_delay,
                        LOG_MAX_ATTEMPTS,
                    );
                    shared.upload.upload_task = Some(upload);
                    return;
                } else {
                    self.log("info", "log_upload_connection_stable_skip");
                    return;
                }
            }
        }
        self.upload_with_retry(code, LOG_MAX_ATTEMPTS);
    }

    #[cfg(test)]
    fn upload_with_retry(&self, code: &str, mut attempts_left: u32) {
        loop {
            {
                let mut shared = self.shared.lock().unwrap();
                if shared.upload.active_code.as_deref() != Some(code) {
                    return;
                }
                if shared.upload.in_flight {
                    self.log("info", "log_upload_already_in_flight_retry_in_15s");
                    if let Some(code) = shared.upload.active_code.clone() {
                        let old = shared.upload.upload_task;
                        cancel_task(&mut shared, old);
                        let upload = schedule(
                            &mut shared,
                            TaskKind::Upload,
                            code,
                            self.timings().retry_delay,
                            attempts_left,
                        );
                        shared.upload.upload_task = Some(upload);
                    }
                    return;
                }
                shared.upload.in_flight = true;
            }
            let Some(payload) = self.build_payload() else {
                self.shared.lock().unwrap().upload.in_flight = false;
                return;
            };
            let (role, duration) = {
                let s = self.shared.lock().unwrap();
                (
                    s.upload.role.clone(),
                    (now_ms() - s.upload.punch_start_ms).max(0) as u64,
                )
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let result = runtime.block_on(async {
                self._client
                    .post(self.route(LOG_ROUTE_UPLOAD))
                    .headers(upload_headers(
                        &self.config,
                        &payload,
                        code,
                        &role,
                        duration,
                    ))
                    .body(payload.clone())
                    .send()
                    .await
            });
            let response = match result {
                Ok(response) => {
                    let status = response.status().as_u16();
                    let body =
                        runtime.block_on(async { response.text().await.unwrap_or_default() });
                    log_upload_parse_response(status, &body)
                }
                Err(error) => LogApiResponse {
                    code: if error.is_timeout() {
                        "timeout".to_owned()
                    } else {
                        "network".to_owned()
                    },
                    ..LogApiResponse::default()
                },
            };
            if self.is_upload_finished() {
                return;
            }
            let callback = {
                let mut shared = self.shared.lock().unwrap();
                if shared.upload.uploaded {
                    return;
                }
                shared.upload.in_flight = false;
                if response.success {
                    shared.upload.uploaded = true;
                    shared.upload.on_uploaded.clone()
                } else {
                    None
                }
            };
            if response.success {
                self.log(
                    "info",
                    &format!("log_upload_uploaded role={role} bytes={}", payload.len()),
                );
                if let Some(callback) = callback {
                    callback();
                }
                self.emit("log:uploaded", json!({"role": role}));
                return;
            }
            if attempts_left > 1 {
                attempts_left -= 1;
                self.log(
                    "warn",
                    &format!("log_upload_failed retry_left={attempts_left}"),
                );
                std::thread::sleep(self.timings().retry_delay);
                if self.shared.lock().unwrap().upload.active_code.as_deref() != Some(code) {
                    return;
                }
            } else {
                self.log(
                    "warn",
                    &format!("log_upload_gave_up code={}", response.code),
                );
                return;
            }
        }
    }

    fn mark_uploaded(&self) {
        let callback = {
            let mut shared = self.shared.lock().unwrap();
            shared.upload.uploaded = true;
            shared.upload.on_uploaded.clone()
        };
        if let Some(callback) = callback {
            callback();
        }
        let role = self.shared.lock().unwrap().upload.role.clone();
        self.emit("log:uploaded", json!({"role": role}));
    }

    fn emit(&self, event: &str, data: Value) {
        if let Some(sink) = &self.config.event_sink {
            sink(event, data);
        }
    }
}

impl Drop for LogUploadManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn report_status_request(
    config: &LogUploadConfig,
    client: &reqwest::Client,
    code: &str,
    role: &str,
    query: bool,
    enabled: bool,
) {
    // enabled 必须是玩家的真实开关：写死 true 会让「已关闭上传」的玩家在服务端
    // 仍被登记为已启用，既污染后台统计，也会让对手误判"对手已上传"。
    let mut body = json!({"code": code, "role": role, "enabled": enabled});
    if query {
        body["query"] = json!(true);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        client
            .post(route(config, LOG_ROUTE_STATUS))
            .headers(json_headers(config))
            .json(&body)
            .send()
            .await
    });
    if let Ok(response) = result {
        let status = response.status().as_u16();
        let body = runtime.block_on(async { response.text().await.unwrap_or_default() });
        let parsed = log_upload_parse_response(status, &body);
        if !query && !parsed.success {
            if let Some(sink) = &config.log_sink {
                sink(
                    "warn",
                    &format!("log_upload_status_report_failed code={}", parsed.code),
                );
            }
        }
    }
}

fn username() -> Option<String> {
    let name = if cfg!(target_os = "windows") {
        std::env::var("USERNAME").ok()
    } else {
        std::env::var("USER").ok()
    };
    name.filter(|name| !name.is_empty())
}

fn json_headers(config: &LogUploadConfig) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&format!("VoxLink-App/{}", config.version)).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-voxlink-version"),
        HeaderValue::from_str(&config.version).unwrap(),
    );
    headers
}

fn upload_headers(
    config: &LogUploadConfig,
    payload: &[u8],
    code: &str,
    role: &str,
    duration_ms: u64,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(&format!("VoxLink-App/{}", config.version)).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-voxlink-version"),
        HeaderValue::from_str(&config.version).unwrap(),
    );
    headers.insert(
        HeaderName::from_static("x-log-sha256"),
        HeaderValue::from_str(&log_upload_sha256_hex(payload)).unwrap(),
    );
    for (name, value) in [
        ("x-log-role", role),
        ("x-log-code", code),
        ("x-log-version", config.version.as_str()),
        (
            "x-log-client-type",
            &log_upload_client_type(&config.client_type, config.android),
        ),
    ] {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    let player_name = config.player_name.clone().or_else(username);
    if let Some(name) = player_name.as_deref().filter(|v| !v.is_empty()) {
        let name = name.rsplit('\\').next().unwrap_or(name);
        if let Ok(value) = HeaderValue::from_str(name) {
            headers.insert(HeaderName::from_static("x-log-name"), value);
        }
    }
    headers.insert(
        HeaderName::from_static("x-log-duration-ms"),
        HeaderValue::from_str(&duration_ms.to_string()).unwrap(),
    );
    headers
}

fn schedule(
    shared: &mut Shared,
    kind: TaskKind,
    code: String,
    delay: Duration,
    attempts_left: u32,
) -> u64 {
    shared.next_id += 1;
    let id = shared.next_id;
    shared.tasks.push_back(Task {
        id,
        kind,
        code,
        attempts_left,
        deadline: Instant::now() + delay,
    });
    id
}

fn cancel_task(shared: &mut Shared, id: Option<u64>) {
    if let Some(id) = id {
        shared.tasks.retain(|task| task.id != id);
    }
}

fn cancel_all(shared: &mut Shared) {
    shared.tasks.clear();
    shared.upload.upload_task = None;
    shared.upload.poll_task = None;
}

fn next_task(shared: &Shared) -> Option<Task> {
    shared
        .tasks
        .iter()
        .min_by_key(|task| task.deadline)
        .cloned()
}

fn take_task(shared: &mut Shared, id: u64) {
    shared.tasks.retain(|task| task.id != id);
}

fn run_worker(
    commands: mpsc::Receiver<()>,
    shared: std::sync::Weak<Mutex<Shared>>,
    config: LogUploadConfig,
    client: reqwest::Client,
    enabled: Arc<AtomicBool>,
) {
    #[allow(clippy::never_loop)]
    loop {
        if commands.recv().is_err() {
            return;
        }
        loop {
            let (task, wait) = {
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let mut shared = shared.lock().unwrap();
                if shared.stopping {
                    return;
                }
                let next = next_task(&shared);
                let wait = next.as_ref().map_or(Duration::from_secs(3600), |task| {
                    task.deadline.saturating_duration_since(Instant::now())
                });
                if wait.is_zero() {
                    let task = next.unwrap();
                    take_task(&mut shared, task.id);
                    if task.kind == TaskKind::Upload {
                        shared.upload.in_flight = true;
                    }
                    (Some(task), Duration::ZERO)
                } else {
                    (None, wait)
                }
            };
            if let Some(task) = task {
                match task.kind {
                    TaskKind::Upload => upload_task(task, &config, &client, &shared, &enabled),
                    TaskKind::Poll => poll_task(task, &config, &client, &shared),
                }
            }
            if !wait.is_zero() {
                match commands.recv_timeout(wait) {
                    Ok(()) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                }
            }
            if wait.is_zero() {
                continue;
            }
            unreachable!("未来任务已处理或继续");
        }
    }
}

/// 生产路径的上传时机判据（自由函数版，供 `upload_task` 与测试共用）。
///
/// 与 Java `LogUploadManager.runUpload` 的三分支一致：
/// 链路静默 → 立即传；未满稳定窗 → 推迟；已稳定超过 120s → 跳过（成功样本不上传）。
fn upload_gate_for(
    code: &str,
    config: &LogUploadConfig,
    shared: &Arc<Mutex<Shared>>,
) -> UploadGate {
    let mut shared = match shared.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if shared.upload.active_code.as_deref() != Some(code) {
        return UploadGate::Skip;
    }
    let connected = shared.upload.connected_ms;
    let last_active = shared.upload.last_active_ms;
    let now = now_ms();
    if connected <= 0 {
        return UploadGate::Proceed;
    }
    let timings = *config.timings.as_deref().unwrap_or(&Timings::default());
    if now - last_active > ms(LOG_ACTIVITY_TIMEOUT) {
        if let Some(sink) = &config.log_sink {
            sink("info", "log_upload_transport_silent_upload_now");
        }
        return UploadGate::Proceed;
    }
    if now - connected < ms(LOG_STABLE_WINDOW) {
        let old = shared.upload.upload_task;
        cancel_task(&mut shared, old);
        let upload = schedule(
            &mut shared,
            TaskKind::Upload,
            code.to_owned(),
            timings.postpone_delay,
            LOG_MAX_ATTEMPTS,
        );
        shared.upload.upload_task = Some(upload);
        return UploadGate::Postpone;
    }
    if let Some(sink) = &config.log_sink {
        sink("info", "log_upload_connection_stable_skip");
    }
    UploadGate::Skip
}

fn upload_task(
    task: Task,
    config: &LogUploadConfig,
    client: &reqwest::Client,
    shared: &std::sync::Weak<Mutex<Shared>>,
    _enabled: &AtomicBool,
) {
    let mut attempts_left = task.attempts_left;
    // 判据需要 Arc（要能 cancel/重排 task），这里 upgrade 一次复用。
    let shared_arc = shared.upgrade();
    loop {
        // 上传时机判据：稳定会话不传、未稳定推迟、链路静默立即传。
        // 之前这段只在 #[cfg(test)] 的 run_upload 里，生产路径完全没有，
        // 导致连上 120s 以上的成功会话到点照传，污染失败样本池。
        let gate = match shared_arc.as_ref() {
            Some(arc) => upload_gate_for(&task.code, config, arc),
            None => UploadGate::Skip,
        };
        match gate {
            UploadGate::Proceed => {}
            UploadGate::Postpone | UploadGate::Skip => {
                set_in_flight(shared, false);
                return;
            }
        }
        let enabled = shared
            .upgrade()
            .is_some_and(|shared| shared.lock().unwrap().worker_enabled.load(Ordering::SeqCst));
        if !is_active(shared, &task.code) || !enabled {
            set_in_flight(shared, false);
            return;
        }
        let Some(payload) = build_payload_for(config) else {
            set_in_flight(shared, false);
            return;
        };
        let (role, duration) = state_for(shared);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            client
                .post(route(config, LOG_ROUTE_UPLOAD))
                .headers(upload_headers(
                    config, &payload, &task.code, &role, duration,
                ))
                .body(payload.clone())
                .send()
                .await
        });
        let response = match result {
            Ok(response) => {
                let status = response.status().as_u16();
                let body = runtime.block_on(async { response.text().await.unwrap_or_default() });
                log_upload_parse_response(status, &body)
            }
            Err(error) => LogApiResponse {
                code: if error.is_timeout() {
                    "timeout".to_owned()
                } else {
                    "network".to_owned()
                },
                ..LogApiResponse::default()
            },
        };
        set_in_flight(shared, false);
        if response.success {
            if is_uploaded(shared) {
                return;
            }
            let callback = mark_uploaded_for(shared);
            if let Some(sink) = &config.log_sink {
                sink(
                    "info",
                    &format!("log_upload_uploaded role={role} bytes={}", payload.len()),
                );
            }
            if let Some(callback) = callback {
                callback();
            }
            if let Some(sink) = &config.event_sink {
                sink("log:uploaded", json!({"role": role}));
            }
            return;
        }
        if attempts_left > 1 {
            attempts_left -= 1;
            if let Some(sink) = &config.log_sink {
                sink(
                    "warn",
                    &format!("log_upload_failed retry_left={attempts_left}"),
                );
            }
            std::thread::sleep(
                config
                    .timings
                    .as_deref()
                    .copied()
                    .unwrap_or_default()
                    .retry_delay,
            );
            if !is_active(shared, &task.code) {
                return;
            }
        } else {
            if let Some(sink) = &config.log_sink {
                sink(
                    "warn",
                    &format!("log_upload_gave_up code={}", response.code),
                );
            }
            return;
        }
    }
}

fn poll_task(
    task: Task,
    config: &LogUploadConfig,
    client: &reqwest::Client,
    shared: &std::sync::Weak<Mutex<Shared>>,
) {
    if !is_active(shared, &task.code) {
        return;
    }
    let enabled = shared
        .upgrade()
        .is_some_and(|shared| shared.lock().unwrap().worker_enabled.load(Ordering::SeqCst));
    let body =
        json!({"code": task.code, "role": state_for(shared).0, "enabled": enabled, "query": true});
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        client
            .post(route(config, LOG_ROUTE_STATUS))
            .headers(json_headers(config))
            .json(&body)
            .send()
            .await
    });
    let parsed = match result {
        Ok(response) => {
            let status = response.status().as_u16();
            let body = runtime.block_on(async { response.text().await.unwrap_or_default() });
            log_upload_parse_response(status, &body)
        }
        Err(_) => LogApiResponse::default(),
    };
    decide_poll(shared, config, &parsed);
}

fn decide_poll(
    shared: &std::sync::Weak<Mutex<Shared>>,
    config: &LogUploadConfig,
    response: &LogApiResponse,
) {
    let (active, code, connected, start) = {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let s = shared.lock().unwrap();
        (
            s.upload.poll_task.is_some(),
            s.upload.active_code.clone().unwrap_or_default(),
            s.upload.connected_ms,
            s.upload.punch_start_ms,
        )
    };
    if !active {
        return;
    }
    if response.opponent_uploaded() {
        if let Some(sink) = &config.log_sink {
            sink("info", "log_upload_opponent_uploaded_host_upload_now");
        }
        reschedule_upload_now(
            shared,
            &code,
            config
                .timings
                .as_deref()
                .copied()
                .unwrap_or_default()
                .immediate_delay,
        );
        return;
    }
    if connected > 0 && now_ms() - connected >= ms(LOG_STABLE_WINDOW) {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let mut s = shared.lock().unwrap();
        let old = s.upload.poll_task;
        cancel_task(&mut s, old);
        s.upload.poll_task = None;
        return;
    }
    if now_ms() - start > ms(LOG_HOST_WAIT_TIMEOUT) {
        if let Some(sink) = &config.log_sink {
            sink("info", "log_upload_host_wait_timeout_upload_anyway");
        }
        reschedule_upload_now(
            shared,
            &code,
            config
                .timings
                .as_deref()
                .copied()
                .unwrap_or_default()
                .immediate_delay,
        );
        return;
    }
    let Some(shared) = shared.upgrade() else {
        return;
    };
    let mut s = shared.lock().unwrap();
    if s.upload.poll_task.is_some() {
        let poll = schedule(
            &mut s,
            TaskKind::Poll,
            code,
            config
                .timings
                .as_deref()
                .copied()
                .unwrap_or_default()
                .poll_interval,
            0,
        );
        s.upload.poll_task = Some(poll);
    }
}

fn reschedule_upload_now(shared: &std::sync::Weak<Mutex<Shared>>, code: &str, delay: Duration) {
    let Some(shared) = shared.upgrade() else {
        return;
    };
    let mut s = shared.lock().unwrap();
    if s.upload.active_code.as_deref() != Some(code) {
        return;
    }
    let old = s.upload.upload_task;
    cancel_task(&mut s, old);
    let upload = schedule(
        &mut s,
        TaskKind::Upload,
        code.to_owned(),
        delay,
        LOG_MAX_ATTEMPTS,
    );
    s.upload.upload_task = Some(upload);
}

fn set_in_flight(shared: &std::sync::Weak<Mutex<Shared>>, value: bool) {
    if let Some(shared) = shared.upgrade() {
        shared.lock().unwrap().upload.in_flight = value;
    }
}

fn state_for(shared: &std::sync::Weak<Mutex<Shared>>) -> (String, u64) {
    let Some(shared) = shared.upgrade() else {
        return (String::new(), 0);
    };
    let s = shared.lock().unwrap();
    (
        s.upload.role.clone(),
        (now_ms() - s.upload.punch_start_ms).max(0) as u64,
    )
}

fn is_active(shared: &std::sync::Weak<Mutex<Shared>>, code: &str) -> bool {
    shared
        .upgrade()
        .is_some_and(|shared| shared.lock().unwrap().upload.active_code.as_deref() == Some(code))
}

fn is_uploaded(shared: &std::sync::Weak<Mutex<Shared>>) -> bool {
    shared
        .upgrade()
        .is_some_and(|shared| shared.lock().unwrap().upload.uploaded)
}

fn mark_uploaded_for(shared: &std::sync::Weak<Mutex<Shared>>) -> Option<Arc<UploadedCallback>> {
    let shared = shared.upgrade()?;
    let mut s = shared.lock().unwrap();
    s.upload.uploaded = true;
    s.upload.on_uploaded.clone()
}

fn route(config: &LogUploadConfig, route: &str) -> String {
    format!(
        "{}/{}",
        config.server_url.trim_end_matches('/'),
        route.trim_start_matches('/')
    )
}

fn build_payload_for(config: &LogUploadConfig) -> Option<Vec<u8>> {
    let raw = if let Some(provider) = &config.log_files {
        let files = provider()?;
        let path = files.dir().join(LOG_FILE_LATEST);
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        if metadata.len() == 0 {
            return None;
        }
        use std::io::SeekFrom;
        let mut file = File::open(files.dir().join(LOG_FILE_LATEST)).ok()?;
        let count = metadata.len().min(LOG_MAX_BYTES);
        file.seek(SeekFrom::Start(metadata.len() - count)).ok()?;
        let mut data = vec![0; count as usize];
        file.read_exact(&mut data).ok()?;
        data
    } else {
        let path = config
            .settings_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("logs")
            .join(LOG_FILE_LATEST);
        let metadata = fs::metadata(path).ok()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return None;
        }
        let mut file = File::open(
            config
                .settings_path
                .parent()
                .unwrap_or(Path::new("."))
                .join("logs")
                .join(LOG_FILE_LATEST),
        )
        .ok()?;
        let count = metadata.len().min(LOG_MAX_BYTES);
        file.seek(SeekFrom::Start(metadata.len() - count)).ok()?;
        let mut data = vec![0; count as usize];
        file.read_exact(&mut data).ok()?;
        data
    };
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).ok()?;
    encoder.finish().ok()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn ms(duration: Duration) -> i64 {
    duration.as_millis().min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests;

/// 把日志字节规整成 UTF-8 再上传。
///
/// 与模组端同因：Windows 中文环境下日志可能是 GBK/系统默认编码落盘，
/// 服务端按原字节存取、页面按 UTF-8 显示，于是中文全成乱码，
/// 最有价值的本地化状态行无法检索。已经是合法 UTF-8 的原样返回。
fn normalize_log_bytes_to_utf8(raw: Vec<u8>) -> Vec<u8> {
    if raw.is_empty() || std::str::from_utf8(&raw).is_ok() {
        return raw;
    }
    // 非 UTF-8：按 GB18030（GBK 超集，覆盖 Windows 默认中文编码）真正解码。
    // 截断点可能切在多字节字符中间，decode 的第二个返回值标记了是否出现替换字符，
    // 这里刻意忽略它：宁可边界处有个占位符，也不能整份丢弃。
    let (text, _, _) = encoding_rs::GB18030.decode(&raw);
    text.into_owned().into_bytes()
}
