use crate::api::{APIError, ApiClient, QueryValues};
use crate::modsync::download::{
    lang_line, response_success, run_download_loop, DownloadContext, DownloadEmitter,
    MODSYNC_DOWNLOAD_EVENT, MODSYNC_PROGRESS_EVENT,
};
use crate::modsync::{jstr, ModSyncEntry, ModSyncJarScan};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, Mutex as AsyncMutex};
use tokio::task::JoinSet;

pub const MODSYNC_FETCH_MANIFEST: &str = "MANIFEST";
pub const MODSYNC_FETCH_UNSUPPORTED: &str = "UNSUPPORTED";
pub const MODSYNC_FETCH_EMPTY: &str = "EMPTY";
pub const MODSYNC_FETCH_NOT_READY: &str = "NOT_READY";
pub const MODSYNC_FETCH_BYPASSED: &str = "BYPASSED";
pub const MODSYNC_FETCH_NOT_CONFIGURED: &str = "NOT_CONFIGURED";
pub const MODSYNC_GATE_DISABLED: &str = "DISABLED";
pub const MODSYNC_RESOLVED_EVENT: &str = "modsync:resolved";
pub const MODSYNC_RESOLVE_EVENT: &str = "modsync:resolve";

const FETCH_PER_TRY: Duration = Duration::from_secs(8);
const FETCH_DEADLINE: Duration = Duration::from_secs(45);
const FETCH_ATTEMPTS: usize = 30;
const TRANSIENT_SLEEP: Duration = Duration::from_millis(1500);
const NOT_READY_SLEEP: Duration = Duration::from_millis(2000);
const SLEEP_STEP: Duration = Duration::from_millis(100);
const LANG_MC_MISMATCH: &str = "voxlink.modsync.mc_mismatch";
const LANG_LOADER_MISMATCH: &str = "voxlink.modsync.loader_mismatch";
const LANG_DISABLED_HINT: &str = "voxlink.modsync.disabled_hint";
const LANG_DIFF_LINE: &str = "voxlink.modsync.diff_line";
const LANG_GATE_FAILED: &str = "voxlink.modsync.gate_failed_warn";
const LANG_UNSUPPORTED: &str = "voxlink.logui.modsync_unsupported";
const LANG_FETCH_FAILED: &str = "voxlink.logui.modsync_fetch_failed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncGuestEnv {
    pub loader: String,
    pub game_version: String,
    pub mods_dir: String,
}

impl ModSyncGuestEnv {
    pub fn configured(&self) -> bool {
        !self.mods_dir.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModSyncRetryTimings {
    pub per_try: Duration,
    pub deadline: Duration,
    pub max_attempts: usize,
    pub transient_sleep: Duration,
    pub not_ready_sleep: Duration,
    pub sleep_step: Duration,
}

impl Default for ModSyncRetryTimings {
    fn default() -> Self {
        Self {
            per_try: FETCH_PER_TRY,
            deadline: FETCH_DEADLINE,
            max_attempts: FETCH_ATTEMPTS,
            transient_sleep: TRANSIENT_SLEEP,
            not_ready_sleep: NOT_READY_SLEEP,
            sleep_step: SLEEP_STEP,
        }
    }
}

pub type ManifestFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, APIError>> + Send + 'a>>;

pub trait ManifestTransport: Send + Sync + std::fmt::Debug {
    fn call(&self, route: &str, body: Value) -> ManifestFuture<'_>;
}

#[derive(Debug, Clone)]
pub struct ApiManifestTransport {
    client: ApiClient,
    base_url: String,
}

impl ApiManifestTransport {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: ApiClient::new(),
            base_url: base_url.into(),
        }
    }
}

impl ManifestTransport for ApiManifestTransport {
    fn call(&self, route: &str, body: Value) -> ManifestFuture<'_> {
        let client = self.client.clone();
        let base_url = self.base_url.clone();
        let route = route.to_owned();
        Box::pin(async move {
            client
                .do_request(
                    &base_url,
                    reqwest::Method::POST,
                    &route,
                    &QueryValues::new(),
                    Some(&body),
                )
                .await
        })
    }
}

