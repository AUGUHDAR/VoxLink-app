use crate::api::{APIError, ApiClient};
use crate::events::{ConnState, EventBus};
use crate::overlay::overlay::{set_overlay_log, LogFn, OverlayManager, OverlayRole};
use crate::session::{Role, SessionPhase};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub const TOPO_SCHEDULE_DELAY_MS: u64 = 1000;
pub const TOPO_SCHEDULE_PERIOD_MS: u64 = 500;
pub const TOPO_UUID_PREFIX_LEN: usize = 8;
pub const TOPO_AWAIT_TERMINATION: Duration = Duration::from_secs(2);
pub const TOPO_AWAIT_POLL_EVERY: Duration = Duration::from_millis(10);
pub const TOPO_ROUTE_POLL: &str = "/topology/poll";
pub const TOPO_ROUTE_REPORT_READY: &str = "/topology/report_ready";

static TOPOLOGY_DELAY: std::sync::LazyLock<TopologyDelay> =
    std::sync::LazyLock::new(TopologyDelay::new);
static TOPOLOGY_MAIN_THREAD: Mutex<Option<Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) + Send + Sync>>> =
    Mutex::new(None);
static TOPOLOGY_PREFETCHED: AtomicBool = AtomicBool::new(false);
static APP_TOPOLOGY_CLIENT: std::sync::LazyLock<Mutex<Option<Arc<TopologyClient>>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));
static TOPOLOGY_OWNERS: std::sync::LazyLock<Mutex<HashMap<usize, Arc<TopologyClient>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

type MainThreadHook = Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>) + Send + Sync>;
type TaskCallback = Arc<dyn Fn() + Send + Sync>;

struct DelayEntry {
    due: std::time::Instant,
    seq: u64,
    task: Box<dyn Fn() + Send>,
}

#[derive(Default)]
struct TopologyDelay {
    state: Mutex<DelayState>,
    wake: Notify,
}

#[derive(Default)]
struct DelayState {
    tasks: Vec<DelayEntry>,
    stopped: bool,
    seq: u64,
}

impl TopologyDelay {
    fn new() -> Self {
        Self::default()
    }

    fn schedule(&'static self, delay: Duration, task: impl Fn() + Send + 'static) {
        let mut state = self.state.lock().unwrap();
        if state.stopped {
            return;
        }
        state.seq = state.seq.wrapping_add(1);
        let entry = DelayEntry {
            due: std::time::Instant::now() + delay,
            seq: state.seq,
            task: Box::new(task),
        };
        state.tasks.push(entry);
        state.tasks.sort_by(|left, right| {
            left.due
                .cmp(&right.due)
                .then_with(|| left.seq.cmp(&right.seq))
        });
        drop(state);
        self.wake.notify_one();
    }

    async fn worker(&'static self) {
        loop {
            let (due, wait, stopped) = {
                let mut state = self.state.lock().unwrap();
                let now = std::time::Instant::now();
                let mut due = Vec::new();
                while state.tasks.first().is_some_and(|task| task.due <= now) {
                    due.push(state.tasks.remove(0).task);
                }
                let wait = state
                    .tasks
                    .first()
                    .map(|task| task.due.saturating_duration_since(now));
                let stopped = state.stopped;
                drop(state);
                (due, wait, stopped)
            };
            for task in due {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
            }
            if stopped && wait.is_none() {
                return;
            }
            if let Some(wait) = wait {
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = sleep(wait) => {}
                }
            } else {
                self.wake.notified().await;
            }
        }
    }

    async fn shutdown(&'static self) {
        {
            let mut state = self.state.lock().unwrap();
            if state.stopped {
                return;
            }
            state.stopped = true;
        }
        let deadline = tokio::time::Instant::now() + TOPO_AWAIT_TERMINATION;
        loop {
            if self.state.lock().unwrap().tasks.is_empty() {
                break;
            }
            if tokio::time::Instant::now() > deadline {
                self.state.lock().unwrap().tasks.clear();
                break;
            }
            sleep(TOPO_AWAIT_POLL_EVERY).await;
        }
        self.wake.notify_waiters();
    }
}

