use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::header::{ACCEPT_ENCODING, CONTENT_LENGTH, RANGE};
use reqwest::Client;
use sha1::{Digest, Sha1};
use sha2::Sha512;
use tokio::sync::Semaphore;

use crate::modsync::download::{
    atomic_replace, ensure_safe_file_name, mirror_download_url, DownloadError,
};
use crate::modsync::download_source::SourcePool;

pub(crate) const SEGMENT_MIN_BYTES: i64 = 1024 * 1024;
pub(crate) const SEG_MIN_STEP: i64 = 1024 * 1024;
pub(crate) const SEG_MAX_STEP: i64 = 4 * 1024 * 1024;
pub(crate) const SEG_TARGET_COUNT: i64 = 16;
pub(crate) const SEG_MAX_CONCURRENCY: usize = 16;
pub(crate) const GLOBAL_CONN_BUDGET: usize = 32;
pub(crate) const MAX_SLOW_SWITCHES: usize = 2;
pub(crate) const SLOW_WINDOW_MS: u64 = 8_000;
pub(crate) const SLOW_SMALL_WINDOW_MS: u64 = 4_000;
pub(crate) const SLOW_LARGE_MIN_BPS: f64 = 256.0 * 1024.0;
pub(crate) const SLOW_SMALL_MIN_BPS: f64 = 32.0 * 1024.0;
pub(crate) const SLOW_WARMUP_MS: u64 = 15_000;
pub(crate) const MAX_BYTES: i64 = 512 * 1024 * 1024;
pub(crate) const CACHE_VERSION: i64 = 1;
pub(crate) const MIRROR_HASH_HEADER: &str = "x-bmclapi-hash";

const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const ABORT_POLL: Duration = Duration::from_millis(150);
const HASH_BUF: usize = 64 * 1024;

pub(crate) fn global_conns() -> &'static Semaphore {
    static SEM: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(GLOBAL_CONN_BUDGET));
    &SEM
}

pub(crate) type ProgressFn = Arc<dyn Fn(i64) + Send + Sync>;
pub(crate) type AbortFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Debug, Clone)]
pub(crate) struct SegmentRequest {
    pub url: String,
    pub file_name: String,
    pub target_dir: PathBuf,
    pub expected_sha512: String,
    pub expected_sha1: String,
    pub size: i64,
    pub extra_sources: Vec<String>,
    pub extra_source_max_bytes: i64,
    pub mirror_prefix: Option<String>,
}

impl SegmentRequest {
    fn has_hash(&self) -> bool {
        !self.expected_sha512.trim().is_empty() || !self.expected_sha1.trim().is_empty()
    }

    fn target(&self) -> PathBuf {
        self.target_dir.join(&self.file_name)
    }

