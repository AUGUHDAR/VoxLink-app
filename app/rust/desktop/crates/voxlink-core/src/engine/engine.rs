//! 连接引擎主体：会话生命周期、信令分派、房客打洞、房主应答。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UdpSocket;

use super::peer::{
    GuestPunchState, GuestState, HostPeer, Mapped, TcpPunchLink, ICE_RESTART_COOLDOWN_MS,
    ICE_RESTART_MAX_ATTEMPTS, PREDICTION_OFF_CAP, ZERO_RECV_FINAL_ROUND_LIMIT,
};
use super::signals::{
    abs_int, is_engine_signal, sig_bool, sig_int, sig_int64, sig_ints, sig_str, sig_strs,
    signal_route, source_allowed, SignalRoute,
};
use super::{
    binding_is_happy_link, peer_caps_legacy, HOST_PUNCH_LIFETIME_MS, OFFER_WAIT_MAPPED_MAX_MS,
    PUNCH_CYCLE_INTERVAL_MS, PUNCH_INFO_TIMEOUT_MS, PUNCH_SYNC_MAX_WAIT_MS, RELAY_PUNCH_TIMEOUT_MS,
    RELAY_REQUEST_TIMEOUT_MS, RELAY_SETUP_TIMEOUT_MS, TCP_PUNCH_WATCHDOG_MS,
};
use crate::api::ApiClient;
use crate::events::ConnState;
pub use crate::events::ConnStatus;
use crate::punch::recommend_profile;
use crate::punch::{nat_class_from_room_type, select_strategy, NatClass, PunchStrategy};
use crate::punch_driver::{punch_listen, Puncher};
use crate::punch_profile::{
    classify_punch_failure, effective_max_cycles, punch_params_from_profile, punch_profile_now,
    punch_profile_switch, tuner_next_params, PunchFailureReason, PunchProfile, PunchResult,
    PUNCH_AGGRESSIVE, PUNCH_EASY_SYM_DUAL, PUNCH_HARD_SYM,
};
use crate::relay::{
    AsyncReadWrite, Epoch, GlobalRelayDispatcher, PunchedTransport, RelayResult, StreamFactory,
    Transport as RelayTransport, TransportKey, XRELAY_LEG_PREFIX,
};
use crate::transport::{RudpConn, RELAY_MUX_CAPABILITY};

// ---- 常量（conn_engine.go:28-54）----

/// conn:state 阶段名。
pub const PHASE_P2P: &str = "p2p";
pub const PHASE_DIRECT: &str = "direct";
pub const PHASE_PRELAY: &str = "prelay";
pub const PHASE_TURN: &str = "turn";
/// 状态名。
pub const STATUS_TRYING: &str = "trying";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_SUCCESS: &str = "success";

/// 直连探测次数。
pub const DIRECT_ATTEMPTS: usize = 3;
/// 直连拨号超时。
pub const DIRECT_DIAL_TIMEOUT_MS: u64 = 3_000;
/// 直连重试间隔。
pub const DIRECT_RETRY_INTERVAL_MS: u64 = 2_000;
/// 直连波次收口上限。
pub const WAVE_SETTLE_WAIT_MS: u64 = 40_000;
/// 外层重建次数。
pub const DIRECT_OUTER_RETRY_MAX: usize = 3;
/// 单次拨号内部重试。
pub const DIRECT_INNER_RETRY_MAX: usize = 3;

/// 阶段枚举（`as_str` 与 Go 常量一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    P2p,
    Direct,
    Prelay,
    Turn,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P2p => PHASE_P2P,
            Self::Direct => PHASE_DIRECT,
            Self::Prelay => PHASE_PRELAY,
            Self::Turn => PHASE_TURN,
        }
    }
}

/// 引擎对外能力出口（App 侧等价物的注入面）。
pub trait EngineIo: Send + Sync {
    fn log(&self, level: &str, msg: &str);
    fn emit_conn_state(&self, state: ConnState);
    fn api(&self) -> Option<ApiClient> {
        None
    }
    fn base_url(&self) -> String {
        String::new()
    }
    fn snapshot_room(&self) -> Option<Value> {
        None
    }
    fn relay_enabled(&self) -> bool {
        true
    }
    fn on_connected(&self) {}
    fn on_disconnected(&self) {}
    fn on_terminal_failure(&self) {}
    /// 信令是否处于降级保活（TURN ready 看门狗据此展期，对齐 Java）。
    fn signaling_degraded(&self) -> bool {
        false
    }
    /// 房主响应 P2P 补模索要时需要扫本地 mods 目录；未注入则视为不支持该能力。
    fn mods_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// 中继节点 HTTP 基地址（补模直传用）；未注入则跳过。
    fn relay_base_url(&self) -> Option<String> {
        None
    }
    /// 房客侧：把<房主补传完成>通知到 ModSync 层，让其重试拉取。
    fn on_mods_fetch_done(&self, _sha1: &str, _ok: bool) {}
}

/// 可拨时序旋钮（生产用默认值，用例可缩短）。
#[derive(Clone)]
pub struct EngineKnobs {
    pub offer_wait_mapped_max: Duration,
    pub punch_sync_max_wait_ms: i64,
    pub punch_cycle_interval: Duration,
    pub host_punch_lifetime: Duration,
    pub punch_info_timeout: Duration,
    pub relay_request_timeout: Duration,
    pub relay_punch_timeout: Duration,
    pub relay_setup_timeout: Duration,
    pub tcp_punch_watchdog: Duration,
    pub direct_dial_timeout: Duration,
    pub direct_retry_interval: Duration,
    pub wave_settle_wait: Duration,
    pub ice_restart_cooldown_ms: i64,
    pub ice_restart_max_attempts: i32,
    /// 用例置 false：不起真实打洞/波次任务（状态机照走）。
    pub start_flows: bool,
    /// 用例置 false：不发 HTTP（bye / 候选池注册）。
    pub http_enabled: bool,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Default for EngineKnobs {
    fn default() -> Self {
        Self {
            offer_wait_mapped_max: Duration::from_millis(OFFER_WAIT_MAPPED_MAX_MS),
            punch_sync_max_wait_ms: PUNCH_SYNC_MAX_WAIT_MS,
            punch_cycle_interval: Duration::from_millis(PUNCH_CYCLE_INTERVAL_MS),
            host_punch_lifetime: Duration::from_millis(HOST_PUNCH_LIFETIME_MS),
            punch_info_timeout: Duration::from_millis(PUNCH_INFO_TIMEOUT_MS),
            relay_request_timeout: Duration::from_millis(RELAY_REQUEST_TIMEOUT_MS),
            relay_punch_timeout: Duration::from_millis(RELAY_PUNCH_TIMEOUT_MS),
            relay_setup_timeout: Duration::from_millis(RELAY_SETUP_TIMEOUT_MS),
            tcp_punch_watchdog: Duration::from_millis(TCP_PUNCH_WATCHDOG_MS),
            direct_dial_timeout: Duration::from_millis(DIRECT_DIAL_TIMEOUT_MS),
            direct_retry_interval: Duration::from_millis(DIRECT_RETRY_INTERVAL_MS),
            wave_settle_wait: Duration::from_millis(WAVE_SETTLE_WAIT_MS),
            ice_restart_cooldown_ms: ICE_RESTART_COOLDOWN_MS,
            ice_restart_max_attempts: ICE_RESTART_MAX_ATTEMPTS,
            start_flows: true,
            http_enabled: true,
            now_ms: Arc::new(crate::relay::system_now_ms),
        }
    }
}

/// 会话绑定参数（bindSession 入参）。
#[derive(Debug, Clone, Default)]
pub struct SessionBinding {
    pub is_host: bool,
    /// 房客侧 HappyLink 房：只走 fed 隧道，不启打洞。
    pub happy_link: bool,
    pub code: String,
    pub token: String,
    pub client_id: String,
    pub host_port: i32,
    pub host_ip: String,
    pub room: Option<Value>,
}

impl SessionBinding {
    /// 房主身份。
    pub fn host(code: impl Into<String>, token: impl Into<String>, host_port: i32) -> Self {
        Self {
            is_host: true,
            happy_link: false,
            code: code.into(),
            token: token.into(),
            client_id: String::new(),
            host_port,
            host_ip: String::new(),
            room: None,
        }
    }

    /// 房客身份。
    pub fn guest(
        code: impl Into<String>,
        token: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Self {
        Self {
            is_host: false,
            happy_link: false,
            code: code.into(),
            token: token.into(),
            client_id: client_id.into(),
            host_port: 0,
            host_ip: String::new(),
            room: None,
        }
    }

    /// HappyLink 房客：只绑身份，不启 p2p。
    pub fn happy_link_guest(
        code: impl Into<String>,
        token: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Self {
        Self {
            happy_link: true,
            ..Self::guest(code, token, client_id)
        }
    }

    pub fn with_room(mut self, room: Option<Value>) -> Self {
        self.room = room;
        self
    }

    pub fn effective_happy_link(&self) -> bool {
        self.happy_link || binding_is_happy_link(self.room.as_ref())
    }
}

/// 连接进度快照（前端展示用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSnapshot {
    pub phase: String,
    pub status: ConnStatus,
    pub address: String,
    pub detail: String,
    pub round: i32,
    pub pred_off: i32,
    pub relay_tried: Vec<&'static str>,
    pub auto_relay: bool,
    pub has_session: bool,
}

/// 内部可变态（单锁保护）。
pub(crate) struct State {
    pub(crate) bound: bool,
    pub(crate) is_host: bool,
    pub(crate) happy_link: bool,
    pub(crate) code: String,
    pub(crate) token: String,
    pub(crate) client_id: String,
    pub(crate) host_port: i32,
    pub(crate) host_ip: String,
    pub(crate) room: Option<Value>,
    /// 会话代次：退房/重绑 +1，跨异步写回屏障。
    pub(crate) epoch: u64,
    pub(crate) last_conn: Option<ConnState>,

    pub(crate) guest: GuestState,
    pub(crate) punch: GuestPunchState,

    pub(crate) peers: HashMap<String, Arc<Mutex<HostPeer>>>,
    pub(crate) h_tcp_links: Vec<TcpPunchLink>,
    pub(crate) host_nat_class: NatClass,

    // 会话级总超时
    pub(crate) conn_start_ms: i64,
    pub(crate) conn_timeout_sec: i32,
    pub(crate) conn_timeout_deadline_ms: i64,
    pub(crate) conn_timeout_gen: u64,

    // 玩家中继（guest）
    pub(crate) r_in_flight: bool,
    pub(crate) r_done: bool,
    pub(crate) r_attempt: i64,
    pub(crate) r_punch_live_attempt: i64,
    pub(crate) r_connected_hint: bool,
    pub(crate) r_sock: Option<Arc<UdpSocket>>,
    pub(crate) r_rudp: Option<Arc<RudpConn>>,
    pub(crate) r_bridge: Option<Arc<crate::net::bridge::TcpBridge>>,
    /// 中继桥建立时刻（毫秒，单调时钟）：黄金打洞窗口的起点。
    /// 对齐 Java `GoldenPunchPlan`：从这一刻起 0~3min 强打、3~6min 降级、之后停。
    pub(crate) r_bridge_at_ms: i64,

    // TCP SimOpen
    pub(crate) tcp_punch_in_flight: bool,
    pub(crate) tcp_punch_token: i64,

    // 中继候选池
    /// 跨房中继两条腿（退房统一关）
    pub(crate) relay_legs: HashMap<String, Arc<RudpConn>>,
    pub(crate) pool_mapped: Option<Mapped>,
    pub(crate) pool_nat_type: String,

    // 自动中继
    pub(crate) auto_relay_mode: bool,
    pub(crate) auto_relay_armed_round: i64,
    pub(crate) carrier_swap_from: String,
    /// 累计打洞发包（跨周期）。
    pub(crate) punch_sent: Arc<AtomicU32>,

    // TURN 镜像（编排器状态的一跳缓存，供锁内谓词读取）
    pub(crate) turn_live: bool,
    pub(crate) turn_in_flight: bool,
    pub(crate) turn_peer_id: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            bound: false,
            is_host: false,
            happy_link: false,
            code: String::new(),
            token: String::new(),
            client_id: String::new(),
            host_port: 0,
            host_ip: String::new(),
            room: None,
            epoch: 0,
            last_conn: None,
            guest: GuestState::default(),
            punch: GuestPunchState::default(),
            peers: HashMap::new(),
            h_tcp_links: Vec::new(),
            host_nat_class: NatClass::Unknown,
            conn_start_ms: 0,
            conn_timeout_sec: 0,
            conn_timeout_deadline_ms: 0,
            conn_timeout_gen: 0,
            r_in_flight: false,
            r_done: false,
            r_attempt: 0,
            r_punch_live_attempt: 0,
            r_connected_hint: false,
            r_sock: None,
            r_rudp: None,
            r_bridge: None,
            r_bridge_at_ms: 0,
            tcp_punch_in_flight: false,
            tcp_punch_token: 0,
            relay_legs: HashMap::new(),
            pool_mapped: None,
            pool_nat_type: String::new(),
            auto_relay_mode: false,
            auto_relay_armed_round: crate::relay::auto::AUTO_RELAY_INITIAL_ROUND,
            carrier_swap_from: String::new(),
            punch_sent: Arc::new(AtomicU32::new(0)),
            turn_live: false,
            turn_in_flight: false,
            turn_peer_id: String::new(),
        }
    }
}

/// 连接引擎（Arc 内部共享）。
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    io: Arc<dyn EngineIo>,
    knobs: EngineKnobs,
    state: Mutex<State>,
    turn: Mutex<Option<Arc<crate::protocol::turn_flow::TurnOrchestrator>>>,
    director: Mutex<Option<Arc<crate::relay::auto::AutoRelayDirector>>>,
    relay_dispatcher: Mutex<Option<Arc<GlobalRelayDispatcher>>>,
    relay_dead_watch_stop: Mutex<Option<Arc<tokio::sync::Notify>>>,
    relay_bridges: Mutex<Vec<Arc<crate::relay::RelayBridge>>>,
    cancel: Mutex<Option<tokio_util::sync::CancellationToken>>,
    mapped_rx: Mutex<Option<tokio::sync::mpsc::Receiver<Mapped>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 后台派发：无运行时（同步用例）时静默丢弃，不 panic。
pub(crate) fn spawn_bg<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(fut);
    }
}

static LOCAL_IP_CACHE: Mutex<(String, i64)> = Mutex::new((String::new(), 0));
static LOCAL_IP_CANDIDATES_CACHE: Mutex<(Vec<String>, i64)> = Mutex::new((Vec::new(), 0));
static IPV6_CACHE: Mutex<(bool, i64)> = Mutex::new((false, 0));

impl Engine {
    pub fn new(io: Arc<dyn EngineIo>, knobs: EngineKnobs) -> Self {
        Self {
            inner: Arc::new(Inner {
                io,
                knobs,
                state: Mutex::new(State::default()),
                turn: Mutex::new(None),
                director: Mutex::new(None),
                relay_dispatcher: Mutex::new(None),
                relay_dead_watch_stop: Mutex::new(None),
                relay_bridges: Mutex::new(Vec::new()),
                cancel: Mutex::new(None),
                mapped_rx: Mutex::new(None),
            }),
        }
    }

    pub fn with_io(io: Arc<dyn EngineIo>) -> Self {
        Self::new(io, EngineKnobs::default())
    }

    pub fn knobs(&self) -> &EngineKnobs {
        &self.inner.knobs
    }

    fn io(&self) -> &Arc<dyn EngineIo> {
        &self.inner.io
    }

    /// 内部状态（同 crate 用例读取用）。
    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.inner.state)
    }

    pub(crate) fn now_ms(&self) -> i64 {
        (self.inner.knobs.now_ms)()
    }

    fn net_log(&self, level: &str, msg: &str) {
        self.io().log(level, msg);
    }

    fn epoch(&self) -> u64 {
        self.st().epoch
    }

    fn session_alive(&self) -> bool {
        let state = self.st();
        state.bound && !state.happy_link_blocked()
    }

    // ---- 生命周期 ----

    /// 绑定会话（bindSession）。房客 + 非 HL 房才自动开始 p2p。
    pub fn bind_session(&self, binding: SessionBinding) {
        let happy_link = binding.effective_happy_link();
        let is_host = binding.is_host;
        let room = binding.room.clone();
        let need_teardown = {
            let state = self.st();
            if !state.bound {
                false
            } else {
                // 同房同角色但 token/clientId 变了（同房重进换发凭证）不算重复绑定
                let same = state.code == binding.code
                    && state.is_host == is_host
                    && state.token == binding.token
                    && state.client_id == binding.client_id;
                if same {
                    self.net_log("info", "忽略重复 bind_session");
                    return;
                }
                true
            }
        };
        if need_teardown {
            self.teardown();
        }
        {
            let mut state = self.st();
            let epoch = state.epoch.wrapping_add(1);
            *state = State {
                epoch,
                ..State::default()
            };
            if let Some(stop) = lock(&self.inner.relay_dead_watch_stop).take() {
                stop.notify_waiters();
            }
            if let Some(dispatcher) = lock(&self.inner.relay_dispatcher).take() {
                dispatcher.reset();
            }
            for bridge in lock(&self.inner.relay_bridges).drain(..) {
                bridge.stop_all();
            }
            state.bound = true;
            state.is_host = is_host;
            state.happy_link = happy_link;
            state.code = binding.code.clone();
            state.token = binding.token.clone();
            state.client_id = binding.client_id.clone();
            state.host_port = binding.host_port;
            state.host_ip = binding.host_ip.clone();
            state.room = room.clone();
            state.auto_relay_armed_round_reset();
            // 新会话起点清零（CM:14502）
            state.guest.punch_ui_start_ms = 0;
            state.guest.host_map_arrived_ms = 0;
            state.guest.trickle_first_ms = 0;
            state.guest.coverage_start_ms = 0;
            state.guest.coverage_immediate = false;
            state.guest.trickle_final = false;
            state.guest.punch_info_sent_ms = 0;
            state.guest.udp_blocked = false;
            state.punch_sent.store(0, SeqCst);
        }
        let token = tokio_util::sync::CancellationToken::new();
        *lock(&self.inner.cancel) = Some(token);
        if !is_host {
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            let mut state = self.st();
            state.guest.mapped_tx = Some(sender);
            drop(state);
            *lock(&self.inner.mapped_rx) = Some(receiver);
        } else {
            *lock(&self.inner.mapped_rx) = None;
        }
        self.reset_turn_orchestrator();
        // 会话起点先全量复位，再挂导演（模组顺序）
        self.stop_auto_relay_all();
        self.net_log(
            "info",
            &format!("connection engine ready (role={})", role_str(is_host)),
        );
        if is_host {
            self.start_relay_pool();
            return;
        }
        if happy_link {
            // 房客 + HL：只走 fed 隧道，绝不启动打洞/中继/TURN，也不发 p2p 阶段事件。
            self.net_log("info", "happy link guest: p2p engine idle");
            return;
        }
        self.schedule_auto_relay_director_arm();
        self.start_relay_pool();
        // 桥内日志（连接结束 / 载具关闭 / 本地应答 ping）以前只进 tracing::debug，
        // 既不落盘也不进界面——排查"第二条连接为什么挂了"时等于瞎的。现在直接进连接日志。
        let bridge_log_engine = self.clone();
        crate::net::bridge::set_joiner_bridge_log(Some(Arc::new(move |level: &str, msg: &str| {
            bridge_log_engine.net_log(level, msg);
        })));
        self.notify_state(Phase::P2p, ConnStatus::Trying, "", "");
    }

    /// 会话结束（LeaveRoom / fatal / 退出）。幂等。
    pub fn unbind_session(&self, code: &str) {
        {
            let state = self.st();
            if !state.bound || state.code != code {
                return;
            }
        }
        self.net_log("info", "connection engine stopping");
        self.teardown();
    }

    /// 全量清理：停打洞、关 socket、拆桥、尽力通知对端。
    pub fn teardown(&self) {
        if let Some(dispatcher) = lock(&self.inner.relay_dispatcher).take() {
            dispatcher.reset();
        }
        for bridge in lock(&self.inner.relay_bridges).drain(..) {
            bridge.stop_all();
        }
        self.stop_auto_relay_all();
        self.stop_relay_pool();
        crate::relay::prewarm::stop();
        // 会话结束：常驻监听连同端口一起收掉（换承载时是不收的）。
        crate::net::bridge::stop_guest_bridge();
        self.teardown_turn(false);
        self.cancel_connection_timeout();

        let (
            mut g_puncher,
            mut g_sock,
            mut g_rudp,
            mut g_bridge,
            mut g_tcp_listener,
            mut g_tcp_conn,
            g_tcp_stop,
            mut r_rudp,
            mut r_bridge,
            mut r_sock,
            peers,
            mut tcp_links,
            extra,
            bye,
        ) = {
            let mut state = self.st();
            let bye = if state.bound && !state.code.is_empty() && !state.token.is_empty() {
                Some((state.code.clone(), state.token.clone(), state.is_host))
            } else {
                None
            };
            let extra: Vec<Arc<super::peer::ExtraPuncher>> = state
                .guest
                .extra_punchers
                .drain()
                .map(|(_, ep)| ep)
                .collect();
            let peers: Vec<Arc<Mutex<HostPeer>>> = state.peers.drain().map(|(_, p)| p).collect();
            let tcp_links = std::mem::take(&mut state.h_tcp_links);
            let taken = (
                state.punch.puncher.take(),
                state.punch.punch_sock.take(),
                state.punch.rudp.take(),
                state.punch.bridge.take(),
                state.punch.tcp_listener.take(),
                state.punch.tcp_conn.take(),
                state.punch.tcp_bridge_stop.take(),
            );
            let r = (
                state.r_rudp.take(),
                state.r_bridge.take(),
                state.r_sock.take(),
            );
            let epoch = state.epoch.wrapping_add(1);
            *state = State {
                epoch,
                ..State::default()
            };
            (
                taken.0, taken.1, taken.2, taken.3, taken.4, taken.5, taken.6, r.0, r.1, r.2,
                peers, tcp_links, extra, bye,
            )
        };

        if let Some((code, token, is_host)) = bye {
            self.send_bye_async(code, token, is_host);
        }

        let io = Arc::clone(self.io());
        let http_enabled = self.inner.knobs.http_enabled;
        spawn_bg(async move {
            crate::net::udp_forward::close_all_udp_forward_bridges().await;
            let _ = &io;
            let _ = http_enabled;
        });

        if let Some(puncher) = g_puncher.take() {
            puncher.stop();
        }
        if let Some(sock) = g_sock.take() {
            drop(sock);
        }
        if let Some(bridge) = g_bridge.take() {
            bridge.stop();
        }
        if let Some(rc) = g_rudp.take() {
            let _ = rc.close();
        }
        if let Some(listener) = g_tcp_listener.take() {
            drop(listener);
        }
        if let Some(conn) = g_tcp_conn.take() {
            drop(conn);
        }
        drop(g_tcp_stop);
        for link in tcp_links.drain(..) {
            drop(link);
        }
        for ep in extra {
            ep.close();
        }
        if let Some(bridge) = r_bridge.take() {
            bridge.stop();
        }
        if let Some(rc) = r_rudp.take() {
            let _ = rc.close();
        }
        if let Some(sock) = r_sock.take() {
            drop(sock);
        }
        for peer in peers {
            let mut peer = lock(&peer);
            if let Some(puncher) = peer.puncher.take() {
                puncher.stop();
            }
            for extra in peer.extra_punchers.drain(..) {
                extra.stop();
            }
            if let Some(rc) = peer.rudp.take() {
                let _ = rc.close();
            }
        }
        clear_local_ip_cache();
    }

    fn send_bye_async(&self, code: String, token: String, is_host: bool) {
        if !self.inner.knobs.http_enabled {
            return;
        }
        let Some(api) = self.io().api() else {
            return;
        };
        let base = self.io().base_url();
        let to = if is_host {
            String::new()
        } else {
            "host".to_owned()
        };
        spawn_bg(async move {
            let body = json!({
                "code": code, "token": token, "isHost": is_host,
                "type": "disconnect", "data": {}, "to": to,
            });
            let _: Result<Value, _> = api.post(&base, "/signal/send", &body).await;
        });
    }

    /// 当前 hostPort。
    pub fn current_host_port(&self) -> i32 {
        self.st().host_port
    }

    pub fn role_is_host(&self) -> bool {
        self.st().is_host
    }

    pub fn is_happy_link(&self) -> bool {
        let state = self.st();
        state.bound && state.happy_link
    }

    // ---- 状态广播 ----

    /// 引擎侧状态推送：会话已解绑时静默。
    pub fn notify_state(&self, phase: Phase, status: ConnStatus, address: &str, detail: &str) {
        let (alive, local_nat, remote_nat, room, is_host) = {
            let state = self.st();
            let alive = state.bound;
            (
                alive,
                state.guest.local_nat,
                state.guest.remote_nat,
                state.room.clone(),
                state.is_host,
            )
        };
        if !alive {
            return;
        }
        let progress = self.progress_value();
        match status {
            ConnStatus::Success => self.io().on_connected(),
            ConnStatus::Failed => self.io().on_disconnected(),
            _ => {}
        }
        let nat = self.nat_display_value(local_nat, remote_nat, room, is_host);
        let conn = ConnState {
            phase: phase.as_str().to_owned(),
            status,
            address: address.to_owned(),
            detail: detail.to_owned(),
            nat,
            progress,
        };
        {
            let mut state = self.st();
            state.last_conn = Some(conn.clone());
        }
        self.io().emit_conn_state(conn);
    }

    fn nat_display_value(
        &self,
        local: NatClass,
        remote: NatClass,
        room: Option<Value>,
        is_host: bool,
    ) -> Option<Value> {
        let local_raw = crate::overlay::nat_display::cached_local_raw_nat();
        let view;
        let source: Option<&dyn crate::overlay::nat_display::NatDisplaySource> = match &room {
            Some(value) => {
                let remote_raw = if is_host {
                    String::new()
                } else {
                    value
                        .get("natType")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                // 模组端在信令里发的是 modVersion（SignalingClient.java:218/312），
                // 老代码只认 hostModVersion，于是模组房永远显示"版本: 未知"。
                let version = value
                    .get("hostModVersion")
                    .or_else(|| value.get("modVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                view = crate::overlay::nat_display::RoomNatView::new(is_host, remote_raw, version);
                Some(&view)
            }
            None => None,
        };
        let snapshot =
            crate::overlay::nat_display::nat_display_snapshot(local, remote, &local_raw, source);
        Some(snapshot.to_value())
    }

    /// 最近一次 conn:state；无则 idle。
    pub fn snapshot(&self) -> ConnState {
        let state = self.st();
        match &state.last_conn {
            Some(conn) => conn.clone(),
            None => ConnState::default(),
        }
    }

    pub fn nat_type_key(&self) -> String {
        self.st().pool_nat_type.clone()
    }

    /// 进度快照（Go connProgressSnapshot：round/predOff/relayTried/autoRelay）。
    fn progress_value(&self) -> Option<Value> {
        let (alive, round, pred_off, auto_mode) = {
            let state = self.st();
            (
                state.bound,
                state.guest.retry_round,
                state.guest.prediction_off,
                state.auto_relay_mode,
            )
        };
        if !alive {
            return None;
        }
        let (turn, player) = match lock(&self.inner.director).clone() {
            Some(director) => (director.turn_attempted(), director.player_attempted()),
            None => (false, false),
        };
        let mut tried: Vec<&str> = Vec::with_capacity(2);
        if turn {
            tried.push("turn");
        }
        if player {
            tried.push("player");
        }
        Some(json!({
            "round": round,
            "predOff": pred_off,
            "relayTried": tried,
            "autoRelay": auto_mode,
        }))
    }

    /// 进度快照。
    pub fn engine_snapshot(&self) -> EngineSnapshot {
        let state = self.st();
        let mut relay_tried = Vec::new();
        let director = lock(&self.inner.director).clone();
        if let Some(director) = &director {
            if director.turn_attempted() {
                relay_tried.push("turn");
            }
            if director.player_attempted() {
                relay_tried.push("player");
            }
        }
        EngineSnapshot {
            phase: state
                .last_conn
                .as_ref()
                .map(|c| c.phase.clone())
                .unwrap_or_default(),
            status: state
                .last_conn
                .as_ref()
                .map(|c| c.status)
                .unwrap_or(ConnStatus::Idle),
            address: state
                .last_conn
                .as_ref()
                .map(|c| c.address.clone())
                .unwrap_or_default(),
            detail: state
                .last_conn
                .as_ref()
                .map(|c| c.detail.clone())
                .unwrap_or_default(),
            round: state.guest.retry_round,
            pred_off: state.guest.prediction_off,
            relay_tried,
            auto_relay: state.auto_relay_mode,
            has_session: state.bound,
        }
    }

    // ---- 打洞周期代数 ----

    /// cycle CAS：防重复/迟到 holepunch_offer。
    pub fn begin_guest_cycle(&self) -> (u64, bool) {
        let mut state = self.st();
        if state.guest.active || state.punch.p2p_done {
            return (state.guest.cycle, false);
        }
        if state.guest.retry_cancelled && state.guest.retry_round > 0 {
            drop(state);
            self.net_log(
                "info",
                "voxlink.connection.persistent_retry_cancelled_skip_round",
            );
            let state = self.st();
            return (state.guest.cycle, false);
        }
        state.guest.active = true;
        state.guest.cycle = state.guest.cycle.wrapping_add(1);
        (state.guest.cycle, true)
    }

    pub fn end_guest_cycle(&self) {
        self.st().guest.active = false;
    }

    /// 本轮代数是否仍有效。
    pub fn gen_valid(&self, gen: u64) -> bool {
        let state = self.st();
        state.bound && gen == state.guest.cycle
    }

    /// 关 p2p 打洞 socket，并在它正是登记中的那一个时同步清引用。
    fn close_guest_punch_sock(&self, sock: &Arc<UdpSocket>) {
        let mut state = self.st();
        if let Some(current) = &state.punch.punch_sock {
            if Arc::ptr_eq(current, sock) {
                state.punch.punch_sock = None;
            }
        }
    }

    /// 会话取消代次（供任务判活）。
    fn alive_at(&self, epoch: u64) -> bool {
        let state = self.st();
        state.bound && state.epoch == epoch
    }

    // ---- 信令 ----

    /// 发一条信令（POST /signal/send）。
    pub async fn send_signal(&self, typ: &str, data: Value, to: &str) -> Result<(), String> {
        let (code, token, is_host) = {
            let state = self.st();
            (state.code.clone(), state.token.clone(), state.is_host)
        };
        if code.is_empty() || token.is_empty() {
            return Err("session not bound".to_owned());
        }
        let Some(api) = self.io().api() else {
            return Err("no api".to_owned());
        };
        let base = self.io().base_url();
        let body = json!({
            "code": code, "token": token, "isHost": is_host,
            "type": typ, "data": data, "to": to,
        });
        let _: Value = api
            .post(&base, "/signal/send", &body)
            .await
            .map_err(|error| error.message)?;
        Ok(())
    }

    /// 尽力发送（错误只记日志）。
    fn signal_quiet(&self, typ: &str, data: Value, to: &str) {
        if !self.inner.knobs.http_enabled {
            return;
        }
        if typ == "peer_port" {
            // 日志脱敏：不落地址
            let engine = self.clone();
            let to = to.to_owned();
            let typ = typ.to_owned();
            spawn_bg(async move {
                let _ = engine.send_signal(&typ, data, &to).await;
            });
            return;
        }
        let engine = self.clone();
        let to = to.to_owned();
        let typ = typ.to_owned();
        spawn_bg(async move {
            if let Err(error) = engine.send_signal(&typ, data, &to).await {
                engine.net_log("warn", &format!("send {typ} failed: {error}"));
            }
        });
    }

    /// 把一条信令交给引擎（只处理引擎关心的类型）。
    pub fn on_signal(&self, typ: &str, from: &str, data: Value) {
        if !is_engine_signal(typ) {
            return;
        }
        {
            let state = self.st();
            if !state.bound {
                return;
            }
        }
        if !self.signal_from_allowed(typ, from) {
            self.net_log(
                "warn",
                &format!("ignore signal from unexpected source: {typ}"),
            );
            return;
        }
        let is_host = self.role_is_host();
        let Some(route) = signal_route(typ) else {
            return;
        };
        match route {
            SignalRoute::HostOnly => {
                if !is_host {
                    return;
                }
            }
            SignalRoute::GuestOnly => {
                if is_host {
                    return;
                }
            }
            SignalRoute::Both => {}
        }
        let data = if data.is_null() { json!({}) } else { data };
        match typ {
            "join_request" => self.host_on_join_request(from, &data),
            "holepunch_offer" => self.guest_on_offer(from, &data),
            "holepunch_mapped" => self.guest_on_mapped(&data),
            "punch_info" => self.host_on_punch_info(from, &data),
            "peer_port" => self.on_peer_port(&data),
            "disconnect" => self.on_peer_disconnect(from),
            "relay_request" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.host_on_relay_request(&from, &data).await });
            }
            "relay_notify" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.guest_on_relay_notify(&from, &data).await });
            }
            "relay_declined" => {
                let engine = self.clone();
                spawn_bg(async move { engine.guest_on_relay_declined().await });
            }
            "relay_setup" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.guest_on_relay_setup(&from, &data).await });
            }
            "relay_accept" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.host_on_relay_accept(&from, &data).await });
            }
            "relay_ready" => {
                self.net_log("info", "guest relay ready");
                self.host_on_connected(from);
            }
            "connected" => self.host_on_connected(from),
            "reverse_punch_info" => self.guest_on_reverse_punch_info(&data),
            "turn_alloc" => self.host_on_turn_alloc(from, &data),
            "turn_ready" => self.guest_on_turn_ready(&data),
            "turn_nack" => self.guest_on_turn_nack(&data),
            "ice_restart" => self.on_request_ice_restart(from),
            "tcp_punch_info" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.host_on_tcp_punch_info(&from, &data).await });
            }
            "tcp_punch_go" => {
                let engine = self.clone();
                let data = data.clone();
                spawn_bg(async move { engine.guest_on_tcp_punch_go(&data).await });
            }
            "tcp_simopen_request" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move { engine.host_on_tcp_simopen_request(&from, &data).await });
            }
            "cancel_connection" => self.handle_cancel_connection(from),
            "turn_bg_punch" => self.handle_turn_bg_punch(&data),
            "turn_stby" => self.handle_turn_stby(),
            "reverse_holepunch_offer" => self.guest_on_offer(from, &data),
            "host_closing" => self.handle_host_closing(from, &data),
            "room_evicted" => self.handle_room_evicted(from, &data),
            "mods_fetch_request" => {
                let engine = self.clone();
                let from = from.to_owned();
                let data = data.clone();
                spawn_bg(async move {
                    engine.host_on_mods_fetch_request(&from, &data).await;
                });
            }
            "mods_fetch_done" => self.guest_on_mods_fetch_done(&data),
            _ => {}
        }
    }

    /// 判定来源是否与本端角色相称。
    pub fn signal_from_allowed(&self, typ: &str, from: &str) -> bool {
        let (is_host, known) = {
            let state = self.st();
            (state.is_host, state.peers.contains_key(from))
        };
        source_allowed(is_host, typ, from, |_| known)
    }

    // ---- 通用工具 ----

    /// 取已知对端快照。
    pub(crate) fn peer_of(&self, id: &str) -> Option<Arc<Mutex<HostPeer>>> {
        self.st().peers.get(id).cloned()
    }

    pub fn peer_ids(&self) -> Vec<String> {
        self.st().peers.keys().cloned().collect()
    }

    pub fn has_peer(&self, id: &str) -> bool {
        self.st().peers.contains_key(id)
    }

    fn guest_p2p_done(&self) -> bool {
        self.st().punch.p2p_done
    }

    /// 房主侧：任一房客 rudp/TURN 通路或活 TCP 桥。
    pub fn p2p_peer_connected(&self) -> bool {
        let state = self.st();
        if !state.h_tcp_links.is_empty() {
            return true;
        }
        state.peers.values().any(|peer| lock(peer).rudp.is_some())
    }

    /// 直连是否已证实：该房客的 rudp 收到过对端合法帧（或活 TCP 桥）。
    pub fn p2p_peer_confirmed(&self, from: &str) -> bool {
        let state = self.st();
        if !state.h_tcp_links.is_empty() {
            return true;
        }
        let Some(peer) = state.peers.get(from) else {
            return false;
        };
        let rudp = lock(peer).rudp.clone();
        rudp.is_some_and(|rc| rc.peer_confirmed())
    }

    /// 直连/中继是否已有链路（两台机器判据）。
    fn joiner_bridge_running(&self) -> bool {
        let state = self.st();
        state.punch.bridge.is_some()
            || state.r_bridge.is_some()
            || crate::net::bridge::joiner_session_alive()
    }

    /// 是否已有**既有打洞桥**在承载（TURN 热切的前置条件）。
    ///
    /// 不能复用 `joiner_bridge_running()`：它把 `joiner_session_alive()` 算在内，
    /// 而 TURN 自身也会置位该标志，于是每次 TURN 建立都会被误判成"可以热切"，
    /// 进而走进一次必然失败的阻塞式 swap，把刚建好的桥拖死。
    fn punched_bridge_running(&self) -> bool {
        let state = self.st();
        state.punch.bridge.is_some() || state.r_bridge.is_some()
    }
}