#[derive(Debug, Clone, Default)]
struct GateState {
    gated: HashSet<String>,
    bypassed: HashSet<String>,
    user_chose: HashSet<String>,
    skipped: HashSet<String>,
}

#[derive(Debug, Clone, Default)]
struct DownloadState {
    running: bool,
    abort: bool,
    start_ms: i64,
    last: Option<Value>,
}

#[derive(Debug)]
pub struct ModSyncGuestService {
    env: ModSyncGuestEnv,
    join_required_mods_check: bool,
    transport: Arc<dyn ManifestTransport>,
    timings: ModSyncRetryTimings,
    gate: Arc<Mutex<GateState>>,
    download: Arc<Mutex<DownloadState>>,
    abort: Arc<std::sync::atomic::AtomicBool>,
    pending_note: Arc<Mutex<Option<(i32, String)>>>,
    events: broadcast::Sender<Value>,
    download_context: DownloadContext,
    download_tasks: AsyncMutex<JoinSet<()>>,
}

impl ModSyncGuestService {
    pub fn new(
        env: ModSyncGuestEnv,
        join_required_mods_check: bool,
        base_url: impl Into<String>,
        events: broadcast::Sender<Value>,
    ) -> Self {
        Self::with_transport(
            env,
            join_required_mods_check,
            Arc::new(ApiManifestTransport::new(base_url)),
            events,
        )
    }

    pub fn with_transport(
        env: ModSyncGuestEnv,
        join_required_mods_check: bool,
        transport: Arc<dyn ManifestTransport>,
        events: broadcast::Sender<Value>,
    ) -> Self {
        Self {
            env,
            join_required_mods_check,
            transport,
            timings: ModSyncRetryTimings::default(),
            gate: Arc::new(Mutex::new(GateState::default())),
            download: Arc::new(Mutex::new(DownloadState::default())),
            abort: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pending_note: Arc::new(Mutex::new(None)),
            events,
            download_context: DownloadContext::default(),
            download_tasks: AsyncMutex::new(JoinSet::new()),
        }
    }

    pub fn with_timings(mut self, timings: ModSyncRetryTimings) -> Self {
        self.timings = timings;
        self
    }

    pub fn with_download_context(mut self, context: DownloadContext) -> Self {
        self.download_context = context;
        self
    }

    pub fn env(&self) -> &ModSyncGuestEnv {
        &self.env
    }

    pub fn reset_gate_state_for_test(&self) {
        *self.gate.lock().unwrap() = GateState::default();
        *self.pending_note.lock().unwrap() = None;
    }

    pub fn is_bypassed(&self, code: &str) -> bool {
        self.gate.lock().unwrap().bypassed.contains(code)
    }

    pub fn mark_gated(&self, code: &str) {
        self.gate.lock().unwrap().gated.insert(code.to_owned());
    }

    pub fn clear_gated(&self, code: &str) {
        self.gate.lock().unwrap().gated.remove(code);
    }

    pub fn clear_gate_for(&self, code: &str) {
        if code.is_empty() {
            return;
        }
        let mut gate = self.gate.lock().unwrap();
        gate.gated.remove(code);
        gate.bypassed.remove(code);
    }

    pub fn bypass(&self, room_code: &str) -> Value {
        let code = normalize_room_code(room_code);
        if !code.is_empty() {
            self.gate.lock().unwrap().bypassed.insert(code.clone());
            tracing::info!(room = %code, "玩家绕过模组检查");
        }
        response_success(json!({"bypassed": true}))
    }

    pub fn clear_gate(&self, room_code: &str) -> Value {
        self.clear_gate_for(&normalize_room_code(room_code));
        response_success(json!({"cleared": true}))
    }

    pub fn mark_skipped(&self, keys: Vec<String>) -> Value {
        let mut gate = self.gate.lock().unwrap();
        for key in &keys {
            gate.skipped.insert(key.clone());
        }
        response_success(json!({"skipped": keys.len()}))
    }

    pub fn take_pending_note(&self) -> Value {
        let note = self.pending_note.lock().unwrap().take();
        match note {
            Some((level, key)) if !key.is_empty() => {
                response_success(json!({"note": {"level": level, "key": key}}))
            }
            _ => response_success(json!({"note": null})),
        }
    }