pub fn topology_delay_schedule(task: impl Fn() + Send + 'static) {
    static WORKER: std::sync::LazyLock<JoinHandle<()>> =
        std::sync::LazyLock::new(|| tokio::spawn(async { TOPOLOGY_DELAY.worker().await }));
    let _ = &*WORKER;
    TOPOLOGY_DELAY.schedule(Duration::from_millis(TOPO_SCHEDULE_PERIOD_MS), task);
}

pub fn shutdown_topology_delay() {
    tokio::spawn(async { TOPOLOGY_DELAY.shutdown().await });
}

pub fn set_topology_main_thread(hook: Option<MainThreadHook>) {
    *TOPOLOGY_MAIN_THREAD.lock().unwrap() = hook;
}

pub fn topology_run_on_main_thread(action: impl Fn() + Send + Sync + 'static) {
    let action: TaskCallback = Arc::new(action);
    match TOPOLOGY_MAIN_THREAD.lock().unwrap().clone() {
        Some(hook) => hook(action),
        None => action(),
    }
}

pub struct TopologyClient {
    api: ApiClient,
    base_url: String,
    events: EventBus,
    overlay: OverlayManager,
    known_generation: AtomicI32,
    optimizing: AtomicBool,
    reported_ready: AtomicBool,
    state: Mutex<TopologyState>,
    delay: Arc<Notify>,
    callback_owner: Arc<()>,
}

pub type TopologyCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct TopologyState {
    room_code: String,
    token: String,
    is_host: bool,
    node_id: String,
    on_optimizing: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    on_data: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    cached_upstream_id: String,
    cached_downstream_id: String,
}

impl TopologyClient {
    pub fn new(
        api: ApiClient,
        base_url: impl Into<String>,
        events: EventBus,
        log: LogFn,
    ) -> Arc<Self> {
        let manager = OverlayManager::new(&topo_create_node_id(), 0, log.clone());
        // Go: defaultOverlayLog = app.netLog，指向宿主出口而非自身
        set_overlay_log(move |level, message| log(level, message));
        Arc::new(Self {
            api,
            base_url: base_url.into(),
            events,
            overlay: manager,
            known_generation: AtomicI32::new(0),
            optimizing: AtomicBool::new(false),
            reported_ready: AtomicBool::new(false),
            state: Mutex::new(TopologyState::default()),
            delay: Arc::new(Notify::new()),
            callback_owner: Arc::new(()),
        })
    }

    pub fn install(self: &Arc<Self>) {
        *APP_TOPOLOGY_CLIENT.lock().unwrap() = Some(self.clone());
    }

    pub fn get() -> Option<Arc<Self>> {
        APP_TOPOLOGY_CLIENT.lock().unwrap().clone()
    }

    pub fn overlay(&self) -> &OverlayManager {
        &self.overlay
    }

    pub async fn on_room_joined(
        &self,
        room_code: &str,
        token: &str,
        is_host: bool,
        client_id: &str,
        generation: i32,
    ) {
        let node_id = if is_host {
            format!("host_{room_code}")
        } else {
            format!("client_{client_id}")
        };
        {
            let mut state = self.state.lock().unwrap();
            state.room_code = room_code.to_owned();
            state.token = token.to_owned();
            state.is_host = is_host;
            state.node_id = node_id.clone();
        }
        self.known_generation.store(generation, Ordering::Release);
        self.reported_ready.store(false, Ordering::Release);
        let handler = Arc::new({
            let weak = Arc::downgrade(&self.callback_owner);
            move |from: &str, priority: &str, payload: &Value| {
                if let Some(owner) = TOPOLOGY_OWNERS
                    .lock()
                    .unwrap()
                    .get(&(weak.as_ptr() as usize))
                    .cloned()
                {
                    owner.on_data_received(from, priority, payload);
                }
            }
        });
        let links = Arc::new({
            let weak = Arc::downgrade(&self.callback_owner);
            move |reason: &str| {
                if let Some(owner) = TOPOLOGY_OWNERS
                    .lock()
                    .unwrap()
                    .get(&(weak.as_ptr() as usize))
                    .cloned()
                {
                    owner.on_link_signal(reason);
                }
            }
        });
        // 存全局 Arc，供回调按指针反查
        if let Some(image) = Self::get() {
            TOPOLOGY_OWNERS
                .lock()
                .unwrap()
                .insert(Arc::as_ptr(&self.callback_owner) as usize, image);
        }
        if let Err(error) = self.overlay.start(handler, links) {
            self.overlay.rlog(
                "warn",
                format!("P2P overlay start failed, keep direct: {error}"),
            );
        } else {
            self.overlay.set_node_id(node_id.clone());
            self.overlay
                .rlog("info", format!("P2P overlay started, node {node_id}"));
        }
    }