// 供 State 用的辅助方法（打洞状态字段不在 State 内）
impl State {
    fn happy_link_blocked(&self) -> bool {
        !self.is_host && self.happy_link
    }

    fn auto_relay_armed_round_reset(&mut self) {
        self.auto_relay_armed_round = crate::relay::auto::AUTO_RELAY_INITIAL_ROUND;
    }

    fn turn_transport_live(&self) -> bool {
        self.turn_live
    }

    fn turn_mirror_in_flight(&self) -> bool {
        self.turn_in_flight
    }

    fn turn_peer_id(&self) -> String {
        self.turn_peer_id.clone()
    }

    fn turn_orchestrator_standby(&self) -> bool {
        self.turn_live
    }
}

fn role_str(is_host: bool) -> &'static str {
    if is_host {
        "host"
    } else {
        "guest"
    }
}

fn clear_local_ip_cache() {
    let mut guard = lock(&LOCAL_IP_CACHE);
    guard.0.clear();
    guard.1 = 0;
    let mut candidates = lock(&LOCAL_IP_CANDIDATES_CACHE);
    candidates.0.clear();
    candidates.1 = 0;
}

// ==== 房客侧：打洞主流程与隧道收尾 ====

impl Engine {
    /// 收到 host 的 holepunch_offer。
    pub fn guest_on_offer(&self, from: &str, data: &Value) {
        let (gen, ok) = self.begin_guest_cycle();
        if !ok {
            self.net_log("warn", "ignore duplicate/late holepunch_offer");
            return;
        }
        {
            let mut state = self.st();
            state.guest.offer = Some(data.clone());
            state.guest.last_offer = Some(data.clone());
            let ip = sig_str(data, "hostIp");
            if !ip.is_empty() {
                state.host_ip = ip;
            }
            let port = sig_int(data, "hostPort");
            if port > 0 {
                state.host_port = port;
            }
            let local_ip = sig_str(data, "hostLocalIp");
            if !local_ip.is_empty() {
                state.guest.host_local_ip = local_ip;
            }
            let mapped_ip = sig_str(data, "hostMappedIp");
            let mapped_port = sig_int(data, "hostMappedPort");
            if !mapped_ip.is_empty() && mapped_port > 0 {
                let filtered =
                    self.filter_address_family(&mapped_ip, mapped_port, "holepunch_offer");
                if !filtered.is_empty() {
                    state.guest.mapped = Some(Mapped::new(filtered, mapped_port));
                    if state.guest.host_map_arrived_ms == 0 {
                        state.guest.host_map_arrived_ms = self.now_ms();
                    }
                }
            }
            let delta = sig_int(data, "hostMappedPortDelta");
            if delta != 0 {
                state.guest.mapped_delta = delta;
            }
            let range = sig_int(data, "hostMappedPortRange");
            if range > 0 {
                state.guest.host_port_range = range;
            }
            if sig_bool(data, "hostSymmetric") {
                state.guest.remote_nat = if sig_bool(data, "hostEasySym") {
                    NatClass::EasySym
                } else {
                    NatClass::HardSym
                };
            }
        }
        let engine = self.clone();
        let offer = data.clone();
        let from = from.to_owned();
        if !self.inner.knobs.start_flows {
            self.end_guest_cycle();
            return;
        }
        spawn_bg(async move { engine.guest_punch_flow(gen, offer, &from).await });
    }

    /// 是否值得提前预热中继。
    fn should_prefetch_relay(&self, local: NatClass, remote: NatClass) -> bool {
        let state = self.st();
        if state.guest.relay_prefetched {
            return false;
        }
        local.is_symmetric() || remote.is_symmetric() || state.guest.same_cgnat
    }

    /// 会话开打即预热节点（不限 NAT）。
    fn start_relay_prewarm(&self) {
        if !self.inner.knobs.http_enabled {
            return;
        }
        if let Some(api) = self.io().api() {
            crate::relay::prewarm::start(api, self.io().base_url());
        }
    }

