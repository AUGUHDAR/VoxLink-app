use crate::modsync::download_source::SourcePool;
use crate::modsync::hasher::sha1_of_bytes;
use crate::modsync::segmented::{self, SegmentRequest};
use crate::modsync::ModSyncEntry;
use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::broadcast;

pub(crate) const RESTART_LINE1: &str = "voxlink.modsync.restart_line1";
pub(crate) const RESTART_LINE2: &str = "voxlink.modsync.restart_line2";
pub(crate) const LANG_DOWNLOAD_FAILED: &str = "voxlink.modsync.download_failed";
pub(crate) const LANG_DOWNLOAD_CANCELLED: &str = "voxlink.modsync.download_cancelled";
pub(crate) const LANG_RETRY_HINT: &str = "voxlink.modsync.retry_hint";

pub(crate) const MODRINTH_MIRROR_PREFIX: &str = "https://mod.mcimirror.top";
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const PROGRESS_TICK: Duration = Duration::from_millis(250);
const MIN_FILE_CONCURRENCY: usize = 4;
const MAX_FILE_CONCURRENCY: usize = 16;
pub const MODSYNC_PROGRESS_EVENT: &str = "modsync:progress";
pub const MODSYNC_DOWNLOAD_EVENT: &str = "modsync:download";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DownloadError {
    #[error("unsafe fileName: {0}")]
    UnsafeFileName(String),
    #[error("invalid download URL: {0}")]
    InvalidUrl(String),
    #[error("HTTP {0} for {1}")]
    Http(u16, String),
    #[error("{0}")]
    Permanent(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Hash(String),
    #[error("aborted: {0}")]
    Aborted(String),
}

impl DownloadError {
    pub fn is_aborted(&self) -> bool {
        matches!(self, Self::Aborted(_))
    }

    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent(_))
    }

    fn retryable_message(&self) -> Option<String> {
        if self.is_permanent() {
            None
        } else {
            Some(self.to_string())
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DownloadCache {
    verified: Arc<Mutex<BTreeSet<String>>>,
}

impl DownloadCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, sha512: &str) -> bool {
        let key = sha512.trim().to_ascii_lowercase();
        !key.is_empty() && self.verified.lock().unwrap().contains(&key)
    }

    pub fn len(&self) -> usize {
        self.verified.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn insert(&self, sha512: &str) {
        let key = sha512.trim().to_ascii_lowercase();
        if !key.is_empty() {
            self.verified.lock().unwrap().insert(key);
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadContext {
    pub client: Client,
    pub cache: DownloadCache,
    // TURN 额外源，优先于镜像与官方。
    pub turn_sources: std::collections::HashMap<String, Vec<String>>,
    // 额外源单文件上限，超出则排除；0 不限。
    pub extra_source_max_bytes: i64,
}

impl DownloadContext {
    pub fn extra_sources_for(&self, file_name: &str) -> Vec<String> {
        self.turn_sources
            .get(file_name)
            .cloned()
            .unwrap_or_default()
    }
}

impl Default for DownloadContext {
    fn default() -> Self {
        Self {
            client: Client::builder()
                .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
                .build()
                .expect("默认下载客户端必须可创建"),
            cache: DownloadCache::new(),
            turn_sources: std::collections::HashMap::new(),
            // 对齐 TURN 节点上限。
            extra_source_max_bytes: crate::modsync::turn_mods::MAX_FILE_BYTES as i64,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DownloadEmitter {
    pub(crate) events: broadcast::Sender<Value>,
    pub(crate) cache: DownloadCache,
    pub(crate) abort: Arc<AtomicBool>,
}

impl DownloadEmitter {
    pub fn new(
        events: broadcast::Sender<Value>,
        cache: DownloadCache,
        abort: Arc<AtomicBool>,
    ) -> Self {
        Self {
            events,
            cache,
            abort,
        }
    }

    pub fn emit(&self, name: &str, payload: Value) {
        let _ = self.events.send(json!({"event": name, "data": payload}));
    }

    pub fn progress(
        &self,
        entries: &[ModSyncEntry],
        index: usize,
        done: usize,
        bytes_done: i64,
        bytes_total: i64,
        current: &str,
        eta_sec: i64,
    ) {
        let overall_pct = if bytes_total > 0 {
            (bytes_done.saturating_mul(100) / bytes_total).clamp(0, 100)
        } else {
            0
        };
        let remaining = (entries.len() as i64 - done as i64).max(0) as usize;
        self.emit(
            MODSYNC_PROGRESS_EVENT,
            json!({
                "overallPct": overall_pct,
                "done": done,
                "total": entries.len(),
                "current": current,
                "remaining": remaining,
                "etaSec": eta_sec,
                "bytesDone": bytes_done,
                "bytesTotal": bytes_total,
                "index": index,
            }),
        );
    }

    pub fn final_payload(&self, payload: Value) {
        if let Some(sha512) = payload.get("sha512").and_then(Value::as_str) {
            self.cache.insert(sha512);
        }
        self.emit(MODSYNC_DOWNLOAD_EVENT, payload);
    }
}

fn eta_sec(start_ms: i64, bytes_done: i64, bytes_total: i64) -> i64 {
    let elapsed = now_ms().saturating_sub(start_ms).max(1);
    let speed = bytes_done as f64 / (elapsed as f64 / 1000.0);
    if speed > 0.0 {
        ((bytes_total.saturating_sub(bytes_done)).max(0) as f64 / speed) as i64
    } else {
        -1
    }
}

pub(crate) async fn run_download_loop(
    emitter: DownloadEmitter,
    entries: Vec<ModSyncEntry>,
    mods_dir: PathBuf,
    context: DownloadContext,
    start_ms: i64,
) {
    if let Err(error) = fs::create_dir_all(&mods_dir) {
        emitter.final_payload(final_failed(
            &lang_line(LANG_DOWNLOAD_FAILED, &["mods dir"]),
            0,
            None,
        ));
        tracing::warn!(%error, "create mods dir failed");
        return;
    }

    let entries = Arc::new(entries);
    let total_files = entries.len();
    let total_bytes = entries
        .iter()
        .fold(0_i64, |sum, entry| sum.saturating_add(entry.size.max(0)));
    let bytes_done = Arc::new(AtomicI64::new(0));
    let done_files = Arc::new(AtomicUsize::new(0));
    let succeeded = Arc::new(AtomicUsize::new(0));
    let failed_any = Arc::new(AtomicBool::new(false));
    let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let current_title = Arc::new(Mutex::new(String::new()));
    let stop_ticker = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(SourcePool::new());
    let parallel = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(MIN_FILE_CONCURRENCY)
        .clamp(MIN_FILE_CONCURRENCY, MAX_FILE_CONCURRENCY)
        .min(total_files.max(1));
    tracing::info!(files = total_files, parallel, "modsync download start");

    emitter.progress(&entries, 0, 0, 0, total_bytes, "", -1);

    let ticker = {
        let emitter = emitter.clone();
        let entries = entries.clone();
        let bytes_done = bytes_done.clone();
        let done_files = done_files.clone();
        let current_title = current_title.clone();
        let stop = stop_ticker.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PROGRESS_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let done = done_files.load(Ordering::Acquire);
                let bytes = bytes_done.load(Ordering::Acquire);
                let current = current_title.lock().map(|v| v.clone()).unwrap_or_default();
                let eta = eta_sec(start_ms, bytes, total_bytes);
                emitter.progress(
                    &entries,
                    done.min(total_files),
                    done,
                    bytes,
                    total_bytes,
                    &current,
                    eta,
                );
            }
        })
    };

    let mut results = stream::iter(0..total_files)
        .map(|index| {
            let emitter = emitter.clone();
            let entries = entries.clone();
            let context = context.clone();
            let mods_dir = mods_dir.clone();
            let pool = pool.clone();
            let bytes_done = bytes_done.clone();
            let done_files = done_files.clone();
            let succeeded = succeeded.clone();
            let failed_any = failed_any.clone();
            let last_error = last_error.clone();
            let current_title = current_title.clone();
            async move {
                let entry = entries[index].clone();
                let abort = emitter.abort.clone();
                if abort.load(Ordering::Acquire) {
                    return;
                }
                if let Ok(mut current) = current_title.lock() {
                    *current = entry.title.clone();
                }
                if !safe_file_name(&entry.file_name, &mods_dir) {
                    failed_any.store(true, Ordering::Release);
                    if let Ok(mut error) = last_error.lock() {
                        error.get_or_insert_with(|| entry.title.clone());
                    }
                    return;
                }

                let file_bytes = Arc::new(AtomicI64::new(0));
                let progress: segmented::ProgressFn = {
                    let file_bytes = file_bytes.clone();
                    let aggregate = bytes_done.clone();
                    Arc::new(move |value: i64| {
                        let previous = file_bytes.swap(value, Ordering::AcqRel);
                        if value > previous {
                            aggregate.fetch_add(value - previous, Ordering::AcqRel);
                        }
                    })
                };
                let request = SegmentRequest {
                    url: entry.download_url.clone(),
                    file_name: entry.file_name.clone(),
                    target_dir: mods_dir.clone(),
                    expected_sha512: entry.sha512.clone(),
                    expected_sha1: entry.sha1.clone(),
                    size: entry.size.max(0),
                    extra_sources: context.extra_sources_for(&entry.file_name),
                    extra_source_max_bytes: context.extra_source_max_bytes,
                    mirror_prefix: Some(MODRINTH_MIRROR_PREFIX.to_owned()),
                };
                let abort_fn: segmented::AbortFn = {
                    let abort = abort.clone();
                    Arc::new(move || abort.load(Ordering::Acquire))
                };
                let result = segmented::download_file(
                    &context.client,
                    &request,
                    abort_fn,
                    Some(progress),
                    Some(pool),
                )
                .await;

                match result {
                    Ok(_) => {
                        let finished = done_files.fetch_add(1, Ordering::AcqRel) + 1;
                        succeeded.fetch_add(1, Ordering::AcqRel);
                        let bytes = bytes_done.load(Ordering::Acquire);
                        let eta = eta_sec(start_ms, bytes, total_bytes);
                        emitter.progress(
                            &entries,
                            finished.min(total_files),
                            finished,
                            bytes,
                            total_bytes,
                            &entry.title,
                            eta,
                        );
                    }
                    Err(error) if error.is_aborted() => {}
                    Err(error) => {
                        failed_any.store(true, Ordering::Release);
                        if let Ok(mut slot) = last_error.lock() {
                            slot.get_or_insert_with(|| entry.title.clone());
                        }
                        tracing::warn!(file = %entry.file_name, %error, "modsync file failed");
                    }
                }
            }
        })
        .buffer_unordered(parallel);

    while results.next().await.is_some() {}

    stop_ticker.store(true, Ordering::Release);
    ticker.abort();

    let succeeded_count = succeeded.load(Ordering::Acquire);
    let bytes_total_done = bytes_done.load(Ordering::Acquire);
    let eta = eta_sec(start_ms, bytes_total_done, total_bytes);
    emitter.progress(
        &entries,
        total_files,
        done_files.load(Ordering::Acquire),
        bytes_total_done,
        total_bytes,
        "",
        eta,
    );

    if emitter.abort.load(Ordering::Acquire) {
        emitter.final_payload(final_cancelled(succeeded_count));
        return;
    }
    let failed = failed_any.load(Ordering::Acquire);
    if succeeded_count > 0 && !failed {
        emitter.final_payload(json!({
            "outcome": "done",
            "downloaded": succeeded_count,
            "restart": true,
            "restartKeys": [
                {"key": RESTART_LINE1, "args": [succeeded_count.to_string()]},
                {"key": RESTART_LINE2}
            ]
        }));
        return;
    }
    let name = last_error
        .lock()
        .ok()
        .and_then(|value| value.clone())
        .map(|value| clip_chars(&value, 40))
        .unwrap_or_else(|| "?".to_owned());
    emitter.final_payload(final_failed(
        &lang_line(LANG_DOWNLOAD_FAILED, &[&name]),
        succeeded_count,
        Some(&lang_line(LANG_RETRY_HINT, &[])),
    ));
}

pub(crate) async fn download_verified<F>(
    client: &Client,
    raw_url: &str,
    expected_sha512: &str,
    expected_sha1: &str,
    file_name: &str,
    mods_dir: &Path,
    should_abort: F,
    mirror_prefix: Option<&str>,
) -> Result<i64, DownloadError>
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    download_verified_with_sources(
        client,
        raw_url,
        expected_sha512,
        expected_sha1,
        file_name,
        mods_dir,
        should_abort,
        mirror_prefix,
        &[],
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_verified_with_sources<F>(
    client: &Client,
    raw_url: &str,
    expected_sha512: &str,
    expected_sha1: &str,
    file_name: &str,
    mods_dir: &Path,
    should_abort: F,
    mirror_prefix: Option<&str>,
    extra_sources: &[String],
    pool: Option<Arc<SourcePool>>,
) -> Result<i64, DownloadError>
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    download_verified_full(
        client,
        raw_url,
        expected_sha512,
        expected_sha1,
        file_name,
        mods_dir,
        should_abort,
        mirror_prefix,
        extra_sources,
        pool,
        None,
    )
    .await
}

// 完整入口：有 size 走分片。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_verified_full<F>(
    client: &Client,
    raw_url: &str,
    expected_sha512: &str,
    expected_sha1: &str,
    file_name: &str,
    mods_dir: &Path,
    should_abort: F,
    mirror_prefix: Option<&str>,
    extra_sources: &[String],
    pool: Option<Arc<SourcePool>>,
    extra_size: Option<i64>,
) -> Result<i64, DownloadError>
where
    F: Fn() -> bool + Send + Sync + 'static,
{
    ensure_safe_file_name(file_name)?;
    let request = SegmentRequest {
        url: raw_url.to_owned(),
        file_name: file_name.to_owned(),
        target_dir: mods_dir.to_path_buf(),
        expected_sha512: expected_sha512.to_owned(),
        expected_sha1: expected_sha1.to_owned(),
        size: extra_size.unwrap_or(0).max(0),
        extra_sources: extra_sources.to_vec(),
        extra_source_max_bytes: crate::modsync::turn_mods::MAX_FILE_BYTES as i64,
        mirror_prefix: mirror_prefix.map(str::to_owned),
    };
    let abort: segmented::AbortFn = Arc::new(should_abort);
    segmented::download_file(client, &request, abort, None, pool).await
}

pub(crate) fn atomic_replace(part: &Path, target: &Path) -> io::Result<()> {
    if fs::rename(part, target).is_ok() {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let existing: Vec<u16> = part.as_os_str().encode_wide().chain(Some(0)).collect();
        let new: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let moved = unsafe {
            MoveFileExW(
                existing.as_ptr(),
                new.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved != 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(not(windows))]
    {
        fs::rename(part, target)
    }
}

pub(crate) fn mirror_download_url(raw_url: &str, prefix: Option<&str>) -> String {
    if raw_url.is_empty() {
        return raw_url.to_owned();
    }
    let prefix = prefix.unwrap_or(MODRINTH_MIRROR_PREFIX);
    if let Some(path) = raw_url.strip_prefix("https://cdn.modrinth.com/") {
        return format!("{prefix}/{path}");
    }
    let Ok(url) = reqwest::Url::parse(raw_url) else {
        return raw_url.to_owned();
    };
    let Some(host) = url.host_str() else {
        return raw_url.to_owned();
    };
    let forge = host == "edge.forgecdn.net"
        || host == "mediafilez.forgecdn.net"
        || host == "media.forgecdn.net"
        || host.ends_with("-service.overwolf.wtf");
    if forge {
        let mut out = format!("{prefix}{}", url.path());
        if let Some(query) = url.query() {
            out.push('?');
            out.push_str(query);
        }
        out
    } else {
        raw_url.to_owned()
    }
}

pub(crate) fn ensure_safe_file_name(file_name: &str) -> Result<(), DownloadError> {
    let error = || DownloadError::UnsafeFileName(file_name.to_owned());
    if file_name.trim().is_empty()
        || file_name.contains("..")
        || file_name.contains(['/', '\\', ':'])
        || file_name
            .chars()
            .any(|character| character < '\u{20}' || character == '\u{7f}')
        || file_name == "."
        || file_name == ".."
    {
        return Err(error());
    }
    #[cfg(windows)]
    {
        let reserved = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        let stem = file_name
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if reserved.contains(&stem.as_str()) || file_name.ends_with(['.', ' ']) {
            return Err(error());
        }
    }
    Ok(())
}

pub(crate) fn safe_file_name(file_name: &str, mods_dir: &Path) -> bool {
    if ensure_safe_file_name(file_name).is_err() {
        return false;
    }
    let Ok(normalized_dir) = mods_dir.canonicalize() else {
        return false;
    };
    let target = normalized_dir.join(file_name);
    if target.parent() != Some(normalized_dir.as_path()) {
        return false;
    }
    if let Ok(metadata) = fs::symlink_metadata(&target) {
        if metadata.file_type().is_symlink() {
            return false;
        }
    }
    true
}

fn final_cancelled(downloaded: usize) -> Value {
    json!({
        "outcome": "cancelled",
        "note": {"key": LANG_DOWNLOAD_CANCELLED},
        "downloaded": downloaded,
    })
}

fn final_failed(note: &Value, downloaded: usize, hint: Option<&Value>) -> Value {
    let mut payload = json!({
        "outcome": "failed",
        "downloaded": downloaded,
        "note": note,
    });
    if let Some(hint) = hint {
        payload["hint"] = hint.clone();
    }
    payload
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub(crate) fn sha1_hex(data: &[u8]) -> String {
    sha1_of_bytes(data)
}

pub(crate) fn clip_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

pub(crate) fn lang_line(key: &str, args: &[&str]) -> Value {
    if args.is_empty() {
        json!({"key": key})
    } else {
        json!({"key": key, "args": args})
    }
}

pub(crate) fn response_success(data: Value) -> Value {
    json!({"ok": true, "data": data})
}

pub(crate) fn response_error(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": code, "message": message})
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;