    pub fn poll_and_get_peer_latency(&self) -> BTreeMap<String, i64> {
        let mut output = BTreeMap::new();
        if self.overlay.role() == OverlayRole::None {
            return output;
        }
        let (upstream_id, downstream_id) = {
            let state = self.state.lock().unwrap();
            (
                state.cached_upstream_id.clone(),
                state.cached_downstream_id.clone(),
            )
        };
        let upstream = self.overlay.upstream_latency();
        let downstream = self.overlay.downstream_latency();
        if upstream > 0 && !upstream_id.is_empty() {
            output.insert(upstream_id, upstream as i64);
        }
        if downstream > 0 && !downstream_id.is_empty() {
            output.insert(downstream_id, downstream as i64);
        }
        output
    }

    pub fn overlay_port(&self) -> u16 {
        self.overlay.local_port()
    }

    pub fn handle_topology_instruction(&self, instruction: &Value) {
        let Some(instruction) = instruction.as_object() else {
            return;
        };
        let action = topo_str(instruction, "action").unwrap_or_default();
        let generation = topo_int(instruction, "generation") as i32;
        if generation <= self.known_generation.load(Ordering::Acquire) {
            return;
        }
        self.known_generation.store(generation, Ordering::Release);
        self.reported_ready.store(false, Ordering::Release);
        self.overlay.rlog(
            "info",
            format!("Process topology instruction: action={action}, gen={generation}"),
        );
        match action.as_str() {
            "become_head" => self.handle_become_head(instruction),
            "connect_to" => self.handle_connect_to(instruction),
            "direct_server" => self.handle_direct_server(instruction),
            _ => self
                .overlay
                .rlog("warn", format!("Unknown topology instruction: {action}")),
        }
    }

    pub fn handle_poll_instructions(&self, response: &Value) {
        let Some(response) = response.as_object() else {
            return;
        };
        if topo_bool(response.get("optimizing")) {
            self.set_optimizing(true);
        }
        if topo_str(response, "mode").as_deref() == Some("direct_fallback")
            && self.overlay.role() != OverlayRole::None
        {
            self.overlay.switch_to_direct_mode();
        }
        if let Some(instructions) = response.get("instructions").and_then(Value::as_array) {
            for instruction in instructions {
                self.handle_topology_instruction(instruction);
            }
        }
    }