    /// guest 打洞主流程。
    pub async fn guest_punch_flow(&self, gen: u64, offer: Value, _from: &str) {
        struct Guard(Engine);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.end_guest_cycle();
            }
        }
        let _guard = Guard(self.clone());

        let sock = match punch_listen(0) {
            Ok(sock) => sock,
            Err(error) => {
                self.net_log("error", &format!("punch socket create failed: {error}"));
                self.notify_state(
                    Phase::P2p,
                    ConnStatus::Failed,
                    "",
                    "punch socket create failed",
                );
                return;
            }
        };

        let _urls = crate::protocol::stun_probe::stun_all_urls();
        let probe = crate::protocol::stun_probe::stun_get_cached_result();
        let probe_groups = crate::protocol::stun_probe::stun_server_groups_from_detector();
        let probe = match probe {
            Some(cached) if cached.servers.iter().any(|server| server.reachable) => cached,
            _ => crate::protocol::stun_probe::stun_probe_server_groups(&probe_groups).await,
        };
        if !self.gen_valid(gen) {
            return;
        }
        crate::protocol::stun_probe::stun_set_cached_result(probe.clone());
        let urls = crate::protocol::stun_probe::stun_urls_probed_first(
            &[crate::protocol::stun_probe::stun_all_urls()],
            Some(&probe),
        );
        let samples = self.stun_samples(&sock, &urls, 3, 2).await;
        let mapped_list: Vec<crate::punch::MappedAddr> = samples
            .addrs
            .iter()
            .map(Mapped::from_stun)
            .map(|m| m.to_punch_mapped())
            .collect::<Vec<_>>();
        let mut local_nat =
            crate::protocol::stun_probe::nat_class_from_stun_nat_type(probe.nat_type);
        if local_nat == NatClass::Unknown {
            local_nat = crate::punch::nat_class_from_delta(&mapped_list);
        }
        let mine = samples.first().map(Mapped::from_stun);
        {
            let mut state = self.st();
            state.guest.local_nat = local_nat;
            if let Some(mine) = &mine {
                state.pool_mapped = Some(mine.clone());
                // 候选池 natType 优先用 STUN 探测的结论（含 RFC 5780 行为判定），
                // 端口差法只作兜底：CGNAT 下同 socket 连问几台服务器端口就会顺序
                // 漂移，端口差法据此一律判 symmetric，服务端 contains("sym") 就把
                // 这台机器踢出候选池——这正是"有中继却时灵时不灵"的来源之一。
                state.pool_nat_type = match probe.nat_type {
                    crate::protocol::stun_probe::StunNatType::Unknown => {
                        crate::relay::pool::pool_nat_type_from_samples(&mapped_list, local_nat)
                    }
                    known => known.key().to_owned(),
                };
                state.guest.my_mapped_ip = mine.ip.clone();
                state.guest.my_mapped_port = mine.port;
            }
            // 确有 STUN 尝试且全不可达。
            state.guest.udp_blocked =
                !probe.servers.is_empty() && probe.reachable_stun_urls.is_empty();
        }
        if samples.is_empty() {
            self.net_log(
                "warn",
                "all STUN probes failed, punch_info without mapped addr",
            );
        }
        self.refresh_guest_same_cgnat();
        self.start_relay_prewarm();
        if self.inner.knobs.start_flows {
            let engine = self.clone();
            spawn_bg(async move { engine.guest_wave1_direct(gen).await });
        }

        let room_nat = self
            .io()
            .snapshot_room()
            .and_then(|room| {
                room.get("natType")
                    .and_then(Value::as_str)
                    .map(nat_class_from_room_type)
            })
            .unwrap_or(NatClass::Unknown);
        let mut remote_nat = room_nat;
        if sig_bool(&offer, "hostSymmetric") {
            remote_nat = if sig_bool(&offer, "hostEasySym") {
                NatClass::EasySym
            } else {
                NatClass::HardSym
            };
        }

        let mut punch_data = serde_json::Map::new();
        if let Some(mine) = &mine {
            punch_data.insert("joinerMappedIp".into(), json!(mine.ip));
            punch_data.insert("joinerMappedPort".into(), json!(mine.port));
        }
        if let Some(local_ip) = get_local_ip() {
            if !local_ip.is_empty() {
                punch_data.insert("joinerLocalIp".into(), json!(local_ip));
            }
        }
        if local_nat.is_symmetric() {
            punch_data.insert("joinerSymmetric".into(), json!(true));
            if local_nat == NatClass::EasySym {
                punch_data.insert("joinerEasySym".into(), json!(true));
            }
            let delta = crate::protocol::stun::delta_from_samples(&samples.addrs);
            if delta != 0 {
                punch_data.insert("joinerMappedPortDelta".into(), json!(delta));
            }
        }
        punch_data.insert(
            crate::relay::trickle::FIELD_CAPS.into(),
            json!(crate::relay::trickle::caps_field()),
        );
        if let Err(error) = self
            .send_signal("punch_info", Value::Object(punch_data), "host")
            .await
        {
            self.net_log("warn", &format!("send punch_info failed: {error}"));
        }
        self.st().guest.punch_info_sent_ms = self.now_ms();

        let sync_at = self.punch_start_at(&offer);
        // 仅对称档位需要齐射对齐。
        let align = local_nat.is_symmetric() || remote_nat.is_symmetric();
        let start_at = if align { sync_at } else { self.now_ms() };
        self.net_log(
            "info",
            &format!(
                "[Connection] Wave 1 spawned; wait_mapped up to {}ms",
                self.inner.knobs.offer_wait_mapped_max.as_millis()
            ),
        );
        let waited = self.wait_mapped(start_at).await;
        self.net_log(
            "info",
            &format!(
                "[Connection] wait_mapped finished (received={})",
                waited.is_some()
            ),
        );
        let host_mapped = waited.or_else(|| self.st().guest.mapped.clone());
        let (host_ip, host_port) = {
            let state = self.st();
            (state.host_ip.clone(), state.host_port)
        };
        let target = host_mapped
            .as_ref()
            .and_then(Mapped::socket_addr)
            .or_else(|| format!("{host_ip}:{host_port}").parse::<SocketAddr>().ok());
        let Some(mut target) = target else {
            self.net_log("error", "holepunch_offer missing usable target");
            self.notify_state(Phase::P2p, ConnStatus::Failed, "", "missing punch target");
            return;
        };

        let mut profile = recommend_profile(local_nat, remote_nat);
        punch_profile_switch(profile, "nat_matrix");
        self.arm_connection_timeout(
            profile,
            local_nat.is_symmetric(),
            sig_bool(&offer, "hostSymmetric"),
        );
        self.net_log(
            "info",
            &format!(
                "NAT local={local_nat} remote={remote_nat} -> profile {}",
                profile.name
            ),
        );
        if self.should_prefetch_relay(local_nat, remote_nat) {
            self.st().guest.relay_prefetched = true;
            crate::overlay::topology_prefetch_relay();
        }

        let room = self.io().snapshot_room();
        let code = self.room_code();
        let auth_key = if host_supports_cap(room.as_ref(), "punchAuthV1") {
            let client_id = self.st().client_id.clone();
            let key = crate::protocol::punch_auth::derive_direct_key(&code, &client_id);
            if key.is_some() {
                self.net_log("info", "punch auth enabled (punchAuthV1)");
            }
            key
        } else {
            None
        };
        let mut host_port_range = sig_int(&offer, "hostMappedPortRange");
        // 房主映射端口步长（0=未知）：端口范围矩阵里"对称房主有 delta"分支要用。
        let offer_host_delta = sig_int(&offer, "hostMappedPortDelta");
        self.st().punch.punch_sock = Some(sock.clone());

        let mut last_failure: Option<PunchFailureReason> = None;
        let mut last_result: Option<HealthResult> = None;
        let mut cycle = 0i32;
        let fixed_local = local_nat;
        let probe = probe_shape();

        loop {
            if !self.gen_valid(gen) || self.guest_p2p_done() {
                self.close_guest_punch_sock(&sock);
                return;
            }
            let (recv_ever, off_count, round) = {
                let state = self.st();
                (
                    state.guest.recv_ever,
                    state.guest.prediction_off,
                    state.guest.retry_round,
                )
            };
            if off_count >= PREDICTION_OFF_CAP && !recv_ever {
                self.net_log(
                    "warn",
                    "PREDICTION_OFF cap (50) with zero recv, stop direct punch",
                );
                self.notify_state(
                    Phase::P2p,
                    ConnStatus::Failed,
                    "",
                    "prediction capped, direct paused",
                );
                self.close_guest_punch_sock(&sock);
                return;
            }
            if round >= ZERO_RECV_FINAL_ROUND_LIMIT && !recv_ever {
                self.net_log("warn", "20 retry rounds with zero recv, final");
                self.notify_state(
                    Phase::P2p,
                    ConnStatus::Failed,
                    "",
                    "peer silent, direct paused",
                );
                self.close_guest_punch_sock(&sock);
                return;
            }

            let (cur_mapped, delta, sym, peer_nat, peer_range) = {
                let state = self.st();
                (
                    state.guest.mapped.clone(),
                    state.guest.mapped_delta,
                    state.guest.remote_nat == NatClass::HardSym,
                    state.guest.remote_nat,
                    state.guest.host_port_range,
                )
            };
            if let Some(mapped) = &cur_mapped {
                if let Some(addr) = mapped.socket_addr() {
                    target = addr;
                    if delta != 0 && !sym {
                        let predicted = i32::from(target.port()) + delta;
                        if predicted > 0 && predicted <= 65535 {
                            target.set_port(predicted as u16);
                        }
                    }
                }
            }
            if peer_nat != NatClass::Unknown && peer_nat != remote_nat {
                remote_nat = peer_nat;
                let next = recommend_profile(fixed_local, remote_nat);
                if next.name != profile.name {
                    profile = next;
                    punch_profile_switch(profile, "peer_nat_update");
                    self.net_log(
                        "info",
                        &format!("peer NAT update -> profile {}", profile.name),
                    );
                }
            }
            if peer_range > 0 {
                host_port_range = peer_range;
            }

            let params = tuner_next_params(
                profile,
                cycle,
                effective_max_cycles(profile, probe),
                last_failure,
                last_result.as_ref(),
            );
            let strategy = select_strategy(fixed_local, remote_nat, cycle, false);

            let puncher = Puncher::new_puncher(
                Some(sock.clone()),
                Some(profile),
                Some(params.clone()),
                auth_key.as_ref().map(|key| key.to_vec()),
            );
            puncher.set_logf(Arc::new(|level: &str, msg: &str| {
                tracing::debug!(target: "voxlink::punch", level, msg);
            }));
            puncher.set_target(target);
            self.st().guest.set_template(
                gen,
                profile,
                &params,
                auth_key.as_ref().map(|k| k.as_slice()),
            );
            {
                let engine = self.clone();
                puncher.set_on_peer(Arc::new(move |addr: SocketAddr| {
                    engine.signal_quiet(
                        "peer_port",
                        json!({"peer_ip": addr.ip().to_string(), "peer_port": addr.port()}),
                        "host",
                    );
                }));
            }
            self.st().punch.puncher = Some(puncher.clone());
            puncher.set_sent_counter(self.st().punch_sent.clone());

            if cycle == 0 {
                let now = self.now_ms();
                if start_at > now {
                    tokio::time::sleep(Duration::from_millis((start_at - now) as u64)).await;
                }
            }
            if !self.gen_valid(gen) || self.guest_p2p_done() {
                puncher.cancel();
                self.close_guest_punch_sock(&sock);
                return;
            }
            // 打洞真正开始才计时。
            {
                let mut state = self.st();
                if state.guest.punch_ui_start_ms == 0 {
                    state.guest.punch_ui_start_ms = self.now_ms();
                }
            }

            let base_port = i32::from(target.port());
            // 端口范围矩阵（对齐 Java ConnectionManager:2245-2274）：
            // - 对称房客 × 锥形房主 → 0（明确不扫！CGNAT 洪泛保护会让双向全丢）
            // - 对称房主：有 host_delta 用 max(hostRange, maxRange)，否则 cycle0 用 maxRange、
            //   之后用 portPredictionMaxRange
            // - 锥×锥：cycle0 用 defaultPortRange、cycle1 用 widePortRange、之后 maxPortRange
            // 恒用单一范围是错的：会在本该不扫的组合上做大幅扫射。
            let host_sym = remote_nat.is_symmetric();
            let joiner_sym = local_nat.is_symmetric();
            let host_delta = offer_host_delta;
            let pred_range = if joiner_sym && !host_sym {
                0
            } else if host_sym {
                if host_delta != 0 {
                    host_port_range.max(profile.max_port_range)
                } else if cycle == 0 {
                    profile.max_port_range
                } else {
                    profile.port_prediction_max_range
                }
            } else if cycle == 0 {
                profile.default_port_range
            } else if cycle == 1 {
                profile.wide_port_range
            } else {
                profile.max_port_range
            };
            let outcome = if profile.name == PUNCH_EASY_SYM_DUAL.name {
                puncher.punch_easy_sym_dual(target).await
            } else if profile.name == PUNCH_HARD_SYM.name {
                let group = make_punch_socket_group(&sock, profile.hard_sym_socket_count);
                puncher.punch_group(group, 0).await
            } else if strategy == PunchStrategy::ReverseOnly && cycle == 0 {
                self.punch_with_attempts(&puncher, base_port, 0).await
            } else if pred_range <= 0 {
                self.punch_with_attempts(&puncher, base_port, 0).await
            } else {
                self.punch_with_attempts(&puncher, base_port, pred_range)
                    .await
            };

            if outcome.success() {
                self.guest_win_p2p(
                    gen,
                    &puncher,
                    &sock,
                    auth_key.as_ref().map(|k| k.as_slice()),
                )
                .await;
                return;
            }

            if outcome.result.recv_punch > 0 || outcome.result.recv_ack > 0 {
                self.st().guest.recv_ever = true;
            }
            if self.guest_p2p_done() {
                // 直连 TCP 桥已在这一拍内胜出：别再报 Trying 把界面地址清掉。
                puncher.cancel();
                self.close_guest_punch_sock(&sock);
                return;
            }
            let classified = classify_punch_failure(Some(&outcome.result));
            if classified == PunchFailureReason::PredictionOff {
                let count = {
                    let mut state = self.st();
                    state.guest.prediction_off += 1;
                    state.guest.prediction_off
                };
                self.notify_state(Phase::P2p, ConnStatus::Trying, "", "");
                if count == PREDICTION_OFF_CAP {
                    self.net_log(
                        "warn",
                        "PREDICTION_OFF hit 50, prediction disabled for session",
                    );
                }
            }
            // 仅三种失败原因计入黑名单（Go recordUdpFailure 同口径）
            if matches!(
                classified,
                PunchFailureReason::NoResponse
                    | PunchFailureReason::FirewallDetected
                    | PunchFailureReason::PredictionOff
            ) {
                crate::address_blacklist::observe_blacklisted_target(&target);
                crate::address_blacklist::address_blacklist().record_udp_failure(&target);
            }
            last_failure = Some(classified);
            last_result = Some(outcome.result.clone());
            puncher.cancel();

            let my_mapped_ip = self.st().guest.my_mapped_ip.clone();
            self.try_tcp_hole_punch(cycle, fixed_local, &my_mapped_ip);

            cycle += 1;
            if cycle >= effective_max_cycles(profile, probe) {
                let round = {
                    let mut state = self.st();
                    state.guest.retry_round += 1;
                    state.guest.retry_round
                };
                self.notify_state(Phase::P2p, ConnStatus::Trying, "", "");
                profile = escalate_profile_for_round(profile);
                punch_profile_switch(profile, "continuous_retry_round");
                self.net_log(
                    "info",
                    &format!(
                        "punch cycles exhausted, retry round {round} (profile {})",
                        profile.name
                    ),
                );
                cycle = 0;
            }

            // cycle 间退避（对齐 Java BACKOFF_DELAYS_MS={1000,2000,4000}）：
            // 固定 1s 会让重试轮次过密，更容易撞服务器限流。
            let backoff = match cycle.min(3) {
                0 | 1 => 1_000u64,
                2 => 2_000,
                _ => 4_000,
            };
            let sleep_ms = self.inner.knobs.punch_cycle_interval.as_millis() as u64;
            tokio::time::sleep(std::time::Duration::from_millis(sleep_ms.max(backoff))).await;
        }
    }

    /// 单 cycle 内的多拍重试（对齐 Java `punchMaxAttempts` + 指数退避）。
    ///
    /// 每拍之间 800/1600/3200ms 退避（`punchRetryDelayMs * 2^n`，上限 2^4）。
    /// 之前每 cycle 只打一次，同一时间窗内的重发轮次只有 Java 的 1/3，
    /// 弱网抖动下直连命中率明显偏低。
    async fn punch_with_attempts(
        &self,
        puncher: &Puncher,
        base_port: i32,
        pred_range: i32,
    ) -> crate::punch_driver::PunchOutcome {
        let profile = crate::punch_profile::punch_profile_now();
        let max_attempts = profile.punch_max_attempts.max(1);
        let retry_base = i64::from(profile.punch_retry_delay_ms.max(0));
        let mut attempt = 0;
        loop {
            attempt += 1;
            let outcome = puncher.punch_prediction(base_port, pred_range, false).await;
            if outcome.success() || attempt >= max_attempts {
                return outcome;
            }
            // 第 n 拍后等 retry_base * 2^(n-1)（上限 2^4=16 倍）
            let shift = (attempt - 1).clamp(0, 4) as u32;
            let delay = retry_base.max(0) as u64 * (1u64 << shift);
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
        }
    }

    /// 打洞成功后的收尾（主 puncher 与 extra puncher 共用）。
    pub async fn guest_win_p2p(
        &self,
        gen: u64,
        puncher: &Puncher,
        sock: &Arc<UdpSocket>,
        auth_key: Option<&[u8]>,
    ) {
        let (win_conn, actual) = puncher.win();
        let win_sock = win_conn.unwrap_or_else(|| sock.clone());
        if !self.gen_valid(gen) {
            puncher.cancel();
            return;
        }
        {
            let mut state = self.st();
            if state.punch.p2p_done {
                drop(state);
                puncher.cancel();
                self.close_guest_punch_sock(sock);
                return;
            }
            state.punch.puncher = None;
            state.punch.punch_sock = None;
        }

        let rc = RudpConn::new(win_sock, actual);
        if let Some(key) = auth_key {
            rc.set_auth_key(Some(key), false);
        }
        let restart_engine = self.clone();
        rc.set_on_restart(Some(Arc::new(move || {
            let engine = restart_engine.clone();
            engine.guest_ice_restart();
        })));
        crate::transport::setup_relay_mux(
            &rc,
            true,
            host_supports_cap(self.io().snapshot_room().as_ref(), RELAY_MUX_CAPABILITY),
            None,
            "joiner",
            "guest",
        );
        if self.try_carrier_swap(&rc).await {
            puncher.cancel();
            self.close_guest_punch_sock(sock);
            self.net_log("info", "p2p new carrier hot-swapped, bridge untouched");
            // 换道会先把界面置回"连接中"：端口没变，立刻补一条 success 收回来。
            let port = crate::net::bridge::joiner_port();
            if port > 0 {
                self.notify_state(
                    Phase::P2p,
                    ConnStatus::Success,
                    &format!("127.0.0.1:{port}"),
                    "",
                );
            }
            return;
        }
        rc.start();
        let down_engine = self.clone();
        let down: crate::net::bridge::DownCb = Arc::new(move || {
            let engine = down_engine.clone();
            spawn_bg(async move { engine.guest_bridge_down().await });
        });
        self.arm_carrier_rebuild_hook();
        crate::net::bridge::set_host_resident_capable(host_supports_cap(
            self.io().snapshot_room().as_ref(),
            crate::transport::RESIDENT_BRIDGE_CAPABILITY,
        ));
        let bridge = match crate::net::bridge::start_guest_bridge(rc.clone(), Some(down)).await {
            Ok((address, bridge)) => {
                let accepted = {
                    let mut state = self.st();
                    let accepted =
                        !(state.punch.p2p_done || !state.bound || gen != state.guest.cycle);
                    if accepted {
                        state.punch.rudp = Some(rc.clone());
                        state.punch.bridge = Some(bridge);
                        state.punch.p2p_done = true;
                        state.conn_timeout_deadline_ms = 0;
                    }
                    accepted
                };
                if !accepted {
                    puncher.cancel();
                    let _ = rc.close();
                    self.close_guest_punch_sock(sock);
                    self.net_log("warn", "p2p tunnel too late, dropped");
                    return;
                }
                puncher.cancel();
                self.net_log("info", "P2P punch succeeded, rudp tunnel up");
                address.to_string()
            }
            Err(error) => {
                puncher.cancel();
                let _ = rc.close();
                self.close_guest_punch_sock(sock);
                self.notify_state(
                    Phase::P2p,
                    ConnStatus::Failed,
                    "",
                    &format!("local bridge failed: {error}"),
                );
                return;
            }
        };
        self.start_voice_forward(rc.clone(), false);
        let _ = self.send_signal("connected", json!({}), "host").await;
        self.notify_state(Phase::P2p, ConnStatus::Success, &bridge, "");
        // 房主侧一条传输只承载一条 MC 会话：列表 ping 结束后这条腿就没了。
        // 挂零下行看门狗，玩家点"加入"的新连接才能触发承载重建。
        if let Some(turn) = self.turn_orchestrator() {
            turn.arm_session_liveness_watchdog();
        }
    }

    /// 收到 holepunch_mapped。
    pub fn guest_on_mapped(&self, data: &Value) {
        let ip = sig_str(data, "hostMappedIp");
        let port = sig_int(data, "hostMappedPort");
        if ip.is_empty() || port <= 0 {
            return;
        }
        let filtered = self.filter_address_family(&ip, port, "holepunch_mapped");
        if filtered.is_empty() {
            return;
        }
        // 房主主动下发映射 = 对端确认在打洞。
        // v2 智能触发要靠这个判据区分"双方都在打但打不通"和"对端根本没打"，
        // 之前这个字段永远 false，v2 三条判据里有两条实际上从不成立。
        self.st().guest.peer_confirmed_punching = true;
        let mapped = Mapped::new(filtered, port);
        let puncher;
        {
            let mut state = self.st();
            state.guest.mapped = Some(mapped.clone());
            if state.guest.host_map_arrived_ms == 0 {
                state.guest.host_map_arrived_ms = self.now_ms();
            }
            let delta = sig_int(data, "hostMappedPortDelta");
            if delta != 0 {
                state.guest.mapped_delta = delta;
            }
            let range = sig_int(data, "hostMappedPortRange");
            if range > 0 {
                state.guest.host_port_range = range;
            }
            if sig_bool(data, "hostSymmetric") {
                state.guest.remote_nat = if sig_bool(data, "hostEasySym") {
                    NatClass::EasySym
                } else {
                    NatClass::HardSym
                };
            }
            puncher = state.punch.puncher.clone();
            let mut ports = sig_ints(data, "hostMappedPorts");
            if ports.is_empty() {
                ports = vec![port];
            }
            let more = crate::relay::trickle::parse_more(data.as_object());
            let trickle = more.is_some();
            let first = trickle && state.guest.trickle_first_ms == 0;
            let now = self.now_ms();
            if trickle {
                if first {
                    state.guest.trickle_first_ms = now;
                }
                if crate::relay::trickle::final_batch(more) {
                    state.guest.trickle_final = true;
                }
                ports =
                    crate::relay::trickle::merge_ports(&state.guest.last_host_mapped_ports, &ports);
            }
            // 仅分批流程改变 COVERAGE 起点。
            if trickle {
                let start = crate::relay::trickle::coverage_start_ms(
                    crate::relay::trickle::final_batch(more),
                    now,
                    state.guest.trickle_first_ms,
                );
                if start > 0 {
                    state.guest.coverage_start_ms = start;
                    // 8000ms 兜底：等价 Java wait=0。
                    state.guest.coverage_immediate = !crate::relay::trickle::final_batch(more);
                }
            }
            let changed =
                !super::signals::int_slices_equal(&state.guest.last_host_mapped_ports, &ports);
            state.guest.last_host_mapped_ports = ports.clone();
            state.guest.host_mapped_ports = ports.clone();
            if ports.len() > 1 && puncher.is_some() {
                drop(state);
                // 分批流程只增不减，不重建已有打洞。
                if changed && !trickle {
                    self.guest_close_extra_punchers("holepunch_mapped");
                }
                if self.inner.knobs.start_flows {
                    self.guest_spawn_extra_punchers(&mapped.ip, &ports);
                }
                self.st().guest.mapped = Some(mapped.clone());
            }
        }
        self.store_guest_host_local_ip(&sig_str(data, "hostLocalIp"), true, "holepunch_mapped");
        self.refresh_guest_same_cgnat();
        if self.inner.knobs.start_flows {
            self.guest_cgnat_direct_on_mapped();
        }
        self.send_mapped(mapped.clone());
        if let Some(puncher) = puncher {
            if let Some(addr) = mapped.socket_addr() {
                puncher.set_target(addr);
            }
        }
    }

    /// 收到 peer_port：对端以其实际源地址纠偏我方打洞目标。
    pub fn on_peer_port(&self, data: &Value) {
        let ip = sig_str(data, "peer_ip");
        let port = sig_int(data, "peer_port");
        if ip.is_empty() || port <= 0 {
            return;
        }
        let Ok(addr) = format!("{ip}:{port}").parse::<SocketAddr>() else {
            return;
        };
        let puncher = self.st().punch.puncher.clone();
        if let Some(puncher) = puncher {
            puncher.set_target(addr);
        }
    }

    /// MC 断开/桥拆/链路判死：复位 p2p 并重新打洞。
    pub async fn guest_bridge_down(&self) {
        self.guest_teardown_p2p();
        self.net_log("warn", "MC tunnel down, ICE restart requested");
        self.notify_state(Phase::P2p, ConnStatus::Trying, "", "link_lost");
        self.guest_ice_restart();
    }

    /// 拆 guest p2p 隧道与桥（不动 TURN/中继）。
    pub fn guest_teardown_p2p(&self) {
        let (rudp, bridge, listener, conn, stop) = {
            let mut state = self.st();
            (
                state.punch.rudp.take(),
                state.punch.bridge.take(),
                state.punch.tcp_listener.take(),
                state.punch.tcp_conn.take(),
                state.punch.tcp_bridge_stop.take(),
            )
        };
        {
            let mut state = self.st();
            state.punch.p2p_done = false;
            state.guest.active = false;
        }
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        drop(listener);
        drop(conn);
        drop(stop);
    }

    /// 心跳闭环：链路死亡 → 通知对端 + 以最近 offer 重新驱动打洞。
    /// 同步外壳：与 guest_punch_flow 互为调用点，必须断开 async 递归类型。
    pub fn guest_ice_restart(&self) {
        let engine = self.clone();
        spawn_bg(async move { engine.guest_ice_restart_inner().await });
    }

    async fn guest_ice_restart_inner(&self) {
        if self.turn_active() {
            self.teardown_turn(true);
        }
        // 载体已死但 p2p_done 仍置位（假直连）：先拆才能开新周期
        let stale_direct = {
            let state = self.st();
            state.punch.p2p_done
                && state
                    .punch
                    .rudp
                    .as_ref()
                    .is_some_and(|rc| !rc.is_connected())
        };
        if stale_direct {
            self.guest_teardown_p2p();
        }
        let attempt = {
            let mut state = self.st();
            let now = self.now_ms();
            if now - state.guest.last_ice_restart_ms < self.inner.knobs.ice_restart_cooldown_ms {
                drop(state);
                self.net_log("info", "ice_restart_cooldown_ignored");
                return;
            }
            state.guest.ice_restart_attempts += 1;
            if state.guest.ice_restart_attempts > self.inner.knobs.ice_restart_max_attempts {
                drop(state);
                self.net_log("warn", "ice_restart_max_attempts_reached");
                return;
            }
            state.guest.last_ice_restart_ms = now;
            state.guest.recv_ever = false;
            state.guest.prediction_off = 0;
            state.guest.retry_round = 0;
            state.guest.ice_restart_attempts
        };
        self.net_log(
            "info",
            &format!(
                "ice_restart_trigger {}/{}",
                attempt, self.inner.knobs.ice_restart_max_attempts
            ),
        );
        let _ = self.send_signal("ice_restart", json!({}), "host").await;
        let offer = self.st().guest.last_offer.clone();
        let Some(offer) = offer else {
            return;
        };
        let (gen, ok) = self.begin_guest_cycle();
        if ok && self.inner.knobs.start_flows {
            let engine = self.clone();
            spawn_bg(async move { engine.guest_punch_flow(gen, offer, "host").await });
        }
        self.start_auto_relay_director();
    }

    /// 收到对端 ice_restart：拆当前链路重新协商。
    pub fn on_request_ice_restart(&self, from: &str) {
        self.net_log("warn", "peer requested ICE restart, renegotiate");
        if self.role_is_host() {
            self.host_restart_peer(from);
            return;
        }
        self.guest_teardown_p2p();
        let offer = {
            let mut state = self.st();
            state.guest.recv_ever = false;
            state.guest.prediction_off = 0;
            state.guest.retry_round = 0;
            state.guest.last_offer.clone()
        };
        if let Some(offer) = offer {
            let (gen, ok) = self.begin_guest_cycle();
            if ok && self.inner.knobs.start_flows {
                let engine = self.clone();
                spawn_bg(async move { engine.guest_punch_flow(gen, offer, "host").await });
            }
        }
    }

    /// 收到对端 disconnect。
    pub fn on_peer_disconnect(&self, from: &str) {
        if self.role_is_host() {
            let peer = self.st().peers.remove(from);
            if let Some(peer) = peer {
                let mut peer = lock(&peer);
                if let Some(puncher) = peer.puncher.take() {
                    puncher.stop();
                }
                for extra in peer.extra_punchers.drain(..) {
                    extra.stop();
                }
                if let Some(rc) = peer.rudp.take() {
                    let _ = rc.close();
                }
                self.net_log("info", "peer disconnected");
            }
            return;
        }
        let (rudp, bridge, puncher) = {
            let mut state = self.st();
            let taken = (
                state.punch.rudp.take(),
                state.punch.bridge.take(),
                state.punch.puncher.take(),
            );
            state.punch.p2p_done = false;
            state.guest.active = false;
            taken
        };
        if let Some(puncher) = puncher {
            puncher.stop();
        }
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        self.net_log("warn", "host disconnected, will retry punch");
    }

    /// 地址族过滤（逐句对齐 CM:15549-15585）。
    pub(crate) fn filter_address_family(&self, ip: &str, port: i32, tag: &str) -> String {
        if ip.is_empty() {
            return String::new();
        }
        if ip.contains(':') {
            if !verify_ipv6_connectivity() {
                self.net_log(
                    "warn",
                    &format!("[AddrFilter] ignore unreachable ipv6 ({tag})"),
                );
                return String::new();
            }
            return ip.to_owned();
        }
        if ip.starts_with("127.") || ip.starts_with("0.") || ip == "localhost" {
            self.net_log(
                "warn",
                &format!("[AddrFilter] ignore loopback candidate port={port} ({tag})"),
            );
            return String::new();
        }
        ip.to_owned()
    }

    async fn stun_samples(
        &self,
        sock: &Arc<UdpSocket>,
        urls: &[String],
        n: usize,
        _tries: usize,
    ) -> super::StunSamples {
        let mut addrs = Vec::new();
        for url in urls.iter().take(n) {
            if let Some(mapped) = crate::protocol::stun_probe::stun_discover_mapped_address(
                sock,
                std::slice::from_ref(url),
            )
            .await
            {
                addrs.push(mapped);
            }
        }
        super::StunSamples { addrs }
    }

    fn punch_start_at(&self, offer: &Value) -> i64 {
        let now = self.now_ms();
        let sync = sig_int64(offer, "punchSyncTimeMs");
        if sync > 0 {
            let delta = sync - now;
            if delta > 0 && delta <= self.inner.knobs.punch_sync_max_wait_ms {
                return sync;
            }
            if delta > self.inner.knobs.punch_sync_max_wait_ms {
                self.net_log(
                    "warn",
                    "punchSyncTimeMs clock skew too large, ignore synced start",
                );
            }
        }
        now
    }

    async fn wait_mapped(&self, start_at: i64) -> Option<Mapped> {
        let now = self.now_ms();
        let wait = if self.st().guest.mapped.is_some() {
            0
        } else {
            ((start_at - now).max(0) as u64)
                .min(self.inner.knobs.offer_wait_mapped_max.as_millis() as u64)
        };
        if wait == 0 {
            return self.st().guest.mapped.clone();
        }
        let mut receiver = lock(&self.inner.mapped_rx).take()?;
        let received = tokio::time::timeout(Duration::from_millis(wait), receiver.recv()).await;
        *lock(&self.inner.mapped_rx) = Some(receiver);
        received.ok().flatten()
    }

    fn send_mapped(&self, mapped: Mapped) {
        let state = self.st();
        if let Some(sender) = &state.guest.mapped_tx {
            let _ = sender.try_send(mapped);
        }
    }

    fn arm_connection_timeout(
        &self,
        profile: &'static PunchProfile,
        joiner_sym: bool,
        host_sym: bool,
    ) {
        self.arm_connection_timeout_scaled(profile, joiner_sym, host_sym, 0);
    }

    /// `override_sec` > 0 时用它替代档位超时（用例拨表；0 = 生产路径）。
    pub(crate) fn arm_connection_timeout_scaled(
        &self,
        profile: &'static PunchProfile,
        joiner_sym: bool,
        host_sym: bool,
        override_sec: u64,
    ) {
        let timeout_sec = if joiner_sym || host_sym {
            self.net_log("info", "global_timeout_extended");
            profile.symmetric_connection_timeout_sec
        } else {
            profile.connection_timeout_sec
        };
        let timeout_sec = if override_sec > 0 {
            override_sec as i32
        } else {
            timeout_sec
        };
        let (round_value, generation) = {
            let mut state = self.st();
            state.conn_start_ms = self.now_ms();
            state.conn_timeout_sec = timeout_sec;
            state.conn_timeout_gen = state.conn_timeout_gen.wrapping_add(1);
            let generation = state.conn_timeout_gen;
            state.conn_timeout_deadline_ms = self.now_ms() + i64::from(timeout_sec) * 1000;
            if state.guest.retry_round != 0 {
                state.conn_timeout_deadline_ms = 0;
            }
            (state.guest.retry_round, generation)
        };
        if round_value != 0 {
            return;
        }
        let engine = self.clone();
        let timeout = Duration::from_secs(timeout_sec.max(0) as u64);
        spawn_bg(async move {
            tokio::time::sleep(timeout).await;
            let fire = {
                let mut state = engine.st();
                if state.conn_timeout_gen != generation {
                    false
                } else if state.punch.p2p_done || state.guest.active {
                    false
                } else {
                    state.conn_timeout_deadline_ms = 0;
                    state.bound
                }
            };
            if fire {
                engine.net_log("warn", "voxlink.connection.global_timeout");
                engine.notify_state(
                    Phase::P2p,
                    ConnStatus::Failed,
                    "",
                    "voxlink.connection.global_timeout",
                );
            }
        });
    }

    fn cancel_connection_timeout(&self) {
        let mut state = self.st();
        state.conn_timeout_deadline_ms = 0;
        state.conn_timeout_gen = state.conn_timeout_gen.wrapping_add(1);
    }
}

// ==== 房主侧：join / 打洞应答 / 桥接 ====

