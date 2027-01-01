//! TURN 中继编排（Go turn_flow.go 逐函数迁移）
//! guest：拉节点→探测→allocate→BIND→发 turn_alloc→等 turn_ready
//! host：收 turn_alloc→BIND→turn_ready→后台升直连

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::UdpSocket;

use super::std_turn::{
    std_turn_allocate, std_turn_channel_bind, std_turn_channel_bind_quiet, std_turn_close,
    std_turn_refresh_quiet, StdTurnSession,
};
use super::turn::DEFAULT_LIFETIME;
use super::turn_client::{
    std_turn_fetch_cred, turn_allocate, turn_bind_with_retry, turn_fetch_node_list,
    turn_probe_nodes, turn_release, turn_remember_good_node, TurnAllocation, TurnNodeInfo,
    TurnPathCodec, TurnSession, TURN_BIND_OK, TURN_BIND_ROLE_CONFLICT, TURN_KEEPALIVE_INTERVAL,
    TURN_ROLE_GUEST, TURN_ROLE_HOST,
};
use crate::api::ApiClient;
use crate::protocol::punch_auth::derive_direct_key;
use crate::transport::rudp_conn::{
    ChannelDataPathCodec, LogFn, RudpConn, RESIDENT_BRIDGE_CAPABILITY,
};

// ---- 常量（逐条抄录）----

/// 首拍复查间隔 10s
pub const TURN_READY_FIRST_CHECK: Duration = Duration::from_secs(10);
/// 判死基线 30s
pub const TURN_READY_BASE_WAIT: Duration = Duration::from_secs(30);
/// 信令不健康展期 20s
pub const TURN_READY_DEGRADED_EXTEND: Duration = Duration::from_secs(20);
/// 最多展期到第 3 轮
pub const TURN_READY_MAX_ROUND: i32 = 3;
/// 首拍触发点 20s
pub const TURN_READY_TIMEOUT: Duration = Duration::from_secs(20);
/// guest 总预算 35s
pub const TURN_TOTAL_BUDGET: Duration = Duration::from_secs(35);
/// turn_ready 重发 4s
pub const TURN_READY_RESEND_DELAY: Duration = Duration::from_secs(4);
/// 标准 TURN 保活 240s
pub const STD_TURN_KEEPALIVE_EVERY: Duration = Duration::from_secs(240);
/// 单操作超时 8000ms
pub const STD_TURN_OP_TIMEOUT_MS: i32 = 8000;
/// 标准 TURN 通道号
pub const STD_TURN_CHANNEL: u16 = 0x4000;

/// 阶段名
pub const PHASE_TURN: &str = "turn";
pub const STATUS_TRYING: &str = "trying";
pub const STATUS_SUCCESS: &str = "success";
pub const STATUS_FAILED: &str = "failed";
/// TURN 失败键
pub const KEY_AUTO_TURN_FAILED: &str = "voxlink.turn.failed";
/// 标准 TURN 能力名
pub const CAP_STD_TURN_V1: &str = "stdTurnV1";
/// 单条 MC 连接零下行判死窗：房主侧一传输一会话，超时即重建承载。
pub const SESSION_NO_DOWNLINK_MS: i64 = 6_000;
/// 重建冷却：同一条连接不反复触发。
pub const SESSION_REBUILD_COOLDOWN_MS: i64 = 20_000;

// ---- 信令字段取值（对齐 sigStr/sigInt/sigInt64/sigBool）----

pub fn turn_sig_str(data: &Value, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub fn turn_sig_int(data: &Value, key: &str) -> i32 {
    match data.get(key) {
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                value as i32
            } else {
                // Go roomInt 对 float64 直接截断
                number.as_f64().map(|value| value as i32).unwrap_or(0)
            }
        }
        _ => 0,
    }
}