    pub fn handle_topology_signal(&self, signal_type: &str) {
        match signal_type {
            "topology_optimization_done" => {
                self.set_optimizing(false);
                self.overlay.rlog("info", "Topology optimization completed");
            }
            "topology_change" => {
                // 取全局持有的 Arc，避免裸指针自增引用计数
                let client = Self::get();
                // 无运行时（同步调用点）时静默跳过
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        if let Some(client) = client {
                            client.poll_topology().await;
                        }
                    });
                }
            }
            _ => {}
        }
    }

    pub async fn poll_topology(&self) {
        self.poll_topology_inner(false).await;
    }

    pub async fn poll_topology_now(&self) {
        self.poll_topology_inner(true).await;
    }

    async fn poll_topology_inner(&self, loud: bool) {
        let (code, token, is_host) = {
            let state = self.state.lock().unwrap();
            (state.room_code.clone(), state.token.clone(), state.is_host)
        };
        if code.is_empty() || token.is_empty() {
            return;
        }
        let generation = if loud {
            0
        } else {
            self.known_generation.load(Ordering::Acquire)
        };
        let response = self
            .api
            .post::<Value>(
                &self.base_url,
                TOPO_ROUTE_POLL,
                &json!({"code":code,"token":token,"isHost":is_host,"generation":generation}),
            )
            .await;
        match response {
            Ok(response) if !response.is_null() => {
                if loud {
                    self.overlay.rlog("info", "Layer2 中继预热完成");
                }
                // 改为提交值拷贝，避免闭包捕获 &self 生命周期
                let instructions = response.clone();
                topology_run_on_main_thread(move || {
                    if let Some(client) = TopologyClient::get() {
                        client.handle_poll_instructions(&instructions);
                    }
                });
            }
            Err(error) if loud => {
                self.overlay
                    .rlog("warn", format!("Layer2 中继预热失败: {}", error.code));
            }
            _ => {}
        }
    }

    pub async fn on_room_left(&self) {
        self.overlay.stop();
        {
            let mut state = self.state.lock().unwrap();
            state.room_code.clear();
            state.token.clear();
            state.node_id.clear();
            state.cached_upstream_id.clear();
            state.cached_downstream_id.clear();
        }
        self.known_generation.store(0, Ordering::Release);
        self.set_optimizing(false);
        self.reported_ready.store(false, Ordering::Release);
    }

    pub fn is_optimizing(&self) -> bool {
        self.optimizing.load(Ordering::Acquire)
    }

    pub fn set_on_optimizing_changed(&self, callback: impl Fn(bool) + Send + Sync + 'static) {
        self.state.lock().unwrap().on_optimizing = Some(Arc::new(callback));
    }

    pub fn set_on_data_received(&self, callback: impl Fn(Value) + Send + Sync + 'static) {
        self.state.lock().unwrap().on_data = Some(Arc::new(callback));
    }

    pub fn known_generation(&self) -> i32 {
        self.known_generation.load(Ordering::Acquire)
    }

    pub fn node_id(&self) -> String {
        self.state.lock().unwrap().node_id.clone()
    }

    fn handle_become_head(&self, instruction: &Map<String, Value>) {
        let downstream = topo_str(instruction, "downstream").unwrap_or_default();
        let host = topo_str(instruction, "downstream_ip").unwrap_or_default();
        let port = topo_int(instruction, "downstream_port") as u16;
        self.state.lock().unwrap().cached_downstream_id = downstream.clone();
        self.overlay.become_head(&downstream, &host, port);
        self.set_optimizing(true);
        self.schedule_report_ready(TOPO_SCHEDULE_DELAY_MS);
    }

    fn handle_connect_to(&self, instruction: &Map<String, Value>) {
        let upstream = topo_str(instruction, "upstream").unwrap_or_default();
        let host = topo_str(instruction, "upstream_ip").unwrap_or_else(|| "0.0.0.0".to_owned());
        let port = topo_int(instruction, "upstream_port") as u16;
        let downstream = topo_str(instruction, "downstream");
        {
            let mut state = self.state.lock().unwrap();
            state.cached_upstream_id = upstream.clone();
            state.cached_downstream_id = downstream.clone().unwrap_or_default();
        }
        self.overlay.connect_upstream(&upstream, &host, port);
        if let Some(downstream) = downstream.filter(|value| !value.is_empty()) {
            let port = topo_int(instruction, "downstream_port") as u16;
            let host = topo_str(instruction, "downstream_ip").unwrap_or_default();
            self.overlay.set_downstream(&downstream, &host, port);
        }
        self.set_optimizing(true);
        self.schedule_report_ready(TOPO_SCHEDULE_PERIOD_MS);
    }

    fn handle_direct_server(&self, instruction: &Map<String, Value>) {
        let reason = topo_str(instruction, "reason").unwrap_or_else(|| "unknown".to_owned());
        self.overlay
            .rlog("info", format!("Switched to direct mode, reason: {reason}"));
        self.overlay.switch_to_direct_mode();
        self.set_optimizing(true);
        let client = Self::get();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(client) = client {
                    client.report_link_ready().await;
                }
            });
        }
    }

    fn schedule_report_ready(&self, delay_ms: u64) {
        // 取全局 Arc，禁止 from_raw 自增引用计数
        let client = Self::get();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            sleep(Duration::from_millis(delay_ms)).await;
            if let Some(client) = client {
                client.report_link_ready().await;
            }
        });
    }

    pub async fn report_link_ready(&self) {
        if self.reported_ready.swap(true, Ordering::AcqRel) {
            return;
        }
        let (code, token, is_host) = {
            let state = self.state.lock().unwrap();
            (state.room_code.clone(), state.token.clone(), state.is_host)
        };
        if code.is_empty() || token.is_empty() {
            return;
        }
        match self
            .api
            .post::<Value>(
                &self.base_url,
                TOPO_ROUTE_REPORT_READY,
                &json!({"code":code,"token":token,"isHost":is_host}),
            )
            .await
        {
            Ok(_) => self.overlay.rlog("info", "Link ready report success"),
            Err(error) => {
                let code = topo_err_code(&error);
                if code.contains("INVALID_TOKEN") || code.contains("ROOM_NOT_FOUND") {
                    self.overlay.rlog(
                        "debug",
                        format!("Link ready report skipped (room gone): {code}"),
                    );
                } else {
                    self.overlay
                        .rlog("warn", format!("Link ready report failed: {code}"));
                }
            }
        }
    }

    pub fn set_optimizing(&self, value: bool) {
        if self.optimizing.swap(value, Ordering::AcqRel) == value {
            return;
        }
        let callback = self.state.lock().unwrap().on_optimizing.clone();
        if let Some(callback) = callback {
            callback(value);
        }
    }

    fn on_data_received(&self, from: &str, priority: &str, payload: &Value) {
        self.overlay.rlog(
            "debug",
            format!("Received P2P data, from={from}, priority={priority}"),
        );
        let callback = self.state.lock().unwrap().on_data.clone();
        if let Some(callback) = callback {
            callback(payload.clone());
        }
    }

    fn on_link_signal(&self, reason: &str) {
        match reason {
            "ready" => {
                self.overlay.rlog("info", "P2P link ready");
                let client = unsafe { Arc::from_raw(self as *const Self) };
                tokio::spawn(async move { client.report_link_ready().await });
            }
            other => {
                self.overlay
                    .rlog("warn", format!("P2P link broken: {other}"));
                self.overlay.switch_to_direct_mode();
            }
        }
    }

    fn emit_conn_state(&self, phase: String, status: &str) {
        let state = ConnState {
            phase,
            status: match status {
                "success" => crate::events::ConnStatus::Success,
                "failed" => crate::events::ConnStatus::Failed,
                _ => crate::events::ConnStatus::Trying,
            },
            ..ConnState::default()
        };
        self.events.emit(
            "conn:state",
            serde_json::to_value(state).unwrap_or(Value::Null),
        );
    }
}