    fn set_pending_note(&self, level: i32, key: &str) {
        *self.pending_note.lock().unwrap() = Some((level, key.to_owned()));
    }

    pub async fn gate(&self, request: &ModSyncGateRequest) -> Result<Value, APIError> {
        let code = normalize_room_code(&request.code);
        let scope = normalize_scope(&request.scope);
        if !self.join_required_mods_check || !is_voxlink_code(&code) {
            return Ok(response_success(
                serde_json::to_value(ModSyncGateResponse {
                    action: "proceed".to_owned(),
                    outcome: MODSYNC_GATE_DISABLED.to_owned(),
                    code,
                    scope: String::new(),
                    loader: String::new(),
                    mc_version: String::new(),
                    pending_note: None,
                    note_level: 0,
                    downloadable: Vec::new(),
                    incompatible: Vec::new(),
                    not_found: Vec::new(),
                    unresolvable: Vec::new(),
                    version_diff: Vec::new(),
                    skip_keys: Vec::new(),
                    total_bytes: 0,
                })
                .expect("gate response serializes"),
            ));
        }
        if self.is_bypassed(&code) {
            return Ok(self.proceed_response(MODSYNC_FETCH_BYPASSED, &code, &scope, None));
        }
        if !self.env.configured() {
            return Ok(self.proceed_response(MODSYNC_FETCH_NOT_CONFIGURED, &code, &scope, None));
        }

        if !self.room_supports_manifest(&code).await {
            self.set_pending_note(0, LANG_UNSUPPORTED);
            return Ok(self.proceed_response(
                MODSYNC_FETCH_UNSUPPORTED,
                &code,
                &scope,
                Some((LANG_UNSUPPORTED, 0)),
            ));
        }

        self.mark_gated(&code);
        self.set_pending_note(-1, "");
        let result = self.fetch_with_retry(&code, &scope).await;
        if self.is_bypassed(&code) {
            self.clear_gated(&code);
            return Ok(self.proceed_response(MODSYNC_FETCH_BYPASSED, &code, &scope, None));
        }
        if result.outcome != MODSYNC_FETCH_MANIFEST {
            let note = match result.outcome.as_str() {
                MODSYNC_FETCH_UNSUPPORTED => Some((LANG_UNSUPPORTED, 0)),
                MODSYNC_FETCH_NOT_READY => Some((LANG_FETCH_FAILED, 2)),
                _ => None,
            };
            if let Some((key, level)) = note {
                self.set_pending_note(level, key);
            }
            self.clear_gated(&code);
            return Ok(self.proceed_response(&result.outcome, &code, &scope, note));
        }
        self.clear_gated(&code);
        let manifest = result.manifest.unwrap_or(Value::Null);
        let diff = self.compute_diff(&manifest);
        let host_mc = jstr(&manifest, "mcVersion");
        let host_loader = jstr(&manifest, "loader");
        let mut unresolvable = Vec::new();
        if !host_mc.is_empty() && host_mc != self.env.game_version {
            unresolvable.push(lang_line(
                LANG_MC_MISMATCH,
                &[&host_mc, &self.env.game_version],
            ));
        }
        if !host_loader.is_empty() && !host_loader.eq_ignore_ascii_case(&self.env.loader) {
            unresolvable.push(lang_line(
                LANG_LOADER_MISMATCH,
                &[&host_loader, &self.env.loader],
            ));
        }
        unresolvable.extend(diff.unresolvable);

        let mut response = ModSyncGateResponse {
            action: "proceed".to_owned(),
            outcome: MODSYNC_FETCH_MANIFEST.to_owned(),
            code,
            scope,
            loader: host_loader,
            mc_version: host_mc,
            pending_note: None,
            note_level: 0,
            downloadable: diff.downloadable,
            incompatible: Vec::new(),
            not_found: Vec::new(),
            unresolvable,
            version_diff: diff.version_diff,
            skip_keys: diff.skip_keys,
            total_bytes: 0,
        };
        if response.downloadable.is_empty()
            && diff.manual_entries.is_empty()
            && response.unresolvable.is_empty()
            && response.version_diff.is_empty()
        {
            return Ok(response_success(
                serde_json::to_value(response).expect("gate response serializes"),
            ));
        }
        for entry in &diff.manual_entries {
            if !entry.project_id.is_empty() || !entry.download_url.is_empty() {
                response.incompatible.push(entry.clone());
            } else {
                response.not_found.push(entry.clone());
            }
        }
        response.total_bytes = response
            .downloadable
            .iter()
            .fold(0_i64, |sum, entry| sum.saturating_add(entry.size));
        response.action = "choose".to_owned();
        if !response.incompatible.is_empty() || !response.not_found.is_empty() {
            self.start_resolve(&response);
        }
        for entry in response
            .downloadable
            .iter_mut()
            .chain(response.incompatible.iter_mut())
            .chain(response.not_found.iter_mut())
        {
            entry.title = clean_text(&entry.title);
            entry.file_name = clean_text(&entry.file_name);
        }
        Ok(response_success(
            serde_json::to_value(response).expect("gate response serializes"),
        ))
    }