pub fn turn_sig_int64(data: &Value, key: &str) -> i64 {
    data.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub fn turn_sig_bool(data: &Value, key: &str) -> bool {
    data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn turn_room_int(room: &Value, key: &str) -> i32 {
    room.get(key)
        .and_then(Value::as_i64)
        .map(|value| value as i32)
        .unwrap_or(0)
}

// ---- 房主能力表判定 ----

/// 取 hostCapabilities 数组
pub fn host_capabilities_of(room: &Value) -> Vec<Value> {
    room.get("hostCapabilities")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// 房主是否旧版（无能力）
pub fn host_is_legacy(room: Option<&Value>) -> bool {
    let Some(room) = room else { return true };
    if turn_room_int(room, "hostProtocolVersion") == 0 {
        return true;
    }
    host_capabilities_of(room).is_empty()
}

/// 房主能力表是否含 cap
pub fn host_supports_cap(room: Option<&Value>, cap: &str) -> bool {
    if host_is_legacy(room) {
        return false;
    }
    let Some(room) = room else { return false };
    host_capabilities_of(room)
        .iter()
        .any(|item| item.as_str() == Some(cap))
}

/// 房主是否支持标准 TURN
pub fn host_supports_std_turn(room: Option<&Value>) -> bool {
    host_supports_cap(room, CAP_STD_TURN_V1)
}

/// 对端能力表是否含 cap
pub fn peer_caps_contain(data: &Value, cap: &str) -> bool {
    data.get("clientCapabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| caps.iter().any(|item| item.as_str() == Some(cap)))
}

/// 对端是否旧版加入者
pub fn peer_data_is_legacy(data: Option<&Value>) -> bool {
    let Some(data) = data else { return true };
    if turn_room_int(data, "clientProtocolVersion") == 0 {
        return true;
    }
    data.get("clientCapabilities")
        .and_then(Value::as_array)
        .is_none_or(|caps| caps.is_empty())
}

/// 已登记形态的旧版判定
pub fn peer_caps_legacy(caps: &[String], protocol_version: i32) -> bool {
    protocol_version == 0 || caps.is_empty()
}

// ---- 打洞钩子类型 ----

/// 打洞结果
pub struct PunchOutcome {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
}

/// 打洞异步入口
pub type PunchFuture = Pin<Box<dyn Future<Output = Option<PunchOutcome>> + Send>>;
pub type PunchFn = Arc<dyn Fn(SocketAddr, Duration) -> PunchFuture + Send + Sync>;

/// 桥句柄
pub trait BridgeHandle: Send + Sync {
    fn stop(&self);
}

/// 客人桥（地址 + 句柄）
#[derive(Clone)]
pub struct GuestBridge {
    pub address: String,
    pub handle: Arc<dyn BridgeHandle>,
}

/// 停止信号（幂等）
#[derive(Clone, Default)]
pub struct StopHandle(Arc<std::sync::atomic::AtomicBool>);

impl StopHandle {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn stop(&self) {
        self.0.store(true, SeqCst);
    }
    pub fn is_stopped(&self) -> bool {
        self.0.load(SeqCst)
    }
}

// ---- 引擎钩子（默认空实现）----

pub trait TurnHost: Send + Sync {
    fn net_log(&self, _level: &str, _msg: &str) {}
    fn notify_state(&self, _phase: &str, _status: &str, _address: &str, _reason: &str) {}
    fn send_signal(&self, _kind: &str, _to: &str, _data: Value) -> bool {
        false
    }
    fn snapshot_room(&self) -> Option<Value> {
        None
    }
    fn api(&self) -> Option<Arc<ApiClient>> {
        None
    }
    fn base_url(&self) -> String {
        String::new()
    }
    fn is_host(&self) -> bool {
        false
    }
    fn session_present(&self) -> bool {
        true
    }
    fn host_port(&self) -> i32 {
        0
    }
    fn client_id(&self) -> String {
        String::new()
    }
    fn room_code(&self) -> String {
        String::new()
    }
    fn session_token(&self) -> String {
        String::new()
    }
    fn signal_unhealthy(&self) -> bool {
        false
    }
    /// 本端 UDP/STUN 全阻。
    fn udp_blocked(&self) -> bool {
        false
    }
    fn request_signal_catch_up(&self) {}
    fn p2p_peer_connected(&self) -> bool {
        false
    }
    /// 直连是否已证实（收到过对端 RUDP 帧）；未证实不得拦 TURN。
    fn p2p_peer_confirmed(&self, _from: &str) -> bool {
        self.p2p_peer_connected()
    }
    fn start_host_lazy_bridge(&self, _transport: Arc<RudpConn>, _host_port: i32) {}
    fn start_guest_bridge(
        &self,
        _transport: Arc<RudpConn>,
        _down: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<GuestBridge, String> {
        Err("本地桥未接线".to_owned())
    }
    fn try_carrier_swap(&self, _transport: &Arc<RudpConn>) -> bool {
        false
    }
    /// 是否已有打的洞桥在承载（TURN 热切的前提）；不得把 TURN 自身算进去。
    fn punched_bridge_running(&self) -> bool {
        false
    }
    fn relay_fail_or_auto(&self, _key: &str, _text: &str) {}
    /// 是否已武装"下一段载具热切"（会话收尾后重建承载时用）。
    fn carrier_swap_armed(&self) -> bool {
        false
    }
    /// 武装热切：下一段 TURN 建好后走 swap，本地端口不动。
    fn arm_carrier_swap(&self) {}
    /// 触发一次承载重建（不碰本地桥）。
    fn request_carrier_rebuild(&self) {}
    fn auto_relay_failover_or_end(&self, _key: &str, _text: &str) {}
    fn relay_recovered(&self) -> bool {
        false
    }
    fn relay_bridge_down(&self) {}
    fn joiner_journal_start(&self) {}
    fn arm_relay_verify_watchdog(&self, _turn_path: bool) {}
    fn relay_attempt_current(&self) -> i64 {
        0
    }
    fn relay_success(&self, _attempt: i64, _address: &str) {}
    fn on_hotstandby_promote(&self, _transport: &Arc<RudpConn>) {}
    fn on_hotstandby_bridge_failed(&self) {}
    fn set_relay_bridge(&self, _bridge: Arc<dyn BridgeHandle>) {}
    fn my_mapped(&self) -> Option<SocketAddr> {
        None
    }
    fn peer_mapped(&self) -> Option<SocketAddr> {
        None
    }
    fn punch(&self) -> Option<PunchFn> {
        None
    }
    fn logf(&self) -> Option<LogFn> {
        None
    }
}

// ---- 可拨旋钮（默认即模组常量）----

pub struct TurnKnobs {
    pub ready_first_check: Duration,
    pub ready_base_wait: Duration,
    pub ready_degraded_extend: Duration,
    pub ready_max_round: i32,
    pub ready_timeout: Duration,
    pub total_budget: Duration,
    pub ready_resend_delay: Duration,
    pub keepalive_interval: Duration,
    pub std_keepalive_every: Duration,
    pub std_op_timeout_ms: i32,
    pub bind_rounds: usize,
    pub probe_nodes: bool,
    pub bg_monitor_period: Duration,
    pub bg_window: Duration,
    pub switch_watch_period: Duration,
    pub switch_drop_delay: Duration,
    pub switch_streak_needed: i32,
    pub secondary_alive_window: Duration,
    pub bg_punch_timeout: Duration,
    pub standby_punch_timeout: Duration,
    pub hotstandby_keepalive_every: Duration,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Default for TurnKnobs {
    fn default() -> Self {
        Self {
            ready_first_check: TURN_READY_FIRST_CHECK,
            ready_base_wait: TURN_READY_BASE_WAIT,
            ready_degraded_extend: TURN_READY_DEGRADED_EXTEND,
            ready_max_round: TURN_READY_MAX_ROUND,
            ready_timeout: TURN_READY_TIMEOUT,
            total_budget: TURN_TOTAL_BUDGET,
            ready_resend_delay: TURN_READY_RESEND_DELAY,
            keepalive_interval: TURN_KEEPALIVE_INTERVAL,
            std_keepalive_every: STD_TURN_KEEPALIVE_EVERY,
            std_op_timeout_ms: STD_TURN_OP_TIMEOUT_MS,
            bind_rounds: 3,
            probe_nodes: true,
            bg_monitor_period: Duration::from_secs(30),
            bg_window: Duration::from_secs(360),
            switch_watch_period: Duration::from_secs(1),
            switch_drop_delay: Duration::from_secs(11),
            switch_streak_needed: 6,
            secondary_alive_window: Duration::from_millis(2000),
            bg_punch_timeout: Duration::from_secs(5),
            standby_punch_timeout: Duration::from_secs(10),
            hotstandby_keepalive_every: Duration::from_secs(15),
            now_ms: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as i64)
                    .unwrap_or(0)
            }),
        }
    }
}

// ---- 共享状态 ----

/// TURN 会话状态（单锁保护）
#[derive(Default)]
pub struct TurnCore {
    pub session: Option<Arc<TurnSession>>,
    pub std_session: Option<Arc<StdTurnSession>>,
    pub transport: Option<Arc<RudpConn>>,
    pub bridge: Option<Arc<dyn BridgeHandle>>,
    pub keepalive: Option<StopHandle>,
    pub ready_applied: bool,
    pub peer_id: String,
    pub in_flight: bool,
    pub p2p_done: bool,
    // 后台升直连
    pub hotstandby: Option<Arc<RudpConn>>,
    pub hotstandby_kb: Option<StopHandle>,
    pub bg_monitor: Option<StopHandle>,
    pub bg_deadline_ms: i64,
    pub switch_watch: Option<StopHandle>,
    pub switch_streak: i32,
    pub switch_rollbacks: i32,
    pub bg_punch_won: bool,
    pub p2p_given_up: bool,
    pub switched_to_p2p: bool,
    pub bg_ticks: i64,
    pub bg_attempts: i64,
    pub standby_attempts: i64,
}

/// 共享状态 + 纪元
#[derive(Default)]
pub struct TurnShared {
    core: Mutex<TurnCore>,
    epoch: AtomicI64,
}

impl TurnShared {
    /// 纪元 +1（作废旧异步链）
    pub fn bump(&self) -> i64 {
        self.epoch.fetch_add(1, SeqCst) + 1
    }

    /// 当前纪元
    pub fn epoch(&self) -> i64 {
        self.epoch.load(SeqCst)
    }
}

/// TURN 编排器
#[derive(Clone)]
pub struct TurnOrchestrator {
    pub(crate) shared: Arc<TurnShared>,
    pub(crate) host: Arc<dyn TurnHost>,
    pub(crate) knobs: Arc<TurnKnobs>,
}

impl TurnOrchestrator {
    pub fn new(host: Arc<dyn TurnHost>) -> Self {
        Self::with_knobs(host, Arc::new(TurnKnobs::default()))
    }

    pub fn with_knobs(host: Arc<dyn TurnHost>, knobs: Arc<TurnKnobs>) -> Self {
        Self {
            shared: Arc::new(TurnShared::default()),
            host,
            knobs,
        }
    }

    pub fn host(&self) -> &Arc<dyn TurnHost> {
        &self.host
    }

    pub fn shared(&self) -> Arc<TurnShared> {
        self.shared.clone()
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, TurnCore> {
        self.shared
            .core
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn now_ms(&self) -> i64 {
        (self.knobs.now_ms)()
    }

    // ---- 引擎辅助 ----

    /// 异步链在途标记（Go 的 turnInFlight）
    fn mark_in_flight(&self) {
        let mut core = self.lock();
        core.in_flight = true;
        core.ready_applied = false;
    }

    /// TURN 是否在用
    pub fn turn_active(&self) -> bool {
        let core = self.lock();
        core.session.is_some() || core.std_session.is_some()
    }

    /// 调用方已持锁时判 TURN 是否在用（不得重复加锁）
    pub(crate) fn turn_active_core(core: &TurnCore) -> bool {
        core.session.is_some() || core.std_session.is_some()
    }

    /// 是否在途
    pub fn turn_still_in_flight(&self) -> bool {
        self.lock().in_flight
    }

    /// guest 直连是否已赢
    pub fn p2p_guest_done(&self) -> bool {
        self.lock().p2p_done
    }

    /// 标记 guest 直连完成（引擎/用例）
    pub fn mark_p2p_done(&self, done: bool) {
        self.lock().p2p_done = done;
    }

    /// turn_ready 是否就绪
    pub fn turn_ready(&self) -> bool {
        let transport = self.lock().transport.clone();
        transport.is_some_and(|tr| tr.is_connected())
    }

    /// 抓当前纪元
    pub fn turn_epoch_now(&self) -> i64 {
        self.shared.epoch.load(SeqCst)
    }

    /// 异步写回屏障
    pub fn turn_write_back_allowed(&self, epoch: i64, need_in_flight: bool) -> bool {
        if self.shared.epoch.load(SeqCst) != epoch || !self.host.session_present() {
            return false;
        }
        if need_in_flight && !self.lock().in_flight {
            return false;
        }
        true
    }

    /// host→guest 失败回执
    pub fn send_turn_nack(&self, to: &str, reason: &str) {
        self.host
            .send_signal("turn_nack", to, json!({ "reason": reason }));
    }

    // ---- 保活 ----

    fn stop_turn_keepalive(&self) {
        if let Some(handle) = self.lock().keepalive.take() {
            handle.stop();
        }
    }

    /// 停保活（供 turn_bg 静默释放复用）
    pub(crate) fn stop_keepalive_public(&self) {
        self.stop_turn_keepalive();
    }

    fn spawn_keepalive(&self, body: Arc<dyn Fn() + Send + Sync>, every: Duration) {
        self.stop_turn_keepalive();
        let handle = StopHandle::new();
        self.lock().keepalive = Some(handle.clone());
        let flag = handle.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if flag.is_stopped() {
                    return;
                }
                body();
            }
        });
    }

    /// v1 保活 15s
    pub fn start_turn_keepalive(&self, session: Arc<TurnSession>) {
        let every = self.knobs.keepalive_interval;
        self.spawn_keepalive(Arc::new(move || session.send_keepalive()), every);
    }

    /// 标准保活 240s
    pub fn start_std_turn_keepalive(&self, session: Arc<StdTurnSession>) {
        let every = self.knobs.std_keepalive_every;
        self.spawn_keepalive(
            Arc::new(move || {
                std_turn_refresh_quiet(&session, DEFAULT_LIFETIME);
                std_turn_channel_bind_quiet(&session);
            }),
            every,
        );
    }

    // ---- 全量拆除 ----

    /// 全量拆除 TURN
    pub fn teardown_turn(&self, notify_fail: bool) {
        let promoted = self.promote_hotstandby_on_turn_death();
        let mut notify_fail = notify_fail;
        if promoted {
            notify_fail = false;
        }
        // 纪元 +1：作废旧异步链
        self.shared.epoch.fetch_add(1, SeqCst);
        let (session, std_session, transport, bridge, is_host) = {
            let mut core = self.lock();
            let session = core.session.take();
            let std_session = core.std_session.take();
            let transport = core.transport.take();
            let bridge = core.bridge.take();
            core.in_flight = false;
            core.ready_applied = false;
            core.peer_id.clear();
            (session, std_session, transport, bridge, self.host.is_host())
        };

        self.stop_turn_keepalive();
        self.stop_turn_bg_monitor_internal();
        self.stop_turn_switch_watch();
        self.stop_hotstandby_keepalive();
        if !promoted {
            let standby = self.lock().hotstandby.take();
            if let Some(standby) = standby {
                let _ = standby.close();
            }
        }
        if let Some(session) = session {
            let session_id = session.session_id_hex().to_owned();
            session.unbind();
            if let Some(api) = self.host.api() {
                let base = self.host.base_url();
                let code = self.host.room_code();
                let client_id = self.host.client_id();
                let token = self.host.session_token();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        super::turn_client::turn_release(
                            &api,
                            &base,
                            &code,
                            &client_id,
                            &token,
                            &session_id,
                        )
                        .await;
                    });
                }
            }
        }
        if let Some(std_session) = std_session {
            std_turn_close(&std_session);
        }
        if let Some(bridge) = bridge {
            // guest 侧的桥是**常驻监听**（玩家手里那条 127.0.0.1:端口）。
            // 换承载/传输判死都只该换腿，不能把监听一起带走——旧形态在这里 stop()，
            // 于是传输一断端口就消失（实测 54986 → 56206），玩家复制好的地址当场失效。
            // 会话真正结束（退房/退出）由 Engine::teardown → stop_guest_bridge() 统一收尾。
            if is_host {
                bridge.stop();
            }
        }
        if let Some(transport) = transport {
            let _ = transport.close();
        }
        if notify_fail && !is_host {
            self.host
                .relay_fail_or_auto(KEY_AUTO_TURN_FAILED, "TURN 中继建立失败");
        }
    }

    // ---- guest：触发与主流程 ----

    /// 玩家点击 TURN 中继
    pub fn use_turn_relay(&self) -> Result<(), String> {
        {
            let mut core = self.lock();
            if !self.host.session_present() || self.host.is_host() {
                return Err("仅房客可使用 TURN 中继".to_owned());
            }
            if core.in_flight || core.session.is_some() || core.std_session.is_some() {
                return Ok(());
            }
            if core.p2p_done {
                self.host.net_log("info", "直连已建立，跳过 TURN 请求");
                return Ok(());
            }
            core.in_flight = true;
            core.ready_applied = false;
        }
        let code = self.host.room_code();
        let token = self.host.session_token();
        let client_id = self.host.client_id();
        let room = self.host.snapshot_room();
        let me = self.clone();
        tokio::spawn(async move { me.turn_guest_flow(code, token, client_id, room).await });
        Ok(())
    }

    /// guest 主流程
    pub async fn turn_guest_flow(
        &self,
        code: String,
        token: String,
        client_id: String,
        room: Option<Value>,
    ) {
        self.host.notify_state(PHASE_TURN, STATUS_TRYING, "", "");
        self.host.net_log("info", "TURN 中继：正在选择节点…");
        let budget = self.arm_total_budget();
        self.turn_guest_flow_inner(code, token, client_id, room)
            .await;
        budget.stop();
    }

    /// 35s 总预算
    fn arm_total_budget(&self) -> StopHandle {
        let handle = StopHandle::new();
        let flag = handle.clone();
        let me = self.clone();
        let budget = self.knobs.total_budget;
        tokio::spawn(async move {
            tokio::time::sleep(budget).await;
            if flag.is_stopped() {
                return;
            }
            if !me.p2p_guest_done() && !me.turn_ready() {
                me.host.net_log("warn", "TURN 流程总超时（35s），拆除");
                me.teardown_turn(true);
            }
        });
        handle
    }

    async fn turn_guest_flow_inner(
        &self,
        code: String,
        token: String,
        client_id: String,
        room: Option<Value>,
    ) {
        let Some(api) = self.host.api() else {
            self.host
                .net_log("warn", "TURN 节点列表获取失败: 无可用节点");
            self.teardown_turn(true);
            return;
        };
        let base = self.host.base_url();
        let nodes = turn_fetch_node_list(&api, &base).await;
        let nodes = match nodes {
            Ok(nodes) if !nodes.is_empty() => nodes,
            Ok(_) => {
                self.host
                    .net_log("warn", "TURN 节点列表获取失败: 无可用节点");
                self.teardown_turn(true);
                return;
            }
            Err(err) => {
                self.host
                    .net_log("warn", &format!("TURN 节点列表获取失败: {err}"));
                self.teardown_turn(true);
                return;
            }
        };
        let mut probed: Vec<super::turn_client::TurnProbeResult> = if self.knobs.probe_nodes {
            match super::turn_client::turn_cached_probe_results(&self.host.base_url()) {
                Some(cached) => {
                    self.host.net_log("info", "TURN 使用预热节点缓存");
                    cached
                }
                None => {
                    let fresh = turn_probe_nodes(&nodes).await;
                    super::turn_client::turn_store_probe_results(&self.host.base_url(), &fresh);
                    fresh
                }
            }
        } else {
            nodes
                .iter()
                .map(|node| super::turn_client::TurnProbeResult {
                    node: node.clone(),
                    rtt_ms: 0,
                })
                .collect()
        };
        // UDP 全阻时优先 TCP 承载节点。
        if self.host.udp_blocked() {
            super::turn_client::turn_prefer_tcp_carrier(&mut probed);
        }
        let Some(first) = probed.first() else {
            self.teardown_turn(true);
            return;
        };
        let node: TurnNodeInfo = first.node.clone();
        if first.rtt_ms < 0 {
            self.host
                .net_log("warn", "全部节点探测超时，仍尝试 bind（弱网）");
        } else {
            self.host.net_log(
                "info",
                &format!(
                    "已选节点 {}（rtt={}ms 负载={}/{}）",
                    node.id, first.rtt_ms, node.sessions, node.max_sessions
                ),
            );
        }
        turn_remember_good_node(&node.id);

        if node.std_turn_port > 0 && host_supports_cap(room.as_ref(), CAP_STD_TURN_V1) {
            self.host
                .net_log("info", "节点声明 stdTurnV1：优先标准 TURN（RFC 5766）");
            // 标准 TURN 与自研 v1 必须互补：标准那条路失败（凭证/allocate/channel
            // 任一环节不通）时自动回落到单端口自研协议，而不是直接判失败。
            // 这是"单端口服务器 + 标准 TURN 客户端"能混跑的前提。
            if self
                .std_turn_guest_flow(node.clone(), code.clone(), token.clone(), client_id.clone())
                .await
            {
                return;
            }
            self.host
                .net_log("warn", "标准 TURN 未建立，回落到自研 TURN v1（单端口）");
        }
        self.turn_v1_guest_flow(node, code, token, client_id, room)
            .await;
    }

    /// 自定义协议 v1
    pub async fn turn_v1_guest_flow(
        &self,
        node: TurnNodeInfo,
        code: String,
        token: String,
        client_id: String,
        room: Option<Value>,
    ) {
        let epoch = self.turn_epoch_now();
        self.mark_in_flight();
        self.host.net_log("info", "TURN 中继：正在分配会话…");
        let Some(api) = self.host.api() else {
            self.host.net_log("warn", "TURN allocate 失败");
            self.teardown_turn(true);
            return;
        };
        let base = self.host.base_url();
        let alloc = turn_allocate(&api, &base, &code, &client_id, &token, &node.id).await;
        let Some(alloc) = alloc else {
            self.host.net_log("warn", "TURN allocate 失败");
            self.teardown_turn(true);
            return;
        };
        // 竞态二次检查：直连可能已打通
        if self.p2p_guest_done() && !self.turn_active() {
            turn_release(
                &api,
                &base,
                &code,
                &client_id,
                &token,
                &alloc.session_id_hex,
            )
            .await;
            self.teardown_turn(false);
            return;
        }

        let session = TurnSession::new(&alloc, TURN_ROLE_GUEST, &alloc.guest_ticket).await;
        let logf = self.host.logf();
        let bind_code = turn_bind_with_retry(&session, self.knobs.bind_rounds, logf.as_ref()).await;
        let mut bind_code = bind_code;
        if bind_code == TURN_BIND_ROLE_CONFLICT {
            bind_code = TURN_BIND_OK;
            self.host
                .net_log("info", "TURN bind ROLE_CONFLICT 容忍（会话已绑定）");
        }
        if bind_code != TURN_BIND_OK {
            self.host
                .net_log("warn", &format!("TURN bind 失败 code={bind_code}"));
            session.unbind();
            self.teardown_turn(true);
            return;
        }
        // 写回屏障
        if !self.turn_write_back_allowed(epoch, true) {
            session.unbind();
            self.host
                .net_log("warn", "TURN 流程在 bind 期间被取消，丢弃会话");
            return;
        }

        let (sock, endpoint) = {
            let mut core = self.lock();
            core.session = Some(session.clone());
            core.peer_id = "host".to_owned();
            (session.socket(), session.endpoint())
        };
        self.start_turn_keepalive(session.clone());
        self.host
            .net_log("info", "TURN guest 会话已绑定，发送 turn_alloc");
        let (Some(sock), Some(endpoint)) = (sock, endpoint) else {
            self.host.net_log("warn", "TURN 会话 socket 不可用");
            self.teardown_turn(true);
            return;
        };

        let transport = RudpConn::new(sock, Some(endpoint));
        transport.set_codec(Some(Arc::new(TurnPathCodec {
            session_id: *session.session_id(),
            from_role: TURN_ROLE_GUEST,
            to_role: TURN_ROLE_HOST,
        })));
        self.apply_turn_auth(&transport, &code, &client_id, room.as_ref(), None);
        let punch_auth = host_supports_cap(room.as_ref(), "punchAuthV1")
            && crate::protocol::punch_auth::derive_direct_key(&code, &client_id).is_some();
        // residentBridgeV1：双方都声明时常驻桥能力生效，TURN 承载也进 mux 模式
        // （chan0 的 1 字节 EOF 才能承载"本次 MC 会话结束"的边界）。
        // 信号字段必须与实际 enable_mux 同源，否则房主开 mux、房客没开会解不开帧。
        let resident = host_supports_cap(room.as_ref(), RESIDENT_BRIDGE_CAPABILITY);
        if resident {
            transport.enable_mux();
        }
        self.lock().transport = Some(transport);

        self.host.send_signal(
            "turn_alloc",
            "host",
            json!({
                "sessionId": alloc.session_id_hex,
                "host": alloc.host,
                "port": alloc.port,
                "ticket": alloc.host_ticket,
                "expire": alloc.expire_sec,
                "clientId": client_id,
                "punchAuth": punch_auth,
                "residentBridge": resident,
            }),
        );

        self.spawn_ready_watchdog(false, 0);
    }

    /// 标准 TURN guest
    /// 标准 TURN（RFC 5766）guest 流程。返回 true 表示通道已建立；
    /// 返回 false 时调用方必须回落到自研 v1——两者互补而不是互斥。
    pub async fn std_turn_guest_flow(
        &self,
        node: TurnNodeInfo,
        code: String,
        token: String,
        client_id: String,
    ) -> bool {
        let epoch = self.turn_epoch_now();
        self.mark_in_flight();
        self.host.net_log("info", "标准 TURN：正在签发凭证…");
        let Some(api) = self.host.api() else {
            self.host.net_log("warn", "标准 TURN 凭证签发失败");
            self.teardown_turn(true);
            return false;
        };
        let base = self.host.base_url();
        let logf = self.host.logf();
        let cred = std_turn_fetch_cred(
            &api,
            &base,
            &code,
            &client_id,
            &token,
            &node.id,
            logf.as_ref(),
        )
        .await;
        let Some(cred) = cred else {
            self.host.net_log("warn", "标准 TURN 凭证签发失败");
            self.teardown_turn(true);
            return false;
        };
        if self.p2p_guest_done() && !self.turn_active() {
            self.teardown_turn(false);
            return false;
        }
        let session = std_turn_allocate(
            &cred.host,
            cred.port,
            &cred.username,
            &cred.password,
            self.knobs.std_op_timeout_ms,
        )
        .await;
        let Some(session) = session else {
            self.host.net_log("warn", "标准 TURN allocate 失败");
            self.teardown_turn(true);
            return false;
        };
        if !self.turn_write_back_allowed(epoch, true) {
            std_turn_close(&session);
            self.host
                .net_log("warn", "标准 TURN 流程在 allocate 期间被取消，丢弃会话");
            return false;
        }
        {
            let mut core = self.lock();
            core.std_session = Some(session.clone());
            core.peer_id = "host".to_owned();
        }
        self.start_std_turn_keepalive(session.clone());
        let Some(relay) = session.relay_addr() else {
            self.host
                .net_log("warn", "标准 TURN allocate 无 relay 地址");
            self.teardown_turn(true);
            return false;
        };
        self.host
            .net_log("info", "标准 TURN guest 已分配 relay，发送 turn_alloc");
        // 与 stdTurn 建传输时 enable_mux 的判据同源：房主不支持常驻桥就发 false。
        let resident = host_supports_cap(
            self.host.snapshot_room().as_ref(),
            RESIDENT_BRIDGE_CAPABILITY,
        );
        self.host.send_signal(
            "turn_alloc",
            "host",
            json!({
                "stdTurn": true,
                "nodeId": node.id,
                "nodeHost": node.host,
                "stdTurnPort": node.std_turn_port,
                "relayHost": relay.ip().to_string(),
                "relayPort": relay.port(),
                "clientId": client_id,
                "punchAuth": true,
                "residentBridge": resident,
            }),
        );
        self.spawn_ready_watchdog(true, 0);
        true
    }

    fn spawn_ready_watchdog(&self, std: bool, round: i32) {
        self.schedule_ready_watchdog(std, round, self.knobs.ready_timeout);
    }

    /// turn_ready 分级看门狗入口（判定 + 自派发下一拍）
    pub fn turn_ready_watchdog(&self, std: bool, round: i32) {
        self.run_ready_watchdog_once(std, round);
    }

    /// 延时后再调一次看门狗（非递归，只排任务）
    fn schedule_ready_watchdog(&self, std: bool, round: i32, delay: Duration) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            me.run_ready_watchdog_once(std, round);
        });
    }

    /// 看门狗单拍（由 schedule 调用；内部再排下一拍）
    fn run_ready_watchdog_once(&self, std: bool, round: i32) {
        let no_ready = !self.turn_ready() && self.lock().peer_id == "host";
        if !no_ready || self.p2p_guest_done() {
            return;
        }
        if round == 0 {
            self.host
                .net_log("warn", "20s 未收到 turn_ready，补拉一次信令，10s 后复查");
            self.host.request_signal_catch_up();
            self.schedule_ready_watchdog(std, 1, self.knobs.ready_first_check);
            return;
        }
        let waited = self.knobs.ready_base_wait
            + self.knobs.ready_degraded_extend * ((round - 1).max(0) as u32);
        if self.host.signal_unhealthy() && round < self.knobs.ready_max_round {
            self.host.net_log(
                "warn",
                &format!("信令不健康，turn_ready 等待展期至 {waited:?}"),
            );
            self.host.request_signal_catch_up();
            self.schedule_ready_watchdog(std, round + 1, self.knobs.ready_degraded_extend);
            return;
        }
        let kind = if std {
            "stdTurn turn_ready"
        } else {
            "turn_ready"
        };
        self.host.net_log(
            "warn",
            &format!("{waited:?} 等待 {kind} 仍未就绪（房主失联/信令丢失），拆除 TURN"),
        );
        self.teardown_turn(true);
    }

    /// TURN 路径密钥现场重派生
    pub fn apply_turn_auth(
        &self,
        transport: &Arc<RudpConn>,
        room_code: &str,
        joiner_client_id: &str,
        room: Option<&Value>,
        alloc_data: Option<&Value>,
    ) {
        let mut key: Option<[u8; 32]> = None;
        if let Some(room) = room {
            // guest：host 声明 punchAuthV1
            if host_supports_cap(Some(room), "punchAuthV1") && !joiner_client_id.is_empty() {
                key = derive_direct_key(room_code, joiner_client_id);
            }
        } else if let Some(alloc_data) = alloc_data {
            // host：guest 显式声明 punchAuth
            if turn_sig_bool(alloc_data, "punchAuth") {
                let peer_id = turn_sig_str(alloc_data, "clientId");
                if !peer_id.is_empty() {
                    key = derive_direct_key(room_code, &peer_id);
                }
            }
        }
        match key {
            Some(key) => {
                transport.set_auth_key(Some(&key), true);
                self.host.net_log("info", "TURN 传输层认证已启用");
            }
            None => {
                self.host
                    .net_log("info", "TURN 传输层明文（对端未声明 punchAuthV1）");
            }
        }
    }

    // ---- host：turn_alloc 处理 ----

    /// host 处理 turn_alloc
    pub fn host_on_turn_alloc(&self, from: &str, data: &Value) {
        if !self.host.is_host() || !self.host.session_present() {
            return;
        }
        if turn_sig_bool(data, "stdTurn") {
            self.host_on_std_turn_alloc(from, data);
            return;
        }
        if self.host.p2p_peer_confirmed(from) && !self.turn_active() {
            self.host.net_log("info", "直连已证实，忽略 turn_alloc");
            self.send_turn_nack(from, "direct_won");
            return;
        }
        {
            let core = self.lock();
            if core.session.is_some() || core.std_session.is_some() {
                return;
            }
        }
        let session_id_hex = turn_sig_str(data, "sessionId");
        let epoch = self.turn_epoch_now();
        let host = turn_sig_str(data, "host");
        let port = turn_sig_int(data, "port");
        let ticket = turn_sig_str(data, "ticket");
        let expire = turn_sig_int64(data, "expire");
        if session_id_hex.len() != 32 || host.is_empty() || port <= 0 || ticket.is_empty() {
            self.send_turn_nack(from, "bad_alloc");
            return;
        }
        let me = self.clone();
        let from = from.to_owned();
        let data = data.clone();
        tokio::spawn(async move {
            let alloc = TurnAllocation {
                session_id_hex,
                host,
                port,
                host_ticket: ticket.clone(),
                guest_ticket: ticket.clone(),
                expire_sec: expire,
            };
            let session = TurnSession::new(&alloc, TURN_ROLE_HOST, &ticket).await;
            let logf = me.host.logf();
            let mut code =
                turn_bind_with_retry(&session, me.knobs.bind_rounds, logf.as_ref()).await;
            if code == TURN_BIND_ROLE_CONFLICT {
                code = TURN_BIND_OK;
                me.host.net_log(
                    "info",
                    "TURN host bind ROLE_CONFLICT 容忍（首发已被接受，响应丢失）",
                );
            }
            if code != TURN_BIND_OK {
                me.host
                    .net_log("warn", &format!("TURN host bind 失败 code={code}"));
                me.send_turn_nack(&from, "bind_failed");
                session.unbind();
                return;
            }

            let (sock, endpoint, mc_port, room_code) = {
                let mut core = me.lock();
                if core.session.is_some()
                    || core.std_session.is_some()
                    || !me.host.session_present()
                    || epoch != me.turn_epoch_now()
                {
                    drop(core);
                    session.unbind();
                    return;
                }
                core.session = Some(session.clone());
                core.peer_id = from.clone();
                (
                    session.socket(),
                    session.endpoint(),
                    me.host.host_port(),
                    me.host.room_code(),
                )
            };
            me.start_turn_keepalive(session.clone());
            let (Some(sock), Some(endpoint)) = (sock, endpoint) else {
                me.host.net_log("warn", "TURN host 会话 socket 不可用");
                me.send_turn_nack(&from, "bind_failed");
                me.teardown_turn(false);
                return;
            };

            let transport = RudpConn::new(sock, Some(endpoint));
            transport.set_codec(Some(Arc::new(TurnPathCodec {
                session_id: *session.session_id(),
                from_role: TURN_ROLE_HOST,
                to_role: TURN_ROLE_GUEST,
            })));
            me.apply_turn_auth(&transport, &room_code, "", None, Some(&data));
            me.lock().transport = Some(transport.clone());
            // residentBridgeV1：对端 turn_alloc 显式声明才开 mux（旧版 guest 无此字段 → 保持明文流）。
            if turn_sig_bool(&data, "residentBridge") {
                transport.enable_mux();
            }
            transport.start();
            me.host.start_host_lazy_bridge(transport.clone(), mc_port);
            me.start_turn_bg_monitor();

            me.host.send_signal(
                "turn_ready",
                &from,
                json!({ "clientId": me.host.client_id() }),
            );
            // 4s 投递保险重发
            let resend = me.clone();
            let peer = from.clone();
            let delay = me.knobs.ready_resend_delay;
            let same_session = session.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let same = {
                    let core = resend.lock();
                    core.session
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &same_session))
                        && core.peer_id == peer
                };
                if same {
                    resend.host.send_signal(
                        "turn_ready",
                        &peer,
                        json!({ "clientId": resend.host.client_id() }),
                    );
                    resend.host.net_log("info", "turn_ready 已补发（投递保险）");
                }
            });
            me.host.net_log("info", "TURN host 通路已建立");
        });
    }

    /// host 处理标准 turn_alloc
    pub fn host_on_std_turn_alloc(&self, from: &str, data: &Value) {
        if self.host.p2p_peer_confirmed(from) && !self.turn_active() {
            self.host
                .net_log("info", "直连已证实，忽略 stdTurn turn_alloc");
            self.send_turn_nack(from, "direct_won");
            return;
        }
        {
            let core = self.lock();
            if core.session.is_some() || core.std_session.is_some() {
                return;
            }
        }
        let relay_host = turn_sig_str(data, "relayHost");
        let relay_port = turn_sig_int(data, "relayPort");
        let node_id = turn_sig_str(data, "nodeId");
        if relay_host.is_empty() || relay_port <= 0 || node_id.is_empty() {
            self.send_turn_nack(from, "bad_alloc");
            return;
        }
        let epoch = self.turn_epoch_now();
        let me = self.clone();
        let from = from.to_owned();
        let data = data.clone();
        tokio::spawn(async move {
            let (code, token, room_code, mc_port) = {
                let core = me.lock();
                let _ = &core;
                (
                    me.host.room_code(),
                    me.host.session_token(),
                    me.host.room_code(),
                    me.host.host_port(),
                )
            };
            let Some(api) = me.host.api() else {
                me.host.net_log("warn", "标准 TURN host 凭证签发失败");
                me.send_turn_nack(&from, "std_cred_failed");
                return;
            };
            let base = me.host.base_url();
            let logf = me.host.logf();
            let cred = std_turn_fetch_cred(
                &api,
                &base,
                &code,
                &me.host.client_id(),
                &token,
                &node_id,
                logf.as_ref(),
            )
            .await;
            let Some(cred) = cred else {
                me.host.net_log("warn", "标准 TURN host 凭证签发失败");
                me.send_turn_nack(&from, "std_cred_failed");
                return;
            };
            let session = std_turn_allocate(
                &cred.host,
                cred.port,
                &cred.username,
                &cred.password,
                me.knobs.std_op_timeout_ms,
            )
            .await;
            let Some(session) = session else {
                me.host.net_log("warn", "标准 TURN host allocate 失败");
                me.send_turn_nack(&from, "std_alloc_failed");
                return;
            };
            let Some(peer) = super::turn_client::turn_udp_addr_host_port(&relay_host, relay_port)
            else {
                // 对端 relay 地址非 IP 字面量
                me.host
                    .net_log("warn", "标准 TURN host 对端 relay 地址不可解析");
                std_turn_close(&session);
                me.send_turn_nack(&from, "std_bind_failed");
                return;
            };
            if !std_turn_channel_bind(&session, peer, STD_TURN_CHANNEL, me.knobs.std_op_timeout_ms)
                .await
            {
                me.host.net_log("warn", "标准 TURN host ChannelBind 失败");
                std_turn_close(&session);
                me.send_turn_nack(&from, "std_bind_failed");
                return;
            }
            {
                let mut core = me.lock();
                if core.session.is_some()
                    || core.std_session.is_some()
                    || !me.host.session_present()
                    || epoch != me.turn_epoch_now()
                {
                    drop(core);
                    std_turn_close(&session);
                    return;
                }
                core.std_session = Some(session.clone());
                core.peer_id = from.clone();
            }
            me.start_std_turn_keepalive(session.clone());

            let transport = RudpConn::new(session.sock.clone(), Some(session.endpoint()));
            transport.set_codec(Some(Arc::new(ChannelDataPathCodec(
                super::turn::ChannelDataCodec::new(STD_TURN_CHANNEL),
            ))));
            transport.set_logf(me.host.logf());
            me.apply_turn_auth(&transport, &room_code, "", None, Some(&data));
            me.lock().transport = Some(transport.clone());
            // residentBridgeV1：对端 turn_alloc 显式声明才开 mux（与自研 TURN 分支同口径）。
            if turn_sig_bool(&data, "residentBridge") {
                transport.enable_mux();
            }
            transport.start();
            me.host.start_host_lazy_bridge(transport.clone(), mc_port);
            me.start_turn_bg_monitor();

            let Some(relay) = session.relay_addr() else {
                me.host.net_log("warn", "标准 TURN host 无 relay 地址");
                return;
            };
            let ready = json!({
                "stdTurn": true,
                "relayHost": relay.ip().to_string(),
                "relayPort": relay.port(),
                "clientId": me.host.client_id(),
            });
            me.host.send_signal("turn_ready", &from, ready.clone());
            let resend = me.clone();
            let peer_from = from.clone();
            let delay = me.knobs.ready_resend_delay;
            let same_session = session.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let same = {
                    let core = resend.lock();
                    core.std_session
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &same_session))
                        && core.peer_id == peer_from
                };
                if same {
                    resend.host.send_signal("turn_ready", &peer_from, ready);
                    resend
                        .host
                        .net_log("info", "stdTurn turn_ready 已补发（投递保险）");
                }
            });
            me.host.net_log("info", "标准 TURN host 通路已建立");
        });
    }

    // ---- guest：turn_ready 处理 ----

    /// guest 处理 turn_ready
    pub fn guest_on_turn_ready(&self, data: &Value) {
        if self.host.is_host() {
            return;
        }
        if turn_sig_bool(data, "stdTurn") {
            self.guest_on_std_turn_ready(data);
            return;
        }
        let transport = {
            let mut core = self.lock();
            let Some(transport) = core.transport.clone() else {
                return;
            };
            if transport.is_connected_strict() || core.session.is_none() {
                return;
            }
            if core.p2p_done && !(core.session.is_some() || core.std_session.is_some()) {
                drop(core);
                self.teardown_turn(false);
                return;
            }
            if core.ready_applied {
                return;
            }
            core.ready_applied = true;
            core.in_flight = false;
            transport
        };
        // TURN 承载不开 mux
        transport.start();
        self.turn_guest_bridge_up(transport);
    }

    /// guest 处理标准 turn_ready
    pub fn guest_on_std_turn_ready(&self, data: &Value) {
        let session = {
            let mut core = self.lock();
            let Some(session) = core.std_session.clone() else {
                return;
            };
            if core.p2p_done && !(core.session.is_some() || core.std_session.is_some()) {
                drop(core);
                self.teardown_turn(false);
                return;
            }
            if core.ready_applied {
                return;
            }
            core.ready_applied = true;
            session
        };
        let relay_host = turn_sig_str(data, "relayHost");
        let relay_port = turn_sig_int(data, "relayPort");
        if relay_host.is_empty() || relay_port <= 0 {
            self.teardown_turn(true);
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let Some(peer) = super::turn_client::turn_udp_addr_host_port(&relay_host, relay_port)
            else {
                me.host
                    .net_log("warn", "标准 TURN guest 对端 relay 地址不可解析");
                me.teardown_turn(true);
                return;
            };
            if !std_turn_channel_bind(&session, peer, STD_TURN_CHANNEL, me.knobs.std_op_timeout_ms)
                .await
            {
                me.host.net_log("warn", "标准 TURN guest ChannelBind 失败");
                me.teardown_turn(true);
                return;
            }
            // 竞态屏障：ChannelBind 期间可能已拆
            let (transport, room, room_code, joiner) = {
                let mut core = me.lock();
                let Some(current) = core.std_session.clone() else {
                    return;
                };
                if !Arc::ptr_eq(&current, &session) {
                    return;
                }
                let transport = RudpConn::new(session.sock.clone(), Some(session.endpoint()));
                transport.set_codec(Some(Arc::new(ChannelDataPathCodec(
                    super::turn::ChannelDataCodec::new(STD_TURN_CHANNEL),
                ))));
                transport.set_logf(me.host.logf());
                core.in_flight = false;
                core.transport = Some(transport.clone());
                (
                    transport,
                    me.host.snapshot_room(),
                    me.host.room_code(),
                    me.host.client_id(),
                )
            };
            me.apply_turn_auth(&transport, &room_code, &joiner, room.as_ref(), None);
            // residentBridgeV1：房主支持常驻桥 → 标准 TURN 承载同样进 mux（对齐 self.turn_v1_guest_flow）。
            if host_supports_cap(room.as_ref(), RESIDENT_BRIDGE_CAPABILITY) {
                transport.enable_mux();
            }
            transport.start();
            me.turn_guest_bridge_up(transport);
        });
    }

    /// guest 侧桥接 + 成功上报
    pub fn turn_guest_bridge_up(&self, transport: Arc<RudpConn>) {
        self.start_turn_bg_monitor();
        // 载具热切只在已有 joiner 桥承载时才有意义；冷启动必须直接跳过，
        // 否则会为一次必然 false 的判定付出阻塞式 runtime 调用的代价（曾导致桥卡死）。
        //
        // 除打洞桥外还认"常驻本地桥 + 已武装换道"：房主侧一条传输只承载一条
        // MC 会话，列表 ping 结束后需要重建承载，此时端口必须原样保留。
        let armed_swap = self.host.carrier_swap_armed();
        if (self.host.punched_bridge_running()
            || (armed_swap && crate::net::bridge::joiner_session_alive()))
            && self.host.try_carrier_swap(&transport)
        {
            self.host
                .net_log("info", "[AutoRelay] carrier hot-swapped to TURN");
            let port = crate::net::bridge::joiner_port();
            if port > 0 {
                self.host.notify_state(
                    PHASE_TURN,
                    STATUS_SUCCESS,
                    &format!("127.0.0.1:{port}"),
                    "",
                );
            }
            return;
        }
        {
            let mut core = self.lock();
            if core.p2p_done {
                drop(core);
                let _ = transport.close();
                return;
            }
            core.p2p_done = true;
        }

        let me = self.clone();
        let down: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            me.host.net_log("warn", "TURN 桥已断开");
            me.lock().p2p_done = false;
            me.host
                .notify_state(PHASE_TURN, STATUS_TRYING, "", "link_lost");
            me.teardown_turn(false);
            if !me.host.relay_recovered() {
                me.host
                    .auto_relay_failover_or_end(KEY_AUTO_TURN_FAILED, "TURN 中继隧道已断开");
            }
        });

        match self.host.start_guest_bridge(transport.clone(), down) {
            Err(err) => {
                self.lock().p2p_done = false;
                let _ = transport.close();
                self.host.notify_state(
                    PHASE_TURN,
                    STATUS_FAILED,
                    "",
                    &format!("本地桥建立失败：{err}"),
                );
            }
            Ok(bridge) => {
                let address = bridge.address.clone();
                let me2 = self.clone();
                transport.set_on_restart(Some(Arc::new(move || {
                    me2.host
                        .net_log("warn", "对端请求 ICE 重启，拆除 TURN 重新协商");
                    me2.teardown_turn(false);
                })));
                self.lock().bridge = Some(bridge.handle);
                self.host.net_log("info", "TURN 中继已建立");
                self.host.joiner_journal_start();
                self.host.arm_relay_verify_watchdog(true);
                self.host
                    .notify_state(PHASE_TURN, STATUS_SUCCESS, &address, "");
                self.arm_session_liveness_watchdog();
            }
        }
    }

    /// guest 处理 turn_nack
    pub fn guest_on_turn_nack(&self, data: &Value) {
        let reason = turn_sig_str(data, "reason");
        self.host
            .net_log("warn", &format!("TURN 被房主拒绝（{reason}），提前拆除"));
        self.teardown_turn(true);
    }

    /// 单条 MC 连接的零下行看门狗。
    ///
    /// 背景：房主侧（模组 `P2PBridge` 的 legacy 载具）是"一条传输只承载一条 MC 会话"，
    /// 会话一结束就把那条腿收走；应用端本地桥却要常驻跨多条连接。于是列表 ping
    /// 之后玩家真正点"加入"时，新连接没有承载，表现就是"TURN 成功但永远进不去"。
    /// 这里在"本连接 6s 零下行"时重建承载并热切回同一个本地端口。
    pub fn arm_session_liveness_watchdog(&self) {
        if self.host.is_host() {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let mut rebuilt_at: i64 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if !me.host.session_present() {
                    return;
                }
                if !crate::net::bridge::joiner_session_alive() {
                    return;
                }
                let started = crate::net::bridge::joiner_conn_started_ms();
                if started == 0 {
                    continue;
                }
                if crate::net::bridge::joiner_conn_down_ms() >= started {
                    continue; // 这条连接已经见到下行，交给传输层判活
                }
                let now = me.now_ms();
                if now - started < SESSION_NO_DOWNLINK_MS {
                    continue;
                }
                if now - rebuilt_at < SESSION_REBUILD_COOLDOWN_MS {
                    continue;
                }
                rebuilt_at = now;
                me.host.net_log(
                    "warn",
                    "this MC session has no downlink, rebuilding carrier (local port kept)",
                );
                // 本地桥必须留着：只摘句柄，不 stop（端口不能变）
                let _ = me.lock().bridge.take();
                me.teardown_turn(false);
                crate::net::bridge::reset_joiner_conn_probe();
                me.host.arm_carrier_swap();
                me.host.request_carrier_rebuild();
            }
        });
    }
}

#[cfg(test)]
#[path = "turn_flow_tests.rs"]
mod tests;