impl Engine {
    fn room_code(&self) -> String {
        let state = self.st();
        if !state.code.is_empty() {
            return state.code.clone();
        }
        state
            .room
            .as_ref()
            .and_then(|room| room.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// connected / relay_ready：对端桥已就绪的双向证据。
    fn host_on_connected(&self, from: &str) {
        let Some(peer) = self.peer_of(from) else {
            self.net_log("info", "connected before peer bridge, defer confirmation");
            return;
        };
        let ready = {
            let mut peer = lock(&peer);
            peer.peer_ready = true;
            peer.rudp.is_some() || !self.st().h_tcp_links.is_empty()
        };
        if ready {
            self.net_log(
                "info",
                &format!("host bridge confirmed by connected signal from {from}"),
            );
        } else {
            self.net_log("info", "connected before host bridge, defer confirmation");
        }
    }

    /// reverse_punch_info：更新反向打洞目标及对称 NAT 纠偏。
    fn guest_on_reverse_punch_info(&self, data: &Value) {
        if !self.st().guest.active || self.st().punch.p2p_done {
            self.net_log("info", "[ReversePunch] not in connection cycle, ignore");
            return;
        }
        let ip = sig_str(data, "hostMappedIp");
        let mut port = sig_int(data, "hostMappedPort");
        if ip.is_empty() || port <= 0 {
            self.net_log("warn", "[ReversePunch] missing host mapped address");
            return;
        }
        if sig_bool(data, "hostSymmetric") {
            self.st().guest.remote_nat = if sig_bool(data, "hostEasySym") {
                NatClass::EasySym
            } else {
                NatClass::HardSym
            };
        }
        let delta = sig_int(data, "hostMappedPortDelta");
        let predicted = if delta != 0 { port + delta } else { port };
        if (1..=65535).contains(&predicted) {
            port = predicted;
        }
        let Some(addr) = parse_ip_port(&ip, port) else {
            return;
        };
        let (main, extras) = {
            let state = self.st();
            (
                state.punch.puncher.clone(),
                state
                    .guest
                    .extra_punchers
                    .values()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        if let Some(puncher) = main {
            puncher.set_target(addr);
        }
        for extra in extras {
            extra.puncher.set_target(addr);
        }
        self.net_log("info", "[ReversePunch] targets updated");
    }

    /// 收到 join_request → 起 host 侧引擎。
    pub fn host_on_join_request(&self, from: &str, data: &Value) {
        {
            let mut state = self.st();
            if let Some(old) = state.peers.get(from).cloned() {
                let busy = {
                    let peer = lock(&old);
                    peer.rudp.is_some() || peer.puncher.is_some()
                };
                if busy {
                    drop(state);
                    self.net_log("warn", "ignore duplicate join_request");
                    return;
                }
            }
            let caps = sig_strs(data, "clientCapabilities");
            let proto = sig_int(data, "clientProtocolVersion");
            if peer_caps_legacy(&caps, proto) {
                self.net_log("info", "join_request from legacy client");
            }
            let peer = Arc::new(Mutex::new(HostPeer::new(from, caps, proto)));
            state.peers.insert(from.to_owned(), peer.clone());
            let host_port = state.host_port;
            drop(state);
            if host_port <= 0 {
                self.net_log("error", "join_request without room hostPort");
                self.drop_host_peer(&peer);
                return;
            }
            if !self.inner.knobs.start_flows {
                return;
            }
            let engine = self.clone();
            let peer_id = from.to_owned();
            spawn_bg(async move { engine.host_serve_join(&peer_id, host_port).await });
        }
    }

    /// 移除尚未建链的 peer（仍是指向同一实例时）。
    pub fn drop_host_peer(&self, peer: &Arc<Mutex<HostPeer>>) {
        let mut state = self.st();
        let id = lock(peer).id.clone();
        let removable = state
            .peers
            .get(&id)
            .is_some_and(|current| Arc::ptr_eq(current, peer) && lock(current).rudp.is_none());
        if removable {
            state.peers.remove(&id);
        }
    }

    /// host 侧连接主流程：绑 hostPort → STUN → 签发 offer → 等 punch_info → 轮次打洞 → lazy 桥。
    pub async fn host_serve_join(&self, peer_id: &str, host_port: i32) {
        let epoch = self.epoch();
        let (sock, precollected, probe) = {
            let (pre_sock, pre_map) = crate::relay::precollect::take_for_host(self.now_ms());
            let sock = match pre_sock {
                Some(sock) => sock,
                None => match punch_listen(host_port) {
                    Ok(sock) => sock,
                    Err(error) => {
                        self.net_log("error", &format!("host punch socket failed: {error}"));
                        if let Some(peer) = self.peer_of(peer_id) {
                            self.drop_host_peer(&peer);
                        }
                        return;
                    }
                },
            };
            let probe = match crate::protocol::stun_probe::stun_get_cached_result() {
                Some(cached) => cached,
                None => {
                    crate::protocol::stun_probe::stun_probe_server_groups(
                        &crate::protocol::stun_probe::stun_server_groups_from_detector(),
                    )
                    .await
                }
            };
            (sock, pre_map, probe)
        };
        if !self.alive_at(epoch) {
            return;
        }
        let urls = crate::protocol::stun_probe::stun_urls_probed_first(
            &crate::protocol::stun_probe::stun_server_groups_from_detector(),
            Some(&probe),
        );
        crate::protocol::stun_probe::stun_set_cached_result(probe.clone());
        // 复用同一预收集 socket 的旧映射；socket 已换则不匹配本地端口。
        let samples = self.stun_samples(&sock, &urls, 2, 2).await;
        let mut host_mapped = samples.first().map(Mapped::from_stun);
        if host_mapped.is_none() {
            if let Some(pre) = &precollected {
                if !pre.ip.is_empty() && pre.port > 0 {
                    self.net_log(
                        "info",
                        &format!(
                            "[HostPunch] use precollected mapping {}:{} ({} ports)",
                            pre.ip,
                            pre.port,
                            pre.ports.len()
                        ),
                    );
                    host_mapped = Some(Mapped::new(pre.ip.clone(), pre.port));
                }
            }
        }
        let mut host_nat =
            crate::protocol::stun_probe::nat_class_from_stun_nat_type(probe.nat_type);
        if host_nat == NatClass::Unknown {
            host_nat = crate::punch::nat_class_from_delta(
                &samples
                    .addrs
                    .iter()
                    .map(Mapped::from_stun)
                    .map(|m| m.to_punch_mapped())
                    .collect::<Vec<_>>(),
            );
        }
        self.st().host_nat_class = host_nat;

        let mut offer = serde_json::Map::new();
        offer.insert("hostPort".into(), json!(host_port));
        {
            let state = self.st();
            if !state.host_ip.is_empty() {
                offer.insert("hostIp".into(), json!(state.host_ip));
            }
        }
        if let Some(local_ip) = get_local_ip() {
            if !local_ip.is_empty() {
                offer.insert("hostLocalIp".into(), json!(local_ip));
            }
        }
        let mut host_delta = 0;
        // 房主多 socket 阵列探测到的映射端口集合（hostTrickle 首批下发用）
        let mut host_mapped_ports: Vec<i32> = Vec::new();
        if let Some(mapped) = &host_mapped {
            offer.insert("hostMappedIp".into(), json!(mapped.ip));
            offer.insert("hostMappedPort".into(), json!(mapped.port));
            host_delta = crate::protocol::stun::delta_from_samples(&samples.addrs);
            if host_nat.is_symmetric() {
                offer.insert("hostSymmetric".into(), json!(true));
                if host_nat == NatClass::EasySym {
                    offer.insert("hostEasySym".into(), json!(true));
                }
                // 多 socket 阵列：逐 socket 双 STUN，产出 hostMappedPorts
                // （房客生日多端口扇出的输入；Go probeHostSocketArray）
                let profile = crate::punch_profile::punch_profile_now();
                let group_size = profile.hard_sym_socket_count.max(1) as usize;
                let mut group: Vec<Arc<UdpSocket>> = vec![sock.clone()];
                let _ =
                    crate::host_stun_array::extend_host_socket_group(&mut group, group_size).await;
                let array = crate::host_stun_array::probe_host_socket_array(
                    profile,
                    group.clone(),
                    &urls,
                    Some(crate::host_stun_array::real_dual_stun()),
                    {
                        let engine = self.clone();
                        let peer_id = peer_id.to_owned();
                        move || !engine.alive_at(epoch) || engine.peer_of(&peer_id).is_none()
                    },
                )
                .await;
                let announced = crate::host_stun_array::announced_ports(&array);
                if !announced.is_empty() {
                    host_mapped_ports = announced.clone();
                    offer.insert("hostMappedPorts".into(), json!(announced));
                }
                if array.symmetric && !offer.contains_key("hostSymmetric") {
                    offer.insert("hostSymmetric".into(), json!(true));
                }
                let mut ports: Vec<i32> = samples.addrs.iter().map(|a| a.port).collect();
                let mut sequential_ports =
                    crate::protocol::stun_probe::stun_sample_ports_sequential(
                        &sock, &urls, 10, 100,
                    )
                    .await;
                sequential_ports.extend(ports.iter().copied());
                ports = sequential_ports;
                let (delta, range) = crate::protocol::stun::predict_for_offer(&ports);
                if delta != 0 || range > 0 {
                    host_delta = delta;
                    if delta != 0 {
                        offer.insert("hostMappedPortDelta".into(), json!(delta));
                    }
                    if range > 0 {
                        offer.insert("hostMappedPortRange".into(), json!(range));
                    }
                }
            }
        }
        if let Some(peer) = self.peer_of(peer_id) {
            let mut peer = lock(&peer);
            peer.host_mapped = host_mapped.clone();
            peer.host_delta = host_delta;
            // 记录阵列端口：房客带 hostTrickleV1 caps 时首批就要发这批。
            if !host_mapped_ports.is_empty() {
                peer.host_mapped_ports = host_mapped_ports.clone();
            }
            if let Some(mapped) = host_mapped.as_ref() {
                if !peer.host_mapped_ports.contains(&mapped.port) {
                    peer.host_mapped_ports.push(mapped.port);
                }
            }
        }
        let sync = self.now_ms() + 3000;
        offer.insert("punchSyncTimeMs".into(), json!(sync));
        if let Err(error) = self
            .send_signal("holepunch_offer", Value::Object(offer), peer_id)
            .await
        {
            self.net_log("warn", &format!("send holepunch_offer failed: {error}"));
            if let Some(peer) = self.peer_of(peer_id) {
                self.drop_host_peer(&peer);
            }
            return;
        }
        self.net_log("info", "holepunch_offer sent, waiting for joiner");

        // 等 punch_info
        let deadline = self.now_ms() + self.inner.knobs.punch_info_timeout.as_millis() as i64;
        loop {
            let (mapped, same_peer) = {
                let state = self.st();
                match state.peers.get(peer_id) {
                    Some(peer) => (lock(peer).mapped.clone(), true),
                    None => (None, false),
                }
            };
            if mapped.is_some() {
                break;
            }
            if !same_peer {
                return;
            }
            if self.now_ms() > deadline {
                self.net_log("warn", "wait punch_info timeout, cleanup host punch");
                if let Some(peer) = self.peer_of(peer_id) {
                    self.drop_host_peer(&peer);
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let auth_key = {
            let state = self.st();
            let peer_caps = state
                .peers
                .get(peer_id)
                .map(|p| lock(p).caps.clone())
                .unwrap_or_default();
            if peer_caps.iter().any(|cap| cap == "punchAuthV1") {
                crate::protocol::punch_auth::derive_direct_key(&state.code, peer_id)
            } else {
                None
            }
        };
        if auth_key.is_some() {
            self.net_log("info", "punch auth enabled (punchAuthV1, host)");
        }

        let (joiner_nat, joiner_sym, sweeps_required) = {
            let state = self.st();
            match state.peers.get(peer_id) {
                Some(peer) => {
                    let peer = lock(peer);
                    let nat = if peer.nat_class == NatClass::Unknown {
                        NatClass::Cone
                    } else {
                        peer.nat_class
                    };
                    (
                        nat,
                        peer.joiner_sym,
                        host_nat.is_symmetric() && nat.is_symmetric(),
                    )
                }
                None => return,
            }
        };
        let mut profile = recommend_profile(host_nat, joiner_nat);
        punch_profile_switch(profile, "host_nat_matrix");
        self.net_log(
            "info",
            &format!(
                "host NAT local={host_nat} joiner={joiner_nat} -> profile {}",
                profile.name
            ),
        );
        let host_sweep = if joiner_sym || sweeps_required {
            profile.joiner_multi_port_range
        } else {
            0
        };
        if let Some(peer) = self.peer_of(peer_id) {
            lock(&peer).punching = true;
        }

        let mut last_failure: Option<PunchFailureReason> = None;
        let mut last_result: Option<PunchResult> = None;
        let mut cycle = 0i32;
        let probe = probe_shape();
        let deadline_ms = self.now_ms() + self.inner.knobs.host_punch_lifetime.as_millis() as i64;

        loop {
            if self.now_ms() > deadline_ms {
                break;
            }
            let Some(peer) = self.peer_of(peer_id) else {
                return;
            };
            let (won, mapped) = {
                let peer = lock(&peer);
                (peer.rudp.is_some(), peer.mapped.clone())
            };
            if won {
                return;
            }
            let Some(mapped) = mapped else {
                self.net_log("warn", "host punch window ended without punch_info");
                if let Some(peer) = self.peer_of(peer_id) {
                    self.drop_host_peer(&peer);
                }
                return;
            };

            let params = tuner_next_params(
                profile,
                cycle,
                effective_max_cycles(profile, probe),
                last_failure,
                last_result.as_ref(),
            );
            let strategy = select_strategy(host_nat, joiner_nat, cycle, false);
            let sweep = if strategy == PunchStrategy::ReverseOnly && cycle == 0 {
                0
            } else {
                host_sweep
            };

            let Some(target_addr) = mapped.socket_addr() else {
                return;
            };
            let puncher = Puncher::new_puncher(
                Some(sock.clone()),
                Some(profile),
                Some(params.clone()),
                auth_key.map(|key| key.to_vec()),
            );
            puncher.set_logf(Arc::new(|level: &str, msg: &str| {
                tracing::debug!(target: "voxlink::punch", level, msg);
            }));
            puncher.set_target(target_addr);
            {
                let engine = self.clone();
                let to = peer_id.to_owned();
                puncher.set_on_peer(Arc::new(move |addr: SocketAddr| {
                    engine.signal_quiet(
                        "peer_port",
                        json!({"peer_ip": addr.ip().to_string(), "peer_port": addr.port()}),
                        &to,
                    );
                }));
            }
            {
                let mut peer_guard = lock(&peer);
                peer_guard.puncher = Some(puncher.clone());
            }

            let outcome = {
                // 多 socket 扇出（对齐 Java `HOST_MULTI_COUNT`）：
                // 房主侧对称 NAT 时单 socket 打洞命中率极低——对端看到的映射端口
                // 会随源端口变化，必须用一组 socket 同时"撞"才能撞上。
                // Java 在 Sym×Sym 用 hardSymSocketCount(84)、单侧对称时用
                // hostMultiSocketCount，其余用 hostMultiBaseSocketCount。
                let host_sym = host_nat.is_symmetric();
                let joiner_sym = joiner_nat.is_symmetric();
                let fanout = if host_sym && joiner_sym {
                    // Sym×Sym：生日攻击全量 socket 撞端口
                    profile.hard_sym_socket_count
                } else if host_sym {
                    // 单侧对称（双硬档或多端口档）：用多端口档
                    profile
                        .host_multi_socket_count
                        .max(profile.host_multi_min_socket_count)
                } else {
                    profile.host_multi_base_socket_count
                };
                if fanout > 1 {
                    self.net_log(
                        "info",
                        &format!(
                            "[HostPunch] fan-out {fanout} sockets (host_sym={host_sym}, joiner_sym={joiner_sym})"
                        ),
                    );
                    let group = make_punch_socket_group(&sock, fanout);
                    puncher.punch_group(group, sweep.max(0)).await
                } else if sweep > 0 {
                    puncher
                        .punch_prediction(i32::from(target_addr.port()), sweep, false)
                        .await
                } else {
                    puncher
                        .punch_prediction(i32::from(target_addr.port()), 0, false)
                        .await
                }
            };

            if outcome.success() {
                let (win_conn, actual) = puncher.win();
                let win_sock = win_conn.unwrap_or_else(|| sock.clone());
                let rc = RudpConn::new(win_sock, actual);
                if let Some(key) = auth_key.as_ref() {
                    rc.set_auth_key(Some(key.as_slice()), false);
                }
                {
                    let engine = self.clone();
                    let to = peer_id.to_owned();
                    rc.set_on_restart(Some(Arc::new(move || {
                        engine.net_log("warn", "host got ICE restart, renegotiate peer");
                        engine.host_restart_peer(&to);
                    })));
                }
                crate::transport::setup_relay_mux(
                    &rc,
                    true,
                    lock(&peer).has_cap(RELAY_MUX_CAPABILITY),
                    None,
                    peer_id,
                    "host",
                );
                rc.start();
                let accepted = {
                    let state = self.st();
                    let current = state.peers.get(peer_id).cloned();
                    match current {
                        Some(current)
                            if Arc::ptr_eq(&current, &peer) && lock(&current).rudp.is_none() =>
                        {
                            true
                        }
                        _ => false,
                    }
                };
                if !accepted {
                    let _ = rc.close();
                    puncher.cancel();
                    return;
                }
                {
                    let mut peer_guard = lock(&peer);
                    peer_guard.rudp = Some(rc.clone());
                    peer_guard.puncher = None;
                    peer_guard.punching = false;
                }
                let mc_port = self.st().host_port;
                puncher.cancel();
                self.net_log("info", "host rudp tunnel up, waiting for MC handshake");
                self.start_voice_forward(rc.clone(), true);
                if mc_port > 0 && mc_port <= 65535 {
                    crate::net::bridge::start_host_lazy_bridge(
                        rc,
                        mc_port as u16,
                        Some(Arc::new(|level: &str, msg: &str| {
                            tracing::debug!(target: "voxlink::bridge", level, msg);
                        })),
                    );
                }
                return;
            }

            last_failure = Some(classify_punch_failure(Some(&outcome.result)));
            last_result = Some(outcome.result);
            puncher.cancel();
            cycle += 1;
            if cycle >= effective_max_cycles(profile, probe) {
                profile = escalate_profile_for_round(profile);
                punch_profile_switch(profile, "host_continuous_retry");
                cycle = 0;
            }
            tokio::time::sleep(self.inner.knobs.punch_cycle_interval).await;
        }
        if let Some(peer) = self.peer_of(peer_id) {
            lock(&peer).punching = false;
            self.drop_host_peer(&peer);
        }
        self.net_log("warn", "host punch window exhausted");
    }

    /// 拆除某房客链路并重新走 join 协商（ICE 重启 host 侧）。
    pub fn host_restart_peer(&self, peer_id: &str) {
        let peer = self.st().peers.remove(peer_id);
        let Some(peer) = peer else {
            return;
        };
        let (caps, proto, puncher, rudp) = {
            let mut peer = lock(&peer);
            let puncher = peer.puncher.take();
            let rudp = peer.rudp.take();
            (peer.caps.clone(), peer.proto_version, puncher, rudp)
        };
        if let Some(puncher) = puncher {
            puncher.cancel();
        }
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        // 重放必须带 clientProtocolVersion，否则 ICE 重启就把新版房客降级成 legacy
        self.host_on_join_request(
            peer_id,
            &json!({
                "clientId": peer_id,
                "clientCapabilities": caps,
                "clientProtocolVersion": proto,
            }),
        );
    }

    /// 收到 guest punch_info → 登记映射并开始向 guest 打洞。
    pub fn host_on_punch_info(&self, from: &str, data: &Value) {
        let ip = sig_str(data, "joinerMappedIp");
        let port = sig_int(data, "joinerMappedPort");
        if !ip.is_empty()
            && self
                .filter_address_family(&ip, port, "punch_info")
                .is_empty()
        {
            self.net_log(
                "warn",
                "[HostPunchInfo] drop punch_info: address family unreachable",
            );
            return;
        }
        // 房客发来 punch_info = 对端确认在打洞（同 guest 侧口径）
        self.st().guest.peer_confirmed_punching = true;
        let request_host_local_ip = sig_bool(data, "requestHostLocalIp");
        let mut cgnat_hit = false;
        let peer_puncher;
        let peer_target;
        {
            let mut state = self.st();
            let peers = &mut state.peers;
            let Some(peer) = peers.get(from) else {
                return;
            };
            let peer = peer.clone();
            let mut peer = lock(&peer);
            if !ip.is_empty() && port > 0 {
                peer.mapped = Some(Mapped::new(&ip, port));
            }
            peer.request_host_local_ip = request_host_local_ip;
            if !ip.is_empty() && peer.host_mapped.as_ref().is_some_and(|m| m.ip == ip) {
                peer.same_cgnat = true;
                cgnat_hit = true;
            }
            if sig_bool(data, "joinerSymmetric") {
                peer.joiner_sym = true;
                peer.nat_class = if sig_bool(data, "joinerEasySym")
                    || abs_int(sig_int(data, "joinerMappedPortDelta")) < 100
                {
                    NatClass::EasySym
                } else {
                    NatClass::HardSym
                };
            } else {
                peer.nat_class = NatClass::Cone;
            }
            let range = sig_int(data, "joinerMappedPortRange");
            if range > 0 {
                peer.joiner_port_range = range;
            }
            peer_puncher = peer.puncher.clone();
            peer_target = peer.mapped.clone();
        }
        if cgnat_hit {
            self.net_log(
                "warn",
                "[HostPunchInfo] same public IP: both behind same CGNAT",
            );
        }
        if let (Some(puncher), Some(mapped)) = (peer_puncher, peer_target) {
            if let Some(addr) = mapped.socket_addr() {
                puncher.set_target(addr);
            }
        }
        // hostTrickleV1：房客声明支持就立刻回一批已就绪的 host 端口，
        // 别让它干等完整多 socket STUN 扫完（Java 首包快 1~3s 的来源）。
        if crate::relay::trickle::supports(&sig_str(data, "caps")) {
            let engine = self.clone();
            let peer = from.to_owned();
            spawn_bg(async move { engine.host_send_mapped_trickle(&peer, true).await });
        }
    }

    /// 房主向房客分批下发 host 侧映射端口（hostTrickleV1）。
    ///
    /// 对齐 Java `UdpPunchEngine.flushTrickleBase`：首批必须带**多端口数组**
    /// （`hostMappedPorts`），房客据此做多端口扇出；只给单个端口等于退化成
    /// 普通打洞，trickle 的核心收益（提前多目标）就不存在了。
    ///
    /// `more=true` 表示"后面还有"，最后一批用 `more=false` 收尾，
    /// 房客据此起算 COVERAGE。旧客户端（不带 caps）永远收不到这个信号。
    async fn host_send_mapped_trickle(&self, peer_id: &str, first_batch: bool) {
        let (host_mapped_ip, host_mapped_port, known_ports) = match self.peer_of(peer_id) {
            Some(peer) => {
                let peer = lock(&peer);
                match peer.host_mapped.as_ref() {
                    Some(mapped) => (
                        mapped.ip.clone(),
                        mapped.port,
                        peer.host_mapped_ports.clone(),
                    ),
                    None => (String::new(), 0, Vec::new()),
                }
            }
            None => return,
        };
        if host_mapped_ip.is_empty() || host_mapped_port <= 0 {
            return;
        }
        // 端口集：阵列通告过的多端口 + 主映射端口，去重且只保留有效值。
        let mut ports = known_ports;
        ports.push(host_mapped_port);
        let all_ports = crate::relay::trickle::merge_ports(&[], &ports);
        // 首批发全量，后续批只发增量（对齐 Java HostTricklePlan.delta）。
        let (ports_to_send, already_sent) = {
            let peer = match self.peer_of(peer_id) {
                Some(peer) => peer,
                None => return,
            };
            let peer = lock(&peer);
            if first_batch && !peer.trickle_base_sent {
                (all_ports.clone(), peer.trickle_sent_ports.clone())
            } else {
                let delta = crate::relay::trickle::new_ports(&peer.trickle_sent_ports, &all_ports);
                (delta, peer.trickle_sent_ports.clone())
            }
        };
        if ports_to_send.is_empty() && !first_batch {
            // 没有新端口：只发收尾标记即可。
            self.host_send_mapped_final(peer_id).await;
            return;
        }
        let payload = serde_json::json!({
            "hostMappedIp": host_mapped_ip,
            "hostMappedPort": host_mapped_port,
            "hostMappedPorts": ports_to_send,
            "caps": crate::relay::trickle::caps_field(),
            "more": first_batch,
        });
        if let Err(error) = self.send_signal("holepunch_mapped", payload, peer_id).await {
            self.net_log(
                "warn",
                &format!("[HostTrickle] send mapped failed: {error}"),
            );
            return;
        }
        {
            let peer = match self.peer_of(peer_id) {
                Some(peer) => peer,
                None => return,
            };
            let mut peer = lock(&peer);
            let mut merged = already_sent;
            for port in &ports_to_send {
                if !merged.contains(port) {
                    merged.push(*port);
                }
            }
            peer.trickle_sent_ports = merged;
            if first_batch {
                peer.trickle_base_sent = true;
            }
        }
        self.net_log(
            "info",
            &format!(
                "[HostTrickle] sent batch to {peer_id}: {} port(s), more={first_batch}",
                ports_to_send.len()
            ),
        );
        if first_batch {
            // 收尾批：间隔一个基准批次时长后发 more=false，
            // 房客收到才起算 COVERAGE（否则它会一直等"后面还有"）。
            let engine = self.clone();
            let peer = peer_id.to_owned();
            spawn_bg(async move {
                tokio::time::sleep(std::time::Duration::from_millis(
                    crate::relay::trickle::TRICKLE_BASE_BATCH_MS as u64,
                ))
                .await;
                engine.host_send_mapped_final(&peer).await;
            });
        }
    }

    /// hostTrickle 收尾批：带增量端口（若有）并把 `more` 置 false。
    async fn host_send_mapped_final(&self, peer_id: &str) {
        let (ip, port, all_ports, sent_ports, final_sent) = match self.peer_of(peer_id) {
            Some(peer) => {
                let peer = lock(&peer);
                match peer.host_mapped.as_ref() {
                    Some(mapped) => (
                        mapped.ip.clone(),
                        mapped.port,
                        peer.host_mapped_ports.clone(),
                        peer.trickle_sent_ports.clone(),
                        peer.trickle_final_sent,
                    ),
                    None => return,
                }
            }
            None => return,
        };
        if ip.is_empty() || port <= 0 {
            return;
        }
        if final_sent {
            // 收尾只发一次：重复的 more=false 会让房客重复起算 COVERAGE。
            return;
        }
        let mut ports = all_ports;
        ports.push(port);
        let all_ports = crate::relay::trickle::merge_ports(&[], &ports);
        // 收尾批带增量，房客还能多拿一批直连目标（Java 同口径）。
        let delta = crate::relay::trickle::new_ports(&sent_ports, &all_ports);
        let payload = serde_json::json!({
            "hostMappedIp": ip,
            "hostMappedPort": port,
            "hostMappedPorts": delta,
            "caps": crate::relay::trickle::caps_field(),
            "more": false,
        });
        let _ = self.send_signal("holepunch_mapped", payload, peer_id).await;
        if let Some(peer) = self.peer_of(peer_id) {
            let mut peer = lock(&peer);
            peer.trickle_final_sent = true;
        }
        self.net_log(
            "info",
            &format!("[HostTrickle] sent final batch to {peer_id}"),
        );
    }

    // ---- 房主 relay / TURN 应答 ----

    fn global_dispatcher(&self) -> Arc<GlobalRelayDispatcher> {
        if let Some(dispatcher) = lock(&self.inner.relay_dispatcher).as_ref().cloned() {
            return dispatcher;
        }
        let epoch = self.epoch();
        let machine = Arc::new(crate::relay::CandidateMachine::with_clock(Arc::new({
            let engine = self.clone();
            move || engine.now_ms()
        })));
        machine.start_session();
        let dispatcher = GlobalRelayDispatcher::new(
            Arc::new(EngineRelaySignaling {
                engine: self.clone(),
            }),
            Arc::new(EngineRelayPuncher {
                engine: self.clone(),
            }),
            machine,
        );
        *lock(&self.inner.relay_dispatcher) = Some(Arc::clone(&dispatcher));
        if self.inner.knobs.start_flows {
            let owner = self.clone();
            let dispatcher = Arc::clone(&dispatcher);
            let stop = Arc::new(tokio::sync::Notify::new());
            *lock(&self.inner.relay_dead_watch_stop) = Some(Arc::clone(&stop));
            spawn_bg(async move {
                let machine = dispatcher.machine();
                let interval = machine
                    .timings()
                    .failover_delay
                    .max(Duration::from_millis(50));
                loop {
                    tokio::select! {
                        _ = stop.notified() => return,
                        _ = tokio::time::sleep(interval) => {}
                    }
                    let stale = {
                        let state = owner.st();
                        !state.bound || state.epoch != epoch
                    };
                    if stale {
                        continue;
                    }
                    let dead = dispatcher
                        .legs()
                        .into_iter()
                        .filter(|leg| !leg.transport.connected())
                        .collect::<Vec<_>>();
                    for leg in dead {
                        dispatcher.drop_relay_leg(&leg.key);
                    }
                }
            });
        }
        dispatcher
    }

    async fn fetch_global_relay_candidates(
        &self,
        exclude_room: &str,
    ) -> Vec<crate::relay::GlobalCandidate> {
        if !self.inner.knobs.http_enabled {
            return Vec::new();
        }
        let Some(api) = self.io().api() else {
            return Vec::new();
        };
        let base = self.io().base_url();
        let mut query = crate::api::QueryValues::new();
        if !exclude_room.is_empty() {
            query.set("excludeRoom", exclude_room.to_uppercase());
        }
        match api
            .get::<serde_json::Value>(&base, crate::relay::RELAY_CANDIDATES_ROUTE, &query)
            .await
        {
            Ok(payload) => crate::relay::parse_global_candidates(&payload),
            Err(error) => {
                self.net_log(
                    "warn",
                    &format!(
                        "global relay candidate fetch failed: {}",
                        crate::relay::safe_error(&error)
                    ),
                );
                Vec::new()
            }
        }
    }

    /// 收到 relay_request：挑选候选中继者并派发。
    pub async fn host_on_relay_request(&self, from: &str, data: &Value) {
        let fanout = relay_dispatch_fanout(sig_bool(data, "standby"));
        self.net_log("info", "relay_request received");
        if !self.io().relay_enabled() {
            self.net_log("info", "relay disabled in settings, decline relay_request");
            let _ = self.send_signal("relay_declined", json!({}), from).await;
            return;
        }
        let (req_mapped, code) = {
            let state = self.st();
            let mapped = state
                .peers
                .get(from)
                .and_then(|peer| lock(peer).mapped.clone());
            (mapped, state.code.clone())
        };
        let Some(req_mapped) = req_mapped else {
            self.net_log(
                "warn",
                "relay_request without requester mapped addr, decline",
            );
            let _ = self.send_signal("relay_declined", json!({}), from).await;
            return;
        };
        // 房内候选：已建立且 mux 化的锥型在册房客
        let candidates: Vec<crate::relay::HostPeer> = {
            let state = self.st();
            state
                .peers
                .iter()
                .filter(|(id, _)| id.as_str() != from)
                .filter_map(|(id, peer)| {
                    let guard = lock(peer);
                    let mapped = guard.mapped.clone()?;
                    if !mapped.valid() {
                        return None;
                    }
                    if guard.nat_class != NatClass::Cone {
                        return None;
                    }
                    let has_mux = guard.rudp.as_ref().is_some_and(|rc| rc.is_mux_enabled());
                    if !has_mux {
                        return None;
                    }
                    Some(crate::relay::HostPeer {
                        id: id.clone(),
                        mapped: Some(mapped.to_punch_mapped()),
                        nat: guard.nat_class,
                        caps: guard.caps.clone(),
                        has_transport: guard.rudp.is_some(),
                        mux_enabled: has_mux,
                        rto_ms: 100,
                    })
                })
                .collect()
        };
        if candidates.is_empty() {
            self.net_log("info", "no in-room relay candidates, try global lobby pool");
            let dispatcher = self.global_dispatcher();
            let candidates = self.fetch_global_relay_candidates(&code).await;
            let target =
                crate::relay::RelayTarget::new(from, req_mapped.ip.clone(), req_mapped.port);
            let host_mapped = {
                let state = self.st();
                state
                    .peers
                    .values()
                    .find_map(|peer| lock(peer).host_mapped.as_ref().map(Mapped::to_punch_mapped))
                    .or_else(|| state.pool_mapped.as_ref().map(Mapped::to_punch_mapped))
            };
            let guard = {
                let engine = self.clone();
                let peer_id = from.to_owned();
                Arc::new(move || {
                    let state = engine.st();
                    state.bound
                        && state.peers.contains_key(&peer_id)
                        && !state
                            .peers
                            .get(&peer_id)
                            .is_some_and(|peer| lock(peer).rudp.is_some())
                }) as Arc<dyn Fn() -> bool + Send + Sync>
            };
            let reply_host_id = crate::relay::relay_peer_id(&crate::relay::pool::PeerIdentity {
                is_host: true,
                room_code: code.clone(),
                client_id: String::new(),
                token: String::new(),
            });
            dispatcher
                .dispatch(
                    &target,
                    &code,
                    &reply_host_id,
                    host_mapped.as_ref(),
                    candidates,
                    guard,
                )
                .await;
            return;
        }
        let reply_host_id = format!("host-{}", code.to_uppercase());
        for (index, candidate) in candidates.iter().take(fanout).enumerate() {
            self.net_log(
                "info",
                &format!(
                    "relay_batch_index={index} relay_batch_size={}",
                    fanout.min(candidates.len())
                ),
            );
            let setup = json!({
                "targetClientId": from,
                "targetIp": req_mapped.ip,
                "targetPort": req_mapped.port,
                "replyHostId": reply_host_id,
            });
            let Some(mapped) = candidate.mapped.as_ref() else {
                continue;
            };
            let notify = json!({"relayIp": mapped.ip, "relayPort": mapped.port});
            if let Err(error) = self.send_signal("relay_setup", setup, &candidate.id).await {
                self.net_log("warn", &format!("relay_setup send failed: {error}"));
                continue;
            }
            if let Err(error) = self.send_signal("relay_notify", notify, from).await {
                self.net_log("warn", &format!("relay_notify send failed: {error}"));
            }
        }
        self.net_log("info", "relay dispatch done");
    }

    /// 收到 relay_accept：把候选者的子通道桥到独立本地 MC 会话。
    pub async fn host_on_relay_accept(&self, from: &str, data: &Value) {
        let for_client_id = sig_str(data, "forClientId");
        if for_client_id.is_empty() {
            return;
        }
        let mux_chan = sig_int(data, "chan");
        let cross_room = sig_bool(data, "crossRoom");
        let (candidate_rudp, mc_port, dispatcher) = {
            let state = self.st();
            let rudp = if cross_room {
                lock(&self.inner.relay_dispatcher)
                    .as_ref()
                    .and_then(|dispatcher| {
                        dispatcher.relay_leg(&format!("{XRELAY_LEG_PREFIX}{from}"))
                    })
                    .and_then(|transport| {
                        transport
                            .as_any()
                            .downcast_ref::<EngineRelayTransport>()
                            .map(|wrapper| Arc::clone(&wrapper.conn))
                    })
            } else {
                state
                    .peers
                    .get(from)
                    .and_then(|peer| lock(peer).rudp.clone())
            };
            (
                rudp,
                state.host_port,
                lock(&self.inner.relay_dispatcher).clone(),
            )
        };
        if mux_chan <= 0 {
            self.net_log("warn", "relay_accept without chan (legacy), ignore");
            return;
        }
        let Some(candidate_rudp) = candidate_rudp else {
            self.net_log("warn", "relay_accept missing candidate transport, ignore");
            return;
        };
        if !candidate_rudp.is_mux_enabled() {
            self.net_log("warn", "relay_accept candidate transport not muxed, ignore");
            return;
        }
        if mc_port > 0 && mc_port <= 65535 {
            crate::net::bridge::start_host_mux_relay_bridge(
                candidate_rudp,
                mux_chan,
                mc_port as u16,
                Some(Arc::new(|level: &str, msg: &str| {
                    tracing::debug!(target: "voxlink::bridge", level, msg);
                })),
                None,
            );
        }
        if let Some(dispatcher) = dispatcher {
            dispatcher.cancel_budget();
            dispatcher.drop_relay_leg(&format!("{XRELAY_LEG_PREFIX}{from}"));
        }
        self.net_log(
            "info",
            &format!("relay node accepted for {for_client_id} chan{mux_chan}"),
        );
        let _ = self
            .send_signal("relay_notify", json!({"connected": true}), &for_client_id)
            .await;
    }

    // ---- 房主 TURN ----

    pub fn host_on_turn_alloc(&self, from: &str, data: &Value) {
        if let Some(turn) = self.turn_orchestrator() {
            turn.host_on_turn_alloc(from, data);
        }
        self.sync_turn_mirror();
    }

    // ---- 后台升直连（turn_bg） ----

    pub fn handle_turn_bg_punch(&self, data: &Value) {
        if let Some(turn) = self.turn_orchestrator() {
            turn.handle_turn_bg_punch(data);
        }
    }

    pub fn handle_turn_stby(&self) {
        if let Some(turn) = self.turn_orchestrator() {
            turn.handle_turn_stby();
        }
    }
}

// ==== 玩家中继（guest 侧） / TURN / TCP 打洞 / 直连波次 / 自动编排 ====

impl Engine {
    /// TURN 编排器（惰性建，绑会话时重建）。
    pub fn turn_orchestrator(&self) -> Option<Arc<crate::protocol::turn_flow::TurnOrchestrator>> {
        let mut slot = lock(&self.inner.turn);
        if let Some(existing) = slot.as_ref() {
            return Some(existing.clone());
        }
        let host = Arc::new(TurnBridge {
            engine: self.clone(),
        });
        let orchestrator = Arc::new(crate::protocol::turn_flow::TurnOrchestrator::new(host));
        *slot = Some(orchestrator.clone());
        Some(orchestrator)
    }

    /// 把"重建承载"的入口交给本地桥：玩家 ping/登录时桥自己会催一条新腿。
    pub fn arm_carrier_rebuild_hook(&self) {
        if let Some(orchestrator) = self.turn_orchestrator() {
            let host = orchestrator.host.clone();
            crate::net::bridge::set_carrier_rebuild_hook(Some(Arc::new(move || {
                host.request_carrier_rebuild();
            })));
        }
    }

    fn reset_turn_orchestrator(&self) {
        if let Some(turn) = lock(&self.inner.turn).take() {
            turn.teardown_turn(false);
        }
    }

    pub fn turn_active(&self) -> bool {
        self.turn_orchestrator()
            .is_some_and(|turn| turn.turn_active())
    }

    fn teardown_turn(&self, notify_fail: bool) {
        if let Some(turn) = lock(&self.inner.turn).clone() {
            turn.teardown_turn(notify_fail);
        }
        let mut state = self.st();
        state.turn_live = false;
        state.turn_in_flight = false;
        state.turn_peer_id.clear();
    }

    /// 同步 TURN 编排器状态到锁内镜像（锁内谓词与候选池续约门读取用）。
    fn sync_turn_mirror(&self) {
        let (live, in_flight) = match lock(&self.inner.turn).clone() {
            Some(turn) => (turn.turn_active(), turn.turn_still_in_flight()),
            None => (false, false),
        };
        let mut state = self.st();
        state.turn_live = live;
        state.turn_in_flight = in_flight;
    }

    /// 玩家点击 TURN 中继（仅房客）。
    pub fn use_turn_relay(&self) -> Result<(), String> {
        let Some(turn) = self.turn_orchestrator() else {
            return Err("turn unavailable".to_owned());
        };
        turn.use_turn_relay()
    }

    pub fn guest_on_turn_ready(&self, data: &Value) {
        if let Some(turn) = self.turn_orchestrator() {
            turn.guest_on_turn_ready(data);
        }
        self.sync_turn_mirror();
    }

    pub fn guest_on_turn_nack(&self, data: &Value) {
        if let Some(turn) = self.turn_orchestrator() {
            turn.guest_on_turn_nack(data);
        }
    }

    // ---- 玩家中继 ----

    /// guest 请求玩家中继。
    pub async fn use_player_relay(&self) -> Result<(), String> {
        let (is_host, in_flight, live) = {
            let state = self.st();
            (
                state.is_host,
                state.r_in_flight,
                state.r_rudp.is_some() || state.r_bridge.is_some(),
            )
        };
        if !self.io().relay_enabled() {
            return Err("relay disabled in settings".to_owned());
        }
        if is_host {
            return Err("host does not need player relay".to_owned());
        }
        if in_flight {
            return Err("player relay already in flight".to_owned());
        }
        if live {
            return Err("player relay already established".to_owned());
        }
        let attempt = {
            let mut state = self.st();
            // 发中继请求**不停**前台打洞：中继是兜底手段，不是放弃直连的理由。
            // 旧实现在这里直接 stop()，等于一旦转中继就再也升不回直连——
            // Java 的 keepPunchingAfterRelayBridge 正是为了修这个。
            // 只在 P2P 已成功时才把打洞器收掉（那时已经没必要再打）。
            if state.punch.p2p_done {
                if let Some(puncher) = state.punch.puncher.take() {
                    puncher.stop();
                }
            }
            state.r_attempt += 1;
            state.r_in_flight = true;
            state.r_done = false;
            state.r_attempt
        };
        self.notify_state(Phase::Prelay, ConnStatus::Trying, "", "");
        let client_id = self.st().client_id.clone();
        if let Err(error) = self
            .send_signal("relay_request", json!({"clientId": client_id}), "host")
            .await
        {
            self.guest_relay_fail(attempt, &format!("send relay_request failed: {error}"));
            return Ok(());
        }
        self.net_log("info", "relay_request sent, waiting for dispatch");
        let engine = self.clone();
        let timeout = self.inner.knobs.relay_request_timeout;
        spawn_bg(async move {
            tokio::time::sleep(timeout).await;
            let still = {
                let state = engine.st();
                state.r_in_flight
                    && !state.r_done
                    && state.r_attempt == attempt
                    && state.r_rudp.is_none()
            };
            if still {
                engine.guest_relay_fail(attempt, "relay request timeout (20s)");
            }
        });
        Ok(())
    }

    fn guest_relay_fail(&self, attempt: i64, reason: &str) {
        let (sock, rudp, bridge) = {
            let mut state = self.st();
            if attempt != state.r_attempt || state.r_done {
                return;
            }
            state.r_done = true;
            state.r_in_flight = false;
            (
                state.r_sock.take(),
                state.r_rudp.take(),
                state.r_bridge.take(),
            )
        };
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        drop(sock);
        self.net_log("warn", &format!("player relay failed: {reason}"));
        self.relay_fail_or_auto("voxlink.relay.failed", reason);
    }

    pub(crate) async fn guest_on_relay_declined(&self) {
        let (standby, active) = {
            let state = self.st();
            (state.turn_orchestrator_standby(), state.r_in_flight)
        };
        if standby && !active {
            self.net_log("info", "player relay standby unavailable, turn unchanged");
            return;
        }
        if !active {
            self.net_log("info", "ignore late relay_declined");
            return;
        }
        let attempt = self.st().r_attempt;
        self.guest_relay_fail(attempt, "host or relay peer declined");
    }

    pub(crate) async fn guest_on_relay_notify(&self, from: &str, data: &Value) {
        if !from.is_empty() && from != "host" {
            return;
        }
        let attempt = self.st().r_attempt;
        let relay_ip = sig_str(data, "relayIp");
        let relay_port = sig_int(data, "relayPort");
        if !relay_ip.is_empty() && relay_port > 0 {
            self.sync_turn_mirror();
            let (turn_live, active) = {
                let state = self.st();
                (state.turn_transport_live(), state.r_in_flight)
            };
            if turn_live && !active {
                self.net_log("info", "relay_notify while TURN carrying: standby only");
                return;
            }
            if !active {
                self.net_log("info", "ignore late relay_notify");
                return;
            }
            self.net_log("info", "relay_notify received, punching");
            let engine = self.clone();
            if self.inner.knobs.start_flows {
                spawn_bg(async move {
                    engine
                        .relay_punch_flow(attempt, &relay_ip, relay_port)
                        .await;
                });
            }
            return;
        }
        if sig_bool(data, "connected") {
            self.sync_turn_mirror();
            let turn_live = self.st().turn_transport_live();
            if turn_live {
                self.net_log("info", "player relay standby ready, turn unchanged");
                return;
            }
            let (active, already) = {
                let mut state = self.st();
                let active = state.r_in_flight || state.r_rudp.is_some();
                if active {
                    state.r_connected_hint = true;
                }
                (active, state.r_rudp.is_some())
            };
            if !active {
                self.net_log("info", "ignore late relay_notify(connected)");
                return;
            }
            self.net_log("info", "relay_notify(connected): relay link ready");
            if already {
                let addr = self.relay_bridge_addr();
                if !addr.is_empty() {
                    self.relay_success(attempt, &addr).await;
                }
            }
        }
    }

    fn relay_bridge_addr(&self) -> String {
        let state = self.st();
        if state.r_bridge.is_none() {
            return String::new();
        }
        let port = crate::net::bridge::joiner_port();
        if port > 0 {
            format!("127.0.0.1:{port}")
        } else {
            String::new()
        }
    }

    /// 中继链路就绪收尾。
    async fn relay_success(&self, attempt: i64, address: &str) {
        let client_id = {
            let mut state = self.st();
            if attempt != state.r_attempt || state.r_done {
                return;
            }
            state.r_done = true;
            state.r_in_flight = false;
            state.client_id.clone()
        };
        self.net_log("info", "relay link ready");
        self.notify_state(Phase::Prelay, ConnStatus::Success, address, "");
        let _ = self
            .send_signal("relay_ready", json!({"clientId": client_id}), "host")
            .await;
        // 中继已通**不等于**放弃直连：Java 的 keepPunchingAfterRelayBridge 只取消
        // 连接超时，保留打洞器与周期。Rust 之前在这里直接停掉，成功率因此差一截。
        self.keep_punching_after_relay_bridge();
    }

    /// 中继建桥后保住前台打洞（对齐 Java `UdpPunchEngine.keepPunchingAfterRelayBridge`）。
    ///
    /// 只做三件事：取消连接超时、保留打洞器、按黄金窗口调度复查。
    /// 绝不能在这里 stop() 打洞器——那是"中继一通就彻底放弃直连"，
    /// 而中继是兜底不是终点，能升到直连就该升。
    fn keep_punching_after_relay_bridge(&self) {
        let has_puncher = self.st().punch.puncher.is_some();
        if !has_puncher {
            // 打洞器本来就没了（例如已升级直连），无需保留
            return;
        }
        self.net_log("info", "relay bridged, keep punching in golden window");
        let engine = self.clone();
        spawn_bg(async move {
            // 每 30s 复查一次：还在黄金窗口就继续，超过 6 分钟才真正停。
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let (still_relay, started_at) = {
                    let state = engine.st();
                    (state.r_bridge.is_some(), state.r_bridge_at_ms)
                };
                if !still_relay {
                    // 中继已拆或已升级直连：本任务收工
                    return;
                }
                let elapsed = engine.now_ms() - started_at;
                match crate::relay::golden::phase(elapsed) {
                    crate::relay::golden::GoldenPhase::Strong => {
                        // 0~3min 黄金强打：中继是兜底不是终点，能升直连就该升。
                        // 对齐 Java `beginGoldenPunch` 重新跑前台周期。之前这里只打日志，
                        // 若前台周期已退出，黄金期就是空转。
                        engine.restart_guest_punch_cycle();
                    }
                    crate::relay::golden::GoldenPhase::PlayerRelay => {
                        // 3~6min：玩家中继阶段。对齐 Java GoldenPunch 每 30s 探一次
                        // 玩家中继（`attemptBgPlayerRelay`），这是 TURN 之外的第二条兜底，
                        // 之前 Rust 完全没有。
                        engine.net_log("info", "golden punch: player-relay phase");
                        if engine.io().relay_enabled() {
                            if let Err(error) = engine.use_player_relay().await {
                                engine.net_log(
                                    "info",
                                    &format!("golden punch: player relay probe skipped: {error}"),
                                );
                            }
                        }
                    }
                    crate::relay::golden::GoldenPhase::Stop => {
                        engine.net_log("info", "golden punch window over, stop punching");
                        let puncher = engine.st().punch.puncher.take();
                        if let Some(puncher) = puncher {
                            puncher.stop();
                        }
                        // 顺带停掉多 socket 扇出的额外打洞器（Java endGoldenPunch 同口径）。
                        let extras: Vec<_> = engine.st().guest.extra_punchers.drain().collect();
                        for (_, extra) in extras {
                            extra.puncher.stop();
                        }
                        return;
                    }
                }
            }
        });
    }

    /// 黄金期续跑前台打洞周期（对齐 Java `PunchCycleDirector.beginGoldenPunch`）。
    ///
    /// 只在"当前没有活跃周期"时重启，避免把正在跑的周期打断重置。
    /// 保留原 offer 与 generation，复用同一套多 socket / 逐级升级 / 反向打洞能力。
    fn restart_guest_punch_cycle(&self) {
        let (should, gen, offer) = {
            let state = self.st();
            let live = state.punch.puncher.is_some();
            let ready = state.guest.active && !state.punch.p2p_done && !state.is_host;
            (
                ready && !live,
                state.conn_timeout_gen,
                state.guest.last_offer.clone(),
            )
        };
        if !should {
            return;
        }
        let offer = match offer {
            Some(offer) => offer,
            None => return,
        };
        self.net_log("info", "golden punch: restart foreground punch cycle");
        let engine = self.clone();
        spawn_bg(async move {
            engine.guest_punch_flow(gen, offer, "host").await;
        });
    }

    /// 对中继者打洞 → rudp → 本地桥 → success → relay_ready。
    async fn relay_punch_flow(&self, attempt: i64, relay_ip: &str, relay_port: i32) {
        let sock = {
            let mut state = self.st();
            if state.r_done || attempt != state.r_attempt || !state.bound {
                return;
            }
            if state.punch.p2p_done
                || state.r_rudp.is_some()
                || state.r_bridge.is_some()
                || state.r_punch_live_attempt == attempt
            {
                drop(state);
                self.net_log(
                    "warn",
                    "relay tunnel building/established, ignore duplicate",
                );
                return;
            }
            state.r_punch_live_attempt = attempt;
            let reusable = state
                .punch
                .punch_sock
                .clone()
                .filter(|_| state.punch.rudp.is_none() && state.punch.puncher.is_none());
            match reusable {
                Some(sock) => Some(sock),
                None => punch_listen(0).ok(),
            }
        };
        let Some(sock) = sock else {
            self.guest_relay_fail(attempt, "relay socket create failed");
            return;
        };
        let Ok(target) = format!("{relay_ip}:{relay_port}").parse::<SocketAddr>() else {
            self.guest_relay_fail(attempt, "relay address unparsable");
            return;
        };
        let puncher = Puncher::new_puncher(Some(sock.clone()), None, None, None);
        puncher.set_target(target);
        // 端口预测扇出（对齐 Java relayParams + joinerMultiPortRange）：
        // 中继节点侧端口同样会漂移，只打单一端口等于把成功率压到 1/N。
        let sweep = crate::punch_profile::punch_profile_now().joiner_multi_port_range;
        let outcome = puncher
            .punch_prediction(i32::from(target.port()), sweep, true)
            .await;
        if !outcome.success() {
            self.guest_relay_fail(attempt, "relay punch failed");
            return;
        }
        let (win_conn, actual) = puncher.win();
        let win_sock = win_conn.unwrap_or_else(|| sock.clone());
        let Some(actual) = actual else {
            self.guest_relay_fail(attempt, "relay punch without peer addr");
            return;
        };
        let rc = RudpConn::new(win_sock, Some(actual));
        {
            let engine = self.clone();
            rc.set_on_restart(Some(Arc::new(move || {
                let engine = engine.clone();
                engine.guest_ice_restart();
            })));
        }
        if self.try_carrier_swap(&rc).await {
            let mut state = self.st();
            if state.r_punch_live_attempt == attempt {
                state.r_punch_live_attempt = 0;
            }
            return;
        }
        rc.start();
        let down_engine = self.clone();
        let down: crate::net::bridge::DownCb = Arc::new(move || {
            let engine = down_engine.clone();
            spawn_bg(async move { engine.relay_bridge_down().await });
        });
        self.arm_carrier_rebuild_hook();
        crate::net::bridge::set_host_resident_capable(host_supports_cap(
            self.io().snapshot_room().as_ref(),
            crate::transport::RESIDENT_BRIDGE_CAPABILITY,
        ));
        let bridge = match crate::net::bridge::start_guest_bridge(rc.clone(), Some(down)).await {
            Ok((address, bridge)) => {
                let accepted = {
                    let mut state = self.st();
                    let accepted = !(state.r_done || attempt != state.r_attempt || !state.bound);
                    if accepted {
                        state.r_sock = Some(sock.clone());
                        state.r_rudp = Some(rc.clone());
                        state.r_bridge = Some(bridge);
                        state.r_punch_live_attempt = 0;
                        // 黄金打洞窗口起点：从这里开始 6 分钟内前台仍继续打，
                        // 一旦打通就换到直连（Java GoldenPunch 同款）。
                        state.r_bridge_at_ms = self.now_ms();
                    }
                    accepted
                };
                if !accepted {
                    let _ = rc.close();
                    return;
                }
                address.to_string()
            }
            Err(error) => {
                self.guest_relay_fail(attempt, &format!("relay local bridge failed: {error}"));
                return;
            }
        };
        self.net_log("info", "relay tunnel established");
        crate::net::bridge::start_joiner_journal();
        let engine = self.clone();
        spawn_bg(async move { engine.arm_relay_verify_watchdog(false).await });
        self.relay_success(attempt, &bridge).await;
    }

    /// 中继桥拆除。
    pub async fn relay_bridge_down(&self) {
        let (rudp, bridge) = {
            let mut state = self.st();
            state.r_in_flight = false;
            state.r_done = false;
            (state.r_rudp.take(), state.r_bridge.take())
        };
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        self.notify_state(Phase::Prelay, ConnStatus::Trying, "", "link_lost");
        self.auto_relay_failover_or_end("voxlink.relay.failed", "relay tunnel down")
            .await;
    }

    fn stop_player_relay(&self) {
        let (sock, rudp, bridge) = {
            let mut state = self.st();
            state.r_in_flight = false;
            (
                state.r_sock.take(),
                state.r_rudp.take(),
                state.r_bridge.take(),
            )
        };
        if let Some(rc) = rudp {
            let _ = rc.close();
        }
        if let Some(bridge) = bridge {
            bridge.stop();
        }
        drop(sock);
    }

    /// 作为中继节点：收到 relay_setup。
    pub async fn guest_on_relay_setup(&self, _from: &str, data: &Value) {
        if sig_bool(data, "crossRoom") {
            self.guest_cross_room_relay_setup(data).await;
            return;
        }
        if !self.io().relay_enabled() {
            self.net_log("info", "relay disabled, decline relay_setup");
            let _ = self.send_signal("relay_declined", json!({}), "host").await;
            return;
        }
        let target_client_id = sig_str(data, "targetClientId");
        let target_ip = sig_str(data, "targetIp");
        let target_port = sig_int(data, "targetPort");
        let host_rudp = self.st().punch.rudp.clone();
        let host_room = self.io().snapshot_room();
        let Some(host_rudp) = host_rudp else {
            let _ = self.send_signal("relay_declined", json!({}), "host").await;
            return;
        };
        if !host_rudp.is_connected() || !host_rudp.is_mux_enabled() {
            if !host_supports_cap(host_room.as_ref(), RELAY_MUX_CAPABILITY) {
                self.net_log(
                    "info",
                    "host lacks relayMuxV1, decline relay_setup (v1 retired)",
                );
            } else {
                self.net_log(
                    "warn",
                    "local transport to host not muxed, decline relay_setup",
                );
            }
            let _ = self.send_signal("relay_declined", json!({}), "host").await;
            return;
        }
        let Ok(target) = format!("{target_ip}:{target_port}").parse::<SocketAddr>() else {
            self.net_log("warn", "relay_setup target invalid, declined");
            let _ = self.send_signal("relay_declined", json!({}), "host").await;
            return;
        };
        self.net_log("info", "acting as relay node");
        let engine = self.clone();
        let bridge_log: crate::net::LogFn = Arc::new(|level: &str, msg: &str| {
            tracing::debug!(target: "voxlink::relay", level, msg);
        });
        if self.inner.knobs.start_flows {
            spawn_bg(async move {
                let sock = match punch_listen(0) {
                    Ok(sock) => sock,
                    Err(_) => {
                        let _ = engine
                            .send_signal("relay_declined", json!({}), "host")
                            .await;
                        return;
                    }
                };
                let puncher = Puncher::new_puncher(Some(sock.clone()), None, None, None);
                puncher.set_target(target);
                // 中继节点对 target 也做端口扇出（同 guest 侧口径）
                let sweep = crate::punch_profile::punch_profile_now().joiner_multi_port_range;
                let outcome = puncher
                    .punch_prediction(i32::from(target.port()), sweep, true)
                    .await;
                if !outcome.success() {
                    engine.net_log("warn", "relay node punch to target failed");
                    let _ = engine
                        .send_signal("relay_declined", json!({}), "host")
                        .await;
                    return;
                }
                let (win_conn, actual) = puncher.win();
                let win_sock = win_conn.unwrap_or(sock);
                let rc = RudpConn::new(win_sock, actual);
                rc.start();
                let mux_chan = allocate_relay_mux_chan();
                if mux_chan == 0 {
                    // 通道号耗尽（房间已有 7 条被中继会话）：诚实拒绝这次中继，
                    // 绝不覆盖别人正在用的通道。已建好的传输要收尾，避免泄漏。
                    engine.net_log(
                        "warn",
                        "[Relay] no free mux channel (7 in use), refuse new relayed session",
                    );
                    let _ = rc.close();
                    return;
                }
                let peer_id = if target_client_id.is_empty() {
                    "sym".to_owned()
                } else {
                    target_client_id.clone()
                };
                let relay_key = format!("muxrelay-{mux_chan}-{peer_id}");
                let relay_bridge = crate::net::bridge::relay_bridge(Some(bridge_log.clone()));
                let leg_a = crate::net::bridge::RelayLeg::of(
                    crate::net::bridge::BridgeStream::mux(host_rudp.clone(), mux_chan),
                );
                let leg_b = crate::net::bridge::RelayLeg::of(
                    crate::net::bridge::BridgeStream::whole(rc.clone()),
                );
                relay_bridge.start_relay(
                    &relay_key,
                    &format!("host-chan{mux_chan}"),
                    &peer_id,
                    leg_a,
                    leg_b,
                );
                if let Err(error) = engine
                    .send_signal(
                        "relay_accept",
                        json!({"forClientId": peer_id, "chan": mux_chan}),
                        "host",
                    )
                    .await
                {
                    engine.net_log("warn", &format!("send relay_accept failed: {error}"));
                }
                engine.net_log("info", "relay bridge established");
            });
        }
    }

    /// 跨房 relay_setup：候选者建立两条专用腿并桥接。
    pub async fn guest_cross_room_relay_setup(&self, data: &Value) {
        if !self.io().relay_enabled() {
            self.net_log("info", "relay disabled, decline cross-room relay_setup");
            let reply_to = if sig_str(data, "replyHostId").is_empty() {
                "host".to_owned()
            } else {
                sig_str(data, "replyHostId")
            };
            let _ = self
                .send_signal("relay_declined", json!({}), &reply_to)
                .await;
            return;
        }
        let host_ip = sig_str(data, "hostIp");
        let host_port = sig_int(data, "hostPort");
        let target_ip = sig_str(data, "targetIp");
        let target_port = sig_int(data, "targetPort");
        if parse_ip_port(&host_ip, host_port).is_none() {
            self.net_log("warn", "[Relay] cross-room declined: host address invalid");
            return;
        }
        if parse_ip_port(&target_ip, target_port).is_none() {
            self.net_log(
                "warn",
                "[Relay] cross-room declined: target address invalid",
            );
            return;
        }
        if !self.inner.knobs.start_flows {
            return;
        }
        let dispatcher = self.global_dispatcher();
        let factory = Arc::new(EngineRelayStreamFactory);
        let bridge = crate::relay::RelayBridge::new();
        match dispatcher
            .handle_cross_room_setup(data, true, true, factory, &bridge)
            .await
        {
            Ok(_) => {
                lock(&self.inner.relay_bridges).push(Arc::clone(&bridge));
                self.net_log("info", "[Relay] cross-room relay bridge established");
            }
            Err(error) => {
                bridge.stop_all();
                self.net_log("warn", &format!("[Relay] cross-room declined: {error}"));
            }
        }
    }

    // ---- TCP 打洞（SimOpen） ----

    /// guest 侧邀约：本端锥形、cycle≥1 且未连通时发 tcp_punch_info。
    pub fn try_tcp_hole_punch(&self, cycle: i32, local_nat: NatClass, my_mapped_ip: &str) {
        if cycle < 1 || local_nat != NatClass::Cone || my_mapped_ip.is_empty() {
            return;
        }
        let (code, is_host) = {
            let mut state = self.st();
            if state.tcp_punch_in_flight || state.punch.p2p_done {
                return;
            }
            state.tcp_punch_in_flight = true;
            state.tcp_punch_token += 1;
            (state.code.clone(), state.is_host)
        };
        if is_host || code.is_empty() {
            self.st().tcp_punch_in_flight = false;
            return;
        }
        let port = match tcp_select_punch_port() {
            Some(port) => port,
            None => {
                self.st().tcp_punch_in_flight = false;
                return;
            }
        };
        let token = self.st().tcp_punch_token;
        let engine = self.clone();
        let watchdog = self.inner.knobs.tcp_punch_watchdog;
        spawn_bg(async move {
            tokio::time::sleep(watchdog).await;
            let mut state = engine.st();
            if state.tcp_punch_token == token {
                state.tcp_punch_in_flight = false;
            }
        });
        self.signal_quiet(
            "tcp_punch_info",
            json!({"tcpPunchIp": my_mapped_ip, "tcpPunchPort": port}),
            "host",
        );
        self.net_log("info", &format!("TCP punch invite sent (port {port})"));
    }

    /// host 收邀约：本端锥形才参与；回 go 并同时互连。
    pub async fn host_on_tcp_punch_info(&self, from: &str, data: &Value) {
        let port = sig_int(data, "tcpPunchPort");
        let joiner_ip = sig_str(data, "tcpPunchIp");
        if port <= 0 || port > 65535 || joiner_ip.is_empty() {
            return;
        }
        if self.p2p_peer_connected() {
            self.net_log("info", "direct established, ignore tcp_punch_info");
            return;
        }
        if self.st().host_nat_class != NatClass::Cone {
            return;
        }
        let _ = self
            .send_signal("tcp_punch_go", json!({"tcpPunchPort": port}), from)
            .await;
        let engine = self.clone();
        let from_owned = from.to_owned();
        if self.inner.knobs.start_flows {
            spawn_bg(async move {
                let conn = tcp_punch_connect(&joiner_ip, port, 5, {
                    let engine = engine.clone();
                    move || engine.p2p_peer_connected()
                })
                .await
                .or_else(|| None);
                if let Some(conn) = conn {
                    if let Err(error) = engine.on_tcp_punch_socket(conn, true, &from_owned).await {
                        engine.net_log("warn", &format!("TCP punch bridge failed: {error}"));
                    }
                }
            });
        }
        self.net_log("info", "TCP punch: go sent, opening simultaneously");
    }

    /// guest 收 go：connect host 映射地址（1 次）败转 listen。
    pub async fn guest_on_tcp_punch_go(&self, data: &Value) {
        let port = sig_int(data, "tcpPunchPort");
        let (in_flight, host_mapped, done) = {
            let state = self.st();
            (
                state.tcp_punch_in_flight,
                state.guest.mapped.clone(),
                state.punch.p2p_done,
            )
        };
        if !in_flight || done || port <= 0 {
            return;
        }
        let Some(host_mapped) = host_mapped else {
            return;
        };
        let engine = self.clone();
        if self.inner.knobs.start_flows {
            spawn_bg(async move {
                let conn = tcp_punch_connect(&host_mapped.ip, port, 1, {
                    let engine = engine.clone();
                    move || engine.st().punch.p2p_done
                })
                .await
                .or_else(|| None);
                if let Some(conn) = conn {
                    if let Err(error) = engine.on_tcp_punch_socket(conn, false, "").await {
                        engine.net_log("warn", &format!("TCP punch bridge failed: {error}"));
                    }
                }
            });
        }
        self.net_log("info", "TCP punch: opening simultaneously");
    }

    /// 赢 socket 桥接：host 直连本地 MC；guest 起本地代理监听。
    async fn on_tcp_punch_socket(
        &self,
        conn: tokio::net::TcpStream,
        is_host: bool,
        peer_id: &str,
    ) -> Result<(), String> {
        if !self.session_alive() {
            return Err("session stopped".to_owned());
        }
        if is_host {
            let mc_port = self.st().host_port;
            if mc_port <= 0 {
                return Err("invalid host port".to_owned());
            }
            let local = tokio::time::timeout(
                Duration::from_millis(crate::engine::BRIDGE_DIAL_TIMEOUT_MS),
                tokio::net::TcpStream::connect(("127.0.0.1", mc_port as u16)),
            )
            .await
            .map_err(|_| "local MC dial timeout".to_owned())?
            .map_err(|error| error.to_string())?;
            let id = TcpPunchLink::next_id();
            let remote = Arc::new(conn);
            let local = Arc::new(local);
            {
                let mut state = self.st();
                state.h_tcp_links.push(TcpPunchLink {
                    id,
                    remote: remote.clone(),
                    local: local.clone(),
                });
            }
            let engine = self.clone();
            spawn_bg(async move {
                pump_tcp_pair(remote, local).await;
                let mut state = engine.st();
                state.h_tcp_links.retain(|link| link.id != id);
            });
            self.net_log("info", "TCP punch succeeded, host bridge up");
            let _ = peer_id;
            return Ok(());
        }
        if self.st().punch.p2p_done {
            return Ok(());
        }
        let Ok(listener) = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await else {
            return Ok(());
        };
        let Ok(address) = listener.local_addr() else {
            return Ok(());
        };
        let accepted = {
            let mut state = self.st();
            let accepted = !(state.punch.p2p_done || !state.bound);
            if accepted {
                state.punch.p2p_done = true;
                state.punch.tcp_listener = Some(Arc::new(listener));
                state.punch.tcp_conn = Some(Arc::new(conn));
            }
            accepted
        };
        if !accepted {
            return Ok(());
        }
        let engine = self.clone();
        spawn_bg(async move {
            let Some(listener) = engine.st().punch.tcp_listener.clone() else {
                return;
            };
            let Ok((mc_conn, _)) = listener.accept().await else {
                return;
            };
            let Some(remote) = engine.st().punch.tcp_conn.clone() else {
                return;
            };
            pump_tcp_pair(Arc::new(mc_conn), remote).await;
            if engine.st().punch.tcp_conn.is_none() {
                return;
            }
            engine.guest_bridge_down().await;
        });
        self.net_log("info", "TCP punch succeeded, local bridge up");
        let _ = self.send_signal("connected", json!({}), "host").await;
        self.notify_state(Phase::P2p, ConnStatus::Success, &address.to_string(), "tcp");
        Ok(())
    }

    // ---- 直连波次（conn_wave） ----

    fn store_guest_host_local_ip(&self, ip: &str, only_if_empty: bool, src: &str) {
        if ip.is_empty() {
            return;
        }
        let stored = {
            let mut state = self.st();
            if only_if_empty && !state.guest.host_local_ip.is_empty() {
                false
            } else {
                state.guest.host_local_ip = ip.to_owned();
                true
            }
        };
        if stored {
            self.net_log("info", &format!("host LAN IP received ({src})"));
        }
    }

    fn refresh_guest_same_cgnat(&self) {
        let changed = {
            let mut state = self.st();
            let host = state
                .guest
                .mapped
                .as_ref()
                .map(|m| m.ip.clone())
                .unwrap_or_default();
            if !state.guest.my_mapped_ip.is_empty()
                && !host.is_empty()
                && state.guest.my_mapped_ip == host
                && !state.guest.same_cgnat
            {
                state.guest.same_cgnat = true;
                true
            } else {
                false
            }
        };
        if changed {
            self.net_log(
                "warn",
                "[HolePunchOffer] same public IP: both behind same CGNAT, P2P unlikely",
            );
        }
    }

    /// 首轮完整扫描完成打点（对齐 Java `UdpHolePuncher.onFirstSweepDone`）。
    ///
    /// 判据：打洞已推进到 profile 的最宽扫描档，说明"该扫的都扫过了"，
    /// v2 的 coverage 判据才有意义。之前这个时刻永远是 0，v2 第三条判据从不成立。
    fn note_first_sweep_done(&self) {
        let already = self.st().guest.first_sweep_done_ms;
        if already > 0 {
            return;
        }
        let reached_widest = {
            let profile = crate::punch_profile::punch_profile_now();
            let state = self.st();
            if !state.guest.active || state.punch.p2p_done {
                false
            } else {
                let cycles = state.guest.cycle as i32;
                let idx = cycles / profile.cycles_per_range.max(1);
                idx + 1 >= profile.progressive_ranges.len() as i32
            }
        };
        if reached_widest {
            // 必须用单调钟：director 侧 TriggerInput.now_ms 取的是 relay::auto::mono_ms()，
            // 这里若写墙钟（system_now_ms ≈ 1.7e12），两者相减恒为负，
            // COVERAGE 判据(now - first_sweep_done_ms >= 5000)就永远不会成立。
            let now = crate::relay::auto::mono_ms();
            self.st().guest.first_sweep_done_ms = now;
            self.net_log("info", "[Punch] first full sweep done");
        }
    }

    /// 同公网 IP 时做一次回环自探测（对齐 Java `RelayOrchestrator.maybeRunSelfLoopback`）。
    ///
    /// 拿现有打洞 socket 往**自己的公网映射地址**发一个探测包：
    ///   - 收得到 → 说明这个公网地址能把包绕回自己，同 IP 场景值得继续打；
    ///   - 收不到 → 同 IP 且回环不通，基本判定 P2P 无望，让 v2 触发提前切中继
    ///     （Java 那里是把同 IP 场景从 30s 等到 1.5s 的关键）。
    ///
    /// 只在"同公网 IP"时跑，且一辈子只跑一次。有歧义（无 socket / 无映射 /
    /// 发送失败）一律当"能通"，不误切。
    fn maybe_probe_self_loopback(&self) {
        let (need, sock, target, already) = {
            let state = self.st();
            let already = state.guest.self_loopback_done;
            let need = state.guest.same_cgnat || state.guest.same_ip_unreachable;
            (
                need,
                state.punch.punch_sock.clone(),
                state.guest.my_mapped_socket_addr(),
                already,
            )
        };
        if already || !need {
            return;
        }
        let (Some(sock), Some(target)) = (sock, target) else {
            return;
        };
        {
            let mut state = self.st();
            if state.guest.self_loopback_done {
                return;
            }
            state.guest.self_loopback_done = true;
        }
        let engine = self.clone();
        spawn_bg(async move {
            // 300ms 窗口（Java 同值）：发一拍、收到即"能回环"
            let reachable = tokio::time::timeout(std::time::Duration::from_millis(300), async {
                let _ = sock.send_to(b"voxlink-loopback", target).await;
                let mut buf = [0u8; 64];
                sock.recv_from(&mut buf).await.is_ok()
            })
            .await
            .unwrap_or(false);
            if !reachable {
                let mut state = engine.st();
                // 只有确实同 IP 才敢下"打不通"的结论
                if state.guest.same_cgnat {
                    state.guest.same_ip_unreachable = true;
                    drop(state);
                    engine.net_log(
                        "warn",
                        "[AutoRelay] same public IP and loopback unreachable, allow early relay",
                    );
                }
            }
        });
    }

    /// 一轮波次用的目标快照。
    fn guest_direct_targets(&self) -> DirectTargets {
        let state = self.st();
        let host_local_ip = state.guest.host_local_ip.clone();
        let same_cgnat = state.guest.same_cgnat;
        let host_ip = state.host_ip.clone();
        let host_connect_port = state.host_port;
        let host_mapped = state.guest.mapped.clone();
        let my_mapped_ip = state.guest.my_mapped_ip.clone();
        let my_mapped_port = state.guest.my_mapped_port;
        let host_ipv6 = state
            .guest
            .offer
            .as_ref()
            .map(|offer| sig_str(offer, "hostIpv6"))
            .unwrap_or_default();
        let mc_port = state
            .room
            .as_ref()
            .and_then(|room| room.get("hostPort").and_then(Value::as_i64))
            .map(|value| value as i32)
            .filter(|value| *value > 0)
            .unwrap_or(host_connect_port);
        DirectTargets {
            host_local_ip,
            same_cgnat,
            host_ip,
            host_connect_port,
            mc_port,
            host_mapped_ip: host_mapped
                .as_ref()
                .map(|m| m.ip.clone())
                .unwrap_or_default(),
            host_mapped_port: host_mapped.as_ref().map(|m| m.port).unwrap_or(0),
            my_mapped_ip,
            my_mapped_port,
            host_ipv6,
        }
    }

    /// Wave1：直连尝试（与 UDP 打洞并行提交）。
    pub async fn guest_wave1_direct(&self, gen: u64) {
        self.net_log("info", &format!("[Connection] Wave 1: start gen={gen}"));
        let cached_candidates = {
            let guard = lock(&LOCAL_IP_CANDIDATES_CACHE);
            if !guard.0.is_empty() && crate::relay::system_now_ms() - guard.1 < 30_000 {
                Some(guard.0.clone())
            } else {
                None
            }
        };
        let candidates = match cached_candidates {
            Some(candidates) => candidates,
            None => tokio::time::timeout(
                Duration::from_secs(2),
                tokio::task::spawn_blocking(local_ipv4_candidates_cached),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        };
        self.net_log(
            "info",
            &format!(
                "[Connection] Wave 1: IPv4 candidates ready count={}",
                candidates.len()
            ),
        );
        self.net_log("info", "[Connection] Wave 1: reading targets");
        let targets = self.guest_direct_targets();
        self.net_log("info", "[Connection] Wave 1: targets read");
        let same_lan = is_same_lan_among(&targets.host_local_ip, &candidates);
        self.net_log(
            "info",
            &format!(
                "[Connection] Wave 1: targets (hostLocalIpPresent={}, sameCgnat={}, sameLan={same_lan})",
                !targets.host_local_ip.is_empty(),
                targets.same_cgnat
            ),
        );
        let mut handshakes: Vec<(String, String, i32, Option<(String, i32)>)> = Vec::new();
        if !targets.host_local_ip.is_empty() && (same_lan || targets.same_cgnat) {
            let reason = if same_lan {
                "LAN"
            } else {
                "CGNAT same public IP"
            };
            self.net_log(
                "info",
                &format!("[Connection] Wave 1: detected {reason}, try direct"),
            );
            let blacklist = if same_lan { None } else { None };
            handshakes.push((
                format!("Wave 1: {reason} direct won"),
                targets.host_local_ip.clone(),
                targets.host_connect_port,
                blacklist,
            ));
            if targets.same_cgnat
                && !same_lan
                && targets.mc_port > 0
                && targets.mc_port != targets.host_connect_port
            {
                self.net_log(
                    "info",
                    "[Connection] Wave 1: CGNAT also try localIp MC port",
                );
                handshakes.push((
                    "Wave 1: CGNAT localIp MC port won".to_owned(),
                    targets.host_local_ip.clone(),
                    targets.mc_port,
                    None,
                ));
            }
        }
        if !targets.host_ipv6.is_empty() && verify_ipv6_connectivity() {
            handshakes.push((
                "Wave 1: IPv6 direct won".to_owned(),
                targets.host_ipv6.clone(),
                targets.host_connect_port,
                None,
            ));
        }
        if handshakes.is_empty() {
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.guest_wave2_direct(gen).await;
            return;
        }
        self.settle_waves(gen, handshakes, &targets).await;
        if self.st().punch.p2p_done {
            return;
        }
        self.guest_wave2_direct(gen).await;
    }

    /// Wave2：TCP 打洞、SimOpen、IPv4/IPv6 直连。
    pub async fn guest_wave2_direct(&self, gen: u64) {
        let targets = self.guest_direct_targets();
        let (round, local_nat) = {
            let state = self.st();
            (state.guest.retry_round, state.guest.local_nat)
        };
        self.try_tcp_hole_punch(round, local_nat, &targets.my_mapped_ip);

        let mut handshakes: Vec<(String, String, i32, Option<(String, i32)>)> = Vec::new();
        if !targets.host_mapped_ip.is_empty() && targets.host_mapped_port > 0 {
            if !targets.my_mapped_ip.is_empty() && targets.my_mapped_port > 0 {
                self.signal_quiet(
                    "tcp_simopen_request",
                    json!({
                        "joinerMappedIp": targets.my_mapped_ip,
                        "joinerMappedPort": targets.my_mapped_port,
                    }),
                    "host",
                );
                self.net_log(
                    "info",
                    "[Connection] Wave 2: send tcp_simopen_request to host",
                );
            }
            let tcp_target_port = if targets.host_connect_port > 0 {
                targets.host_connect_port
            } else {
                targets.host_mapped_port
            };
            handshakes.push((
                "Wave 2: SimOpen won".to_owned(),
                targets.host_mapped_ip.clone(),
                tcp_target_port,
                None,
            ));
            handshakes.push((
                "Wave 2: mapped IPv4 direct won".to_owned(),
                targets.host_mapped_ip.clone(),
                tcp_target_port,
                None,
            ));
        }
        if !targets.host_ip.is_empty() {
            handshakes.push((
                "Wave 2: IPv4 direct won".to_owned(),
                targets.host_ip.clone(),
                targets.host_connect_port,
                Some((targets.host_ip.clone(), targets.host_connect_port)),
            ));
        }
        if targets.same_cgnat && !targets.host_local_ip.is_empty() {
            self.net_log(
                "info",
                "[Connection] Wave 2: CGNAT scenario try hostLocalIp",
            );
            handshakes.push((
                "Wave 2: CGNAT localIp won".to_owned(),
                targets.host_local_ip.clone(),
                targets.host_connect_port,
                None,
            ));
            if targets.mc_port > 0 && targets.mc_port != targets.host_connect_port {
                handshakes.push((
                    "Wave 2: CGNAT MC port won".to_owned(),
                    targets.host_local_ip.clone(),
                    targets.mc_port,
                    None,
                ));
            }
        }
        if !targets.host_ipv6.is_empty() && verify_ipv6_connectivity() {
            handshakes.push((
                "Wave 2: IPv6 won".to_owned(),
                targets.host_ipv6.clone(),
                targets.host_connect_port,
                None,
            ));
        }
        if handshakes.is_empty() {
            self.net_log("info", "[Connection] Wave 2: no TCP fallback, next cycle");
            return;
        }
        self.settle_waves(gen, handshakes, &targets).await;
    }

    /// 波次收口：拨通即建桥（并行），上限 wave_settle_wait。
    async fn settle_waves(
        &self,
        gen: u64,
        handshakes: Vec<(String, String, i32, Option<(String, i32)>)>,
        targets: &DirectTargets,
    ) {
        let limit = self.inner.knobs.wave_settle_wait;
        let mut tasks = Vec::new();
        for (label, host, port, blacklist) in handshakes {
            if port <= 0 {
                continue;
            }
            let engine = self.clone();
            let settle = targets.clone();
            let task = tokio::spawn(async move {
                let ok = tcp_probe(&host, port, engine.inner.knobs.direct_dial_timeout).await;
                if ok {
                    if engine.gen_valid(gen) && !engine.st().punch.p2p_done {
                        engine.net_log("info", &format!("[Connection] {label}"));
                        engine.guest_connect_via_bridge(&host, port).await;
                    }
                } else if let Some((ip, p)) = blacklist {
                    if engine.gen_valid(gen) {
                        engine.record_direct_failure(&ip, p);
                    }
                }
                let _ = settle;
            });
            tasks.push(task);
        }
        let _ = tokio::time::timeout(limit, async {
            for task in tasks {
                let _ = task.await;
            }
        })
        .await;
    }

    /// 直连胜出后的建桥：确认房主可达 → 本地 127.0.0.1 随机口 → 每条 MC 会话现拨一条房主连接。
    ///
    /// 对齐模组 P2PBridge 的直连 joiner 行为：**每条本地 MC 连接现开一条到房主 TCP 桥的连接**，
    /// 不在房间建立时预拨一条闲置连接池着。房主 TCP 桥一 accept 就会去连本地 MC 服务器，
    /// 预拨连接闲置久了会被 MC 握手超时/清理打断，等玩家点「加入」时拿到的是一条死连接。
    /// 列表 ping 仍在本地应答，不碰房主连接。
    pub(crate) async fn guest_connect_via_bridge(&self, host: &str, port: i32) {
        if port <= 0 || host.is_empty() {
            return;
        }
        if self.st().punch.p2p_done {
            return;
        }
        // 可达性确认：拿到后立刻丢弃，绝不当成后续登录会话的池化连接。
        let Some(probe_conn) =
            direct_dial_with_retry(host, port, self.inner.knobs.direct_dial_timeout).await
        else {
            // 直连失败直接拉黑 5 分钟并清 UDP 计数（Go recordDirectFailure）
            if let Some(addr) = parse_ip_port(host, port) {
                crate::address_blacklist::observe_blacklisted_target(&addr);
                crate::address_blacklist::address_blacklist().record_direct_failure(&addr);
            }
            self.net_log(
                "warn",
                "direct probe ok but bridge dial failed, keep punching",
            );
            return;
        };
        drop(probe_conn);
        // 接管粘性端口前必须等在跑的 MC 登录会话收尾，再停掉旧常驻桥（UDP/TURN），
        // 否则要么端口被旧监听占着换成了新端口，要么把玩家正在玩的会话掐断。
        let _session_guard = crate::net::bridge::joiner_session_lock().lock().await;
        crate::net::bridge::stop_resident_guest_bridge();
        let preferred = crate::net::bridge::sticky_guest_port();
        let listener = if preferred != 0 {
            let mut bound = None;
            for attempt in 0..40 {
                match tokio::net::TcpListener::bind(("127.0.0.1", preferred)).await {
                    Ok(listener) => {
                        bound = Some(listener);
                        break;
                    }
                    Err(_) if attempt < 39 => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(_) => {}
                }
            }
            match bound {
                Some(listener) => listener,
                None => match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                    Ok(listener) => listener,
                    Err(_) => {
                        self.net_log("warn", "direct local bridge listener create failed");
                        return;
                    }
                },
            }
        } else {
            match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                Ok(listener) => listener,
                Err(_) => {
                    self.net_log("warn", "direct local bridge listener create failed");
                    return;
                }
            }
        };
        let Ok(address) = listener.local_addr() else {
            return;
        };
        crate::net::bridge::remember_guest_port(address.port());
        let listener = Arc::new(listener);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let accepted = {
            let mut state = self.st();
            let accepted = !(state.punch.p2p_done || !state.bound);
            if accepted {
                state.punch.p2p_done = true;
                state.punch.tcp_listener = Some(Arc::clone(&listener));
                state.punch.tcp_conn = None;
                // 顶掉可能残留的旧监听停止信号（旧任务随之退出，端口释放）。
                if let Some(old_stop) = state.punch.tcp_bridge_stop.replace(stop_tx) {
                    drop(old_stop);
                }
                if let Some(puncher) = state.punch.puncher.take() {
                    puncher.cancel();
                }
            }
            accepted
        };
        if !accepted {
            return;
        }
        let engine = self.clone();
        let direct_host = host.to_owned();
        spawn_bg(async move {
            let mut stop_rx = stop_rx;
            loop {
                let accepted = tokio::select! {
                    _ = &mut stop_rx => None,
                    result = listener.accept() => result.ok(),
                };
                let Some((mc, _)) = accepted else {
                    return;
                };
                let _ = mc.set_nodelay(true);
                let engine = engine.clone();
                let direct_host = direct_host.clone();
                tokio::spawn(async move {
                    let mut mc = mc;
                    // 真实 MC 客户端：先 status ping，再登录。ping 必须在本地应答，
                    // 否则一条一次性的直连腿会被 ping 白白吃掉（玩家永远进不去）。
                    match crate::net::mc_status::peek_handshake(&mut mc).await {
                        crate::net::mc_status::Probe::Handshake {
                            protocol,
                            next_state: 1,
                            ..
                        } => {
                            engine.net_log("info", "本地应答服务器列表 ping（直连桥，不消耗腿）");
                            crate::net::mc_status::answer_status(&mut mc, protocol).await;
                        }
                        crate::net::mc_status::Probe::Legacy => {
                            crate::net::mc_status::answer_legacy(&mut mc).await;
                        }
                        crate::net::mc_status::Probe::Handshake {
                            next_state, raw, ..
                        } => {
                            engine.net_log(
                                "info",
                                &format!("MC 登录连接到达（直连桥，next_state={next_state}），现拨房主连接"),
                            );
                            let _session = crate::net::bridge::joiner_session_lock().lock().await;
                            let Some(conn) = direct_dial_with_retry(
                                &direct_host,
                                port,
                                engine.inner.knobs.direct_dial_timeout,
                            )
                            .await
                            else {
                                engine.net_log("warn", "直连腿重建失败，本条连接断开（请重试）");
                                return;
                            };
                            let _ = conn.set_nodelay(true);
                            pump_tcp_pair_prefixed(Arc::new(mc), Arc::new(conn), raw).await;
                            engine.net_log("info", "MC 连接结束，直连桥保持常驻等待下一条连接");
                        }
                        crate::net::mc_status::Probe::Unknown { buffered } => {
                            let Some(conn) = direct_dial_with_retry(
                                &direct_host,
                                port,
                                engine.inner.knobs.direct_dial_timeout,
                            )
                            .await
                            else {
                                return;
                            };
                            pump_tcp_pair_prefixed(Arc::new(mc), Arc::new(conn), buffered).await;
                        }
                    }
                });
            }
        });
        self.net_log("info", "direct connection established");
        self.notify_state(
            Phase::P2p,
            ConnStatus::Success,
            &address.to_string(),
            "ipv4_direct",
        );
    }

    fn record_direct_failure(&self, _host: &str, _port: i32) {
        // 观察式黑名单：迁移期只留痕，不改造地址黑名单模块行为。
    }

    /// 打洞进行中收到新 mapped 且带内网 IP 时的即时补连。
    fn guest_cgnat_direct_on_mapped(&self) {
        let (cycle_active, same_cgnat, done, gen, ip) = {
            let state = self.st();
            (
                state.guest.active,
                state.guest.same_cgnat,
                state.punch.p2p_done,
                state.guest.cycle,
                state.guest.host_local_ip.clone(),
            )
        };
        if !cycle_active || !same_cgnat || done || ip.is_empty() {
            return;
        }
        let targets = self.guest_direct_targets();
        self.net_log(
            "info",
            "[handleHolepunchMapped] CGNAT: also try hostLocalIp",
        );
        let engine = self.clone();
        let ip2 = ip.clone();
        let connect_port = targets.host_connect_port;
        let mc_port = targets.mc_port;
        spawn_bg(async move {
            if tcp_probe(&ip2, connect_port, engine.inner.knobs.direct_dial_timeout).await
                && engine.gen_valid(gen)
                && !engine.st().punch.p2p_done
            {
                engine.guest_connect_via_bridge(&ip2, connect_port).await;
            }
            if mc_port > 0
                && mc_port != connect_port
                && engine.gen_valid(gen)
                && !engine.st().punch.p2p_done
                && tcp_probe(&ip2, mc_port, engine.inner.knobs.direct_dial_timeout).await
            {
                engine.guest_connect_via_bridge(&ip2, mc_port).await;
            }
        });
    }

    /// 生日端口 puncher：同 CGNAT 上限 12，其余 6。
    fn guest_spawn_extra_punchers(&self, ip: &str, ports: &[i32]) {
        let (template, done, same_cgnat, gen) = {
            let state = self.st();
            (
                state.guest.punch_template.clone(),
                state.punch.p2p_done,
                state.guest.same_cgnat,
                state.guest.cycle,
            )
        };
        let Some(template) = template else {
            return;
        };
        if done || ports.len() < 2 || ip.is_empty() {
            return;
        }
        let cap = if same_cgnat { 12 } else { 6 };
        let max_extra = ports.len().min(cap);
        for (index, port) in ports.iter().enumerate().take(max_extra).skip(1) {
            let key = format!("joiner_extra_{index}");
            if self.st().guest.extra_punchers.contains_key(&key) {
                continue;
            }
            let Ok(sock) = punch_listen(0) else {
                continue;
            };
            let Some(addr) = format!("{ip}:{port}").parse::<SocketAddr>().ok() else {
                continue;
            };
            let puncher = Puncher::new_puncher(
                Some(sock.clone()),
                Some(template.profile),
                Some(template.params.clone()),
                template.auth_key.clone(),
            );
            puncher.set_target(addr);
            let entry = Arc::new(super::peer::ExtraPuncher::new(
                key.clone(),
                puncher,
                sock,
                *port,
            ));
            if self.st().punch.p2p_done || !self.st().bound || gen != self.st().guest.cycle {
                return;
            }
            self.st()
                .guest
                .extra_punchers
                .insert(key.clone(), entry.clone());
            self.net_log("info", &format!("multi-port puncher {key} spawned"));
            let engine = self.clone();
            let ip_owned = ip.to_owned();
            let port_value = *port;
            let template_owned = template.clone();
            spawn_bg(async move {
                engine
                    .run_guest_extra_punch(gen, entry, &ip_owned, port_value, &template_owned)
                    .await;
            });
        }
    }

    async fn run_guest_extra_punch(
        &self,
        gen: u64,
        entry: Arc<super::peer::ExtraPuncher>,
        _ip: &str,
        port: i32,
        template: &super::peer::PunchTemplate,
    ) {
        let outcome = entry
            .puncher
            .punch_prediction(port, template.profile.joiner_multi_port_range, false)
            .await;
        if outcome.result.recv_punch > 0 || outcome.result.recv_ack > 0 {
            self.st().guest.recv_ever = true;
        }
        if outcome.success() {
            let sock = entry.sock.clone();
            let puncher = entry.puncher.clone();
            self.guest_win_p2p(gen, &puncher, &sock, template.auth_key.as_deref())
                .await;
            let mut state = self.st();
            state.guest.extra_punchers.remove(&entry.key);
            return;
        }
        entry.close();
        let mut state = self.st();
        if state
            .guest
            .extra_punchers
            .get(&entry.key)
            .is_some_and(|current| Arc::ptr_eq(current, &entry))
        {
            state.guest.extra_punchers.remove(&entry.key);
        }
    }

    fn guest_close_extra_punchers(&self, reason: &str) {
        let stale: Vec<Arc<super::peer::ExtraPuncher>> = {
            let mut state = self.st();
            let keys: Vec<String> = state
                .guest
                .extra_punchers
                .keys()
                .filter(|key| key.starts_with("joiner_extra_"))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| state.guest.extra_punchers.remove(&key))
                .collect()
        };
        if stale.is_empty() {
            return;
        }
        self.net_log(
            "info",
            &format!("port drift ({reason}): drop {} stale punchers", stale.len()),
        );
        for entry in stale {
            entry.close();
        }
    }

    // ---- TCP SimOpen（房主侧） ----

    pub async fn host_on_tcp_simopen_request(&self, from: &str, data: &Value) {
        let joiner_ip = sig_str(data, "joinerMappedIp");
        let joiner_port = sig_int(data, "joinerMappedPort");
        if joiner_ip.is_empty() || !(1..=65535).contains(&joiner_port) {
            return;
        }
        let connected = self.p2p_peer_connected();
        if connected {
            self.net_log("info", "[TcpSimOpen] already connected, ignoring request");
            return;
        }
        self.net_log(
            "info",
            &format!("[TcpSimOpen] host received joiner {from} request"),
        );
        if !self.inner.knobs.start_flows {
            return;
        }
        let host_port = self.st().host_port;
        if host_port <= 0 || host_port > 65535 {
            return;
        }
        let epoch = self.epoch();
        let engine = self.clone();
        let bridge_engine = engine.clone();
        let peer_id = from.to_owned();
        let won_peer_id = peer_id.clone();
        spawn_bg(async move {
            let Some(conn) = tcp_punch_connect(&joiner_ip, host_port, 5, move || {
                let state = bridge_engine.st();
                !state.bound
                    || state.epoch != epoch
                    || state
                        .peers
                        .get(&won_peer_id)
                        .is_some_and(|peer| lock(peer).rudp.is_some() || lock(peer).peer_ready)
            })
            .await
            else {
                engine.net_log("info", "[TcpSimOpen] host TCP SimOpen failed");
                return;
            };
            if !engine.alive_at(epoch) {
                return;
            }
            if let Err(error) = engine.on_tcp_punch_socket(conn, true, &peer_id).await {
                engine.net_log("info", &format!("[TcpSimOpen] host bridge failed: {error}"));
            } else {
                engine.net_log("info", "[TcpSimOpen] host connected via TCP SimOpen");
            }
        });
    }

    // ---- 会话级总超时（房主/房客共用入口） ----
}

// ==== 自动中继编排 / 取消 / TURN 桥接 / TCP 工具 ====

impl Engine {
    /// 当前导演句柄（用例读侧）。
    pub fn director_handle(&self) -> Option<Arc<crate::relay::auto::AutoRelayDirector>> {
        lock(&self.inner.director).clone()
    }

    /// 起（或重启）自动中继导演。房主不挂。
    pub fn start_auto_relay_director(&self) {
        if self.role_is_host() || self.st().happy_link {
            return;
        }
        self.stop_auto_relay_director();
        let director = Arc::new(crate::relay::auto::AutoRelayDirector::with_clock(Arc::new(
            {
                let engine = self.clone();
                move || engine.now_ms()
            },
        )));
        *lock(&self.inner.director) = Some(director.clone());
        let engine = self.clone();
        spawn_bg(async move {
            let tick = crate::relay::auto::AUTO_RELAY_TICK;
            loop {
                tokio::time::sleep(tick).await;
                let Some(director) = lock(&engine.inner.director).clone() else {
                    return;
                };
                if !engine.auto_relay_tick_once(&director).await {
                    return;
                }
            }
        });
        self.net_log("info", "[AutoRelay] director armed");
    }

    fn stop_auto_relay_director(&self) {
        if lock(&self.inner.director).take().is_some() {
            self.net_log("info", "[AutoRelay] director stopped");
        }
    }

    /// 导演一拍（门序即语义：G1 自取消 → G2 在途 → G3 时长 → G5 证据 → G6 轮次）。
    pub(crate) async fn auto_relay_tick_once(
        &self,
        director: &Arc<crate::relay::auto::AutoRelayDirector>,
    ) -> bool {
        let (
            won,
            same_session,
            turn_active,
            turn_in_flight,
            relay_in_flight,
            punch_ms,
            recv_ever,
            dead_combo,
            prediction_off,
            same_ip,
            retry_round,
            map_known,
            since_map_ms,
            pkts_sent,
            udp_blocked,
            gate_open,
            direct_pending,
        ) = {
            let state = self.st();
            let punch_ms = if state.guest.punch_ui_start_ms > 0 {
                self.now_ms() - state.guest.punch_ui_start_ms
            } else {
                0
            };
            // 实验专用：置位后把打洞计时直接推到兜底阈值之上，使每次连接都走中继，
            // 从而能在不稳定网络里重复测量中继成功率（生产构建没有这个分支）。
            #[cfg(feature = "lab-server-url")]
            let punch_ms = if crate::settings::lab_force_relay() && !state.punch.p2p_done {
                punch_ms.max(crate::relay::auto::AUTO_RELAY_TIER_C_MS + 1)
            } else {
                punch_ms
            };
            let local_sym = state.guest.local_nat.is_symmetric();
            let host_sym = state.guest.remote_nat == NatClass::HardSym
                || state.guest.remote_nat == NatClass::EasySym;
            let (map_known, since_map_ms, gate_open) = {
                let now = self.now_ms();
                let fallback = crate::relay::trickle::coverage_start_ms(
                    false,
                    now,
                    state.guest.trickle_first_ms,
                );
                let start = state.guest.coverage_start_ms.max(fallback);
                if start > 0 {
                    let immediate =
                        state.guest.coverage_immediate || start != state.guest.coverage_start_ms;
                    (true, now - start, immediate)
                } else if state.guest.host_map_arrived_ms > 0 && state.guest.trickle_first_ms == 0 {
                    let since = (now - state.guest.host_map_arrived_ms).min(punch_ms.max(0));
                    (state.guest.mapped.is_some(), since, false)
                } else {
                    (false, 0, false)
                }
            };
            let pkts_sent = u64::from(state.punch_sent.load(SeqCst));
            let turn_live = self.turn_active();
            let direct_confirmed = state
                .punch
                .rudp
                .as_ref()
                .is_some_and(|rc| rc.peer_confirmed());
            // 打洞判胜未证实：不动作，等对端首帧再定输赢
            let direct_pending = state.punch.p2p_done
                && !state.r_done
                && !turn_live
                && state.punch.rudp.is_some()
                && !direct_confirmed;
            (
                state.r_done || turn_live || (state.punch.p2p_done && !direct_pending),
                state.bound,
                turn_live,
                state.turn_mirror_in_flight(),
                state.r_in_flight,
                punch_ms,
                state.guest.recv_ever,
                local_sym && host_sym,
                state.guest.prediction_off,
                state.guest.same_cgnat,
                i64::from(state.guest.retry_round),
                map_known,
                since_map_ms,
                pkts_sent,
                state.guest.udp_blocked,
                gate_open,
                direct_pending,
            )
        };
        if direct_pending {
            return true;
        }
        let (v2_same_unreach, v2_peer_punching, v2_sweep_ms) = {
            let st = self.st();
            (
                st.guest.same_ip_unreachable,
                st.guest.peer_confirmed_punching,
                st.guest.first_sweep_done_ms,
            )
        };
        let input = crate::relay::auto::DirectorInput {
            won,
            same_session,
            turn_active,
            turn_in_flight,
            relay_in_flight,
            punch_ms,
            recv_ever,
            dead_combo,
            prediction_off,
            same_public_ip: same_ip,
            retry_round,
            turn_unhealthy_active: director.turn_unhealthy_active(),
            turn_attempted: director.turn_attempted(),
            player_attempted: director.player_attempted(),
            udp_blocked,
            host_map_known: map_known,
            since_map_ms,
            punch_pkts_sent: pkts_sent,
            coverage_gate_open: gate_open,
            same_ip_unreachable: v2_same_unreach,
            peer_confirmed_punching: v2_peer_punching,
            first_sweep_done: v2_sweep_ms > 0,
            first_sweep_done_ms: v2_sweep_ms,
            now_ms: crate::relay::auto::mono_ms(),
        };
        // 同 IP 场景：先做一次回环自探测，让 v2 能提前判定"这个公网地址绕不回自己"。
        // 放在 tick 之前，本拍就能用上结论。
        self.maybe_probe_self_loopback();
        self.note_first_sweep_done();
        let (action, path) = director.tick(&input);
        match action {
            crate::relay::auto::TickAction::StopDirector => {
                self.stop_auto_relay_director();
                false
            }
            crate::relay::auto::TickAction::Idle => true,
            crate::relay::auto::TickAction::Fire => {
                for line in input.fire_reasons() {
                    self.net_log("info", &line);
                }
                match path.unwrap_or(crate::relay::auto::FirePath::Player) {
                    crate::relay::auto::FirePath::Turn => {
                        director.mark_turn_fired();
                        self.fire_auto_turn().await;
                    }
                    crate::relay::auto::FirePath::Player => {
                        director.mark_player_fired();
                        self.fire_auto_player().await;
                    }
                }
                true
            }
        }
    }

    async fn fire_auto_turn(&self) {
        self.st().auto_relay_mode = true;
        self.net_log("info", "[AutoRelay] auto TURN fired");
        self.notify_state(Phase::Turn, ConnStatus::Trying, "", "");
        if let Err(error) = self.use_turn_relay() {
            self.net_log("warn", &format!("TURN start failed: {error}"));
            self.relay_fail_or_auto("voxlink.turn.failed", &error);
        }
    }

    async fn fire_auto_player(&self) {
        self.st().auto_relay_mode = true;
        self.net_log("info", "[AutoRelay] auto player relay fired");
        self.notify_state(Phase::Prelay, ConnStatus::Trying, "", "");
        if let Err(error) = self.use_player_relay().await {
            self.net_log("warn", &format!("player relay start failed: {error}"));
            self.relay_fail_or_auto("voxlink.relay.failed", &error);
        }
    }

    /// 中继失败唯一出口：自动模式换道/回打洞，非自动保持失败。
    fn relay_fail_or_auto(&self, reason_key: &str, reason_text: &str) {
        if !self.st().auto_relay_mode {
            self.notify_state(Phase::Prelay, ConnStatus::Failed, "", reason_text);
            return;
        }
        let engine = self.clone();
        let key = reason_key.to_owned();
        let text = reason_text.to_owned();
        spawn_bg(async move {
            engine.auto_relay_failover_or_end(&key, &text).await;
        });
    }

    /// 两道耗尽后：复活打洞或终局。
    pub async fn auto_relay_failover_or_end(&self, reason_key: &str, reason_text: &str) {
        let (session_present, turn_next, player_next) = {
            let state = self.st();
            let director = lock(&self.inner.director).clone();
            let (turn_next, player_next, auto_mode) = match director.as_ref() {
                Some(director) => (
                    !director.turn_unhealthy_active() && !director.turn_attempted(),
                    !director.player_attempted(),
                    director.auto_mode(),
                ),
                None => (false, false, state.auto_relay_mode),
            };
            if !auto_mode {
                self.notify_state(Phase::Prelay, ConnStatus::Failed, "", reason_text);
                return;
            }
            (state.bound, turn_next, player_next)
        };
        if !session_present {
            self.st().auto_relay_mode = false;
            return;
        }
        if turn_next {
            self.fire_auto_turn().await;
            return;
        }
        if player_next {
            self.fire_auto_player().await;
            return;
        }
        self.st().auto_relay_mode = false;
        self.net_log(
            "warn",
            &format!("[AutoRelay] both relay paths exhausted ({reason_key}), back to punching"),
        );
        self.notify_state(Phase::P2p, ConnStatus::Trying, "", "");
        if self.role_is_host() {
            return;
        }
        let (carrier_dead, offer) = {
            let mut state = self.st();
            let carrier_dead = state
                .punch
                .rudp
                .as_ref()
                .is_none_or(|rc| !rc.is_connected());
            let can_revive = (state.punch.p2p_done || state.r_done)
                && !self.turn_active()
                && !state.r_in_flight
                && carrier_dead;
            if can_revive {
                state.punch.p2p_done = false;
                state.r_done = false;
                // CM:12894：复活前清掉"对方已取消可持续重试"位
                state.guest.retry_cancelled = false;
            }
            (carrier_dead, state.guest.last_offer.clone())
        };
        let can_revive = {
            let state = self.st();
            !state.punch.p2p_done
                && !state.r_done
                && !state.r_in_flight
                && state.punch.puncher.is_none()
                && !state.guest.active
        };
        let fail_text = if reason_text.is_empty() {
            "multiple attempts failed"
        } else {
            reason_text
        };
        if !can_revive || !carrier_dead || offer.is_none() {
            self.io().on_terminal_failure();
            self.notify_state(Phase::P2p, ConnStatus::Failed, "", fail_text);
            return;
        }
        let offer = offer.expect("已判非空");
        let (gen, ok) = self.begin_guest_cycle();
        if !ok {
            self.io().on_terminal_failure();
            self.notify_state(Phase::P2p, ConnStatus::Failed, "", fail_text);
            return;
        }
        if self.inner.knobs.start_flows {
            let engine = self.clone();
            spawn_bg(async move { engine.guest_punch_flow(gen, offer, "host").await });
        }
    }

    /// 取消连接（CM:14026-14070）：只停持续重试并清这一条对端状态。
    pub fn handle_cancel_connection(&self, from: &str) {
        let is_turn_peer = {
            let state = self.st();
            let peer = state.turn_peer_id();
            !peer.is_empty() && peer == from
        };
        self.st().guest.retry_cancelled = true;
        self.net_log("info", "voxlink.connection.persistent_retry_cancelled");
        if is_turn_peer {
            self.teardown_turn(true);
        }
        self.on_peer_disconnect(from);
    }

    /// host_closing（Java RoomManager:1949 → handleRoomLost("HOST_CLOSED")）：
    /// 房主关房。只认 host/server，其余来源丢弃（防房客伪造踢人）。
    /// 对齐 Java：房客侧先给房主补一个 disconnect、再 leave 房间，然后裁剪会话。
    fn handle_host_closing(&self, from: &str, _data: &Value) {
        if from != "host" && from != "server" {
            self.net_log(
                "warn",
                &format!("[Security] discarded host_closing from untrusted source: {from}"),
            );
            return;
        }
        if self.role_is_host() {
            // 房主自己不会收到自己的 host_closing；真收到说明房间已被他人接管，忽略。
            return;
        }
        self.net_log("info", "host is closing room");
        self.room_lost_from_signal("HOST_CLOSED");
    }

    /// room_evicted（Java RoomManager:1957 → notifyRoomEvicted）：被服务端驱逐。
    /// 只认 host/server。
    fn handle_room_evicted(&self, from: &str, data: &Value) {
        if from != "host" && from != "server" {
            self.net_log(
                "warn",
                &format!("[Security] discarded room_evicted from untrusted source: {from}"),
            );
            return;
        }
        let message = sig_str(data, "message");
        let reason = if message.is_empty() {
            "ROOM_EVICTED".to_owned()
        } else {
            message
        };
        self.net_log("warn", &format!("kicked by server: {reason}"));
        self.room_lost_from_signal(&reason);
    }

    /// 收到会话终结信令后的统一收尾：留房间、拆数据面、通知 UI。
    /// 对齐 Java `RoomManager.handleRoomLost(String)`。
    fn room_lost_from_signal(&self, reason: &str) {
        let (code, token, is_host, was_guest) = {
            let state = self.st();
            let bound = state.bound && !state.code.is_empty() && !state.token.is_empty();
            if !bound {
                (String::new(), String::new(), state.is_host, false)
            } else {
                (
                    state.code.clone(),
                    state.token.clone(),
                    state.is_host,
                    !state.is_host,
                )
            }
        };
        self.teardown();
        if !code.is_empty() && was_guest {
            let engine = self.clone();
            let code_cl = code.clone();
            let token_cl = token.clone();
            let is_host_flag = is_host;
            spawn_bg(async move {
                // 先通知房主本端已离开，再调 leave（顺序同 Java handleRoomLost）
                let _ = engine.send_signal("disconnect", json!({}), "host").await;
                if let Some(api) = engine.io().api() {
                    let body = json!({
                        "code": code_cl,
                        "token": token_cl,
                        "isHost": is_host_flag,
                    });
                    let _: Result<Value, _> = api
                        .post(&engine.io().base_url(), "/room/leave", &body)
                        .await;
                }
            });
        }
        // 对齐 Java handleRoomLost 的收尾：置 failed 并发 on_disconnected，
        // 让上层取消上传计时、通知 UI 会话结束（Engine 没有直连 EventBus 的出口）。
        self.notify_state(Phase::P2p, ConnStatus::Failed, "", reason);
        self.io().on_disconnected();
    }

    /// 房主响应房客的补模索要（对齐 Java `TurnModsClient.serveFetchRequest`）。
    /// 按 sha1 在本地 mods 目录找 jar → 传到中继节点 → 回 `mods_fetch_done`。
    /// 找不到 / 超 5MB / 上传失败都回 ok=false，房客据此放弃这条。
    async fn host_on_mods_fetch_request(&self, from: &str, data: &Value) {
        let sha1 = sig_str(data, "sha1").to_ascii_lowercase();
        if sha1.len() != 40 {
            return;
        }
        let (Some(mods_dir), Some(base_url)) = (self.io().mods_dir(), self.io().relay_base_url())
        else {
            // 未注入补模能力：明确回执失败，免得房客干等到超时。
            let _ = self
                .send_signal("mods_fetch_done", json!({"sha1": sha1, "ok": false}), from)
                .await;
            return;
        };
        let room = self.st().code.clone();
        let ok = crate::modsync::serve_fetch_request(&base_url, &room, &mods_dir, &sha1).await;
        self.net_log(
            "info",
            &format!(
                "[ModSync] fetch request {} {}",
                &sha1[..8],
                if ok { "served" } else { "not served" }
            ),
        );
        let _ = self
            .send_signal("mods_fetch_done", json!({"sha1": sha1, "ok": ok}), from)
            .await;
    }

    /// 房客收到房主的补传回执（对齐 Java `TurnModsClient.onFetchDone`）：
    /// 唤醒 ModSync 层的等待者，让它重试探测节点。
    fn guest_on_mods_fetch_done(&self, data: &Value) {
        let sha1 = sig_str(data, "sha1").to_ascii_lowercase();
        if sha1.len() != 40 {
            return;
        }
        let ok = sig_bool(data, "ok");
        self.io().on_mods_fetch_done(&sha1, ok);
    }

    /// 挂载复查：join 往返 >1s 时导演可能整场落空（F1）。
    fn schedule_auto_relay_director_arm(&self) {
        if self.role_is_host() || self.st().happy_link {
            return;
        }
        let engine = self.clone();
        spawn_bg(async move {
            // 与 run_arm_waiter 同口径：会话未就绪就继续每秒复查，赢下或房主即停。
            loop {
                tokio::time::sleep(crate::relay::auto::AUTO_RELAY_ARM_WAIT).await;
                let (present, won, host) = {
                    let state = engine.st();
                    (
                        state.bound,
                        state.punch.p2p_done || state.r_done,
                        state.is_host,
                    )
                };
                if !present {
                    continue;
                }
                if won || host {
                    return;
                }
                engine.start_auto_relay_director();
                return;
            }
        });
    }

    /// 真连接验证窗：25s 内必须见到下行首包。
    async fn arm_relay_verify_watchdog(&self, turn_path: bool) {
        let Some(director) = lock(&self.inner.director).clone() else {
            return;
        };
        crate::net::bridge::reset_joiner_downlink();
        let armed_at = director.arm_verify();
        let engine = self.clone();
        spawn_bg(async move {
            loop {
                tokio::time::sleep(crate::relay::auto::AUTO_RELAY_TICK).await;
                let downlink = crate::net::bridge::has_joiner_downlink();
                let running = engine.joiner_bridge_running();
                let same_session = engine.st().bound;
                let outcome = director.verify_tick(armed_at, downlink, running, same_session);
                match outcome {
                    crate::relay::auto::VerifyOutcome::Pending => continue,
                    crate::relay::auto::VerifyOutcome::Verified => {
                        engine.st().auto_relay_mode = false;
                        crate::net::bridge::stop_joiner_journal();
                        let path = if turn_path { "turn" } else { "player" };
                        engine
                            .net_log("info", &format!("[AutoRelay] relay verified ({path} path)"));
                        return;
                    }
                    crate::relay::auto::VerifyOutcome::Aborted => return,
                    crate::relay::auto::VerifyOutcome::Dead => {
                        engine.on_relay_verify_dead(&director, turn_path).await;
                        return;
                    }
                }
            }
        });
    }

    async fn on_relay_verify_dead(
        &self,
        director: &Arc<crate::relay::auto::AutoRelayDirector>,
        turn_path: bool,
    ) {
        self.net_log(
            "warn",
            "[AutoRelay] relay path verified DEAD, seamless failover",
        );
        self.notify_state(Phase::Prelay, ConnStatus::Trying, "", "");
        let action = director.on_verify_dead(turn_path);
        match action {
            crate::relay::auto::FailoverAction::FirePlayer => self.fire_auto_player().await,
            crate::relay::auto::FailoverAction::FireTurn => self.fire_auto_turn().await,
            crate::relay::auto::FailoverAction::Terminal => {
                if turn_path {
                    self.teardown_turn(true);
                } else {
                    self.stop_player_relay();
                    self.relay_fail_or_auto("voxlink.relay.failed", "relay failed");
                }
            }
            crate::relay::auto::FailoverAction::Fail => {
                self.stop_player_relay();
                self.relay_fail_or_auto("voxlink.relay.failed", "relay failed");
            }
            crate::relay::auto::FailoverAction::BackToPunch => {
                self.relay_fail_or_auto("voxlink.relay.failed", "relay failed");
            }
            crate::relay::auto::FailoverAction::Revive
            | crate::relay::auto::FailoverAction::End => {}
        }
    }

    /// 载具热切：新到传输不新建桥，热切承载 + 重放上行日志 + 拆旧道。
    async fn try_carrier_swap(&self, transport: &Arc<RudpConn>) -> bool {
        let (from, running) = {
            let state = self.st();
            (
                state.carrier_swap_from.clone(),
                self.joiner_bridge_running(),
            )
        };
        if from.is_empty() || !running {
            return false;
        }
        self.st().carrier_swap_from.clear();
        let journal = crate::net::bridge::take_joiner_uplink_journal();
        // 换上的新腿（TURN/直连重建）同样按房主常驻能力决定会话结束后是否复用。
        crate::net::bridge::set_host_resident_capable(host_supports_cap(
            self.io().snapshot_room().as_ref(),
            crate::transport::RESIDENT_BRIDGE_CAPABILITY,
        ));
        if !crate::net::bridge::swap_joiner_carrier(Some(transport.clone()), journal).await {
            self.net_log(
                "warn",
                "[AutoRelay] carrier swap failed, fresh bridge instead",
            );
            return false;
        }
        self.net_log("info", "[AutoRelay] carrier hot-swapped");
        if from == crate::relay::auto::CARRIER_FROM_TURN {
            self.teardown_turn(true);
        } else {
            self.stop_player_relay();
        }
        let turn_path = from == crate::relay::auto::CARRIER_FROM_PLAYER;
        if let Some(director) = lock(&self.inner.director).clone() {
            director.on_carrier_swap(turn_path);
        }
        self.notify_state(Phase::Prelay, ConnStatus::Trying, "", "");
        true
    }

    /// 统一复位（CM:13056-13068）。
    pub fn stop_auto_relay_all(&self) {
        self.stop_auto_relay_director();
        {
            let mut state = self.st();
            state.carrier_swap_from.clear();
            state.auto_relay_mode = false;
            state.auto_relay_armed_round = crate::relay::auto::AUTO_RELAY_INITIAL_ROUND;
        }
    }

    /// 候选池：会话期注册 + 60s 续约。
    fn start_relay_pool(&self) {
        if !self.inner.knobs.http_enabled {
            return;
        }
        let Some(api) = self.io().api() else {
            return;
        };
        let base = self.io().base_url();
        let registrar: Arc<dyn crate::relay::RegistrationTransport> =
            Arc::new(crate::relay::ApiRegistrar::new(api, base));
        let source: Arc<dyn crate::relay::MappedSource> = Arc::new(PoolSource {
            engine: self.clone(),
        });
        let pool = Arc::new(crate::relay::RelayPool::new(registrar, source));
        let gate_engine = self.clone();
        pool.set_gate(Arc::new(move || {
            gate_engine.sync_turn_mirror();
            let state = gate_engine.st();
            state.bound && !state.punch.p2p_done && !state.r_done && !state.turn_transport_live()
        }));
        let (is_host, code, client_id, token) = {
            let state = self.st();
            (
                state.is_host,
                state.code.clone(),
                state.client_id.clone(),
                state.token.clone(),
            )
        };
        pool.set_identity(crate::relay::pool::PeerIdentity {
            is_host,
            room_code: code,
            client_id,
            token,
        });
        pool.start();
    }

    fn stop_relay_pool(&self) {
        if let Some(dispatcher) = lock(&self.inner.relay_dispatcher).take() {
            dispatcher.reset();
        }
        // 候选池注销：不发会让别人挑到僵尸 peer（服务端 TTL 120s 才回收）。
        let (is_host, code, client_id, token) = {
            let mut state = self.st();
            // 跨房中继腿随会话一起关（relay_global.go stopAllRelayLegs）
            for leg in state.relay_legs.drain().map(|(_, leg)| leg) {
                let _ = leg.close();
            }
            if let Some(bridge) = crate::net::bridge::relay_bridge_if_started() {
                bridge.stop_all_relays();
            }
            state.pool_mapped = None;
            state.pool_nat_type.clear();
            (
                state.is_host,
                state.code.clone(),
                state.client_id.clone(),
                state.token.clone(),
            )
        };
        if !self.inner.knobs.http_enabled || code.is_empty() {
            return;
        }
        let Some(api) = self.io().api() else {
            return;
        };
        let identity = crate::relay::pool::PeerIdentity {
            is_host,
            room_code: code,
            client_id,
            token,
        };
        let peer_id = crate::relay::relay_peer_id(&identity);
        if peer_id.is_empty() {
            return;
        }
        let base = self.io().base_url();
        let body = json!({
            "clientId": peer_id,
            "roomCode": identity.room_code,
            "token": identity.token,
        });
        spawn_bg(async move {
            let _: Result<Value, _> = api.post(&base, "/relay/unregister", &body).await;
        });
    }

    // ---- 语音转发 ----

    fn start_voice_forward(&self, transport: Arc<RudpConn>, is_host: bool) {
        let logf: crate::net::LogFn = Arc::new(|level: &str, msg: &str| {
            tracing::debug!(target: "voxlink::voice", level, msg);
        });
        spawn_bg(async move {
            crate::net::udp_forward::start_voice_forward_bridge(
                Some(transport),
                is_host,
                Some(logf),
            )
            .await;
        });
    }
}

/// 引擎到全局 relay dispatcher 的信令适配。
struct EngineRelaySignaling {
    engine: Engine,
}

#[async_trait::async_trait]
impl crate::relay::Signaling for EngineRelaySignaling {
    async fn send(&self, kind: &str, to: &str, data: Value) -> RelayResult<()> {
        self.engine
            .send_signal(kind, data, to)
            .await
            .map_err(crate::relay::RelayError::Invalid)
    }

    async fn recv(&self) -> RelayResult<crate::relay::Signal> {
        Err(crate::relay::RelayError::Closed)
    }
}

/// 引擎到全局 relay dispatcher 的打洞适配：始终新建独立 RUDP mux 腿。
struct EngineRelayPuncher {
    engine: Engine,
}

#[async_trait::async_trait]
impl crate::relay::Puncher for EngineRelayPuncher {
    async fn punch(
        &self,
        request: crate::relay::PunchRequest,
    ) -> RelayResult<Option<PunchedTransport>> {
        if !self.engine.inner.knobs.start_flows {
            return Ok(None);
        }
        let Some(rc) = punch_relay_leg(request.target, request.timeout).await else {
            return Ok(None);
        };
        rc.enable_mux();
        let Some(socket) = rc.sock_slot() else {
            let _ = rc.close();
            return Ok(None);
        };
        Ok(Some(PunchedTransport::new(
            socket,
            request.target,
            Arc::new(EngineRelayTransport { conn: rc }),
        )))
    }
}

struct EngineRelayTransport {
    conn: Arc<RudpConn>,
}

impl RelayTransport for EngineRelayTransport {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn key(&self) -> TransportKey {
        TransportKey(format!(
            "rudp-{}",
            self.conn
                .remote_addr()
                .map(|addr| addr.to_string())
                .unwrap_or_default()
        ))
    }

    fn epoch(&self) -> Epoch {
        Epoch(0)
    }

    fn mux(&self) -> bool {
        self.conn.is_mux_enabled()
    }

    fn set_mux(&self, enabled: bool) {
        if enabled {
            self.conn.enable_mux();
        }
    }

    fn rto_ms(&self) -> i64 {
        100
    }

    fn connected(&self) -> bool {
        self.conn.is_connected()
    }

    fn close(&self) {
        let _ = self.conn.close();
    }

    fn streams(&self) -> Vec<Arc<AsyncReadWrite>> {
        Vec::new()
    }
}

struct EngineRelayStreamFactory;

#[async_trait::async_trait]
impl StreamFactory for EngineRelayStreamFactory {
    async fn whole(&self, transport: Arc<dyn RelayTransport>) -> RelayResult<Arc<AsyncReadWrite>> {
        let conn = transport
            .as_any()
            .downcast_ref::<EngineRelayTransport>()
            .map(|wrapper| Arc::clone(&wrapper.conn))
            .ok_or_else(|| crate::relay::RelayError::Invalid("not a rudp transport".into()))?;
        Ok(Arc::new(rudp_duplex_stream(Arc::clone(&conn), None)))
    }

    async fn mux(
        &self,
        transport: Arc<dyn RelayTransport>,
        channel: u8,
    ) -> RelayResult<Arc<AsyncReadWrite>> {
        let conn = transport
            .as_any()
            .downcast_ref::<EngineRelayTransport>()
            .map(|wrapper| Arc::clone(&wrapper.conn))
            .ok_or_else(|| crate::relay::RelayError::Invalid("not a rudp transport".into()))?;
        Ok(Arc::new(rudp_duplex_stream(conn, Some(i32::from(channel)))))
    }
}

/// 把异步 RUDP 收发适配成 RelayBridge 需要的双工流。
fn rudp_duplex_stream(conn: Arc<RudpConn>, channel: Option<i32>) -> tokio::io::DuplexStream {
    let (stream, remote) = tokio::io::duplex(64 * 1024);
    let (mut remote_read, mut remote_write) = tokio::io::split(remote);
    let read_conn = Arc::clone(&conn);
    let read_channel = channel;
    spawn_bg(async move {
        let mut buf = vec![0_u8; 16 * 1024];
        loop {
            let read = match read_channel {
                Some(channel) => read_conn.substream(channel).read(&mut buf).await,
                None => read_conn.read(&mut buf).await,
            };
            let count = match read {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            if remote_write.write_all(&buf[..count]).await.is_err() {
                break;
            }
        }
        let _ = remote_write.shutdown().await;
    });
    let write_conn = conn;
    spawn_bg(async move {
        let mut buf = vec![0_u8; 16 * 1024];
        while let Ok(count) = remote_read.read(&mut buf).await {
            if count == 0 {
                break;
            }
            let written = match channel {
                Some(channel) => write_conn.substream(channel).write(&buf[..count]).await,
                None => write_conn.write(&buf[..count]).await,
            };
            if written.is_err() {
                break;
            }
        }
        if let Some(channel) = channel {
            write_conn.close_substream(channel);
        }
    });
    stream
}

/// 波次目标快照。
#[derive(Debug, Clone, Default)]
struct DirectTargets {
    host_local_ip: String,
    same_cgnat: bool,
    host_ip: String,
    host_connect_port: i32,
    mc_port: i32,
    host_mapped_ip: String,
    host_mapped_port: i32,
    my_mapped_ip: String,
    my_mapped_port: i32,
    host_ipv6: String,
}

/// 候选池映射来源。
struct PoolSource {
    engine: Engine,
}

impl crate::relay::MappedSource for PoolSource {
    fn mapped(&self) -> Option<crate::punch::MappedAddr> {
        self.engine
            .st()
            .pool_mapped
            .as_ref()
            .map(Mapped::to_punch_mapped)
    }

    fn nat_type(&self) -> String {
        self.engine.st().pool_nat_type.clone()
    }

    fn probe(&self) -> Option<(crate::punch::MappedAddr, NatClass)> {
        None
    }
}

/// TURN 编排器到引擎的桥。
struct TurnBridge {
    engine: Engine,
}

impl crate::protocol::turn_flow::TurnHost for TurnBridge {
    fn net_log(&self, level: &str, msg: &str) {
        self.engine.net_log(level, msg);
    }

    /// 信令是否不健康（对齐 Java `turnReadyWatchdog` 的
    /// `!isWsConnected || isSignalingDegraded || isSignalPollBackedOff`）。
    ///
    /// 弱网/限流期间不该在 20s 就把 TURN 拆掉——Java 会逐轮展期到 60s+。
    /// 之前没覆写这个方法，走 trait 默认 false，等于展期永远不生效。
    fn signal_unhealthy(&self) -> bool {
        self.engine.io().signaling_degraded()
    }

    fn notify_state(&self, phase: &str, status: &str, address: &str, reason: &str) {
        let phase = match phase {
            PHASE_P2P => Phase::P2p,
            PHASE_DIRECT => Phase::Direct,
            PHASE_PRELAY => Phase::Prelay,
            _ => Phase::Turn,
        };
        let status = match status {
            STATUS_SUCCESS => ConnStatus::Success,
            STATUS_FAILED => ConnStatus::Failed,
            _ => ConnStatus::Trying,
        };
        self.engine.notify_state(phase, status, address, reason);
    }

    fn send_signal(&self, kind: &str, to: &str, data: Value) -> bool {
        self.engine.signal_quiet(kind, data, to);
        true
    }

    fn snapshot_room(&self) -> Option<Value> {
        self.engine.io().snapshot_room()
    }

    fn api(&self) -> Option<Arc<ApiClient>> {
        self.engine.io().api().map(Arc::new)
    }

    fn base_url(&self) -> String {
        self.engine.io().base_url()
    }

    fn is_host(&self) -> bool {
        self.engine.role_is_host()
    }

    fn session_present(&self) -> bool {
        self.engine.st().bound
    }

    fn udp_blocked(&self) -> bool {
        self.engine.st().guest.udp_blocked
    }

    fn host_port(&self) -> i32 {
        self.engine.st().host_port
    }

    fn client_id(&self) -> String {
        self.engine.st().client_id.clone()
    }

    fn room_code(&self) -> String {
        self.engine.room_code()
    }

    fn session_token(&self) -> String {
        self.engine.st().token.clone()
    }

    fn p2p_peer_connected(&self) -> bool {
        self.engine.p2p_peer_connected()
    }

    fn p2p_peer_confirmed(&self, from: &str) -> bool {
        self.engine.p2p_peer_confirmed(from)
    }

    fn start_host_lazy_bridge(&self, transport: Arc<RudpConn>, host_port: i32) {
        if host_port <= 0 || host_port > 65535 {
            return;
        }
        crate::net::bridge::start_host_lazy_bridge(
            transport,
            host_port as u16,
            Some(Arc::new(|level: &str, msg: &str| {
                tracing::debug!(target: "voxlink::bridge", level, msg);
            })),
        );
    }

    fn start_guest_bridge(
        &self,
        transport: Arc<RudpConn>,
        down: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<crate::protocol::turn_flow::GuestBridge, String> {
        // 本函数由同步 trait 方法调用，但不一定运行在 Tokio 工作线程上；
        // 直接 Runtime::block_on 在 runtime 内会 panic/死锁（TURN 桥因此永远建不起来）。
        self.engine.arm_carrier_rebuild_hook();
        crate::net::bridge::set_host_resident_capable(host_supports_cap(
            self.engine.io().snapshot_room().as_ref(),
            crate::transport::RESIDENT_BRIDGE_CAPABILITY,
        ));
        let build = || async move {
            crate::net::bridge::start_guest_bridge(transport, Some(down))
                .await
                .map(|(address, bridge)| {
                    let handle: Arc<dyn crate::protocol::turn_flow::BridgeHandle> =
                        Arc::new(TcpBridgeHandle(bridge));
                    (address.to_string(), handle)
                })
                .map_err(|error| error.to_string())
        };
        let (address, handle) = match tokio::runtime::Handle::try_current() {
            Ok(handle) => tokio::task::block_in_place(|| handle.block_on(build()))?,
            Err(_) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(build())?
            }
        };
        Ok(crate::protocol::turn_flow::GuestBridge { address, handle })
    }

    fn punched_bridge_running(&self) -> bool {
        self.engine.punched_bridge_running()
    }

    fn try_carrier_swap(&self, transport: &Arc<RudpConn>) -> bool {
        let engine = self.engine.clone();
        let transport = transport.clone();
        let swap = || async move { engine.try_carrier_swap(&transport).await };
        // block_in_place 只在 multi-thread runtime 工作线程内安全；其余情形
        // （current-thread runtime / 无 runtime）退化为独立线程执行，避免直接 panic。
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(swap()))
            }
            _ => std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .ok()
                            .map(|runtime| runtime.block_on(swap()))
                            .unwrap_or(false)
                    })
                    .join()
                    .unwrap_or(false)
            }),
        }
    }

    fn relay_fail_or_auto(&self, key: &str, text: &str) {
        self.engine.relay_fail_or_auto(key, text);
    }

    fn carrier_swap_armed(&self) -> bool {
        !self.engine.st().carrier_swap_from.is_empty()
    }

    fn arm_carrier_swap(&self) {
        // 与自动换道同一条路：下一段载具到达时 try_carrier_swap 接手，端口不动。
        self.engine.st().carrier_swap_from = crate::relay::auto::CARRIER_FROM_TURN.to_owned();
    }

    fn request_carrier_rebuild(&self) {
        // 承载已随上一条 MC 会话收尾：TURN 走自动中继，直连走 ICE 重打。
        // 两条路都由 arm_carrier_swap 武装过换道位，新载具到达时热切，端口不动。
        let engine = self.engine.clone();
        spawn_bg(async move {
            if engine.turn_active() {
                engine.fire_auto_turn().await;
            } else {
                engine.guest_ice_restart();
            }
        });
    }

    fn auto_relay_failover_or_end(&self, key: &str, text: &str) {
        let engine = self.engine.clone();
        let key = key.to_owned();
        let text = text.to_owned();
        spawn_bg(async move {
            engine.auto_relay_failover_or_end(&key, &text).await;
        });
    }

    fn relay_recovered(&self) -> bool {
        self.engine.p2p_peer_connected()
    }

    fn joiner_journal_start(&self) {
        crate::net::bridge::start_joiner_journal();
    }

    fn arm_relay_verify_watchdog(&self, turn_path: bool) {
        let engine = self.engine.clone();
        spawn_bg(async move {
            engine.arm_relay_verify_watchdog(turn_path).await;
        });
    }

    fn my_mapped(&self) -> Option<SocketAddr> {
        self.engine.st().guest.my_mapped_socket_addr()
    }

    fn peer_mapped(&self) -> Option<SocketAddr> {
        self.engine
            .st()
            .guest
            .mapped
            .as_ref()
            .and_then(Mapped::socket_addr)
    }

    fn punch(&self) -> Option<crate::protocol::turn_flow::PunchFn> {
        let template = self.engine.st().guest.punch_template.clone();
        let engine = self.engine.clone();
        Some(Arc::new(move |addr, budget| {
            let template = template.clone();
            let engine = engine.clone();
            Box::pin(async move {
                let sock = punch_listen(0).ok()?;
                let profile = template
                    .as_ref()
                    .map_or_else(punch_profile_now, |template| template.profile);
                let params = template.as_ref().map_or_else(
                    || punch_params_from_profile(profile),
                    |template| template.params.clone(),
                );
                let key = template
                    .as_ref()
                    .and_then(|template| template.auth_key.clone())
                    .or_else(|| {
                        let (room, code, peer) = {
                            let state = engine.st();
                            (
                                state.room.clone(),
                                state.code.clone(),
                                state.peers.keys().next().cloned(),
                            )
                        };
                        if !host_supports_cap(room.as_ref(), "punchAuthV1") || code.is_empty() {
                            return None;
                        }
                        let peer = peer?;
                        crate::protocol::punch_auth::derive_direct_key(&code, &peer)
                            .map(|key| key.to_vec())
                    });
                let puncher = Puncher::new_puncher(
                    Some(sock.clone()),
                    Some(profile),
                    Some(params.clone()),
                    key,
                );
                puncher.set_target(addr);
                let outcome = tokio::select! {
                    outcome = puncher.punch_prediction(
                        i32::from(addr.port()),
                        params.port_range,
                        false,
                    ) => outcome,
                    _ = tokio::time::sleep(budget) => {
                        puncher.cancel();
                        return None;
                    }
                };
                if !outcome.success() {
                    puncher.cancel();
                    return None;
                }
                let peer = outcome.actual_addr.unwrap_or(addr);
                let socket = outcome.win_conn.unwrap_or(sock);
                Some(crate::protocol::turn_flow::PunchOutcome { socket, peer })
            })
        }))
    }

    fn logf(&self) -> Option<crate::transport::rudp_conn::LogFn> {
        Some(Arc::new(|level: &str, msg: &str| {
            tracing::debug!(target: "voxlink::turn", level, msg);
        }))
    }
}