    fn proceed_response(
        &self,
        outcome: &str,
        code: &str,
        scope: &str,
        note: Option<(&str, i32)>,
    ) -> Value {
        let (pending_note, note_level) = note
            .map(|(key, level)| (Some(json!({"key": key})), level))
            .unwrap_or((None, 0));
        response_success(
            serde_json::to_value(ModSyncGateResponse {
                action: "proceed".to_owned(),
                outcome: outcome.to_owned(),
                code: code.to_owned(),
                scope: scope.to_owned(),
                loader: String::new(),
                mc_version: String::new(),
                pending_note,
                note_level,
                downloadable: Vec::new(),
                incompatible: Vec::new(),
                not_found: Vec::new(),
                unresolvable: Vec::new(),
                version_diff: Vec::new(),
                skip_keys: Vec::new(),
                total_bytes: 0,
            })
            .expect("gate response serializes"),
        )
    }

    async fn room_supports_manifest(&self, code: &str) -> bool {
        let result = tokio::time::timeout(
            self.timings.per_try,
            self.transport.call("/room/mods", json!({"code": code})),
        )
        .await;
        match result {
            Ok(Ok(data))
                if data.is_object() && data.as_object().is_some_and(|map| !map.is_empty()) =>
            {
                data.get("supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            }
            Ok(Ok(_)) => true,
            Ok(Err(error)) => {
                tracing::warn!(%error, "清单前置探测无结论");
                true
            }
            Err(_) => {
                tracing::warn!("清单前置探测超时");
                true
            }
        }
    }

    pub async fn fetch_with_retry(&self, room_code: &str, scope: &str) -> ModSyncFetchResult {
        let code = normalize_room_code(room_code);
        let mut saw_not_ready = false;
        let mut saw_transient = false;
        let deadline = tokio::time::Instant::now() + self.timings.deadline;
        for attempt in 0..self.timings.max_attempts {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            if self.is_bypassed(&code) {
                return ModSyncFetchResult::new(MODSYNC_FETCH_BYPASSED);
            }
            let call = self.transport.call(
                "/room/mods/request",
                json!({"code": code, "scope": scope, "action": "request_room_mods"}),
            );
            let result = tokio::time::timeout(self.timings.per_try, call).await;
            match result {
                Err(_) => {
                    saw_transient = true;
                    tracing::warn!(attempt = attempt + 1, "清单请求超时");
                    continue;
                }
                Ok(Err(error)) => {
                    let error_code = error.code.to_ascii_uppercase();
                    let network_like = error_code.is_empty()
                        || error_code == "NETWORK"
                        || error_code.starts_with("HTTP_");
                    if !network_like {
                        if is_authoritative_error(&error_code) {
                            tracing::warn!(code = %error_code, "清单请求权威失败");
                            return ModSyncFetchResult::new(MODSYNC_FETCH_NOT_READY);
                        }
                        saw_transient = true;
                        if self
                            .cancellable_sleep(&code, self.timings.transient_sleep)
                            .await
                        {
                            return ModSyncFetchResult::new(MODSYNC_FETCH_BYPASSED);
                        }
                        continue;
                    }
                    saw_transient = true;
                    continue;
                }
                Ok(Ok(data)) => {
                    if data.is_null() || data.as_object().is_some_and(|object| object.is_empty()) {
                        saw_transient = true;
                        if self
                            .cancellable_sleep(&code, self.timings.transient_sleep)
                            .await
                        {
                            return ModSyncFetchResult::new(MODSYNC_FETCH_BYPASSED);
                        }
                        continue;
                    }
                    if !data
                        .get("supported")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                    {
                        return ModSyncFetchResult::new(MODSYNC_FETCH_UNSUPPORTED);
                    }
                    if !data.get("ready").and_then(Value::as_bool).unwrap_or(false) {
                        saw_not_ready = true;
                        if self
                            .cancellable_sleep(&code, self.timings.not_ready_sleep)
                            .await
                        {
                            return ModSyncFetchResult::new(MODSYNC_FETCH_BYPASSED);
                        }
                        continue;
                    }
                    let manifest = json!({
                        "loader": match data.get("loader") {
                            Some(Value::Null) | None => "unknown".to_owned(),
                            _ => jstr(&data, "loader"),
                        },
                        "mcVersion": jstr(&data, "mcVersion"),
                        "mods": array_or_empty(&data, "mods"),
                        "unknownMods": array_or_empty(&data, "unknownMods"),
                        "protocolVersion": jstr(&data, "protocolVersion"),
                    });
                    if array_or_empty(&manifest, "mods").is_empty()
                        && array_or_empty(&manifest, "unknownMods").is_empty()
                    {
                        return ModSyncFetchResult::new(MODSYNC_FETCH_EMPTY);
                    }
                    return ModSyncFetchResult {
                        outcome: MODSYNC_FETCH_MANIFEST.to_owned(),
                        manifest: Some(manifest),
                    };
                }
            }
        }
        if saw_not_ready || saw_transient {
            self.clear_gated(&code);
        }
        ModSyncFetchResult::new(MODSYNC_FETCH_NOT_READY)
    }

    async fn cancellable_sleep(&self, code: &str, duration: Duration) -> bool {
        let mut remaining = duration;
        while remaining > Duration::ZERO {
            if self.is_bypassed(code) {
                return true;
            }
            let step = remaining.min(self.timings.sleep_step.max(Duration::from_millis(1)));
            tokio::time::sleep(step).await;
            remaining = remaining.saturating_sub(step);
        }
        self.is_bypassed(code)
    }

    pub fn compute_diff(&self, manifest: &Value) -> ModSyncDiffResult {
        compute_diff_with_gate(manifest, &self.env, &self.gate)
    }

    pub fn compute_diff_static(manifest: &Value, env: &ModSyncGuestEnv) -> ModSyncDiffResult {
        compute_diff_with_gate(manifest, env, &Arc::new(Mutex::new(GateState::default())))
    }

    /// 后台解析「找不到 / 不兼容」条目：先发 resolving=true，逐条结果经
    /// `modsync:resolved` 回传（bucket + original + resolved），结束后发 resolving=false。
    /// 对齐 Java 侧 ModSyncResolver.applyOne 的载荷形状；网络失败静默，不阻断加入流程。
    fn start_resolve(&self, response: &ModSyncGateResponse) {
        let mut entries: Vec<ModSyncEntry> = Vec::new();
        entries.extend(response.not_found.iter().cloned());
        entries.extend(response.incompatible.iter().cloned());
        if entries.is_empty() {
            return;
        }

        let events = self.events.clone();
        let env = crate::modsync::resolver::ModSyncEnv::new(
            self.env.loader.clone(),
            self.env.game_version.clone(),
        )
        .with_mods_dir(self.env.mods_dir.clone());
        let known = response.downloadable.clone();

        let _ = events.send(json!({
            "event": MODSYNC_RESOLVE_EVENT,
            "data": {"resolving": true}
        }));

        tokio::spawn(async move {
            let fetched =
                match crate::modsync::resolver::resolve_with_known(&entries, &known, env).await {
                    Ok(outcome) => {
                        let mut all = outcome.resolved;
                        all.extend(outcome.dependencies);
                        all
                    }
                    Err(error) => {
                        tracing::warn!(%error, "模组解析失败");
                        Vec::new()
                    }
                };

            // 按 fileName 建索引回原条目：解析结果里 entry 可能就是原条目本身
            let mut by_key: std::collections::HashMap<
                String,
                crate::modsync::resolver::ResolvedMod,
            > = std::collections::HashMap::new();
            for hit in fetched {
                let key = resolve_key(&hit.entry);
                if !key.is_empty() {
                    by_key.insert(key, hit);
                }
            }

            let mut resolved_count = 0_usize;
            for original in &entries {
                let key = resolve_key(original);
                if let Some(hit) = by_key.get(&key) {
                    if hit.bucket == crate::modsync::resolver::MODSYNC_BUCKET_DOWNLOADABLE
                        || hit.bucket == crate::modsync::resolver::MODSYNC_BUCKET_INCOMPATIBLE
                    {
                        resolved_count += 1;
                    }
                    let _ = events.send(json!({
                        "event": MODSYNC_RESOLVED_EVENT,
                        "data": {
                            "bucket": hit.bucket,
                            "original": original,
                            "resolved": hit.entry,
                        }
                    }));
                }
            }

            let _ = events.send(json!({
                "event": MODSYNC_RESOLVE_EVENT,
                "data": {"resolving": false, "resolved": resolved_count}
            }));
        });
    }

    pub fn start_download(&self, entries: Vec<ModSyncEntry>) -> Result<Value, APIError> {
        if !self.env.configured() {
            return Err(APIError::new(
                "NOT_CONFIGURED",
                "尚未配置 MC 实例的 mods 目录",
            ));
        }
        if entries.is_empty() {
            return Err(APIError::new("INVALID_PARAMS", "没有要下载的模组"));
        }
        let mut tasks = self
            .download_tasks
            .try_lock()
            .map_err(|_| APIError::new("BUSY", "下载任务正在启动"))?;
        let mut state = self.download.lock().unwrap();
        if state.running {
            return Err(APIError::new("BUSY", "下载正在进行中"));
        }
        state.running = true;
        state.last = None;
        self.abort
            .store(false, std::sync::atomic::Ordering::Release);
        state.start_ms = crate::modsync::download::now_ms();
        drop(state);

        let count = entries.len();
        let emitter = DownloadEmitter::new(
            self.events.clone(),
            self.download_context.cache.clone(),
            self.abort.clone(),
        );
        let mods_dir = PathBuf::from(&self.env.mods_dir);
        let context = self.download_context.clone();
        let start_ms = self.download.lock().unwrap().start_ms;
        let download_state = self.download.clone();
        let task_entries = entries.clone();
        tasks.spawn(async move {
            let task_emitter = DownloadEmitter::new(
                emitter.events.clone(),
                emitter.cache.clone(),
                emitter.abort.clone(),
            );
            let mut receiver = task_emitter.events.subscribe();
            let download = run_download_loop(task_emitter, task_entries, mods_dir, context, start_ms);
            tokio::pin!(download);
            let mut last = None;
            let mut download_done = false;
            while !download_done || last.is_none() {
                tokio::select! {
                    biased;
                    _ = &mut download, if !download_done => download_done = true,
                    result = receiver.recv(), if last.is_none() => {
                        if let Ok(event) = result {
                            if event.get("event").and_then(Value::as_str) == Some(MODSYNC_DOWNLOAD_EVENT) {
                                last = event.get("data").cloned();
                            }
                        }
                    }
                }
            }
            if last.is_none() {
                if let Ok(event) = receiver.try_recv() {
                    if event.get("event").and_then(Value::as_str) == Some(MODSYNC_DOWNLOAD_EVENT) {
                        last = event.get("data").cloned();
                    }
                }
            }
            let mut state = download_state.lock().unwrap();
            state.running = false;
            state.last = last;
        });
        Ok(response_success(json!({"started": count})))
    }

    pub fn cancel_download(&self) -> Value {
        self.abort.store(true, std::sync::atomic::Ordering::Release);
        response_success(json!({"cancelling": true}))
    }

    pub fn download_state(&self) -> Value {
        let state = self.download.lock().unwrap();
        let mut output = json!({"running": state.running, "abort": state.abort});
        if state.start_ms > 0 {
            output["elapsedMs"] =
                json!(crate::modsync::download::now_ms().saturating_sub(state.start_ms));
        }
        if let Some(last) = &state.last {
            output["last"] = last.clone();
        }
        response_success(output)
    }

    pub async fn reap_download_tasks(&self) {
        let mut tasks = self.download_tasks.lock().await;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "下载任务异常退出");
            }
        }
    }
}