    fn cache_dir(&self) -> PathBuf {
        self.target_dir.join(format!("{}.segments", self.file_name))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SlowPolicy {
    pub window_ms: u64,
    pub small_window_ms: u64,
    pub large_min_bps: f64,
    pub small_min_bps: f64,
    pub max_switches: usize,
}

impl Default for SlowPolicy {
    fn default() -> Self {
        Self {
            window_ms: SLOW_WINDOW_MS,
            small_window_ms: SLOW_SMALL_WINDOW_MS,
            large_min_bps: SLOW_LARGE_MIN_BPS,
            small_min_bps: SLOW_SMALL_MIN_BPS,
            max_switches: MAX_SLOW_SWITCHES,
        }
    }
}

impl SlowPolicy {
    pub(crate) fn is_slow(&self, bytes: i64, window_ms: u64, declared: i64) -> bool {
        if window_ms == 0 {
            return false;
        }
        let bps = bytes as f64 * 1000.0 / window_ms as f64;
        if declared >= SEGMENT_MIN_BYTES {
            bps < self.large_min_bps
        } else {
            bps < self.small_min_bps
        }
    }

    pub(crate) fn can_switch(&self, switches: usize, has_alternative: bool) -> bool {
        has_alternative && switches < self.max_switches
    }
}

pub(crate) fn compute_step(size: i64) -> i64 {
    if size <= 0 {
        return SEG_MIN_STEP;
    }
    let raw = (size + SEG_TARGET_COUNT - 1) / SEG_TARGET_COUNT;
    raw.clamp(SEG_MIN_STEP, SEG_MAX_STEP).max(1).min(size)
}

pub(crate) fn segment_count(size: i64, step: i64) -> usize {
    if size <= 0 || step <= 0 {
        return 0;
    }
    ((size + step - 1) / step) as usize
}

pub(crate) fn build_candidates(req: &SegmentRequest) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: String| {
        if !candidate.is_empty() && !out.contains(&candidate) {
            out.push(candidate);
        }
    };
    let relay_allowed =
        req.extra_source_max_bytes <= 0 || req.size <= 0 || req.size <= req.extra_source_max_bytes;
    if relay_allowed {
        for extra in &req.extra_sources {
            push(extra.clone());
        }
    } else {
        tracing::info!(
            file = %req.file_name,
            size = req.size,
            cap = req.extra_source_max_bytes,
            "relay source excluded by size"
        );
    }
    if !req.url.is_empty() {
        if let Some(prefix) = req.mirror_prefix.as_deref() {
            let mirrored = mirror_download_url(&req.url, Some(prefix));
            if mirrored != req.url {
                push(mirrored);
            }
        }
        for candidate in crate::modsync::download_source::candidates(&req.url, false, &[]) {
            push(candidate);
        }
    }
    out
}

pub(crate) fn is_incapable(error: &DownloadError) -> bool {
    matches!(error, DownloadError::Http(code, _) if *code == 413 || *code == 416)
}

fn aborted(name: &str) -> DownloadError {
    DownloadError::Aborted(name.to_owned())
}

fn check_abort(abort: &AbortFn, name: &str) -> Result<(), DownloadError> {
    if abort() {
        Err(aborted(name))
    } else {
        Ok(())
    }
}

fn content_length(response: &reqwest::Response) -> i64 {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(-1)
}

pub(crate) fn mirror_hash_of(response: &reqwest::Response) -> Option<String> {
    let raw = response.headers().get(MIRROR_HASH_HEADER)?;
    let text = raw.to_str().ok()?.trim().to_ascii_lowercase();
    (text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit())).then_some(text)
}

pub(crate) fn hash_file(path: &Path) -> io::Result<(String, String)> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0_u8; HASH_BUF];
    let mut sha1 = Sha1::new();
    let mut sha512 = Sha512::new();
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        sha1.update(&buffer[..count]);
        sha512.update(&buffer[..count]);
    }
    Ok((hex::encode(sha512.finalize()), hex::encode(sha1.finalize())))
}

fn hash_matches(req: &SegmentRequest, sha512: &str, sha1: &str) -> bool {
    let want512 = req.expected_sha512.trim();
    let want1 = req.expected_sha1.trim();
    if !want512.is_empty() {
        sha512.eq_ignore_ascii_case(want512)
    } else if !want1.is_empty() {
        sha1.eq_ignore_ascii_case(want1)
    } else {
        true
    }
}

pub(crate) fn existing_verified(req: &SegmentRequest) -> Option<i64> {
    let meta = fs::metadata(req.target()).ok()?;
    if !meta.is_file() {
        return None;
    }
    if req.size > 0 && meta.len() != req.size as u64 {
        return None;
    }
    if !req.has_hash() {
        return Some(meta.len() as i64);
    }
    let (s512, s1) = hash_file(&req.target()).ok()?;
    hash_matches(req, &s512, &s1).then_some(meta.len() as i64)
}

pub(crate) fn local_has_sha1(req: &SegmentRequest, sha1: &str) -> bool {
    let Ok(meta) = fs::metadata(req.target()) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if req.size > 0 && meta.len() != req.size as u64 {
        return false;
    }
    hash_file(&req.target())
        .map(|(_, actual)| actual.eq_ignore_ascii_case(sha1))
        .unwrap_or(false)
}

fn verify_and_commit(part: &Path, req: &SegmentRequest) -> Result<i64, DownloadError> {
    let (sha512, sha1) =
        hash_file(part).map_err(|error| DownloadError::Io(error.to_string()))?;
    if !hash_matches(req, &sha512, &sha1) {
        let _ = fs::remove_file(part);
        let kind = if req.expected_sha512.trim().is_empty() {
            "sha1"
        } else {
            "sha512"
        };
        return Err(DownloadError::Hash(format!(
            "{kind} mismatch: {}",
            req.file_name
        )));
    }
    let len = fs::metadata(part)
        .map_err(|error| DownloadError::Io(error.to_string()))?
        .len();
    if req.size > 0 && len != req.size as u64 {
        let _ = fs::remove_file(part);
        return Err(DownloadError::Network(format!(
            "size mismatch: got {len} want {} for {}",
            req.size, req.file_name
        )));
    }
    atomic_replace(part, &req.target()).map_err(|error| {
        let _ = fs::remove_file(part);
        DownloadError::Io(error.to_string())
    })?;
    Ok(len as i64)
}