// ---- TCP 工具 ----

/// 选一个空闲端口作为双方约定的 punch 端口。
pub fn tcp_select_punch_port() -> Option<i32> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    Some(i32::from(port))
}

/// TCP 可达性探测（connect 成功即关闭）。
pub async fn tcp_probe(host: &str, port: i32, timeout: Duration) -> bool {
    if port <= 0 || port > 65535 || host.is_empty() {
        return false;
    }
    let host = host.trim_matches(['[', ']']);
    let target = format!("{host}:{port}");
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect(&target)).await,
        Ok(Ok(_))
    )
}

/// TCP SimOpen 连接超时（tcp_punch.go:22）。
const TCP_PUNCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 连接窗口总时长（tcp_punch.go:23）。
const TCP_PUNCH_CONNECT_WINDOW: Duration = Duration::from_secs(10);
/// 监听窗口总时长（tcp_punch.go:24）。
const TCP_PUNCH_LISTEN_WINDOW: Duration = Duration::from_secs(10);
/// accept 轮询粒度（tcp_punch.go:25）。
const TCP_PUNCH_ACCEPT_POLL: Duration = Duration::from_millis(500);

/// 拨号：内层 3 次 3s 超时，外层最多 3 轮、每轮前 sleep 1s*attempt。
pub async fn direct_dial_with_retry(
    host: &str,
    port: i32,
    timeout: Duration,
) -> Option<tokio::net::TcpStream> {
    for outer in 0..=DIRECT_OUTER_RETRY_MAX {
        if outer > 0 {
            tokio::time::sleep(Duration::from_secs(outer as u64)).await;
        }
        for _attempt in 1..=DIRECT_INNER_RETRY_MAX {
            let target = format!("{host}:{port}");
            if let Ok(Ok(stream)) =
                tokio::time::timeout(timeout, tokio::net::TcpStream::connect(&target)).await
            {
                let _ = stream.set_nodelay(true);
                return Some(stream);
            }
        }
    }
    None
}