// 仅用于持有本客户端任务生命周期的轻量注册，不增加真实引用。
fn arc_increment_placeholder(client: &TopologyClient) -> Arc<TopologyClient> {
    // 调用方都是 Arc<TopologyClient>；通过全局注册表获取同一实例。
    APP_TOPOLOGY_CLIENT
        .lock()
        .unwrap()
        .clone()
        .filter(|candidate| std::ptr::eq(candidate.as_ref(), client))
        .expect("拓扑客户端需先安装")
}

pub fn topo_create_node_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())[..TOPO_UUID_PREFIX_LEN].to_owned()
}

pub fn topology_prefetch_relay() {
    let Some(client) = TopologyClient::get() else {
        return;
    };
    if TOPOLOGY_PREFETCHED.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(async move { client.poll_topology_now().await });
}

pub fn topology_peer_latency() -> BTreeMap<String, i64> {
    TopologyClient::get().map_or_else(BTreeMap::new, |client| client.poll_and_get_peer_latency())
}

pub fn topology_overlay_port() -> u16 {
    TopologyClient::get().map_or(0, |client| client.overlay_port())
}

pub fn topology_handle_instruction(instruction: &Value) {
    if let Some(client) = TopologyClient::get() {
        client.handle_topology_instruction(instruction);
    }
}

pub fn topology_handle_signal(signal_type: &str, data: &Value) -> bool {
    if !matches!(
        signal_type,
        "topology_optimization_done" | "topology_change"
    ) {
        return false;
    }
    let _ = data;
    if let Some(client) = TopologyClient::get() {
        client.handle_topology_signal(signal_type);
    }
    true
}

pub fn topo_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}