fn status_error(status: u16, name: &str) -> DownloadError {
    match status {
        404 | 410 => DownloadError::Permanent(format!("HTTP {status} for {name}")),
        413 | 416 => DownloadError::Http(status, name.to_owned()),
        _ => DownloadError::Http(status, name.to_owned()),
    }
}

fn prepare_cache(req: &SegmentRequest) -> io::Result<PathBuf> {
    let cache = req.cache_dir();
    let identity = cache.join("identity.json");
    let step = compute_step(req.size);
    let sha512 = req.expected_sha512.trim().to_ascii_lowercase();
    let sha1 = req.expected_sha1.trim().to_ascii_lowercase();

    let compatible = identity.is_file()
        && fs::read_to_string(&identity)
            .map(|raw| {
                raw.contains(&format!("\"version\":{CACHE_VERSION}"))
                    && raw.contains(&format!("\"size\":{}", req.size))
                    && raw.contains(&format!("\"step\":{step}"))
                    && (sha512.is_empty() || raw.contains(&format!("\"sha512\":\"{sha512}\"")))
                    && (sha1.is_empty() || raw.contains(&format!("\"sha1\":\"{sha1}\"")))
            })
            .unwrap_or(false);

    if !compatible {
        let _ = fs::remove_dir_all(&cache);
        fs::create_dir_all(&cache)?;
        let mut body = format!(
            "{{\"version\":{CACHE_VERSION},\"size\":{},\"step\":{step}",
            req.size
        );
        if !sha512.is_empty() {
            body.push_str(&format!(",\"sha512\":\"{sha512}\""));
        }
        if !sha1.is_empty() {
            body.push_str(&format!(",\"sha1\":\"{sha1}\""));
        }
        body.push('}');
        fs::write(&identity, body)?;
    }
    Ok(cache)
}

fn segment_bytes(cache: &Path, index: usize, expected: i64) -> i64 {
    let seg = cache.join(format!("{index}.part"));
    match fs::metadata(&seg) {
        Ok(meta) if meta.is_file() => {
            let len = meta.len() as i64;
            if len > expected {
                let _ = fs::remove_file(&seg);
                0
            } else {
                len
            }
        }
        _ => 0,
    }
}