/// 双向搬运两条 TCP 连接。
pub async fn pump_tcp_pair(a: Arc<tokio::net::TcpStream>, b: Arc<tokio::net::TcpStream>) {
    pump_tcp_pair_prefixed(a, b, Vec::new()).await;
}

/// 同上，但先把已经读出来的首包补发给对端（本地应答过握手之后要用）。
pub async fn pump_tcp_pair_prefixed(
    a: Arc<tokio::net::TcpStream>,
    b: Arc<tokio::net::TcpStream>,
    prefix: Vec<u8>,
) {
    if !prefix.is_empty() {
        // 首包可能碰到 WouldBlock / 部分写入：必须等到写全再开泵，
        // 旧实现 try_write 一次失败就直接掐断整条连接。
        let mut written = 0usize;
        while written < prefix.len() {
            if b.as_ref().writable().await.is_err() {
                return;
            }
            match b.as_ref().try_write(&prefix[written..]) {
                Ok(0) => return,
                Ok(step) => written += step,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::Interrupted =>
                {
                    continue;
                }
                Err(_) => return,
            }
        }
    }
    let a_clone = a.clone();
    let b_clone = b.clone();
    let forward = tokio::spawn(async move {
        pump_one(a_clone, b_clone).await;
    });
    let a_clone = a.clone();
    let b_clone = b.clone();
    let backward = tokio::spawn(async move {
        pump_one(b_clone, a_clone).await;
    });
    let _ = tokio::join!(forward, backward);
}