/// 解析条目键：对齐 Java ModSyncResolver.keyOf（有 projectId 用 id，否则用文件名）。
fn resolve_key(entry: &ModSyncEntry) -> String {
    if !entry.project_id.is_empty() {
        format!("id:{}", entry.project_id)
    } else if !entry.file_name.is_empty() {
        format!("file:{}", entry.file_name)
    } else {
        String::new()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncGateRequest {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub scope: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncGateResponse {
    pub action: String,
    pub outcome: String,
    pub code: String,
    pub scope: String,
    pub loader: String,
    pub mc_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_note: Option<Value>,
    pub note_level: i32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub downloadable: Vec<ModSyncEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incompatible: Vec<ModSyncEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[serde(rename = "notfound")]
    pub not_found: Vec<ModSyncEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolvable: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub version_diff: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip_keys: Vec<String>,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncDiffResult {
    pub downloadable: Vec<ModSyncEntry>,
    pub manual_entries: Vec<ModSyncEntry>,
    pub unresolvable: Vec<Value>,
    pub version_diff: Vec<Value>,
    pub skip_keys: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ModSyncFetchResult {
    pub outcome: String,
    pub manifest: Option<Value>,
}

impl ModSyncFetchResult {
    pub fn new(outcome: &str) -> Self {
        Self {
            outcome: outcome.to_owned(),
            manifest: None,
        }
    }
}

pub fn normalize_scope(scope: &str) -> String {
    if scope == "all" {
        "all".to_owned()
    } else {
        "required".to_owned()
    }
}

pub fn normalize_room_code(code: &str) -> String {
    code.trim().to_ascii_uppercase()
}

pub fn is_voxlink_code(code: &str) -> bool {
    code.len() == 6
        && code
            .bytes()
            .all(|byte| matches!(byte, b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z' | b'2'..=b'9'))
}

pub fn normalize_file_name(file_name: &str) -> String {
    static STOP_WORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let stop_words = STOP_WORDS.get_or_init(|| {
        HashSet::from([
            "fabric", "forge", "neoforge", "quilt", "fml", "mc", "all", "for", "the", "with",
        ])
    });
    static RE: OnceLock<Regex> = OnceLock::new();
    let lower = file_name.to_ascii_lowercase();
    let lower = lower.strip_suffix(".jar").unwrap_or(&lower);
    RE.get_or_init(|| Regex::new(r"[^a-z]+").unwrap())
        .split(lower)
        .filter(|token| !token.is_empty() && !stop_words.contains(token))
        .collect()
}

pub fn clean_text(value: &str) -> String {
    static SECTION: OnceLock<Regex> = OnceLock::new();
    static CONTROL: OnceLock<Regex> = OnceLock::new();
    let value = SECTION
        .get_or_init(|| Regex::new("§.").unwrap())
        .replace_all(value, "");
    CONTROL
        .get_or_init(|| Regex::new(r"[\x00-\x1f\x7f]").unwrap())
        .replace_all(&value, "")
        .trim()
        .to_owned()
}

fn array_or_empty<'a>(object: &'a Value, key: &str) -> &'a [Value] {
    object
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn is_authoritative_error(code: &str) -> bool {
    [
        "ROOM_NOT_FOUND",
        "ROOM_EXPIRED",
        "INVALID_TOKEN",
        "ROOM_CLOSED",
        "ROOM_EVICTED",
        "UNKNOWN_ENDPOINT",
        "INVALID_ENDPOINT",
    ]
    .iter()
    .any(|authority| code.contains(authority))
}

fn compute_diff_with_gate(
    manifest: &Value,
    env: &ModSyncGuestEnv,
    gate: &Arc<Mutex<GateState>>,
) -> ModSyncDiffResult {
    let scan = ModSyncJarScan::list_jars_with_disabled(&env.mods_dir);
    let mut local_sha1s = HashSet::new();
    let mut local_file_names = HashSet::new();
    let mut normalized_local = BTreeMap::new();
    let mut normalized_size = BTreeMap::new();
    for jar in &scan.jars {
        if let Ok(hash) = crate::modsync::sha1_file(jar) {
            local_sha1s.insert(hash);
        }
        let path = std::path::Path::new(jar);
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            local_file_names.insert(name.to_owned());
            let normalized = normalize_file_name(name);
            if !normalized.is_empty() {
                normalized_local
                    .entry(normalized.clone())
                    .or_insert_with(|| name.to_owned());
                normalized_size.entry(normalized).or_insert_with(|| {
                    fs::metadata(path)
                        .map(|meta| meta.len() as i64)
                        .unwrap_or(0)
                });
            }
        }
    }
    let mut disabled_sha1s = HashSet::new();
    for name in &scan.disabled {
        let path = PathBuf::from(&env.mods_dir).join(format!("{name}.disabled"));
        if path.is_file() {
            if let Ok(hash) = crate::modsync::sha1_file(path) {
                disabled_sha1s.insert(hash);
            }
        }
    }

    let mut output = ModSyncDiffResult::default();
    // 新格式为对象（带 sha1/size，可走节点直传）；旧格式为纯文件名（仅展示，向后兼容）。
    for unknown in array_or_empty(manifest, "unknownMods") {
        if unknown.is_object() {
            output
                .manual_entries
                .push(ModSyncEntry::from_unknown_object(&unknown));
        } else if let Some(name) = unknown.as_str() {
            output
                .manual_entries
                .push(ModSyncEntry::from_file_name(name));
        }
    }
    for value in array_or_empty(manifest, "mods") {
        if !value.is_object() {
            continue;
        }
        let entry = ModSyncEntry::from_wire(value);
        if entry.project_id.is_empty() {
            continue;
        }
        let mut installed = false;
        let mut installed_but_disabled = false;
        if !entry.sha1.is_empty() {
            installed = local_sha1s.contains(&entry.sha1);
            if !installed && disabled_sha1s.contains(&entry.sha1) {
                installed = true;
                installed_but_disabled = true;
            }
        } else if !entry.file_name.is_empty() && local_file_names.contains(&entry.file_name) {
            installed = true;
        } else if scan.disabled.contains(&entry.file_name) {
            installed = true;
            installed_but_disabled = true;
        }
        let normalized_entry = normalize_file_name(&entry.file_name);
        if !installed
            && !normalized_entry.is_empty()
            && normalized_size
                .get(&normalized_entry)
                .is_some_and(|size| *size == entry.size)
        {
            installed = true;
        }
        if installed {
            if installed_but_disabled {
                output.unresolvable.push(lang_line(
                    LANG_DISABLED_HINT,
                    &[&entry.title, &entry.file_name],
                ));
            }
            continue;
        }
        if !normalized_entry.is_empty() && normalized_local.contains_key(&normalized_entry) {
            let skip_key = format!("{}@{}", entry.project_id, entry.version_number);
            let already = {
                let mut gate = gate.lock().unwrap();
                !gate.skipped.insert(skip_key.clone())
            };
            if !already {
                output
                    .version_diff
                    .push(lang_line(LANG_DIFF_LINE, &[&entry.title]));
                output.skip_keys.push(skip_key);
            }
            continue;
        }
        let compatible = entry.loaders.iter().any(|loader| loader == &env.loader)
            && entry
                .game_versions
                .iter()
                .any(|version| version == &env.game_version)
            && !entry.download_url.is_empty();
        if compatible {
            output.downloadable.push(entry);
        } else {
            output.manual_entries.push(entry);
        }
    }
    output
}

pub fn gate_event_names() -> [&'static str; 2] {
    [MODSYNC_PROGRESS_EVENT, MODSYNC_DOWNLOAD_EVENT]
}

#[cfg(test)]
#[path = "guest_tests.rs"]
mod tests;