pub fn topo_int(map: &Map<String, Value>, key: &str) -> i64 {
    match map.get(key) {
        Some(Value::Number(value)) => value
            .as_i64()
            .or_else(|| value.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::String(value)) => value.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn topo_bool(value: Option<&Value>) -> bool {
    value == Some(&Value::Bool(true))
}

pub fn topo_err_code(error: &APIError) -> &str {
    if error.code.is_empty() {
        "NETWORK_ERROR"
    } else {
        &error.code
    }
}

pub fn topology_session_phase(role: Role) -> SessionPhase {
    match role {
        Role::Host => SessionPhase::Hosting(crate::session::SessionId(0)),
        Role::Guest => SessionPhase::InRoom(crate::session::SessionId(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventBus;
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn node_ids_and_value_helpers_match_go() {
        assert_eq!(topo_create_node_id().len(), TOPO_UUID_PREFIX_LEN);
        let mut map = Map::new();
        map.insert("action".into(), json!("connect_to"));
        map.insert("generation".into(), json!(12));
        map.insert("optimizing".into(), json!(true));
        assert_eq!(topo_str(&map, "action").as_deref(), Some("connect_to"));
        assert_eq!(topo_int(&map, "generation"), 12);
        assert!(topo_bool(map.get("optimizing")));
        assert_eq!(topo_err_code(&APIError::new("NETWORK", "x")), "NETWORK");
    }

    #[test]
    fn generation_gate_and_direct_fallback_are_applied() {
        let client = TopologyClient::new(
            ApiClient::new(),
            "http://127.0.0.1",
            EventBus::default(),
            Arc::new(|_, _| {}),
        );
        client.install();
        client.known_generation.store(3, Ordering::Release);
        client.handle_topology_instruction(&json!({"action":"unknown","generation":3}));
        assert_eq!(client.known_generation(), 3);
        client.handle_topology_instruction(&json!({"action":"become_head","generation":4,"downstream":"peer","downstream_ip":"127.0.0.1","downstream_port":9}));
        assert_eq!(client.known_generation(), 4);
        assert!(client.is_optimizing());
        assert_eq!(client.state.lock().unwrap().cached_downstream_id, "peer");
        client.handle_poll_instructions(&json!({"optimizing":true,"mode":"direct_fallback"}));
        assert_eq!(client.overlay().role(), OverlayRole::None);
    }

    #[tokio::test]
    async fn loopback_poll_and_ready_use_exact_routes_and_bodies() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 2048];
                let header_end = loop {
                    let count = socket.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..count]);
                    if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break index + 4;
                    }
                };
                let text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
                let length = text
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    let count = socket.read(&mut chunk).await.unwrap();
                    buffer.extend_from_slice(&chunk[..count]);
                }
                let path = text.lines().next().unwrap_or_default().to_owned();
                let body: Value =
                    serde_json::from_slice(&buffer[header_end..header_end + length]).unwrap();
                captured.lock().unwrap().push((path.clone(), body));
                let data = if path.contains("report_ready") {
                    json!(null)
                } else {
                    json!({"instructions":[]})
                };
                let body = json!({"success":true,"data":data}).to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let client = TopologyClient::new(
            ApiClient::new(),
            format!("http://{address}"),
            EventBus::default(),
            Arc::new(|_, _| {}),
        );
        client.install();
        client.state.lock().unwrap().room_code = "ABC123".into();
        client.state.lock().unwrap().token = "token".into();
        client.poll_topology().await;
        client.report_link_ready().await;
        server.await.unwrap();
        let requests = requests.lock().unwrap();
        // Go 用 ?route= 传路由，不是路径段
        assert_eq!(requests[0].0, "POST /?route=%2Ftopology%2Fpoll HTTP/1.1");
        assert_eq!(
            requests[0].1,
            json!({"code":"ABC123","token":"token","isHost":false,"generation":0})
        );
        assert_eq!(
            requests[1].0,
            "POST /?route=%2Ftopology%2Freport_ready HTTP/1.1"
        );
        assert_eq!(
            requests[1].1,
            json!({"code":"ABC123","token":"token","isHost":false})
        );
    }

    #[tokio::test]
    async fn delay_executor_runs_due_tasks() {
        let count = Arc::new(AtomicUsize::new(0));
        let output = count.clone();
        topology_delay_schedule(move || {
            output.fetch_add(1, Ordering::SeqCst);
        });
        sleep(Duration::from_millis(550)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn topology_signal_reports_consumption() {
        assert!(topology_handle_signal("topology_change", &json!({})));
        assert!(!topology_handle_signal("other", &json!({})));
    }
}