async fn pump_one(from: Arc<tokio::net::TcpStream>, to: Arc<tokio::net::TcpStream>) {
    let mut buf = vec![0u8; crate::net::bridge::BRIDGE_BUF_SIZE];
    loop {
        let read = from.as_ref().readable().await;
        if read.is_err() {
            return;
        }
        match from.try_read(&mut buf) {
            Ok(0) => return,
            Ok(count) => {
                let mut written = 0;
                while written < count {
                    if to.as_ref().writable().await.is_err() {
                        return;
                    }
                    match to.try_write(&buf[written..count]) {
                        Ok(0) => return,
                        Ok(step) => written += step,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => return,
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
}

pub(crate) fn is_same_lan_among(host_local_ip: &str, candidates: &[String]) -> bool {
    if host_local_ip.is_empty() {
        return false;
    }
    let host: Vec<&str> = host_local_ip.split('.').collect();
    if host.len() != 4 {
        return false;
    }
    candidates.iter().any(|mine| {
        let mine: Vec<&str> = mine.split('.').collect();
        mine.len() == 4 && mine[0] == host[0] && mine[1] == host[1] && mine[2] == host[2]
    })
}

/// 本机任一 IPv4 与房主内网 IP 是否同 /24（StunDetector.java:128-150）。
/// 多网卡下不能只看打分最高的单一地址，否则另一块同网段网卡会被漏判。
pub fn is_same_lan(host_local_ip: &str) -> bool {
    is_same_lan_among(host_local_ip, &local_ipv4_candidates_cached())
}

/// player 中继子通道号（1..7）**独占**分配。耗尽返回 0，调用方须诚实拒绝这次中继。
///
/// 不能用"计数器 % 7 轮转"：第 8 个被中继房客会拿到第 1 个的通道号，
/// 两条会话的字节串进同一子通道，双方一起损坏。房间里有多个房客走中继并不罕见
/// （房主是对称 NAT 时人人要走中继），所以必须真独占。
///
/// 统一委托给 relay 层那份实现，避免两处各自维护计数器（历史上就是两套全局计数器，
/// 互相看不见，更容易撞号）。
pub fn allocate_relay_mux_chan() -> i32 {
    crate::relay::allocate_relay_mux_chan() as i32
}

/// 释放子通道号（会话收尾必须调，否则 7 个槽位迟早占满）。
pub fn release_relay_mux_chan(chan: i32) {
    if (1..=7).contains(&chan) {
        crate::relay::release_relay_mux_chan(chan as u8);
    }
}

// ==== 公共工具：socket 组、档位升级、能力判定、本机地址 ====

/// 调参输入用的结果快照别名。
pub type HealthResult = PunchResult;

fn make_punch_socket_group(first: &Arc<UdpSocket>, count: i32) -> Vec<Arc<UdpSocket>> {
    let count = count.max(1) as usize;
    let mut group = Vec::with_capacity(count);
    group.push(first.clone());
    while group.len() < count {
        match punch_listen(0) {
            Ok(sock) => group.push(sock),
            Err(_) => break,
        }
    }
    group
}

/// 持续重试轮档位升级（DEFAULT→AGGRESSIVE→HARDSYM）。
pub fn escalate_profile_for_round(current: &'static PunchProfile) -> &'static PunchProfile {
    if current.name == PUNCH_HARD_SYM.name {
        return current;
    }
    if current.name == PUNCH_AGGRESSIVE.name {
        return &PUNCH_HARD_SYM;
    }
    &PUNCH_AGGRESSIVE
}

/// host 能力表是否含 cap（房客视角，旧版房主一律不采信）。
pub fn host_supports_cap(room: Option<&Value>, cap: &str) -> bool {
    let Some(Value::Object(map)) = room else {
        return false;
    };
    if map
        .get("hostProtocolVersion")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        == 0
    {
        return false;
    }
    let Some(caps) = map.get("hostCapabilities").and_then(Value::as_array) else {
        return false;
    };
    if caps.is_empty() {
        return false;
    }
    caps.iter().any(|value| value.as_str() == Some(cap))
}

fn probe_shape() -> Option<(bool, usize)> {
    crate::protocol::stun_probe::stun_get_cached_result().map(|result| {
        (
            result.nat_type.symmetric(),
            result.reachable_stun_urls.len(),
        )
    })
}

/// 内网 IP 打分：RFC1918(40) > VPN 26/8、100.64/10(20) > 其他(10)。
pub fn local_ip_score(ip: &str) -> i32 {
    let parts: Vec<&str> = ip.split('.').collect();
    let o2 = parts
        .get(1)
        .and_then(|p| p.parse::<i32>().ok())
        .unwrap_or(-1);
    let mut score = 10;
    if ip.starts_with("10.")
        || ip.starts_with("192.168.")
        || (ip.starts_with("172.") && (16..=31).contains(&o2))
    {
        score = 40;
    } else if ip.starts_with("26.") || (ip.starts_with("100.") && (64..=127).contains(&o2)) {
        score = 20;
    }
    if ip.starts_with("192.168.56.") {
        score -= 100;
    }
    score
}

fn local_ipv4_candidates_cached() -> Vec<String> {
    {
        let guard = lock(&LOCAL_IP_CANDIDATES_CACHE);
        if !guard.0.is_empty() && crate::relay::system_now_ms() - guard.1 < 30_000 {
            return guard.0.clone();
        }
    }
    let candidates = local_ipv4_candidates();
    let mut guard = lock(&LOCAL_IP_CANDIDATES_CACHE);
    guard.0 = candidates.clone();
    guard.1 = crate::relay::system_now_ms();
    candidates
}

/// 本机局域网 IP（全候选打分选优，30s 缓存）。
pub fn get_local_ip() -> Option<String> {
    {
        let guard = lock(&LOCAL_IP_CACHE);
        if !guard.0.is_empty() && crate::relay::system_now_ms() - guard.1 < 30_000 {
            return Some(guard.0.clone());
        }
    }
    let best = local_ip_best();
    if let Some(best) = &best {
        let mut guard = lock(&LOCAL_IP_CACHE);
        guard.0 = best.clone();
        guard.1 = crate::relay::system_now_ms();
    }
    best
}

fn local_ip_best() -> Option<String> {
    local_ipv4_candidates_cached()
        .into_iter()
        .map(|ip| (local_ip_score(&ip), ip))
        .max_by_key(|(score, _)| *score)
        .map(|(_, ip)| ip)
}

/// 本机 IPv4 候选（剔环回/未指定）。
///
/// 两路合并：主机名解析（覆盖已注册地址）+ UDP 路由探测（覆盖未被 DNS 注册的网卡，
/// 如虚拟网卡/USB 网卡）。Go 侧用 `getifaddrs` 枚举全部网卡，UDP 探测是其等价子集。
pub fn local_ipv4_candidates() -> Vec<String> {
    use std::net::ToSocketAddrs;
    let mut out = Vec::new();
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    if !hostname.is_empty() {
        if let Ok(addrs) = (hostname.as_str(), 0u16).to_socket_addrs() {
            for addr in addrs {
                if let SocketAddr::V4(v4) = addr {
                    let ip = v4.ip();
                    if ip.is_loopback() || ip.is_unspecified() {
                        continue;
                    }
                    let text = ip.to_string();
                    if !out.contains(&text) {
                        out.push(text);
                    }
                }
            }
        }
    }
    for ip in local_ipv4_via_routes() {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    #[cfg(windows)]
    for ip in local_ipv4_windows_adapters() {
        if !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

#[cfg(windows)]
fn local_ipv4_windows_adapters() -> Vec<String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_INFO,
        GAA_FLAG_SKIP_FRIENDLY_NAME, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    unsafe {
        let mut size = 0_u32;
        let flags = GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_DNS_INFO
            | GAA_FLAG_SKIP_FRIENDLY_NAME
            | GAA_FLAG_SKIP_MULTICAST;
        let result = GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut size,
        );
        if result != 111 || size == 0 {
            return Vec::new();
        }
        let mut buffer = vec![0_u8; size as usize];
        let result = GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
            &mut size,
        );
        if result != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut adapter = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !adapter.is_null() {
            let mut address = (*adapter).FirstUnicastAddress;
            while !address.is_null() {
                let socket = (*address).Address.lpSockaddr;
                if !socket.is_null() && (*socket).sa_family as u32 == AF_INET as u32 {
                    let raw = (*socket.cast::<SOCKADDR_IN>()).sin_addr.S_un.S_addr;
                    let ip = std::net::Ipv4Addr::from(raw.to_le_bytes());
                    if !ip.is_loopback() && !ip.is_unspecified() {
                        out.push(ip.to_string());
                    }
                }
                address = (*address).Next;
            }
            adapter = (*adapter).Next;
        }
        out
    }
}

/// 用 UDP `connect` 让系统选路，读回本地出口地址（无额外依赖）。
///
/// 覆盖多个默认网关（多网卡/多出口），每个目标给出当前路由选中的本机地址。
fn local_ipv4_via_routes() -> Vec<String> {
    use std::net::{Ipv4Addr, UdpSocket};
    // 公共 DNS + 保留段目标，覆盖面尽量宽
    const PROBE_TARGETS: [&str; 4] = ["8.8.8.8", "1.1.1.1", "114.114.114.114", "10.255.255.255"];
    let mut out: Vec<String> = Vec::new();
    for target in PROBE_TARGETS {
        let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
            continue;
        };
        // connect 不发包，只让内核选中路由
        if socket.connect((target, 53)).is_err() {
            continue;
        }
        if let Ok(local) = socket.local_addr() {
            if let std::net::IpAddr::V4(ip) = local.ip() {
                if ip.is_loopback() || ip.is_unspecified() {
                    continue;
                }
                let text = ip.to_string();
                if !out.contains(&text) {
                    out.push(text);
                }
            }
        }
    }
    out
}

/// 本机 IPv6 连通性（结果 60s 缓存）。
pub fn verify_ipv6_connectivity() -> bool {
    {
        let guard = lock(&IPV6_CACHE);
        if crate::relay::system_now_ms() - guard.1 < 60_000 {
            return guard.0;
        }
    }
    let result = if !has_usable_ipv6_address() {
        false
    } else {
        ipv6_probe_targets()
    };
    let mut guard = lock(&IPV6_CACHE);
    guard.0 = result;
    guard.1 = crate::relay::system_now_ms();
    result
}

/// 本机是否有可用 GUA（ipv6_direct.go fbHasIPv6Connectivity）：
/// 非回环、非链路本地、非 ULA(fc/fd) 即视为可用。
pub fn has_usable_ipv6_address() -> bool {
    local_ipv6_candidates().into_iter().any(|ip| {
        let text = ip.to_ascii_lowercase();
        !text.starts_with("fc") && !text.starts_with("fd")
    })
}

/// 本机 IPv6 候选（剔环回 / 未指定 / 链路本地）。
pub fn local_ipv6_candidates() -> Vec<String> {
    use std::net::ToSocketAddrs;
    let mut out = Vec::new();
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    if hostname.is_empty() {
        return out;
    }
    let Ok(addrs) = (hostname.as_str(), 0u16).to_socket_addrs() else {
        return out;
    };
    for addr in addrs {
        if let SocketAddr::V6(v6) = addr {
            let ip = v6.ip();
            if ip.is_loopback() || ip.is_unspecified() || is_link_local_v6(ip) {
                continue;
            }
            let text = ip.to_string();
            if !out.contains(&text) {
                out.push(text);
            }
        }
    }
    out
}

fn is_link_local_v6(ip: &std::net::Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// 探测目标（ipv6_direct.go fbIPv6TestTargets），端口 53。
const IPV6_TEST_TARGETS: [&str; 2] = ["2001:4860:4860::8888", "2001:4860:4860::8844"];
const IPV6_TEST_PORT: u16 = 53;
const IPV6_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// 任一目标 TCP:53 连通即算有 IPv6 出口（Go 同语义；地址不落日志）。
fn ipv6_probe_targets() -> bool {
    use std::net::ToSocketAddrs;
    for target in IPV6_TEST_TARGETS {
        let Ok(addrs) = (target, IPV6_TEST_PORT).to_socket_addrs() else {
            continue;
        };
        for addr in addrs {
            if !addr.is_ipv6() {
                continue;
            }
            if tcp_connect_blocking(addr, IPV6_PROBE_TIMEOUT) {
                return true;
            }
        }
    }
    false
}

/// 同步 TCP 连通测试（结果只用于布尔判定，不保留连接）。
fn tcp_connect_blocking(addr: SocketAddr, timeout: Duration) -> bool {
    use std::net::TcpStream;
    TcpStream::connect_timeout(&addr, timeout).is_ok()
}

/// TCP SimOpen 互连：同端口 bind/listen 常驻，与 connect 窗口并发。
pub async fn tcp_punch_connect<W>(
    remote_ip: &str,
    port: i32,
    attempts: i32,
    won: W,
) -> Option<tokio::net::TcpStream>
where
    W: Fn() -> bool + Send + Sync + Clone + 'static,
{
    tcp_punch_connect_with_local(remote_ip, port, attempts, won, None).await
}

#[cfg(test)]
pub(crate) async fn tcp_punch_connect_from<W>(
    remote_ip: &str,
    local_ip: std::net::IpAddr,
    port: i32,
    attempts: i32,
    won: W,
) -> Option<tokio::net::TcpStream>
where
    W: Fn() -> bool + Send + Sync + Clone + 'static,
{
    tcp_punch_connect_with_local(remote_ip, port, attempts, won, Some(local_ip)).await
}

async fn tcp_punch_connect_with_local<W>(
    remote_ip: &str,
    port: i32,
    attempts: i32,
    won: W,
    local_ip: Option<std::net::IpAddr>,
) -> Option<tokio::net::TcpStream>
where
    W: Fn() -> bool + Send + Sync + Clone + 'static,
{
    if remote_ip.is_empty() || !(1..=65535).contains(&port) || won() {
        return None;
    }
    let port = port as u16;
    let ip: std::net::IpAddr = remote_ip.trim_matches(['[', ']']).parse().ok()?;
    let bind_ip = local_ip.unwrap_or_else(|| {
        if ip.is_ipv4() {
            if ip == std::net::Ipv4Addr::LOCALHOST {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv4Addr::UNSPECIFIED.into()
            }
        } else {
            std::net::Ipv6Addr::UNSPECIFIED.into()
        }
    });
    let local = SocketAddr::new(bind_ip, port);
    let socket = if ip.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else {
        tokio::net::TcpSocket::new_v6()
    }
    .ok()?;
    let _ = socket.set_reuseaddr(true);
    socket.bind(local).ok()?;
    // 不能先 listen 再 bind 同端口 connect：Windows 会拒绝第二个绑定。
    // 先起 connect，再让同端口 listener 就绪，二者在整个窗口并行。
    let target = SocketAddr::new(ip, port);
    drop(socket);
    let connect_won = won.clone();
    let mut connect = Box::pin(async move {
        let deadline = tokio::time::Instant::now() + TCP_PUNCH_CONNECT_WINDOW;
        for _ in 0..attempts.max(1) {
            if connect_won() || tokio::time::Instant::now() >= deadline {
                break;
            }
            let socket = if ip.is_ipv4() {
                tokio::net::TcpSocket::new_v4()
            } else {
                tokio::net::TcpSocket::new_v6()
            };
            if let Ok(socket) = socket {
                let _ = socket.set_reuseaddr(true);
                if socket.bind(local).is_ok() {
                    if let Ok(Ok(stream)) =
                        tokio::time::timeout(TCP_PUNCH_CONNECT_TIMEOUT, socket.connect(target))
                            .await
                    {
                        let _ = stream.set_nodelay(true);
                        return Some(stream);
                    }
                }
            }
            let jitter = 50 + (nano_seed() % 200);
            tokio::time::sleep(Duration::from_millis(jitter)).await;
        }
        None
    });
    let accept_deadline = tokio::time::Instant::now() + TCP_PUNCH_LISTEN_WINDOW;
    let listener = {
        let socket = if ip.is_ipv4() {
            tokio::net::TcpSocket::new_v4()
        } else {
            tokio::net::TcpSocket::new_v6()
        }
        .ok()?;
        let _ = socket.set_reuseaddr(true);
        socket.bind(local).ok()?;
        socket.listen(64).ok()?
    };
    let result = tokio::select! {
        stream = &mut connect => stream,
        accepted = async {
            loop {
                if won() {
                    return None;
                }
                let remaining = accept_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                let wait = TCP_PUNCH_ACCEPT_POLL.min(remaining);
                match tokio::time::timeout(wait, listener.accept()).await {
                    Ok(Ok((stream, peer))) if peer.ip() == ip => {
                        let _ = stream.set_nodelay(true);
                        return Some(stream);
                    }
                    Ok(Ok(_)) | Ok(Err(_)) | Err(_) => {}
                }
            }
        } => accepted,
    };
    if result.is_none() {
        let _ = tokio::time::timeout(Duration::from_millis(10), &mut connect).await;
    }
    result
}

/// 抖动种子（无需 rand 依赖）。
fn nano_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0)
}

/// `TcpBridge` 到 TURN 编排器 `BridgeHandle` 的适配（仅转发 stop）。
pub struct TcpBridgeHandle(pub Arc<crate::net::bridge::TcpBridge>);

impl crate::protocol::turn_flow::BridgeHandle for TcpBridgeHandle {
    fn stop(&self) {
        self.0.stop();
    }
}

/// 房内中继派发扇出：热备请求只派一人（对齐模组端 dispatchRelaySetup）。
pub(crate) fn relay_dispatch_fanout(standby: bool) -> usize {
    if standby {
        1
    } else {
        3
    }
}

/// `"ip:port"` 解析（IPv4/IPv6 字面量）。
pub fn parse_ip_port(ip: &str, port: i32) -> Option<SocketAddr> {
    if ip.is_empty() || !(1..=65535).contains(&port) {
        return None;
    }
    let text = ip.trim_matches(['[', ']']);
    let addr: std::net::IpAddr = text.parse().ok()?;
    Some(SocketAddr::new(addr, port as u16))
}

/// 打一条中继腿：punch 成功后包成 RudpConn（已 start）。
async fn punch_relay_leg(target: SocketAddr, budget: Duration) -> Option<Arc<RudpConn>> {
    let sock = punch_listen(0).ok()?;
    let puncher = Puncher::new_puncher(Some(sock.clone()), None, None, None);
    puncher.set_target(target);
    let outcome = tokio::time::timeout(
        budget,
        puncher.punch_prediction(i32::from(target.port()), 0, false),
    )
    .await
    .ok()?;
    if !outcome.success() {
        return None;
    }
    let (win_conn, actual) = puncher.win();
    let win_sock = win_conn.unwrap_or(sock);
    let rc = RudpConn::new(win_sock, actual);
    rc.start();
    Some(rc)
}