fn merge_segments(cache: &Path, count: usize, part: &Path) -> io::Result<i64> {
    use std::io::Write;
    let mut out = fs::File::create(part)?;
    let mut total = 0_i64;
    for index in 0..count {
        let seg = cache.join(format!("{index}.part"));
        let mut src = fs::File::open(&seg)?;
        total += io::copy(&mut src, &mut out)? as i64;
    }
    out.flush()?;
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_range(
    client: &Client,
    source: &str,
    seg: &Path,
    from: i64,
    to: i64,
    expected_len: i64,
    offset: i64,
    index: usize,
    received: &mut i64,
    done: &AtomicI64,
    on_bytes: &ProgressFn,
    abort: &AbortFn,
    slow: &SlowPolicy,
    allow_slow_switch: bool,
    has_alternative: bool,
    declared: i64,
) -> Result<(), DownloadError> {
    use std::io::Write;

    let names = seg.display().to_string();
    // 响应头超时：连上但服务端不回头的场景（黑洞/CDN 卡死）必须 15s 换源，
    // 否则会无限等待。此前 HEADER_TIMEOUT 只声明不使用，等同没有保护。
    let mut response = tokio::time::timeout(
        HEADER_TIMEOUT,
        client
            .get(source)
            .header(RANGE, format!("bytes={from}-{to}"))
            .header(ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await
    .map_err(|_| DownloadError::Network(format!("响应头超时（{names}）")))?
    .map_err(|error| DownloadError::Network(error.to_string()))?;

    let status = response.status();
    if status.as_u16() != 206 {
        if status.as_u16() == 200 {
            return Err(range_unsupported(&names));
        }
        return Err(status_error(status.as_u16(), &names));
    }

    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(seg)
        .map_err(|error| DownloadError::Io(error.to_string()))?;
    let mut written = offset;
    let mut window = Instant::now();
    let mut window_bytes = 0_i64;
    let mut last_data = Instant::now();

    loop {
        check_abort(abort, &names)?;
        if last_data.elapsed() > IDLE_TIMEOUT {
            let _ = file.flush();
            return Err(DownloadError::Network(format!(
                "idle timeout segment {index}"
            )));
        }
        let next = tokio::select! {
            chunk = response.chunk() => chunk,
            _ = tokio::time::sleep(ABORT_POLL) => continue,
        };
        match next {
            Ok(Some(chunk)) => {
                file.write_all(&chunk)
                    .map_err(|error| DownloadError::Io(error.to_string()))?;
                let n = chunk.len() as i64;
                written += n;
                window_bytes += n;
                last_data = Instant::now();
                if written > expected_len {
                    let _ = file.flush();
                    return Err(DownloadError::Network(format!(
                        "segment overflow {index}"
                    )));
                }
                *received += n;
                let total = done.fetch_add(n, Ordering::AcqRel) + n;
                on_bytes(total);

                if allow_slow_switch {
                    let window_ms = slow.window_for_window(declared);
                    if window.elapsed().as_millis() as u64 >= window_ms
                        && has_alternative
                        && slow.is_slow(window_bytes, window_ms, declared)
                    {
                        let _ = file.flush();
                        return Err(DownloadError::Network(format!(
                            "slow source segment {index}"
                        )));
                    }
                    if window.elapsed().as_millis() as u64 >= window_ms {
                        window = Instant::now();
                        window_bytes = 0;
                    }
                }
            }
            Ok(None) => break,
            Err(error) => {
                let _ = file.flush();
                return Err(DownloadError::Network(error.to_string()));
            }
        }
    }

    let _ = file.flush();
    if written < expected_len {
        return Err(DownloadError::Network(format!(
            "segment {index} short read ({written}/{expected_len})"
        )));
    }
    Ok(())
}

impl SlowPolicy {
    pub(crate) fn window_for_window(&self, declared: i64) -> u64 {
        if declared >= SEGMENT_MIN_BYTES {
            self.window_ms
        } else {
            self.small_window_ms
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_segment(
    client: &Client,
    cache: &Path,
    index: usize,
    start: i64,
    len: i64,
    sources: &[String],
    pool: &SourcePool,
    received: &mut i64,
    done: &AtomicI64,
    on_bytes: &ProgressFn,
    abort: &AbortFn,
    slow: &SlowPolicy,
    switch_state: &AtomicUsize,
    allow_slow_switch: bool,
    declared: i64,
) -> Result<(), DownloadError> {
    let seg = cache.join(format!("{index}.part"));
    let mut last_error: Option<DownloadError> = None;
    let mut live: Vec<String> = sources.to_vec();
    let max_tries = sources.len() * 2 + 1;

    for _ in 0..max_tries {
        check_abort(abort, "segment")?;
        let mut offset = fs::metadata(&seg).map(|m| m.len() as i64).unwrap_or(0);
        if offset > len {
            let _ = fs::remove_file(&seg);
            offset = 0;
        }
        if offset >= len {
            return Ok(());
        }
        if live.is_empty() {
            break;
        }
        let ordered = pool.order(&live, len.max(1) as u64);
        let source = ordered.first().cloned().unwrap_or_default();
        let alternatives = live.len() > 1;

        match fetch_range(
            client,
            &source,
            &seg,
            start + offset,
            start + len - 1,
            len,
            offset,
            index,
            received,
            done,
            on_bytes,
            abort,
            slow,
            allow_slow_switch,
            alternatives,
            declared,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) if error.is_aborted() => return Err(error),
            Err(error) if is_incapable(&error) => {
                last_error = Some(error);
                live.retain(|url| url != &source);
            }
            Err(error) if error.is_permanent() => {
                pool.fail(&source);
                last_error = Some(error);
                live.retain(|url| url != &source);
            }
            Err(error) => {
                let switching = allow_slow_switch
                    && alternatives
                    && slow.can_switch(
                        switch_state.load(Ordering::Acquire),
                        alternatives,
                    );
                pool.fail(&source);
                last_error = Some(error);
                if switching {
                    switch_state.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| DownloadError::Network(format!("segment {index} failed"))))
}

async fn segmented(
    client: &Client,
    req: &SegmentRequest,
    source: &str,
    fallbacks: &[String],
    pool: &Arc<SourcePool>,
    abort: &AbortFn,
    on_bytes: &ProgressFn,
    allow_slow_switch: bool,
) -> Result<i64, DownloadError> {
    let size = req.size;
    let step = compute_step(size);
    let count = segment_count(size, step);
    if count == 0 {
        return Err(DownloadError::Network("empty segmented request".to_owned()));
    }
    let cache = prepare_cache(req).map_err(|error| DownloadError::Io(error.to_string()))?;

    let mut received = vec![0_i64; count];
    let mut done0 = 0_i64;
    for index in 0..count {
        let expected = step.min(size - index as i64 * step);
        let have = segment_bytes(&cache, index, expected);
        received[index] = have;
        done0 += have;
    }

    let mut sources = vec![source.to_owned()];
    for fallback in fallbacks {
        if !sources.contains(fallback) {
            sources.push(fallback.clone());
        }
    }
    let sources = Arc::new(sources);
    let done = Arc::new(AtomicI64::new(done0));
    let next = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let first_error: Arc<std::sync::Mutex<Option<DownloadError>>> =
        Arc::new(std::sync::Mutex::new(None));
    let switch_state = Arc::new(AtomicUsize::new(0));
    let slow = SlowPolicy::default();

    let state: Vec<Arc<std::sync::Mutex<i64>>> =
        received.iter().map(|value| Arc::new(std::sync::Mutex::new(*value))).collect();

    on_bytes(done0);
    let workers = SEG_MAX_CONCURRENCY.min(count).max(1);
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let cache = cache.clone();
        let sources = sources.clone();
        let done = done.clone();
        let next = next.clone();
        let failed = failed.clone();
        let first_error = first_error.clone();
        let switch_state = switch_state.clone();
        let state = state.clone();
        let abort = abort.clone();
        let on_bytes = on_bytes.clone();
        let client = client.clone();
        let pool = pool.clone();

        handles.push(tokio::spawn(async move {
            loop {
                if failed.load(Ordering::Acquire) || abort() {
                    return;
                }
                let index = next.fetch_add(1, Ordering::AcqRel);
                if index >= count {
                    return;
                }
                let start = index as i64 * step;
                let len = step.min(size - start);
                if *state[index].lock().unwrap() >= len {
                    continue;
                }
                let Ok(permit) = global_conns().acquire().await else {
                    return;
                };
                let mut got = *state[index].lock().unwrap();
                let result = fetch_segment(
                    &client,
                    &cache,
                    index,
                    start,
                    len,
                    &sources,
                    &pool,
                    &mut got,
                    &done,
                    &on_bytes,
                    &abort,
                    &slow,
                    &switch_state,
                    allow_slow_switch,
                    size,
                )
                .await;
                *state[index].lock().unwrap() = got;
                drop(permit);
                if let Err(error) = result {
                    let mut guard = first_error.lock().unwrap();
                    if guard.is_none() {
                        *guard = Some(error);
                    }
                    failed.store(true, Ordering::Release);
                    return;
                }
            }
        }));
    }
    for handle in handles {
        let _ = handle.await;
    }

    if abort() {
        return Err(aborted(&req.file_name));
    }
    if let Some(error) = first_error.lock().unwrap().take() {
        if is_incapable(&error) || error.is_permanent() {
            let _ = fs::remove_dir_all(&cache);
        }
        return Err(error);
    }

    let part = req
        .target_dir
        .join(format!("{}.{}.part", req.file_name, nonce()));
    merge_segments(&cache, count, &part).map_err(|error| DownloadError::Io(error.to_string()))?;
    match verify_and_commit(&part, req) {
        Ok(bytes) => {
            let _ = fs::remove_dir_all(&cache);
            Ok(bytes)
        }
        Err(error) => {
            if matches!(error, DownloadError::Hash(_)) {
                let _ = fs::remove_dir_all(&cache);
            }
            Err(error)
        }
    }
}

async fn plain(
    client: &Client,
    req: &SegmentRequest,
    source: &str,
    pool: &SourcePool,
    abort: &AbortFn,
    on_bytes: &ProgressFn,
    allow_slow_switch: bool,
    has_alternative: bool,
) -> Result<i64, DownloadError> {
    let _permit = global_conns()
        .acquire()
        .await
        .map_err(|_| DownloadError::Network("connection budget closed".to_owned()))?;
    let part = req.target_dir.join(format!("{}.{}.part", req.file_name, nonce()));
    let started = Instant::now();
    // 同上：整文件下载同样需要响应头超时保护。
    let mut response = tokio::time::timeout(
        HEADER_TIMEOUT,
        client
            .get(source)
            .header(ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await
    .map_err(|_| DownloadError::Network("响应头超时（整文件）".to_owned()))?
    .map_err(|error| DownloadError::Network(error.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        return Err(status_error(status.as_u16(), &req.file_name));
    }
    if let Some(sha1) = mirror_hash_of(&response) {
        if local_has_sha1(req, &sha1) {
            let local = fs::metadata(req.target())
                .map(|meta| meta.len() as i64)
                .unwrap_or(0);
            tracing::info!(file = %req.file_name, bytes = local, "mirror hash header matched local file");
            return Ok(local);
        }
    }
    let declared = content_length(&response);
    if declared > MAX_BYTES {
        return Err(DownloadError::Permanent(format!(
            "declared size {declared} exceeds limit for {}",
            req.file_name
        )));
    }

    use std::io::Write;
    let mut file = fs::File::create(&part).map_err(|error| DownloadError::Io(error.to_string()))?;
    let mut total = 0_i64;
    let mut window = Instant::now();
    let mut window_bytes = 0_i64;
    let mut last_data = Instant::now();
    let slow = SlowPolicy::default();

    let result = loop {
        if abort() {
            break Err(aborted(&req.file_name));
        }
        if last_data.elapsed() > IDLE_TIMEOUT {
            break Err(DownloadError::Network("idle timeout".to_owned()));
        }
        let next = tokio::select! {
            chunk = response.chunk() => chunk,
            _ = tokio::time::sleep(ABORT_POLL) => continue,
        };
        match next {
            Ok(Some(chunk)) => {
                total += chunk.len() as i64;
                if total > MAX_BYTES {
                    break Err(DownloadError::Network(format!(
                        "file too large: {}",
                        req.file_name
                    )));
                }
                if let Err(error) = file.write_all(&chunk) {
                    break Err(DownloadError::Io(error.to_string()));
                }
                window_bytes += chunk.len() as i64;
                last_data = Instant::now();
                on_bytes(total);

                if allow_slow_switch {
                    let window_ms = slow.window_for_window(declared);
                    if window.elapsed().as_millis() as u64 >= window_ms {
                        if has_alternative && slow.is_slow(window_bytes, window_ms, declared) {
                            break Err(DownloadError::Network("slow source".to_owned()));
                        }
                        window = Instant::now();
                        window_bytes = 0;
                    }
                }
            }
            Ok(None) => break Ok(()),
            Err(error) => break Err(DownloadError::Network(error.to_string())),
        }
    };
    let _ = file.flush();
    drop(file);
    if let Err(error) = result {
        let _ = fs::remove_file(&part);
        return Err(error);
    }
    if declared > 0 && total != declared {
        let _ = fs::remove_file(&part);
        return Err(DownloadError::Network(format!(
            "size mismatch: got {total} want {declared} for {}",
            req.file_name
        )));
    }
    let headers_ms = started.elapsed().as_millis() as u64;
    let body_ms = headers_ms.max(1);
    let bytes = verify_and_commit(&part, req)?;
    pool.observe(source, headers_ms, body_ms, bytes.max(0) as u64);
    Ok(bytes)
}

fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

const RANGE_UNSUPPORTED: &str = "range unsupported";

fn range_unsupported(name: &str) -> DownloadError {
    DownloadError::Network(format!("{RANGE_UNSUPPORTED}: {name}"))
}

fn is_range_unsupported(error: &DownloadError) -> bool {
    matches!(error, DownloadError::Network(message) if message.starts_with(RANGE_UNSUPPORTED))
}

#[allow(clippy::too_many_arguments)]
async fn attempt(
    client: &Client,
    req: &SegmentRequest,
    source: &str,
    fallbacks: &[String],
    pool: &Arc<SourcePool>,
    abort: &AbortFn,
    on_bytes: &ProgressFn,
    slow_switch_budget: usize,
) -> Result<i64, DownloadError> {
    let allow_slow_switch = slow_switch_budget <= MAX_SLOW_SWITCHES;
    let can_segment = req.size >= SEGMENT_MIN_BYTES && req.has_hash() && !pool.is_dead(source);

    if can_segment {
        match segmented(
            client,
            req,
            source,
            fallbacks,
            pool,
            abort,
            on_bytes,
            allow_slow_switch,
        )
        .await
        {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.is_aborted() => return Err(error),
            Err(error) if is_range_unsupported(&error) => {
                tracing::warn!(file = %req.file_name, "range unsupported, falling back to plain GET");
                let _ = fs::remove_dir_all(req.cache_dir());
            }
            Err(error) => return Err(error),
        }
    }

    plain(
        client,
        req,
        source,
        pool,
        abort,
        on_bytes,
        allow_slow_switch,
        !fallbacks.is_empty(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn last_resort(
    client: &Client,
    req: &SegmentRequest,
    candidates: &[String],
    incapable: &std::collections::HashSet<String>,
    pool: &Arc<SourcePool>,
    abort: &AbortFn,
    on_bytes: &ProgressFn,
) -> Result<Option<i64>, DownloadError> {
    for source in candidates {
        if incapable.contains(source) || pool.is_dead(source) {
            continue;
        }
        if abort() {
            return Err(aborted(&req.file_name));
        }
        tracing::info!(file = %req.file_name, source = %source, "last-resort download");
        match attempt(
            client,
            req,
            source,
            &[],
            pool,
            abort,
            on_bytes,
            MAX_SLOW_SWITCHES + 1,
        )
        .await
        {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(error) if error.is_aborted() => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "last-resort source failed");
            }
        }
    }
    Ok(None)
}

// Segment + resume + fallback.
pub(crate) async fn download_file(
    client: &Client,
    req: &SegmentRequest,
    should_abort: Arc<dyn Fn() -> bool + Send + Sync>,
    progress: Option<ProgressFn>,
    pool: Option<Arc<SourcePool>>,
) -> Result<i64, DownloadError> {
    ensure_safe_file_name(&req.file_name)?;
    if let Some(size) = existing_verified(req) {
        if let Some(on_bytes) = progress.as_ref() {
            on_bytes(size);
        }
        return Ok(size);
    }

    let pool = pool.unwrap_or_else(|| Arc::new(SourcePool::new()));
    let candidates = build_candidates(req);
    if candidates.is_empty() {
        return Err(DownloadError::Network(format!(
            "no download source for {}",
            req.file_name
        )));
    }
    let on_bytes = progress.unwrap_or_else(|| Arc::new(|_| {}));

    let mut errors: Vec<String> = Vec::new();
    let mut slow_switches = 0_usize;
    let mut incapable: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (index, source) in candidates.iter().enumerate() {
        check_abort(&should_abort, &req.file_name)?;
        let fallbacks = &candidates[index + 1..];
        match attempt(
            client,
            req,
            source,
            fallbacks,
            &pool,
            &should_abort,
            &on_bytes,
            slow_switches,
        )
        .await
        {
            Ok(bytes) => return Ok(bytes),
            Err(error) if error.is_aborted() => return Err(error),
            Err(error) if is_incapable(&error) => {
                incapable.insert(source.clone());
                errors.push(error.to_string());
            }
            Err(error) if error.is_permanent() => {
                pool.fail(source);
                errors.push(error.to_string());
                if fallbacks.is_empty() {
                    return Err(error);
                }
            }
            Err(error) => {
                check_abort(&should_abort, &req.file_name)?;
                slow_switches += 1;
                errors.push(error.to_string());
                if fallbacks.is_empty() || slow_switches > MAX_SLOW_SWITCHES {
                    break;
                }
            }
        }
    }

    if let Some(bytes) = last_resort(
        client,
        req,
        &candidates,
        &incapable,
        &pool,
        &should_abort,
        &on_bytes,
    )
    .await?
    {
        return Ok(bytes);
    }

    let message = if errors.is_empty() {
        "all sources failed".to_owned()
    } else {
        errors.join(" | ")
    };
    Err(DownloadError::Network(format!("MODRINTH: {message}")))
}
