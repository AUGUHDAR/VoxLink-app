//! rudp_conn.rs — 可靠 UDP 隧道运行时（rudp.go 逐函数迁移）。
//!
//! 语义对齐 Go `rudp.go`：累计 ACK、滑动窗口、RTO(RFC6298) 重传、FEC 组 4 + XOR
//! 恢复、KEEPALIVE/RESTART/DISCONNECT/VOICE、接收去重与乱序重组、mux 子通道
//! （relayMuxV1，按通道=会话键隔离）、死对端熔断救援队列、源地址漂移重绑。
//! 帧编解码直接复用 `protocol::rudp`（字节互通）。
//!
//! Rust 化差异（语义等价）：
//! - Go 的 goroutine/doneCh → tokio 任务 + `DoneSignal`；每个任务持会话代际
//!   （generation），Close 升代并唤醒全部等待者，形成写回屏障。
//! - udp_path.go 的全局 sync.Map（按 *rudpConn 键）在本迁移里改为挂在会话内的
//!   `OnceLock<Arc<RudpPathSet>>`——两文件同属本模块，无需包级表。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst,
};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::net::UdpSocket;
use tokio::sync::Notify;

use crate::protocol::punch_auth;
use crate::protocol::rudp::{
    compute_xor_payload, decode_frame, encode_frame, recover_fec_payload, seq_after, seq_diff,
    RudpFrame, RUDP_FEC_GROUP_SIZE, RUDP_MAX_PAYLOAD, RUDP_RECV_BUF_SIZE, RUDP_RECV_WINDOW,
    RUDP_TURN_MAX_CHUNK, RUDP_TYPE_ACK, RUDP_TYPE_DATA, RUDP_TYPE_DISCONNECT, RUDP_TYPE_FEC_XOR,
    RUDP_TYPE_KEEPALIVE, RUDP_TYPE_PUNCH, RUDP_TYPE_PUNCH_ACK, RUDP_TYPE_RESTART, RUDP_TYPE_VOICE,
};
use crate::protocol::turn::ChannelDataCodec;

use super::udp_path::RudpPathSet;

// ---- 常量（对齐 rudp.go const 块）----

const RUDP_FEC_GROUP_USIZE: usize = RUDP_FEC_GROUP_SIZE as usize;
const RUDP_BUF_CHUNKS_MAX: usize = 512; // 交付队列上限
const RUDP_SMALL_THRESH: usize = 512;
const RUDP_SMALL_DUP_DELAY: Duration = Duration::from_millis(50);
const RUDP_TICK: Duration = Duration::from_millis(50);
const RUDP_KEEPALIVE_EVERY: Duration = Duration::from_secs(1);
const RUDP_RTO_MIN_MS: i64 = 100;
const RUDP_RTO_MAX_MS: i64 = 800;
const RUDP_INIT_RTO_MS: i64 = 200;
const RUDP_BACKOFF_MS: i64 = 250;
const RUDP_SILENCE_DEGRADE_MS: i64 = 8_000;
const RUDP_SILENCE_DEAD_MS: i64 = 24_000;
const RUDP_SILENCE_HARD_MS: i64 = 60_000;
const RUDP_STUCK_WRITE_LIMIT: Duration = Duration::from_secs(30);
// 单向死：心跳连续 5 拍零入站（模组 HEARTBEAT_FAIL_LIMIT=5）
const RUDP_HEARTBEAT_FAIL_LIMIT: i32 = 5;
// TX 死：对端仍有入站，但本端在途 DATA 的 oldest ACK 连续 10 拍零推进。
const RUDP_TX_NO_ACK_FAIL_LIMIT: i32 = 10;
// 死对端熔断：20 轮 + 全程零收包 + 静默 23s
const RUDP_DEAD_PEER_BREAKER_ROUNDS: i32 = 20;
const RUDP_DEAD_PEER_BREAKER_MIN_SILENCE_MS: i64 = 23_000;
const RUDP_RESCUE_INTERVAL_MS: i64 = 6_000;
const RUDP_RESCUE_MAX_ROUNDS: i32 = 8;
// 端口漂移重绑窗口
pub(crate) const RUDP_CURRENT_PORT_ALIVE_MS: i64 = 6_000;
const RUDP_REBIND_CONFIRM_WIN_MS: i64 = 5_000;
// 早到 EOF 只对 chan 1..7 落位
const RUDP_MUX_EARLY_EOF_MAX_CHAN: i32 = 7;

/// mux 能力名（模组 CAP_RELAY_MUX_V1）。
pub const RELAY_MUX_CAPABILITY: &str = "relayMuxV1";

/// 常驻桥能力名（模组 CAP_RESIDENT_BRIDGE_V1）：
/// 房主侧桥一条载具跨多条 MC 会话常驻；双方都声明时 TURN 承载也开 mux
/// （会话边界 chan0 EOF 需要有带内通道能承载）。
pub const RESIDENT_BRIDGE_CAPABILITY: &str = "residentBridgeV1";

/// 心跳判死的关闭原因（模组 heartbeatTick 判死点）。
pub const RUDP_REASON_ONE_WAY_DEAD: &str = "单向死: 心跳连续 5 拍零入站";

/// 收到 PUNCH 的回包字节（模组 sendPunchAck 同款）。
pub const RUDP_PUNCH_ACK_PB: [u8; 5] = [0x56, 0x4C, RUDP_TYPE_PUNCH_ACK, 0, 0];

// ---- 错误 ----

/// 运行时错误（对齐 errRudpClosed/errRudpStuck/errRudpAborted）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RudpError {
    #[error("rudp: 连接已关闭")]
    Closed,
    #[error("rudp: 传输停滞（对端无响应）")]
    Stuck,
    #[error("rudp: 读侧被会话收尾打断")]
    Aborted,
    #[error("rudp: socket 为空")]
    NoSocket,
    #[error("rudp: 对端地址为空")]
    NoRemote,
    #[error("udp: {0}")]
    Io(String),
}

// ---- 路径包封编解码器 ----

/// 传输层"路径"包封编解码器（Go rudpPathCodec 语义）：
/// 直连路径 None（rudp 帧裸跑）；TURN 路径套信封。
pub trait PathCodec: Send + Sync + 'static {
    /// rudp 帧 → 路径线上包。
    fn encode(&self, frame: &[u8]) -> Vec<u8>;
    /// 路径线上包 → rudp 帧；不属于本协议的包返回 None。
    fn decode(&self, packet: &[u8]) -> Option<Vec<u8>>;

    /// 判死容错倍数（默认 1 = 保持直连口味的原始阈值）。
    ///
    /// TURN 承载比直连多两跳（client→relay→peer），relay 抖动或排队会让
    /// "连续 5 秒零收包"变成常态而不是故障。用同一套激进阈值会把握手
    /// 刚成功的 TURN 链路立刻拆掉，表现为"中继时好时坏"。
    fn dead_tolerance_scale(&self) -> i32 {
        1
    }
}

/// 标准 TURN ChannelData 包封（RFC 5766 §11.4），包一层 `PathCodec`。
#[derive(Debug, Clone, Copy)]
pub struct ChannelDataPathCodec(pub ChannelDataCodec);

impl PathCodec for ChannelDataPathCodec {
    fn encode(&self, frame: &[u8]) -> Vec<u8> {
        self.0.encode(frame)
    }
    fn decode(&self, packet: &[u8]) -> Option<Vec<u8>> {
        self.0.decode(packet)
    }
    /// 中继多两跳：容错 3 倍（5 拍 → 15 拍），仍能在真死时 15 秒内收口。
    fn dead_tolerance_scale(&self) -> i32 {
        3
    }
}

// ---- 关闭/中止信号（Go doneCh 的 Rust 形态）----

/// 单次关闭或中止信号；`close` 幂等，等待者全部唤醒。
#[derive(Default)]
pub struct DoneSignal {
    flag: AtomicBool,
    notify: Notify,
}

impl DoneSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_closed(&self) -> bool {
        self.flag.load(SeqCst)
    }

    pub fn close(&self) {
        self.flag.store(true, SeqCst);
        self.notify.notify_waiters();
    }

    /// 等待关闭；先注册再复查，避免丢唤醒。
    pub async fn wait(&self) {
        if self.is_closed() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_closed() {
            return;
        }
        notified.await;
    }
}

// ---- 内部状态 ----

#[derive(Debug)]
struct Pending {
    data: Vec<u8>,
    send_time: Instant,
    retries: i32,
}

/// 发送侧（send 锁保护）。
struct SendState {
    next_seq: u32,
    oldest_unacked: u32,
    pending: HashMap<u32, Pending>,
    srtt: f64,
    rttvar: f64,
    rto_ms: i64,
    window: usize,
    failures: i32,
    degraded: bool,
    last_ack_seq: u32,
    dup_ack_count: i32,
    fec_send_group: Vec<Vec<u8>>,
    fec_send_group_id: i64,
    dead_peer_rounds: i32,
    dead_peer_streak_start: i64,
    rescue: HashMap<u32, Pending>,
    rescue_last_seq: i64,
    rescue_rounds: i32,
    rescue_last_resend: i64,
}

/// mux 子通道状态（recv 锁保护）。
#[derive(Default)]
struct SubstreamState {
    chunks: VecDeque<Vec<u8>>,
    eof: bool,
}

/// 接收侧（recv 锁保护）。
struct RecvState {
    recv_buf: HashMap<u32, Vec<u8>>,
    buffered: usize,
    fec_groups: HashMap<u32, HashMap<u32, Vec<u8>>>,
    fec_xor: HashMap<u32, Vec<u8>>,
    fec_lens: HashMap<u32, Vec<usize>>,
    fec_min_group: u32,
    fec_has_min: bool,
    chunks: VecDeque<Vec<u8>>,
    main_eof: bool,
    sub_streams: HashMap<i32, SubstreamState>,
}

struct AuthState {
    key: Option<Vec<u8>>,
    allow_downgrade: bool,
    consecutive_drops: i32,
}

// ---- 回调/日志类型 ----

pub type LogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type CbFn = Arc<dyn Fn() + Send + Sync>;
pub type ClosedFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type VoiceFn = Arc<dyn Fn(&[u8]) + Send + Sync>;
type LinkDeadFn = Arc<dyn Fn(&str) + Send + Sync>;
type ActivityFn = Arc<dyn Fn() + Send + Sync>;

static LINK_DEAD_HOOK: Mutex<Option<LinkDeadFn>> = Mutex::new(None);
static ACTIVITY_HOOK: Mutex<Option<ActivityFn>> = Mutex::new(None);

/// 挂传输判死上报钩子（Go transportLinkDead → app 网络日志）。
pub fn set_transport_link_dead_hook(hook: Option<LinkDeadFn>) {
    *LINK_DEAD_HOOK.lock().unwrap() = hook;
}

/// 判死四类上报（模组 :1148/:1174/:1180/:1206 的共同出口）。
fn transport_link_dead(reason: &str) {
    if let Some(hook) = LINK_DEAD_HOOK.lock().unwrap().as_ref() {
        hook(reason);
    }
}

/// 挂收包活跃上报钩子（模组 ReliableUdpTransport:609 → LogUploadManager.onTransportActivity）。
pub fn set_transport_activity_hook(hook: Option<ActivityFn>) {
    *ACTIVITY_HOOK.lock().unwrap() = hook;
}

/// 收包活跃标记（模组 :599，app 级 1s 节流）。
///
/// 这里是热路径（每收一个包都会走到），所以只做一次指针读取 + 调用；
/// 节流在钩子实现里（LogUploadManager::on_transport_activity 自带 1s 门），
/// 避免在传输层再引入一层状态。
fn transport_activity() {
    // 不用 unwrap：poison 时静默降级，活跃标记丢失不应影响数据面
    let guard = match ACTIVITY_HOOK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(hook) = guard.as_ref() {
        hook();
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Go udpSendTo：最多 3 次尝试（打洞期兜底 WSAECONNRESET）。
pub(crate) fn udp_send_to(sock: Option<&Arc<UdpSocket>>, buf: &[u8], addr: SocketAddr) {
    let Some(sock) = sock else { return };
    for _ in 0..3 {
        if sock.try_send_to(buf, addr).is_ok() {
            return;
        }
    }
}

// ---- 会话 ----

/// 一条可靠 UDP 会话（Go rudpConn）。
pub struct RudpConn {
    pub(crate) sock: RwLock<Option<Arc<UdpSocket>>>,
    pub(crate) remote: Mutex<Option<SocketAddr>>,
    pub(crate) codec: RwLock<Option<Arc<dyn PathCodec>>>,

    auth: Mutex<AuthState>,

    send: Mutex<SendState>,
    ack_notify: Notify,

    recv: Mutex<RecvState>,
    pub(crate) next_expected: AtomicU32,
    data_notify: Notify,

    pub(crate) mux_enabled: AtomicBool,

    /// 主会话流（chan0）可复用：本地桥常驻场景下，对端关闭的只是"本次 MC 会话"，
    /// 载具继续服务下一条连接。置位后 chan0 EOF 按序报告一次 Ok(0)（会话边界），
    /// 之后的字节属于下一条会话。默认关闭——EOF 即永久结束（历史语义，中继转发腿等）。
    reusable_main_stream: AtomicBool,

    last_current_port_recv: AtomicI64,
    pending_rebind_port: AtomicI32,
    pending_rebind_time: AtomicI64,

    pub(crate) last_recv: AtomicI64,
    pub(crate) started: AtomicBool,
    pub(crate) closed: DoneSignal,
    close_msg: Mutex<Option<String>>,
    close_once: OnceLock<()>,
    pub(crate) generation: AtomicU64,
    active_tasks: AtomicUsize,

    on_closed: RwLock<Option<ClosedFn>>,
    on_restart: RwLock<Option<CbFn>>,
    on_ice_restart: RwLock<Option<CbFn>>,
    voice_handler: RwLock<Option<VoiceFn>>,
    ice_restart_triggered: AtomicBool,
    pub(crate) logf: RwLock<Option<LogFn>>,

    last_heartbeat_ms: AtomicI64,
    heartbeat_fail_streak: AtomicI32,
    heartbeat_ever_rx: AtomicBool,
    peer_rx_seen: AtomicBool,
    tx_no_ack_streak: AtomicI32,
    tx_no_ack_last_oldest: AtomicI64,
    pub(crate) last_send_ms: AtomicI64,

    pub(crate) paths_once: OnceLock<Arc<RudpPathSet>>,
    me: Mutex<Weak<RudpConn>>,
}

impl RudpConn {
    /// 在给定 UDP socket 与对端地址上建立会话（需调用 start 启动）。
    pub fn new(sock: Arc<UdpSocket>, remote: Option<SocketAddr>) -> Arc<RudpConn> {
        let conn = Arc::new(RudpConn {
            sock: RwLock::new(Some(sock)),
            remote: Mutex::new(remote),
            codec: RwLock::new(None),
            auth: Mutex::new(AuthState {
                key: None,
                allow_downgrade: false,
                consecutive_drops: 0,
            }),
            send: Mutex::new(SendState {
                next_seq: 0,
                oldest_unacked: 0,
                pending: HashMap::new(),
                srtt: 0.0,
                rttvar: 0.0,
                rto_ms: RUDP_INIT_RTO_MS,
                window: 64,
                failures: 0,
                degraded: false,
                last_ack_seq: 0,
                dup_ack_count: 0,
                fec_send_group: Vec::new(),
                fec_send_group_id: -1,
                dead_peer_rounds: 0,
                dead_peer_streak_start: 0,
                rescue: HashMap::new(),
                rescue_last_seq: -1,
                rescue_rounds: 0,
                rescue_last_resend: 0,
            }),
            ack_notify: Notify::new(),
            recv: Mutex::new(RecvState {
                recv_buf: HashMap::new(),
                buffered: 0,
                fec_groups: HashMap::new(),
                fec_xor: HashMap::new(),
                fec_lens: HashMap::new(),
                fec_min_group: 0,
                fec_has_min: false,
                chunks: VecDeque::new(),
                main_eof: false,
                sub_streams: HashMap::new(),
            }),
            next_expected: AtomicU32::new(0),
            data_notify: Notify::new(),
            mux_enabled: AtomicBool::new(false),
            reusable_main_stream: AtomicBool::new(false),
            last_current_port_recv: AtomicI64::new(0),
            pending_rebind_port: AtomicI32::new(-1),
            pending_rebind_time: AtomicI64::new(0),
            last_recv: AtomicI64::new(0),
            started: AtomicBool::new(false),
            closed: DoneSignal::new(),
            close_msg: Mutex::new(None),
            close_once: OnceLock::new(),
            generation: AtomicU64::new(0),
            active_tasks: AtomicUsize::new(0),
            on_closed: RwLock::new(None),
            on_restart: RwLock::new(None),
            on_ice_restart: RwLock::new(None),
            voice_handler: RwLock::new(None),
            ice_restart_triggered: AtomicBool::new(false),
            logf: RwLock::new(None),
            last_heartbeat_ms: AtomicI64::new(0),
            heartbeat_fail_streak: AtomicI32::new(0),
            heartbeat_ever_rx: AtomicBool::new(false),
            peer_rx_seen: AtomicBool::new(false),
            tx_no_ack_streak: AtomicI32::new(0),
            tx_no_ack_last_oldest: AtomicI64::new(-1),
            last_send_ms: AtomicI64::new(0),
            paths_once: OnceLock::new(),
            me: Mutex::new(Weak::new()),
        });
        *conn.me.lock().unwrap() = Arc::downgrade(&conn);
        let now = now_ms();
        conn.last_recv.store(now, SeqCst);
        // 判死锚点与 lastRecvTime 同时起步（模组字段初值）
        conn.last_heartbeat_ms.store(now, SeqCst);
        conn
    }

    pub(crate) fn arc(&self) -> Option<Arc<RudpConn>> {
        self.me.lock().unwrap().upgrade()
    }

    /// 派发受记账的任务（泄漏可见：active_tasks 计数）。
    pub(crate) fn spawn_tracked(&self, fut: impl Future<Output = ()> + Send + 'static) {
        let Some(me) = self.arc() else { return };
        self.active_tasks.fetch_add(1, SeqCst);
        tokio::spawn(async move {
            fut.await;
            me.active_tasks.fetch_sub(1, SeqCst);
        });
    }

    pub fn active_task_count(&self) -> usize {
        self.active_tasks.load(SeqCst)
    }

    pub(crate) fn sock_slot(&self) -> Option<Arc<UdpSocket>> {
        self.sock.read().unwrap().clone()
    }

    pub(crate) fn codec_slot(&self) -> Option<Arc<dyn PathCodec>> {
        self.codec.read().unwrap().clone()
    }

    /// 当前承载的判死容错倍数（无 codec = 直连 = 1）。
    fn dead_tolerance_scale(&self) -> i32 {
        self.codec
            .read()
            .unwrap()
            .as_ref()
            .map(|codec| codec.dead_tolerance_scale())
            .unwrap_or(1)
            .max(1)
    }

    pub fn remote_addr(&self) -> Option<SocketAddr> {
        *self.remote.lock().unwrap()
    }

    /// 挂网络日志（不挂则静默，行为不变）。
    pub fn set_logf(&self, logf: Option<LogFn>) {
        *self.logf.write().unwrap() = logf;
    }

    pub(crate) fn rlog(&self, level: &str, msg: &str) {
        if let Some(logf) = self.logf.read().unwrap().as_ref() {
            logf(level, &format!("[ReliableUdp] {}", msg));
        }
    }

    /// 注册关闭回调（对端断开/判死/重传超限时触发一次）。
    pub fn set_on_closed(&self, cb: Option<ClosedFn>) {
        *self.on_closed.write().unwrap() = cb;
    }

    /// 注册 ICE 重启回调（历史入口名；见 set_on_ice_restart_requested）。
    pub fn set_on_restart(&self, cb: Option<CbFn>) {
        *self.on_restart.write().unwrap() = cb;
    }

    /// 注册 ICE 重启回调（模组 setOnIceRestartRequested，唯一回调槽）。
    pub fn set_on_ice_restart_requested(&self, cb: Option<CbFn>) {
        *self.on_ice_restart.write().unwrap() = cb;
    }

    pub fn set_voice_handler(&self, handler: Option<VoiceFn>) {
        *self.voice_handler.write().unwrap() = handler;
    }

    pub fn voice_handler(&self) -> Option<VoiceFn> {
        self.voice_handler.read().unwrap().clone()
    }

    /// 通知引擎发起 ICE 重启（模组 triggerIceRestart）。
    fn trigger_ice_restart(&self) {
        if self.closed.is_closed() {
            return;
        }
        // 一次会话只触发一次
        if self.ice_restart_triggered.swap(true, SeqCst) {
            return;
        }
        let cb = self
            .on_ice_restart
            .read()
            .unwrap()
            .clone()
            .or_else(|| self.on_restart.read().unwrap().clone());
        let Some(cb) = cb else { return };
        let Some(me) = self.arc() else { return };
        let me2 = me.clone();
        // 闸门与 CAS 先在本线程完成，回调派发到任务执行
        self.spawn_tracked(async move {
            // 回调异常不回灌传输（模组 recover）
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| cb()));
            if let Err(panic) = result {
                me2.rlog(
                    "warn",
                    &format!("ICE Restart callback exception: {:?}", panic),
                );
            }
        });
    }

    /// 主动发 RESTART 帧（模组 sendRestart：11B 裸帧、seq=0、ack=0）。
    pub fn send_restart(&self) {
        self.send_frame(&RudpFrame::new(RUDP_TYPE_RESTART));
    }

    /// 设置路径包封编解码器（须在 Start 前调用；None=直连裸跑）。
    pub fn set_codec(&self, codec: Option<Arc<dyn PathCodec>>) {
        *self.codec.write().unwrap() = codec;
    }

    /// 启用 punchAuthV1 帧认证；allowDowngrade 供 TURN 互操作降级。
    pub fn set_auth_key(&self, key: Option<&[u8]>, allow_downgrade: bool) {
        let mut auth = self.auth.lock().unwrap();
        auth.key = key.map(|k| k.to_vec());
        auth.allow_downgrade = allow_downgrade;
        auth.consecutive_drops = 0;
    }

    /// 取当前认证密钥（None=明文）。
    pub(crate) fn armed_auth_key(&self) -> Option<Vec<u8>> {
        self.auth.lock().unwrap().key.clone()
    }

    /// 认证失败丢弃计数；连续 3 次且允许降级 → 回明文。
    pub(crate) fn auth_drop(&self) {
        let mut auth = self.auth.lock().unwrap();
        if auth.key.is_none() {
            return;
        }
        auth.consecutive_drops += 1;
        if auth.allow_downgrade && auth.consecutive_drops >= 3 {
            auth.key = None;
            self.rlog(
                "warn",
                &format!(
                    "peer sends unauthenticated frames x{}, TURN interop downgrade to plaintext",
                    auth.consecutive_drops
                ),
            );
            // 给明文通道一整个窗口（模组 handleAuthDrop 同款复位）
            self.heartbeat_fail_streak.store(0, SeqCst);
            self.last_recv.store(now_ms(), SeqCst);
        }
    }

    /// 认证通过，复位计数。
    pub(crate) fn auth_ok(&self) {
        self.auth.lock().unwrap().consecutive_drops = 0;
    }

    /// 启动收发循环；连接建立第一件事：发一个 KEEPALIVE（模组 start 即发）。
    pub fn start(self: &Arc<Self>) {
        self.started.store(true, SeqCst);
        self.send_frame(&RudpFrame::new(RUDP_TYPE_KEEPALIVE));
        let recv_me = self.clone();
        self.spawn_tracked(async move {
            recv_me.recv_loop().await;
        });
        let tick_me = self.clone();
        self.spawn_tracked(async move {
            tick_me.tick_loop().await;
        });
        let ka_me = self.clone();
        self.spawn_tracked(async move {
            ka_me.keepalive_loop().await;
        });
    }

    /// 连接是否存活。
    pub fn is_connected(&self) -> bool {
        !self.closed.is_closed()
    }

    /// 对齐模组 isConnected：已 start 且未关闭（载具热切排干判据用）。
    pub fn is_connected_strict(&self) -> bool {
        self.started.load(SeqCst) && !self.closed.is_closed()
    }

    /// 出口是否还有未被确认的数据（救援队列不计）。
    pub fn has_pending_outbound(&self) -> bool {
        !self.send.lock().unwrap().pending.is_empty()
    }

    // ---- mux 子通道 ----

    /// 进入 mux 模式（双方都声明 relayMuxV1 才调；必须在 start 之前）。
    pub fn enable_mux(&self) {
        self.mux_enabled.store(true, SeqCst);
    }

    pub fn is_mux_enabled(&self) -> bool {
        self.mux_enabled.load(SeqCst)
    }

    /// 取/建子通道句柄。
    pub fn substream(self: &Arc<Self>, chan: i32) -> Arc<RudpSubstream> {
        self.recv
            .lock()
            .unwrap()
            .sub_streams
            .entry(chan)
            .or_default();
        Arc::new(RudpSubstream {
            conn: self.clone(),
            chan,
        })
    }

    /// 子通道是否已被对端正常关闭（未建过的通道也报 EOF）。
    pub fn is_substream_eof(&self, chan: i32) -> bool {
        let recv = self.recv.lock().unwrap();
        match recv.sub_streams.get(&chan) {
            None => true,
            Some(sc) => sc.eof,
        }
    }

    /// 标记主会话流可复用（本地桥常驻）：对端关闭单次 MC 会话只产生一次 Ok(0) 边界，
    /// 读侧不会被永久关死，下一条会话的字节照常可读。必须在开始泵数据之前调用。
    pub fn enable_reusable_main_stream(&self) {
        self.reusable_main_stream.store(true, SeqCst);
    }

    pub fn reusable_main_stream(&self) -> bool {
        self.reusable_main_stream.load(SeqCst)
    }

    /// 本端主动关闭子通道：发仅含 chan 字节的 1 字节载荷作 EOF（可靠 DATA）。
    pub fn close_substream(&self, chan: i32) {
        if !self.mux_enabled.load(SeqCst) {
            return;
        }
        let mut send = self.send.lock().unwrap();
        if self.closed.is_closed() || !self.started.load(SeqCst) {
            return;
        }
        let seq = send.next_seq;
        send.next_seq = send.next_seq.wrapping_add(1);
        let payload = vec![chan as u8];
        send.pending.insert(
            seq,
            Pending {
                data: payload.clone(),
                send_time: Instant::now(),
                retries: 0,
            },
        );
        self.send_data_packet(&mut send, seq, &payload, false);
    }

    // ---- 生命周期 ----

    /// 按原因关闭（首因记录 + 判死上报 + Close）。
    pub fn close_with(&self, reason: &str) {
        {
            let mut msg = self.close_msg.lock().unwrap();
            if msg.is_none() {
                *msg = Some(reason.to_string());
            }
        }
        // 判死四类交出去登记日志样本（模组四个 onLinkDead 判定点）
        if reason_is_dead(reason) {
            transport_link_dead(reason);
        }
        let _ = self.close();
    }

    /// 发送 DISCONNECT 并关闭会话与套接字；取消全部任务。幂等。
    pub fn close(&self) -> Result<(), RudpError> {
        // closeOnce：幂等
        if self.close_once.set(()).is_err() {
            return Ok(());
        }
        // 先尽力发送 DISCONNECT（裸帧；closed 置位后 sendFrame 会跳过发送）
        if let (Some(addr), Some(sock)) = (self.remote_addr(), self.sock_slot()) {
            udp_send_to(
                Some(&sock),
                &encode_frame(&RudpFrame::new(RUDP_TYPE_DISCONNECT)),
                addr,
            );
        }
        self.closed.close();
        // 会话代际屏障：旧代任务/延迟写回一律失效
        self.generation.fetch_add(1, SeqCst);
        // 关闭次路径 socket 与其接收循环（udp_path.go closeSecondaryPath）
        self.close_secondary_path();
        // 主路径 socket 一并释放（模组 close 关 this.socket）
        self.paths().primary_close_socket();
        // 关套接字
        *self.sock.write().unwrap() = None;
        self.data_notify.notify_one();
        self.ack_notify.notify_one();
        let msg = self
            .close_msg
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "closed".to_string());
        if let Some(cb) = self.on_closed.read().unwrap().clone() {
            self.spawn_tracked(async move {
                cb(&msg);
            });
        }
        Ok(())
    }

    // ---- 发送 ----

    /// 尽力发送一帧到当前目标（写错误全部忽略）。
    /// 帧序：rudp 帧 →（认证 4 字节尾）→（路径包封，见 send_on_primary）。
    fn send_frame(&self, frame: &RudpFrame) {
        if self.closed.is_closed() {
            return;
        }
        if self.remote_addr().is_none() {
            return;
        }
        let pkt = encode_frame(frame);
        let pkt = match self.armed_auth_key() {
            Some(key) => punch_auth::append_trailer_4(&key, &pkt),
            None => pkt,
        };
        self.send_on_primary(&pkt);
    }

    /// 收到必回一个 KEEPALIVE（ack=nextExpected，模组 sendKeepalive 同款）。
    fn send_ack(&self) {
        self.send_frame(&RudpFrame {
            frame_type: RUDP_TYPE_ACK,
            ack: self.next_expected.load(SeqCst),
            ..RudpFrame::new(RUDP_TYPE_ACK)
        });
    }

    /// 小包首发 50ms 后复制重发一次（非重传路径）。
    fn send_data_packet(&self, send: &mut SendState, seq: u32, payload: &[u8], first: bool) {
        self.send_frame(&RudpFrame::data(
            seq,
            self.next_expected.load(SeqCst),
            payload,
        ));
        if first && payload.len() < RUDP_SMALL_THRESH && !send.degraded {
            let Some(me) = self.arc() else { return };
            let dup = payload.to_vec();
            let gen = self.generation.load(SeqCst);
            self.spawn_tracked(async move {
                tokio::time::sleep(RUDP_SMALL_DUP_DELAY).await;
                // 会话代际屏障：关闭或升代后不再写回
                if me.closed.is_closed() || me.generation.load(SeqCst) != gen {
                    return;
                }
                me.send_frame(&RudpFrame::data(seq, me.next_expected.load(SeqCst), dup));
            });
        }
    }

    /// FEC_XOR 帧字节布局照模组 sendFecPacket。
    fn send_fec_frame(&self, group_id: u32, xor_payload: Vec<u8>, lengths: Vec<usize>) {
        self.send_frame(&RudpFrame::fec_xor(
            group_id,
            xor_payload,
            lengths.len(),
            lengths,
        ));
    }

    /// 当前路径的发送分块上限：TURN 包封要给信封让出字节。
    pub fn max_send_chunk(&self) -> usize {
        if self.codec_slot().is_some() {
            RUDP_TURN_MAX_CHUNK
        } else {
            RUDP_MAX_PAYLOAD
        }
    }

    /// 写侧入口：按当前路径上限分片写入隧道（mux 模式下即 chan 0 的流）。
    pub async fn write(self: &Arc<Self>, buf: &[u8]) -> Result<usize, RudpError> {
        self.write_chan(buf, 0).await
    }

    /// 分片写入：mux 模式每个分片载荷前缀 1 字节 chan，非 mux 忽略 chan
    /// （线上格式与历史版本逐字节一致）。分块按当前主路径上限（R6 接线）。
    pub async fn write_chan(self: &Arc<Self>, buf: &[u8], chan: i32) -> Result<usize, RudpError> {
        if !self.started.load(SeqCst) || self.closed.is_closed() {
            return Err(RudpError::Closed);
        }
        let mut written = 0usize;
        while written < buf.len() {
            let end = (written + self.primary_max_send_chunk()).min(buf.len());
            let slice = &buf[written..end];
            let prefixed;
            let chunk: &[u8] = if self.mux_enabled.load(SeqCst) {
                let mut with_chan = Vec::with_capacity(slice.len() + 1);
                with_chan.push(chan as u8);
                with_chan.extend_from_slice(slice);
                prefixed = with_chan;
                &prefixed
            } else {
                slice
            };
            self.write_chunk(chunk).await?;
            written = end;
        }
        Ok(written)
    }

    /// 发送一个分片：窗口控制 → 登记 pending → 发 DATA → FEC 组管理。
    async fn write_chunk(self: &Arc<Self>, chunk: &[u8]) -> Result<(), RudpError> {
        let gen = self.generation.load(SeqCst);
        let mut stuck_start: Option<Instant> = None;
        let mut stuck_base = 0u32;
        loop {
            {
                let mut send = self.send.lock().unwrap();
                if seq_diff(send.next_seq, send.oldest_unacked) < send.window as u32 {
                    // 窗口有空位：登记 pending → 发 DATA → FEC 组管理
                    let seq = send.next_seq;
                    send.next_seq = send.next_seq.wrapping_add(1);
                    let data = chunk.to_vec();
                    send.pending.insert(
                        seq,
                        Pending {
                            data: data.clone(),
                            send_time: Instant::now(),
                            retries: 0,
                        },
                    );
                    self.send_data_packet(&mut send, seq, &data, true);
                    // FEC 发送组：组满 4 包补发一个 XOR（组内同步发送保证帧序）
                    let group_id = (seq / RUDP_FEC_GROUP_SIZE) as i64;
                    if group_id != send.fec_send_group_id {
                        send.fec_send_group.clear();
                        send.fec_send_group_id = group_id;
                    }
                    send.fec_send_group.push(data);
                    if send.fec_send_group.len() == RUDP_FEC_GROUP_USIZE {
                        let group = std::mem::take(&mut send.fec_send_group);
                        let lengths: Vec<usize> = group.iter().map(|g| g.len()).collect();
                        let refs: Vec<&[u8]> = group.iter().map(|g| g.as_slice()).collect();
                        let xor = compute_xor_payload(&refs);
                        self.send_fec_frame(group_id as u32, xor, lengths);
                    }
                    return Ok(());
                }
                if self.closed.is_closed() {
                    return Err(RudpError::Closed);
                }
            }
            // 窗口满：等 ACK / 关闭 / 1s 兜底
            tokio::select! {
                _ = self.closed.wait() => return Err(RudpError::Closed),
                _ = self.ack_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            {
                let send = self.send.lock().unwrap();
                if self.closed.is_closed() || self.generation.load(SeqCst) != gen {
                    return Err(RudpError::Closed);
                }
                match stuck_start {
                    None => {
                        stuck_start = Some(Instant::now());
                        stuck_base = send.oldest_unacked;
                    }
                    Some(start) => {
                        if send.oldest_unacked != stuck_base {
                            stuck_start = Some(Instant::now());
                            stuck_base = send.oldest_unacked;
                        } else if start.elapsed() >= RUDP_STUCK_WRITE_LIMIT {
                            // 传输停滞：异步收尾本会话
                            if let Some(me) = self.arc() {
                                let closer = me.clone();
                                me.spawn_tracked(async move {
                                    closer.close_with("传输停滞");
                                });
                            }
                            return Err(RudpError::Stuck);
                        }
                    }
                }
            }
        }
    }

    /// 累计 ACK：推进 oldestUnacked、更新 RTO、唤醒写侧。
    fn process_ack(&self, ack: u32) {
        let now = Instant::now();
        {
            let mut send = self.send.lock().unwrap();
            if ack == send.last_ack_seq {
                send.dup_ack_count += 1;
                if send.dup_ack_count >= 3 && !send.pending.is_empty() {
                    // 三连重复 ACK：快速重传最旧未确认段
                    let oldest = send.oldest_unacked;
                    let mut fast_rtx: Option<(u32, Vec<u8>)> = None;
                    if let Some(pp) = send.pending.get_mut(&oldest) {
                        pp.send_time = now;
                        pp.retries += 1;
                        fast_rtx = Some((oldest, pp.data.clone()));
                    }
                    if let Some((seq, data)) = fast_rtx {
                        self.send_data_packet(&mut send, seq, &data, false);
                    }
                    send.dup_ack_count = 0;
                }
            } else {
                send.last_ack_seq = ack;
                send.dup_ack_count = 0;
            }

            while !send.pending.is_empty() && seq_after(ack, send.oldest_unacked) {
                let oldest = send.oldest_unacked;
                let mut rto_sample: Option<i64> = None;
                if let Some(pp) = send.pending.get_mut(&oldest) {
                    if pp.retries == 0 {
                        rto_sample =
                            Some(pp.send_time.elapsed().as_millis().min(i64::MAX as u128) as i64);
                    }
                }
                if let Some(sample) = rto_sample {
                    self.update_rto(&mut send, sample);
                }
                send.pending.remove(&oldest);
                send.oldest_unacked = send.oldest_unacked.wrapping_add(1);
                send.failures = 0;
                send.degraded = false;
            }

            // 救援完成：累计 ack 越过救援段末尾 = 整段已被接收
            if !send.rescue.is_empty()
                && send.rescue_last_seq >= 0
                && seq_after(ack, send.rescue_last_seq as u32)
            {
                send.rescue.clear();
                self.rlog("info", "rescue queue fully acked, stop rescue retransmit");
            }
        }
        self.ack_notify.notify_one();
    }

    /// RFC6298（夹 [100,800]ms，对齐模组 updateRto）。
    fn update_rto(&self, send: &mut SendState, sample_ms: i64) {
        if sample_ms <= 0 {
            return;
        }
        let sample = sample_ms as f64;
        if send.srtt <= 0.0 {
            send.srtt = sample;
            send.rttvar = sample / 2.0;
        } else {
            send.rttvar = (3.0 * send.rttvar + (send.srtt - sample).abs()) / 4.0;
            send.srtt = (7.0 * send.srtt + sample) / 8.0;
        }
        let mut rto = (send.srtt + 10.0f64.max(4.0 * send.rttvar)) as i64;
        if rto < RUDP_RTO_MIN_MS {
            rto = RUDP_RTO_MIN_MS;
        }
        if rto > RUDP_RTO_MAX_MS {
            rto = RUDP_RTO_MAX_MS;
        }
        send.rto_ms = rto;
    }

    fn reset_failures(&self) {
        let mut send = self.send.lock().unwrap();
        send.failures = 0;
        send.degraded = false;
    }

    // ---- 接收循环 ----

    async fn recv_loop(self: Arc<Self>) {
        let mut buf = vec![0u8; RUDP_RECV_BUF_SIZE];
        loop {
            if self.closed.is_closed() {
                return;
            }
            let Some(sock) = self.sock_slot() else {
                // 承载 socket 已被关闭：按模组判死点形态走 closeWith
                self.close_with("传输停滞: 承载 socket 已被关闭");
                return;
            };
            // Go 侧 50ms 读超时只为轮询 doneCh；tokio select 直接取消即可，
            // 避免 Windows IOCP 下反复取消 recv_from 丢包的竞态
            tokio::select! {
                _ = self.closed.wait() => return,
                res = sock.recv_from(&mut buf) => match res {
                    Err(_) => continue, // WSAECONNRESET 等一律继续
                    Ok((n, from)) => self.handle_packet(&buf[..n], from),
                },
            }
        }
    }

    /// 单个入站包：活跃标记 → 包封 → 认证 → 重绑 → 解码 → 帧处理。
    fn handle_packet(&self, pkt: &[u8], from: SocketAddr) {
        transport_activity();
        let pkt: Vec<u8> = match self.codec_slot() {
            Some(codec) => match codec.decode(pkt) {
                Some(frame) => frame,
                None => return,
            },
            None => pkt.to_vec(),
        };
        // 认证模式：所有帧必须携带有效截断 MAC，失败一律丢弃
        if let Some(key) = self.armed_auth_key() {
            if pkt.len() < 9 || !punch_auth::verify_trailer_4(&key, &pkt) {
                self.auth_drop();
                return;
            }
            self.auth_ok();
        }
        // 源地址重绑只看 packet 的来源、不碰帧体（帧长门之外）
        if pkt.len() >= 3 && pkt[0] == 0x56 && pkt[1] == 0x4C {
            self.maybe_rebind_remote(from);
        }
        if let Some(primary) = self.get_primary_path() {
            if self.handle_probe_frame(&primary, &pkt, Some(from)) {
                return;
            }
        }
        let Some(frame) = decode_frame(&pkt) else {
            return;
        };
        // 主路径 rx 记账（udp_path.go R4 接线）
        self.note_primary_rx(&pkt);
        self.process_frame(&frame);
    }

    /// 对端端口漂移重绑（逐条对齐模组 maybeRebindRemote）。
    fn maybe_rebind_remote(&self, from: SocketAddr) {
        // 地址漂移只对无包封的直连路径生效
        if self.codec_slot().is_some() {
            return;
        }
        let mut remote = self.remote.lock().unwrap();
        let Some(current) = *remote else {
            // 打洞期以 None 建会话：首个有效源直接定目标
            *remote = Some(from);
            return;
        };
        let now = now_ms();
        if current == from {
            self.last_current_port_recv.store(now, SeqCst);
            self.pending_rebind_port.store(-1, SeqCst);
            return;
        }
        if current.ip() != from.ip() {
            return;
        }
        // 当前端口仍存活（6s 内收到过有效包）时绝不 rebind
        let last = self.last_current_port_recv.load(SeqCst);
        if last > 0 && now - last < RUDP_CURRENT_PORT_ALIVE_MS {
            return;
        }
        // 候选新端口须在 5s 窗口内再次命中才真正 rebind
        if self.pending_rebind_port.load(SeqCst) == from.port() as i32
            && now - self.pending_rebind_time.load(SeqCst) < RUDP_REBIND_CONFIRM_WIN_MS
        {
            let old = current.port();
            *remote = Some(from);
            self.last_current_port_recv.store(now, SeqCst);
            self.pending_rebind_port.store(-1, SeqCst);
            self.rlog(
                "info",
                &format!(
                    "Remote port drifted {} -> {}, rebind to actual peer socket (symmetric NAT)",
                    old,
                    from.port()
                ),
            );
        } else {
            self.pending_rebind_port.store(from.port() as i32, SeqCst);
            self.pending_rebind_time.store(now, SeqCst);
        }
    }

    fn mark_recv(&self) {
        self.last_recv.store(now_ms(), SeqCst);
        self.peer_rx_seen.store(true, SeqCst);
    }

    /// 是否收到过对端任一合法帧（直连已证实的判据）。
    pub fn peer_confirmed(&self) -> bool {
        self.peer_rx_seen.load(SeqCst)
    }

    /// 帧分发（对齐模组 processFrame 的类型语义）。
    pub(crate) fn process_frame(&self, frame: &RudpFrame) {
        match frame.frame_type {
            RUDP_TYPE_PUNCH => {
                self.mark_recv();
                // 回 56 4C 02 00 00（模组 sendPunchAck 同款 5 字节）
                self.send_frame(&RudpFrame::new(RUDP_TYPE_PUNCH_ACK));
            }
            RUDP_TYPE_PUNCH_ACK => self.mark_recv(),
            RUDP_TYPE_DATA => self.handle_data(frame),
            RUDP_TYPE_ACK => {
                self.mark_recv();
                self.process_ack(frame.ack);
            }
            RUDP_TYPE_DISCONNECT => self.close_with("对端断开"),
            RUDP_TYPE_KEEPALIVE => {
                self.mark_recv();
                self.reset_failures();
                // 收到必回一个 KEEPALIVE（ack=nextExpected）
                self.send_frame(&RudpFrame {
                    frame_type: RUDP_TYPE_KEEPALIVE,
                    ack: self.next_expected.load(SeqCst),
                    ..RudpFrame::new(RUDP_TYPE_KEEPALIVE)
                });
            }
            RUDP_TYPE_FEC_XOR => {
                self.mark_recv();
                self.handle_fec_xor(frame);
            }
            RUDP_TYPE_RESTART => {
                self.mark_recv();
                // 对端 RESTART：触发本端 ICE 重启（模组 case 10）
                self.rlog("info", "Received peer RESTART signal, trigger ICE Restart");
                self.trigger_ice_restart();
            }
            RUDP_TYPE_VOICE => {
                self.mark_recv();
                self.handle_voice(frame);
            }
            _ => {}
        }
    }

    /// VOICE 载荷交给回调；回调异常绝不影响数据面（模组 handleVoice）。
    fn handle_voice(&self, frame: &RudpFrame) {
        let Some(handler) = self.voice_handler() else {
            return;
        };
        if frame.payload.is_empty() {
            return;
        }
        let payload = &frame.payload;
        if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(|| handler(payload))) {
            self.rlog("warn", &format!("voice handler exception: {:?}", panic));
        }
    }

    fn handle_data(&self, frame: &RudpFrame) {
        self.mark_recv();
        self.process_ack(frame.ack);
        // Rust 解码出的 DATA 载荷恒非 nil，无需判空分支
        let payload = frame.payload.clone();
        let seq = frame.seq;
        let group_id = seq / RUDP_FEC_GROUP_SIZE;

        {
            let mut recv = self.recv.lock().unwrap();
            // FEC 分组登记（收端永远登记，超窗清理）
            self.fec_store(&mut recv, group_id, seq, payload.clone());

            let expected = self.next_expected.load(SeqCst);
            // 对端重启识别（对齐 Java ReliableUdpTransport:855）：
            // 认证流上收到的 seq 远落后于期望值 ⇒ 对端在同一 5 元组上换了实例、seq 归零。
            // 此时必须重置接收状态，否则这些包全被判成"旧包"只回 ACK，
            // 数据面永久停滞却又不会被 24s/60s 判死（keepalive 照常流动）。
            // 只在认证模式下启用：非认证流上伪造"落后 seq"可以重置接收窗口（重放攻击面）。
            let auth_armed = self.auth.lock().map(|a| a.key.is_some()).unwrap_or(false);
            if auth_armed && seq_after(expected, seq) && seq_diff(expected, seq) > 128 {
                self.rlog(
                    "warn",
                    &format!(
                        "peer restarted (seq {seq} far behind expected {expected}), reset receive state"
                    ),
                );
                self.next_expected.store(seq, SeqCst);
                recv.recv_buf.clear();
                recv.fec_groups.clear();
                recv.fec_xor.clear();
                recv.fec_lens.clear();
                recv.fec_has_min = false;
                recv.buffered = 0;
            }
            if seq == expected {
                if recv.buffered >= RUDP_BUF_CHUNKS_MAX {
                    drop(recv);
                    self.send_ack();
                    return;
                }
                self.deliver_payload(&mut recv, payload);
                self.drain_recv_buf(&mut recv);
            } else if seq_after(seq, expected) && seq_diff(seq, expected) < RUDP_RECV_WINDOW {
                // 乱序窗口内：缓存待重组（重复直接去重）
                recv.recv_buf.entry(seq).or_insert(payload);
            } else {
                // 旧包/超出乱序窗口：只 ACK 不交付
                drop(recv);
                self.send_ack();
                return;
            }
        }
        self.data_notify.notify_one();

        self.send_ack();
        self.fec_try_recover(group_id);
    }

    /// 按 nextExpected 排干缓存（须持 recv 锁）。
    fn drain_recv_buf(&self, recv: &mut RecvState) {
        loop {
            let nxt = self.next_expected.load(SeqCst);
            let Some(cached) = recv.recv_buf.get(&nxt).cloned() else {
                break;
            };
            if recv.buffered >= RUDP_BUF_CHUNKS_MAX {
                break;
            }
            recv.recv_buf.remove(&nxt);
            self.deliver_payload(recv, cached);
        }
    }

    /// 登记 DATA 到 FEC 组并做窗口清理（须持 recv 锁）。
    fn fec_store(&self, recv: &mut RecvState, group_id: u32, seq: u32, payload: Vec<u8>) {
        recv.fec_groups
            .entry(group_id)
            .or_default()
            .insert(seq, payload);
        if !recv.fec_has_min || group_id < recv.fec_min_group {
            recv.fec_min_group = group_id;
            recv.fec_has_min = true;
        }
        if recv.fec_groups.len() > 20 {
            let cutoff = recv.fec_min_group.wrapping_add(10);
            recv.fec_groups.retain(|gid, _| *gid >= cutoff);
            recv.fec_xor.retain(|gid, _| *gid >= cutoff);
            recv.fec_lens.retain(|gid, _| *gid >= cutoff);
            if !recv.fec_groups.is_empty() {
                recv.fec_min_group = *recv.fec_groups.keys().min().unwrap();
            }
        }
    }

    /// 完整 DATA 载荷统一投递口（须持 recv 锁）：
    /// 非 mux 整块进主流；mux 按首字节 chan 路由，chan0 进主流、其余进子通道。
    fn deliver_payload(&self, recv: &mut RecvState, payload: Vec<u8>) {
        if !self.mux_enabled.load(SeqCst) {
            recv.chunks.push_back(payload);
            recv.buffered += 1;
            self.next_expected.fetch_add(1, SeqCst);
            return;
        }
        if payload.is_empty() {
            recv.buffered += 1;
            self.next_expected.fetch_add(1, SeqCst);
            return;
        }
        let chan = payload[0] as i32;
        if payload.len() == 1 {
            // 载荷只有 chan 字节 = 该子通道对端关闭（EOF）
            if chan == 0 {
                // chan0 的 EOF = 对端结束了「本次 MC 会话」。边界必须和字节同序：
                // 入队一个空块哨兵，排在它前面的字节先被读完，读侧随后拿到 Ok(0)。
                // 复用模式（常驻桥）下读侧复位后继续消费哨兵之后的字节（下一条会话）；
                // 非复用模式读完哨兵后 main_eof 置位，之后的读永远 Ok(0)——历史语义不变。
                recv.chunks.push_back(Vec::new());
            } else if let Some(sc) = recv.sub_streams.get_mut(&chan) {
                sc.eof = true;
            } else if (1..=RUDP_MUX_EARLY_EOF_MAX_CHAN).contains(&chan) {
                // F14 早到 EOF 落位：子通道还没注册也必须落位；>7 视为垃圾
                recv.sub_streams.entry(chan).or_default().eof = true;
            }
            recv.buffered += 1;
            self.next_expected.fetch_add(1, SeqCst);
            return;
        }
        let inner = payload[1..].to_vec();
        if chan == 0 {
            recv.chunks.push_back(inner);
        } else {
            recv.sub_streams
                .entry(chan)
                .or_default()
                .chunks
                .push_back(inner);
        }
        recv.buffered += 1;
        self.next_expected.fetch_add(1, SeqCst);
    }

    /// 收齐 3 个 DATA + XOR → 恢复缺失包（模组 tryFecRecovery 同款判定）。
    fn fec_try_recover(&self, group_id: u32) {
        let mut recv = self.recv.lock().unwrap();
        if !(recv.fec_groups.contains_key(&group_id)
            && recv.fec_xor.contains_key(&group_id)
            && recv.fec_lens.contains_key(&group_id))
        {
            return;
        }
        let start_seq = group_id * RUDP_FEC_GROUP_SIZE;
        let mut missing_seq = 0u32;
        let mut missing_idx: Option<usize> = None;
        let mut received = 0usize;
        for i in 0..RUDP_FEC_GROUP_USIZE {
            let seq = start_seq + i as u32;
            if recv.fec_groups[&group_id].contains_key(&seq) {
                received += 1;
            } else if seq_after(self.next_expected.load(SeqCst), seq) {
                // 已交付过的也算收到
                received += 1;
            } else {
                missing_seq = seq;
                missing_idx = Some(i);
            }
        }
        let recovered = if received == RUDP_FEC_GROUP_USIZE - 1 {
            let missing_idx = missing_idx.expect("3 收必有缺失位");
            let others: Vec<Vec<u8>> = recv.fec_groups[&group_id].values().cloned().collect();
            let refs: Vec<&[u8]> = others.iter().map(|p| p.as_slice()).collect();
            let xor = recv.fec_xor[&group_id].clone();
            let lens = recv.fec_lens[&group_id].clone();
            Some(recover_fec_payload(&refs, &xor, &lens, missing_idx))
        } else if received == RUDP_FEC_GROUP_USIZE {
            None
        } else {
            return;
        };
        if let Some(recovered) = recovered {
            if recv.buffered < RUDP_BUF_CHUNKS_MAX {
                recv.recv_buf.insert(missing_seq, recovered);
                self.drain_recv_buf(&mut recv);
            }
        }
        recv.fec_groups.remove(&group_id);
        recv.fec_xor.remove(&group_id);
        recv.fec_lens.remove(&group_id);
    }

    fn handle_fec_xor(&self, frame: &RudpFrame) {
        {
            let mut recv = self.recv.lock().unwrap();
            recv.fec_xor.insert(frame.seq, frame.payload.clone());
            recv.fec_lens.insert(frame.seq, frame.fec_lengths.clone());
        }
        self.fec_try_recover(frame.seq);
    }

    // ---- 重传/判死循环 ----

    async fn tick_loop(self: Arc<Self>) {
        let mut deadline = tokio::time::Instant::now() + RUDP_TICK;
        loop {
            tokio::select! {
                _ = self.closed.wait() => return,
                _ = tokio::time::sleep_until(deadline) => {
                    deadline += RUDP_TICK;
                    self.retransmit_check();
                }
            }
        }
    }

    /// 重传/降级/判死/熔断/救援（50ms 拍）。
    fn retransmit_check(&self) {
        if self.closed.is_closed() {
            return;
        }
        let now = Instant::now();
        let now_ms = now_ms();
        let silence_ms = now_ms - self.last_recv.load(SeqCst);
        let mut close_reason: Option<String> = None;
        {
            let mut send = self.send.lock().unwrap();
            if !send.degraded
                && !send.pending.is_empty()
                && send.failures >= 5
                && silence_ms > RUDP_SILENCE_DEGRADE_MS
            {
                send.degraded = true;
            }

            // 两条判死先于重传块：60s 硬超 → pending 非空且 24s 静默
            if silence_ms > RUDP_SILENCE_HARD_MS {
                close_reason = Some("静默超60s".to_string());
            } else if !send.pending.is_empty() && silence_ms > RUDP_SILENCE_DEAD_MS {
                close_reason = Some("静默超24s且有待确认包，判对端已死".to_string());
            } else {
                let max_retrans = {
                    let m = 24000 / send.rto_ms.max(RUDP_RTO_MIN_MS);
                    m.min(120).max(10) as i32
                };
                // 熔断锚点：期间任何对端收包（lastRecv 前移）就整体复位
                let rx = self.last_recv.load(SeqCst);
                if rx > send.dead_peer_streak_start {
                    send.dead_peer_streak_start = rx;
                    send.dead_peer_rounds = 0;
                }

                let rto_ms = send.rto_ms;
                let mut retransmit: Vec<(u32, Vec<u8>)> = Vec::new();
                let mut over_limit: Option<u32> = None;
                let mut new_failures = 0i32;
                for (seq, pp) in send.pending.iter_mut() {
                    let backoff_ms = rto_ms + pp.retries.min(3) as i64 * RUDP_BACKOFF_MS;
                    // 未到期
                    if now.saturating_duration_since(pp.send_time)
                        <= Duration::from_millis(backoff_ms.max(0) as u64)
                    {
                        continue;
                    }
                    if pp.retries >= max_retrans {
                        over_limit = Some(*seq);
                        break;
                    }
                    pp.send_time = now;
                    pp.retries += 1;
                    new_failures += 1;
                    retransmit.push((*seq, pp.data.clone()));
                }
                if let Some(seq) = over_limit {
                    drop(send);
                    self.close_with(&format!("seq {} 重传超限", seq));
                    return;
                }
                let did_retransmit = !retransmit.is_empty();
                send.failures += new_failures;
                for (seq, data) in &retransmit {
                    self.send_data_packet(&mut send, *seq, data, false);
                }

                if did_retransmit {
                    send.dead_peer_rounds += 1;
                    if silence_ms > RUDP_DEAD_PEER_BREAKER_MIN_SILENCE_MS
                        && send.dead_peer_rounds >= RUDP_DEAD_PEER_BREAKER_ROUNDS
                    {
                        self.rlog(
                            "warn",
                            &format!(
                                "Peer unresponsive ({}ms no rx, {} retransmits), rescuing {} pending packets",
                                silence_ms, send.dead_peer_rounds, send.pending.len()
                            ),
                        );
                        // 熔断清窗但不丢数据：积压整体转入救援队列
                        send.rescue.clear();
                        let drained: Vec<(u32, Pending)> = send.pending.drain().collect();
                        for (seq, pp) in drained {
                            send.rescue.insert(seq, pp);
                        }
                        send.rescue_last_seq = send.next_seq as i64 - 1;
                        send.rescue_rounds = 0;
                        send.rescue_last_resend = 0;
                        // 清窗后基序号推进到 nextSeq，否则写侧窗口判定永远阻塞
                        send.oldest_unacked = send.next_seq;
                        send.failures = 0;
                        send.dup_ack_count = 0;
                        send.dead_peer_rounds = 0;
                        send.dead_peer_streak_start = 0;
                    }
                }

                // 救援慢速重传：与重传块同级、独立于 didRetransmit（否则 2..8 轮是死代码）
                if !send.rescue.is_empty()
                    && send.rescue_rounds < RUDP_RESCUE_MAX_ROUNDS
                    && now_ms - send.rescue_last_resend >= RUDP_RESCUE_INTERVAL_MS
                {
                    send.rescue_last_resend = now_ms;
                    send.rescue_rounds += 1;
                    // 沿用原 seq 按序重发：不入 pending、不推进 nextSeq
                    let mut keys: Vec<u32> = send.rescue.keys().copied().collect();
                    keys.sort_unstable();
                    for seq in keys {
                        if let Some(pp) = send.rescue.get(&seq) {
                            let data = pp.data.clone();
                            self.send_data_packet(&mut send, seq, &data, false);
                        }
                    }
                    self.rlog(
                        "info",
                        &format!(
                            "rescue retransmit round {} ({} packets)",
                            send.rescue_rounds,
                            send.rescue.len()
                        ),
                    );
                }
            }
        }
        if let Some(reason) = close_reason {
            self.close_with(&reason);
        }
    }

    // ---- 心跳 ----

    /// 发一帧 KEEPALIVE（模组 sendKeepalive：11B、seq=0、ack=nextExpectedSeq）。
    fn send_keepalive(&self) {
        if !self.started.load(SeqCst) || self.closed.is_closed() {
            return;
        }
        self.send_frame(&RudpFrame {
            frame_type: RUDP_TYPE_KEEPALIVE,
            ack: self.next_expected.load(SeqCst),
            ..RudpFrame::new(RUDP_TYPE_KEEPALIVE)
        });
    }

    /// 对外的保活入口（模组 sendKeepaliveFrame："热备线路保活用"）。
    pub fn send_keepalive_frame(&self) {
        self.send_keepalive();
    }

    /// 语音口发送（ReliableUdpTransport.java:462-483）：超当前主路径分块上限即丢弃。
    /// socket 判据只认"存在且未关"——TURN→直连切换后旧 socket 已关，只看旧 socket
    /// 会让语音永久哑掉（模组审计 P2-4）。
    pub fn send_voice(&self, payload: &[u8]) {
        if payload.is_empty() {
            return;
        }
        if self.sock_slot().is_none() || self.closed.is_closed() {
            return;
        }
        if payload.len() > self.max_send_chunk() {
            self.rlog(
                "debug",
                &format!("Voice payload too large ({}), dropped", payload.len()),
            );
            return;
        }
        self.send_frame(&RudpFrame {
            frame_type: RUDP_TYPE_VOICE,
            payload: payload.to_vec(),
            ..RudpFrame::new(RUDP_TYPE_VOICE)
        });
    }

    /// 心跳拍：连续 5 拍零入站判"单向死"（模组 heartbeatTick）。
    fn heartbeat_tick(&self) {
        if !self.started.load(SeqCst) || self.closed.is_closed() {
            return;
        }
        let now = now_ms();
        if self.last_recv.load(SeqCst) > self.last_heartbeat_ms.load(SeqCst) {
            // 这一拍收到过包：复位轮次并认定曾经双向通过
            self.heartbeat_fail_streak.store(0, SeqCst);
            self.heartbeat_ever_rx.store(true, SeqCst);
        } else if self.heartbeat_ever_rx.load(SeqCst)
            && self.heartbeat_fail_streak.fetch_add(1, SeqCst) + 1
                >= RUDP_HEARTBEAT_FAIL_LIMIT * self.dead_tolerance_scale()
        {
            // never-rx 闸门：从未收进过字节的不判死，交给 24s/60s
            self.rlog(
                "warn",
                &format!(
                    "One-way dead: {} heartbeats no rx, restart & re-punch",
                    self.heartbeat_fail_streak.load(SeqCst)
                ),
            );
            // 模组次序：WARN → sendRestart → triggerIceRestart → close
            self.send_restart();
            self.trigger_ice_restart();
            self.close_with(RUDP_REASON_ONE_WAY_DEAD);
            return;
        }
        // TX 死对称检测：对端仍活着，但在途 DATA 的 oldest ACK 连续 10 拍不推进。
        if self.heartbeat_ever_rx.load(SeqCst) {
            let (oldest, pending) = {
                let send = self.send.lock().unwrap();
                (send.oldest_unacked, !send.pending.is_empty())
            };
            if pending {
                let previous = self.tx_no_ack_last_oldest.load(SeqCst);
                if previous == i64::from(oldest) {
                    let streak = self.tx_no_ack_streak.fetch_add(1, SeqCst) + 1;
                    if streak >= RUDP_TX_NO_ACK_FAIL_LIMIT * self.dead_tolerance_scale() {
                        self.rlog(
                            "warn",
                            &format!("TX dead: {streak} heartbeats no ack progress"),
                        );
                        self.send_restart();
                        self.trigger_ice_restart();
                        self.close_with("TX dead: 连续 10 拍零 ACK 推进");
                        return;
                    }
                } else {
                    self.tx_no_ack_streak.store(0, SeqCst);
                    self.tx_no_ack_last_oldest.store(i64::from(oldest), SeqCst);
                }
            } else {
                self.tx_no_ack_streak.store(0, SeqCst);
                self.tx_no_ack_last_oldest.store(-1, SeqCst);
            }
        } else {
            self.tx_no_ack_streak.store(0, SeqCst);
            self.tx_no_ack_last_oldest.store(-1, SeqCst);
        }
        // 活着的这一拍：锚点推到本拍起点，再发 KEEPALIVE
        self.last_heartbeat_ms.store(now, SeqCst);
        self.send_keepalive();
    }

    async fn keepalive_loop(self: Arc<Self>) {
        let mut deadline = tokio::time::Instant::now() + RUDP_KEEPALIVE_EVERY;
        loop {
            tokio::select! {
                _ = self.closed.wait() => return,
                _ = tokio::time::sleep_until(deadline) => {
                    deadline += RUDP_KEEPALIVE_EVERY;
                    self.heartbeat_tick();
                }
            }
        }
    }

    // ---- 读侧 ----

    /// 阻塞读取按序到达的载荷块（mux 模式下即 chan 0 的自有流）。
    /// 关闭或 chan0 EOF 后队列排空返回 Ok(0)（Go io.EOF）。
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize, RudpError> {
        self.read_abort(buf, None).await
    }

    /// 同 read，但 abort 关闭即刻退出阻塞读（会话收尾用）。
    pub async fn read_abort(
        &self,
        buf: &mut [u8],
        abort: Option<&DoneSignal>,
    ) -> Result<usize, RudpError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            {
                let mut recv = self.recv.lock().unwrap();
                if let Some(chunk) = recv.chunks.front().cloned() {
                    if chunk.is_empty() {
                        // chan0 EOF 哨兵：对端结束了「本次 MC 会话」（按到达顺序）。
                        recv.chunks.pop_front();
                        if recv.buffered > 0 {
                            recv.buffered -= 1;
                        }
                        if !self.reusable_main_stream.load(SeqCst) {
                            // 非复用场景维持历史语义：EOF 即永久结束。
                            recv.main_eof = true;
                        }
                        // 复用场景（常驻桥）：只报告这一次会话边界，下一条会话的字节
                        // 仍在队列/后续 DATA 里，下一次 read 照常消费。
                        return Ok(0);
                    }
                    let n = buf.len().min(chunk.len());
                    buf[..n].copy_from_slice(&chunk[..n]);
                    if n == chunk.len() {
                        recv.chunks.pop_front();
                        if recv.buffered > 0 {
                            recv.buffered -= 1;
                        }
                    } else if let Some(front) = recv.chunks.front_mut() {
                        *front = chunk[n..].to_vec();
                    }
                    return Ok(n);
                }
                let eof = recv.main_eof;
                let closed = self.closed.is_closed();
                if closed {
                    return Ok(0);
                }
                if eof {
                    // 仅非复用模式下 chan0 边界消费后置位：永久 EOF（历史语义）。
                    return Ok(0);
                }
            }
            let aborted = async {
                match abort {
                    Some(signal) => signal.wait().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(aborted);
            tokio::select! {
                _ = aborted.as_mut() => return Err(RudpError::Aborted),
                _ = self.closed.wait() => {}
                _ = self.data_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }
}

// ---- mux 子通道流 ----

/// mux 模式下的一条子通道（会话键）：与 chan0 共享序号空间/窗口/重传，
/// 队列与 EOF 各自独立——两条会话绝不串进同一条字节流。
pub struct RudpSubstream {
    pub(crate) conn: Arc<RudpConn>,
    pub(crate) chan: i32,
}

impl RudpSubstream {
    /// 阻塞读：队列有字节先排干，之后由 eof/传输终止给出 Ok(0)。
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize, RudpError> {
        self.read_abort(buf, None).await
    }

    /// 同 read，带中止信号。
    pub async fn read_abort(
        &self,
        buf: &mut [u8],
        abort: Option<&DoneSignal>,
    ) -> Result<usize, RudpError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            {
                let mut recv = self.conn.recv.lock().unwrap();
                if let Some(sc) = recv.sub_streams.get_mut(&self.chan) {
                    if let Some(chunk) = sc.chunks.front().cloned() {
                        let n = buf.len().min(chunk.len());
                        buf[..n].copy_from_slice(&chunk[..n]);
                        if n == chunk.len() {
                            sc.chunks.pop_front();
                            if recv.buffered > 0 {
                                recv.buffered -= 1;
                            }
                        } else if let Some(front) = sc.chunks.front_mut() {
                            *front = chunk[n..].to_vec();
                        }
                        return Ok(n);
                    }
                }
                let eof = recv
                    .sub_streams
                    .get(&self.chan)
                    .map(|sc| sc.eof)
                    .unwrap_or(false);
                let closed = self.conn.closed.is_closed();
                if eof || closed {
                    return Ok(0);
                }
            }
            let aborted = async {
                match abort {
                    Some(signal) => signal.wait().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::pin!(aborted);
            tokio::select! {
                _ = aborted.as_mut() => return Err(RudpError::Aborted),
                _ = self.conn.closed.wait() => {}
                _ = self.conn.data_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// 把字节作为本子通道的 DATA 写出（mux 分块前缀 chan 字节）。
    pub async fn write(self: &Arc<Self>, buf: &[u8]) -> Result<usize, RudpError> {
        self.conn.write_chan(buf, self.chan).await
    }

    /// 本端关闭子通道（发 1 字节 EOF），不动父传输。
    pub fn close(&self) {
        self.conn.close_substream(self.chan);
    }
}

// ---- 能力协商辅助 ----

/// 房客能力表是否含指定能力。
pub fn peer_caps_list_contains(caps: &[&str], cap: &str) -> bool {
    caps.contains(&cap)
}

/// 双方都声明 relayMuxV1 时让传输进入 mux 模式（须在 start 前）。
/// selfSupports 由调用方按本端能力表传入。
pub fn setup_relay_mux(
    conn: &Arc<RudpConn>,
    self_supports: bool,
    peer_mux: bool,
    logf: Option<LogFn>,
    transport_key: &str,
    side: &str,
) {
    if !self_supports || !peer_mux {
        return;
    }
    conn.enable_mux();
    if let Some(logf) = logf {
        logf(
            "info",
            &format!(
                "[RelayMux] transport '{}' mux enabled ({} side)",
                transport_key, side
            ),
        );
    }
}

/// 区分"判死"与"正常关闭/对端主动断开"（模组四个 onLinkDead 判定点名单）。
pub fn reason_is_dead(reason: &str) -> bool {
    reason.starts_with("单向死")
        || reason.starts_with("TX dead")
        || reason.starts_with("传输停滞")
        || reason.starts_with("静默超60s")
        || reason.starts_with("静默超24s")
        || reason.starts_with("seq ")
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    // ---- 测试辅助（全部走本机回环，不访问公网）----

    async fn bind_local() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("绑定回环"))
    }

    fn sock_addr(sock: &UdpSocket) -> SocketAddr {
        sock.local_addr().unwrap()
    }

    fn ago(d: Duration) -> Instant {
        let now = Instant::now();
        now.checked_sub(d).unwrap_or(now)
    }

    async fn recv_raw(sock: &Arc<UdpSocket>, timeout: Duration) -> Option<(Vec<u8>, SocketAddr)> {
        let mut buf = vec![0u8; 2048];
        // Windows IOCP：反复取消 recv_from 会吞包；只在最终超时取消一次
        let outcome = {
            let mut recv = Box::pin(sock.recv_from(&mut buf));
            tokio::select! {
                _ = tokio::time::sleep(timeout) => None,
                res = &mut recv => res.ok(),
            }
        };
        outcome.map(|(n, from)| (buf[..n].to_vec(), from))
    }

    async fn recv_frame(sock: &Arc<UdpSocket>, timeout: Duration) -> Option<RudpFrame> {
        let (raw, _) = recv_raw(sock, timeout).await?;
        decode_frame(&raw)
    }

    async fn recv_frame_of_type(
        sock: &Arc<UdpSocket>,
        timeout: Duration,
        frame_type: u8,
    ) -> Option<RudpFrame> {
        let deadline = Instant::now() + timeout;
        let mut buf = vec![0u8; 2048];
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let outcome = {
                let mut recv = Box::pin(sock.recv_from(&mut buf));
                tokio::select! {
                    _ = tokio::time::sleep(remaining) => None,
                    res = &mut recv => res.ok(),
                }
            };
            let (n, _) = outcome?;
            if let Some(frame) = decode_frame(&buf[..n]) {
                if frame.frame_type == frame_type {
                    return Some(frame);
                }
            }
        }
        None
    }

    async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool, msg: &str) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cond(), "条件未按时满足: {}", msg);
    }

    async fn push_data(sock: &Arc<UdpSocket>, to: SocketAddr, seq: u32, ack: u32, payload: &[u8]) {
        let pkt = encode_frame(&RudpFrame::data(seq, ack, payload));
        send_pkt_or_panic(sock, &pkt, to, "push_data").await;
    }

    async fn push_frame(sock: &Arc<UdpSocket>, to: SocketAddr, frame: &RudpFrame) {
        let pkt = encode_frame(frame);
        send_pkt_or_panic(sock, &pkt, to, "push_frame").await;
    }

    /// try_send_to 瞬断重试，仍败则报错。
    async fn send_pkt_or_panic(sock: &Arc<UdpSocket>, pkt: &[u8], to: SocketAddr, tag: &str) {
        for _ in 0..100 {
            if sock.try_send_to(pkt, to).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} 发送失败: {}", tag, to);
    }

    /// 在测试主线程内联收集 DATA 帧序号（满负载下不依赖 spawn 调度）。
    async fn collect_seqs(sock: &Arc<UdpSocket>, window: Duration) -> Vec<u32> {
        let deadline = Instant::now() + window;
        let mut buf = vec![0u8; 2048];
        let mut got = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let outcome = {
                let mut recv = Box::pin(sock.recv_from(&mut buf));
                tokio::select! {
                    _ = tokio::time::sleep(remaining) => None,
                    res = &mut recv => res.ok(),
                }
            };
            let Some((n, _)) = outcome else { break };
            if let Some(frame) = decode_frame(&buf[..n]) {
                if frame.frame_type == RUDP_TYPE_DATA {
                    got.push(frame.seq);
                }
            }
        }
        got
    }

    async fn start_pair() -> (Arc<RudpConn>, Arc<RudpConn>) {
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let sb_addr = sock_addr(&sb);
        let a = RudpConn::new(sa, Some(sb_addr));
        let b = RudpConn::new(sb, Some(sa_addr));
        a.start();
        b.start();
        (a, b)
    }

    async fn read_expect(conn: &Arc<RudpConn>, want: &[u8]) {
        let mut buf = [0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got: Vec<u8> = Vec::new();
        while got.len() < want.len() && Instant::now() < deadline {
            let n = tokio::time::timeout(deadline - Instant::now(), conn.read(&mut buf))
                .await
                .expect("读超时")
                .expect("读失败");
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, want);
    }

    // ---- 可靠传输：端到端 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn end_to_end_reliable_transfer() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (a, b) = start_pair().await;
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        a.write(&payload).await.unwrap();
        // 1400 分块 → 多块按序交付
        read_expect(&b, &payload).await;
        a.close().unwrap();
        b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_confirmed_only_after_rx() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (a, b) = start_pair().await;
        assert!(!a.peer_confirmed(), "刚建连不得算已证实");
        a.write(b"hello").await.unwrap();
        read_expect(&b, b"hello").await;
        assert!(b.peer_confirmed(), "收到对端 DATA 帧即已证实");
        a.close().unwrap();
        b.close().unwrap();
    }

    // ---- 丢包重传 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lost_packet_retransmits_until_acked() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let a = RudpConn::new(sa, Some(sock_addr(&sb)));
        a.start();

        let (tx, mut rx) = mpsc::unbounded_channel::<u32>();
        let sink_sb = sb.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut acked_first = false;
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                let outcome = {
                    let mut recv = Box::pin(sink_sb.recv_from(&mut buf));
                    tokio::select! {
                        _ = tokio::time::sleep(remaining) => return,
                        res = &mut recv => res.ok(),
                    }
                };
                let Some((n, _)) = outcome else { continue };
                if let Some(frame) = decode_frame(&buf[..n]) {
                    if frame.frame_type == RUDP_TYPE_DATA {
                        let _ = tx.send(frame.seq);
                        // 只 ACK seq0（扣下 seq1 的 ACK → 触发 RTO 重传）
                        if !acked_first && frame.seq == 0 {
                            acked_first = true;
                            let ack = RudpFrame {
                                frame_type: RUDP_TYPE_ACK,
                                ack: 1,
                                ..RudpFrame::new(RUDP_TYPE_ACK)
                            };
                            let _ = sink_sb.try_send_to(&encode_frame(&ack), sa_addr);
                        }
                    }
                }
            }
        });

        a.write(b"A").await.unwrap();
        a.write(b"B").await.unwrap();

        // seq1 应到 ≥3 次：首发 + 50ms 小包复制 + RTO 重传
        let mut seq1_seen = 0;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(seq)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
            {
                if seq == 1 {
                    seq1_seen += 1;
                }
                if seq1_seen >= 3 {
                    break;
                }
            }
        }
        assert!(
            seq1_seen >= 3,
            "RTO 重传未发生（seq1 只到 {} 次）",
            seq1_seen
        );

        // 补 ACK(2) → pending 清空
        let ack2 = RudpFrame {
            frame_type: RUDP_TYPE_ACK,
            ack: 2,
            ..RudpFrame::new(RUDP_TYPE_ACK)
        };
        let _ = sb.try_send_to(&encode_frame(&ack2), sa_addr);
        wait_until(
            Duration::from_secs(5),
            || !a.has_pending_outbound(),
            "ACK(2) 后 pending 应清空",
        )
        .await;
        a.close().unwrap();
    }

    // ---- 乱序重组 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn out_of_order_reassembly() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        // 先到 seq1，后到 seq0 → 必须按序重组交付
        push_data(&sb, sa_addr, 1, c.next_expected.load(SeqCst), b"B-payload").await;
        push_data(&sb, sa_addr, 0, c.next_expected.load(SeqCst), b"A-payload").await;
        read_expect(&c, b"A-payload").await;
        read_expect(&c, b"B-payload").await;
        c.close().unwrap();
    }

    // ---- 重复去重 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplicate_seq_is_deduped() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        push_data(&sb, sa_addr, 0, c.next_expected.load(SeqCst), b"X").await;
        push_data(&sb, sa_addr, 0, c.next_expected.load(SeqCst), b"X").await;
        push_data(&sb, sa_addr, 1, c.next_expected.load(SeqCst), b"Y").await;
        read_expect(&c, b"X").await;
        read_expect(&c, b"Y").await;
        // 去重后缓存必须清空
        assert!(c.recv.lock().unwrap().recv_buf.is_empty());
        c.close().unwrap();
    }

    // ---- FEC 恢复 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fec_xor_recovers_missing_packet() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        let originals = [
            b"alpha".to_vec(),
            b"beta-payload-long".to_vec(),
            b"gamma".to_vec(),
            b"delta".to_vec(),
        ];
        let lengths: Vec<usize> = originals.iter().map(|p| p.len()).collect();
        // 发 0..2，丢 seq3
        for (seq, payload) in originals.iter().take(3).enumerate() {
            push_data(
                &sb,
                sa_addr,
                seq as u32,
                c.next_expected.load(SeqCst),
                payload,
            )
            .await;
        }
        let refs: Vec<&[u8]> = originals.iter().map(|p| p.as_slice()).collect();
        let xor = compute_xor_payload(&refs);
        push_frame(
            &sb,
            sa_addr,
            &RudpFrame::fec_xor(0, xor, originals.len(), lengths),
        )
        .await;

        for expected in &originals {
            read_expect(&c, expected).await;
        }
        // 组恢复后即清理
        assert!(c.recv.lock().unwrap().fec_groups.is_empty());
        c.close().unwrap();
    }

    // ---- ACK / 窗口 / RTT ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cumulative_ack_drains_window_and_updates_rtt() {
        // 回环用例串行，避免互抢端口
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let a = RudpConn::new(sa, Some(sock_addr(&sb)));
        a.start();

        // 对端按到达序收，乱序留待重传补齐（回环偶发乱序不应卡死）
        let acker_sb = sb;
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut received: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
            let mut expect = 0u32;
            let deadline = Instant::now() + Duration::from_secs(20);
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                let outcome = {
                    let mut recv = Box::pin(acker_sb.recv_from(&mut buf));
                    tokio::select! {
                        _ = tokio::time::sleep(remaining) => return,
                        res = &mut recv => res.ok(),
                    }
                };
                let Some((n, _)) = outcome else { continue };
                if let Some(frame) = decode_frame(&buf[..n]) {
                    if frame.frame_type == RUDP_TYPE_DATA {
                        received.insert(frame.seq);
                        while received.remove(&expect) {
                            expect += 1;
                        }
                        let ack = RudpFrame {
                            frame_type: RUDP_TYPE_ACK,
                            ack: expect,
                            ..RudpFrame::new(RUDP_TYPE_ACK)
                        };
                        let _ = acker_sb.try_send_to(&encode_frame(&ack), sa_addr);
                    }
                }
            }
        });

        // 100 包 × 1400B > 窗口 64 → 写侧必须被 ACK 唤醒推进
        let payload = vec![0xABu8; 100 * 1400];
        let n = tokio::time::timeout(Duration::from_secs(15), a.write(&payload))
            .await
            .expect("写超时")
            .unwrap();
        assert_eq!(n, payload.len());
        wait_until(
            // 并发负载下 5s 会假失败
            Duration::from_secs(20),
            || !a.has_pending_outbound(),
            "pending 应清空",
        )
        .await;
        assert!(a.send.lock().unwrap().srtt > 0.0, "RTT 估算应发生");
        a.close().unwrap();
    }

    // ---- 窗口阻塞写被 Close 唤醒（会话代际屏障）----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn window_full_write_wakes_on_close() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let a = RudpConn::new(sa, Some(sock_addr(&sb)));
        a.start();

        // 65 个分片 > 窗口 64，对端不 ACK → 第 65 片阻塞
        let payload = vec![0u8; 64 * 1400 + 1400];
        let a2 = a.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = a2.write(&payload).await;
            let _ = tx.send(result);
        });
        wait_until(
            Duration::from_secs(3),
            || a.send.lock().unwrap().pending.len() == 64,
            "窗口应塞满并阻塞",
        )
        .await;

        a.close().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("Close 应唤醒阻塞写")
            .unwrap();
        assert_eq!(result, Err(RudpError::Closed));
        // Close 后读写语义
        assert_eq!(a.write(b"x").await, Err(RudpError::Closed));
        let mut buf = [0u8; 8];
        assert_eq!(a.read(&mut buf).await, Ok(0));
        a.close().unwrap(); // 幂等
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tx_zero_ack_progress_is_dead_after_ten_heartbeats() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let conn = RudpConn::new(sa, Some(sock_addr(&sb)));
        conn.started.store(true, SeqCst);
        tokio::time::timeout(Duration::from_secs(2), conn.write(b"unacked"))
            .await
            .expect("write must not block")
            .expect("write must succeed");
        // 模拟对端每拍都有入站，同时把两套时钟锚点同步前移。
        // 不能预先把 last_recv 推到未来：生产代码每拍会用当前时间覆盖 heartbeat 锚点。
        conn.last_heartbeat_ms.store(now_ms() - 1, SeqCst);
        conn.last_recv.store(now_ms(), SeqCst);
        conn.heartbeat_ever_rx.store(true, SeqCst);
        for beat in 0..11 {
            conn.last_recv
                .store(conn.last_heartbeat_ms.load(SeqCst) + 1, SeqCst);
            conn.heartbeat_tick();
            if beat < 10 {
                assert!(
                    !conn.closed.is_closed(),
                    "未满 10 次零 ACK 推进不能提前判死"
                );
            }
        }
        assert!(
            conn.closed.is_closed(),
            "曾收包但有 DATA 零 ACK 推进必须判 TX 死 (streak={}, oldest={})",
            conn.tx_no_ack_streak.load(SeqCst),
            conn.send.lock().unwrap().oldest_unacked,
        );
        assert!(conn
            .close_msg
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|s| s.starts_with("TX dead")));
        drop(_serial);
        conn.close().unwrap();
    }

    /// 中继承载多两跳，判死阈值必须放宽；否则握手刚成功的 TURN 链路会被
    /// 直连口味的心跳阈值立刻拆掉，表现为"中继时好时坏"。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_codec_raises_heartbeat_dead_limit() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let conn = RudpConn::new(sa, Some(sock_addr(&sb)));
        conn.started.store(true, SeqCst);
        assert_eq!(conn.dead_tolerance_scale(), 1, "直连保持原阈值");

        conn.set_codec(Some(Arc::new(ChannelDataPathCodec(
            crate::protocol::turn::ChannelDataCodec::new(0x4000),
        ))));
        assert_eq!(conn.dead_tolerance_scale(), 3, "中继放宽到 3 倍");

        // 直连口味的 5 拍对中继来说不该判死。
        conn.heartbeat_ever_rx.store(true, SeqCst);
        conn.last_heartbeat_ms.store(now_ms() - 1, SeqCst);
        for _ in 0..5 {
            conn.last_recv
                .store(conn.last_heartbeat_ms.load(SeqCst) - 1, SeqCst);
            conn.heartbeat_tick();
        }
        assert!(
            !conn.closed.is_closed(),
            "中继承载 5 拍无收包不应判 one-way dead"
        );

        // 超过 15 拍仍未收包，仍需收口。
        for _ in 0..11 {
            conn.last_recv
                .store(conn.last_heartbeat_ms.load(SeqCst) - 1, SeqCst);
            conn.heartbeat_tick();
        }
        assert!(
            conn.closed.is_closed(),
            "中继承载连续 16 拍无收包必须判 one-way dead"
        );
        drop(_serial);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tx_zero_ack_progress_resets_when_pending_drains() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let conn = RudpConn::new(sa, Some(sock_addr(&sb)));
        conn.started.store(true, SeqCst);
        tokio::time::timeout(Duration::from_secs(2), conn.write(b"acked"))
            .await
            .expect("write must not block")
            .expect("write must succeed");
        conn.last_heartbeat_ms.store(now_ms() - 1, SeqCst);
        conn.last_recv.store(now_ms(), SeqCst);
        conn.heartbeat_ever_rx.store(true, SeqCst);
        for _ in 0..9 {
            conn.last_recv
                .store(conn.last_heartbeat_ms.load(SeqCst) + 1, SeqCst);
            conn.heartbeat_tick();
        }
        let next_seq = { conn.send.lock().unwrap().next_seq };
        tokio::time::timeout(Duration::from_secs(2), async {
            conn.process_ack(next_seq);
            conn.last_recv
                .store(conn.last_heartbeat_ms.load(SeqCst) + 1, SeqCst);
            conn.heartbeat_tick();
            assert!(!conn.closed.is_closed(), "pending 清空后不得沿用旧 streak");
        })
        .await
        .expect("process_ack/heartbeat must not block");
        drop(_serial);
        conn.close().unwrap();
    }

    // ---- 死对端熔断救援队列（F9）----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dead_peer_breaker_moves_pending_to_rescue() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.started.store(true, SeqCst); // 不启泵，手动驱动 retransmit_check

        for p in ["A", "B", "C"] {
            c.write(p.as_bytes()).await.unwrap();
        }

        // 熔断临界态：静默 23.5s（贴着 24s 判死之前）+ 已累计 19 轮
        let stale = now_ms() - 23_500;
        c.last_recv.store(stale, SeqCst);
        {
            let mut send = c.send.lock().unwrap();
            for pp in send.pending.values_mut() {
                pp.send_time = ago(Duration::from_secs(60));
            }
            send.dead_peer_rounds = RUDP_DEAD_PEER_BREAKER_ROUNDS - 1;
            send.dead_peer_streak_start = stale;
        }
        c.retransmit_check();

        let next;
        {
            let send = c.send.lock().unwrap();
            assert_eq!(send.rescue.len(), 3, "清窗不丢数据");
            assert!(send.pending.is_empty(), "熔断应清空 pending");
            assert_eq!(send.oldest_unacked, send.next_seq, "基序号必须推进");
            assert_eq!(send.rescue_last_seq, send.next_seq as i64 - 1);
            assert_eq!(send.rescue_rounds, 1, "首轮救援随熔断当拍即发");
            next = send.next_seq;
        }
        let got = collect_seqs(&sb, Duration::from_millis(1000)).await;
        assert!(got.len() >= 3, "首轮救援未发包: {:?}", got);

        // 第二轮：pending 已空 → didRetransmit 恒 false，救援仍必须发包
        c.send.lock().unwrap().rescue_last_resend = now_ms() - RUDP_RESCUE_INTERVAL_MS - 1000;
        c.retransmit_check();
        assert_eq!(
            c.send.lock().unwrap().rescue_rounds,
            2,
            "救援不得被 didRetransmit 门控"
        );
        let got = collect_seqs(&sb, Duration::from_millis(1000)).await;
        assert!(got.len() >= 3, "第二轮救援未发包: {:?}", got);

        // 累计 ack 越过救援段末尾 = 整段已被接收 → 停止救援
        c.process_ack(next);
        assert!(
            c.send.lock().unwrap().rescue.is_empty(),
            "ack 覆盖后救援队列应清空"
        );
        c.send.lock().unwrap().rescue_last_resend = 0;
        c.retransmit_check();
        let got = collect_seqs(&sb, Duration::from_millis(500)).await;
        assert!(got.is_empty(), "救援已停却仍发包: {:?}", got);
        c.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rescue_round_budget_exhausts() {
        // 回环用例串行，避免互抢端口
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.started.store(true, SeqCst);

        {
            let mut send = c.send.lock().unwrap();
            send.rescue.insert(
                7,
                Pending {
                    data: vec![b'Z'],
                    send_time: Instant::now(),
                    retries: 0,
                },
            );
            send.rescue_last_seq = 7;
            send.rescue_rounds = RUDP_RESCUE_MAX_ROUNDS - 1;
            send.rescue_last_resend = 0;
        }
        c.retransmit_check(); // 第 8 轮（预算内最后一次）
        assert_eq!(c.send.lock().unwrap().rescue_rounds, RUDP_RESCUE_MAX_ROUNDS);
        c.send.lock().unwrap().rescue_last_resend = 0;
        c.retransmit_check();
        assert_eq!(
            c.send.lock().unwrap().rescue_rounds,
            RUDP_RESCUE_MAX_ROUNDS,
            "超出 8 轮预算后仍在重传"
        );
        let got = collect_seqs(&sb, Duration::from_millis(1000)).await;
        // 断言按「不同 seq 数」而不是「包数」：send_data_packet 对小包
        // （<512B，first=true）会在 50ms 后补发一个同 seq 的重复包（RUDP_SMALL_DUP_DELAY）。
        // Linux 的调度更快，重复包会在 1000ms 窗口内到达，校验包数会误报。
        let mut distinct = got.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct, vec![7], "预算内应只发一轮救援包: {:?}", got);
        c.close().unwrap();
    }

    // ---- mux：线上字节 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_wire_format_and_plain_compat() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let peer = sock_addr(&sb);

        let muxed = RudpConn::new(sa.clone(), Some(peer));
        muxed.enable_mux();
        assert!(muxed.is_mux_enabled());
        muxed.started.store(true, SeqCst); // 不启泵，避免 keepalive 混入抓包
        muxed.substream(3).write(b"mc").await.unwrap();

        let (raw, _) = recv_raw(&sb, Duration::from_secs(5))
            .await
            .expect("无 DATA 帧");
        let frame = decode_frame(&raw).unwrap();
        assert_eq!(frame.frame_type, RUDP_TYPE_DATA);
        assert_eq!(frame.payload, vec![3, b'm', b'c'], "mux 分片前缀 chan 字节");
        assert_eq!(raw.len(), 13 + frame.payload.len());

        // 非 mux 线上不得出现 chan 字节（互操作零影响）
        let plain = RudpConn::new(sa, Some(peer));
        plain.started.store(true, SeqCst);
        plain.write(b"mc").await.unwrap();
        let (raw, _) = recv_raw(&sb, Duration::from_secs(5))
            .await
            .expect("无非 mux DATA 帧");
        let frame = decode_frame(&raw).unwrap();
        assert_eq!(frame.payload, b"mc".to_vec());
        muxed.close().unwrap();
        plain.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_chunk_budget_keeps_turn_cap() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.set_codec(Some(Arc::new(ChannelDataPathCodec(ChannelDataCodec::new(
            0x4001,
        )))));
        c.enable_mux();
        c.started.store(true, SeqCst);
        assert_eq!(c.max_send_chunk(), RUDP_TURN_MAX_CHUNK);

        // 1374 是数据字节预算，chan 字节缀在分片之后
        let payload = vec![0x7Au8; RUDP_TURN_MAX_CHUNK];
        c.substream(1).write(&payload).await.unwrap();
        let send = c.send.lock().unwrap();
        let sizes: Vec<usize> = send.pending.values().map(|pp| pp.data.len()).collect();
        assert_eq!(sizes, vec![RUDP_TURN_MAX_CHUNK + 1], "1374 数据 + 1 chan");
        drop(send);
        c.close().unwrap();
    }

    // ---- mux：按会话键隔离 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_substreams_isolated_by_session_key() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let sb_addr = sock_addr(&sb);
        let a = RudpConn::new(sa, Some(sb_addr));
        let b = RudpConn::new(sb, Some(sa_addr));
        a.enable_mux();
        b.enable_mux();
        a.start();
        b.start();

        a.write(b"MAIN").await.unwrap();
        let chan2_a = a.substream(2);
        chan2_a.write(b"RELAY2").await.unwrap();
        let chan3_a = a.substream(3);
        chan3_a.write(b"RELAY3").await.unwrap();

        read_expect(&b, b"MAIN").await;
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(2).read(&mut buf))
            .await
            .expect("chan2 读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"RELAY2");
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(3).read(&mut buf))
            .await
            .expect("chan3 读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"RELAY3");

        // 关闭 chan2 只影响该会话键；chan3 与 chan0 不连坐
        chan2_a.close();
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(2).read(&mut buf))
            .await
            .expect("chan2 EOF 超时")
            .unwrap();
        assert_eq!(n, 0, "chan2 对端应见 EOF");
        chan3_a.write(b"MORE3").await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(3).read(&mut buf))
            .await
            .expect("chan3 续读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"MORE3");
        a.write(b"AFTER").await.unwrap();
        read_expect(&b, b"AFTER").await;
        a.close().unwrap();
        b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_early_eof_lands_and_garbage_chan_ignored() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let sb_addr = sock_addr(&sb);
        let b = RudpConn::new(sb, Some(sa_addr));
        b.enable_mux();
        b.start();

        // seq0：chan5 的早到 EOF（本端从未注册 5）
        push_data(&sa, sb_addr, 0, b.next_expected.load(SeqCst), &[5]).await;
        wait_until(
            Duration::from_secs(5),
            || {
                b.recv
                    .lock()
                    .unwrap()
                    .sub_streams
                    .get(&5)
                    .map(|sc| sc.eof)
                    .unwrap_or(false)
            },
            "早到 EOF 未落位",
        )
        .await;
        let mut buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(5).read(&mut buf))
            .await
            .expect("EOF 读超时")
            .unwrap();
        assert_eq!(n, 0, "已落位的子通道读应立刻 EOF");

        // seq1：chan9 的 EOF 视为垃圾，不凭空建通道
        push_data(&sa, sb_addr, 1, b.next_expected.load(SeqCst), &[9]).await;
        wait_until(
            Duration::from_secs(5),
            || b.next_expected.load(SeqCst) >= 2,
            "seq1 未被投递",
        )
        .await;
        assert!(
            !b.recv.lock().unwrap().sub_streams.contains_key(&9),
            "chan>7 的 EOF 不应落位建通道"
        );

        // 非 mux 传输上 close_substream 是 no-op
        let plain = RudpConn::new(sa, Some(sb_addr));
        plain.started.store(true, SeqCst);
        plain.close_substream(3);
        assert!(
            plain.send.lock().unwrap().pending.is_empty(),
            "非 mux closeSubstream 不该发帧"
        );
        b.close().unwrap();
        plain.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_close_substream_peer_sees_eof_parent_alive() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let sb_addr = sock_addr(&sb);
        let a = RudpConn::new(sa, Some(sb_addr));
        let b = RudpConn::new(sb, Some(sa_addr));
        a.enable_mux();
        b.enable_mux();
        a.start();
        b.start();

        let chan4 = a.substream(4);
        chan4.write(b"tail").await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(4).read(&mut buf))
            .await
            .expect("tail 读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"tail");

        chan4.close();
        let n = tokio::time::timeout(Duration::from_secs(5), b.substream(4).read(&mut buf))
            .await
            .expect("EOF 读超时")
            .unwrap();
        assert_eq!(n, 0, "对端应见 EOF");
        assert!(b.is_substream_eof(4));

        // 关子通道绝不影响父传输与 chan0
        assert!(a.is_connected() && b.is_connected());
        a.write(b"after").await.unwrap();
        read_expect(&b, b"after").await;
        a.close().unwrap();
        b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mux_chan0_eof_is_ordered_and_reusable_mid_stream() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let sb_addr = sock_addr(&sb);
        let a = RudpConn::new(sa, Some(sb_addr));
        let b = RudpConn::new(sb, Some(sa_addr));
        a.enable_mux();
        b.enable_mux();
        b.enable_reusable_main_stream();
        a.start();
        b.start();

        // 同一条载具上排：数据 A → 会话边界 → 下一条会话数据 B
        a.write(b"aaa").await.unwrap();
        a.close_substream(0);
        a.write(b"bbb").await.unwrap();

        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), b.read(&mut buf))
            .await
            .expect("首段读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"aaa", "边界之前的字节必须先读到");
        let n = tokio::time::timeout(Duration::from_secs(5), b.read(&mut buf))
            .await
            .expect("边界读超时")
            .unwrap();
        assert_eq!(n, 0, "chan0 EOF 必须按序报告为一次 0 字节边界");
        let n = tokio::time::timeout(Duration::from_secs(5), b.read(&mut buf))
            .await
            .expect("下一会话读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"bbb", "复用模式下边界之后字节必须可继续读");
        assert!(b.is_connected(), "会话边界不得关闭载具");

        // 非复用对端维持历史语义：EOF 之后永远 Ok(0)
        let sc = bind_local().await;
        let sd = bind_local().await;
        let sc_addr = sock_addr(&sc);
        let sd_addr = sock_addr(&sd);
        let c = RudpConn::new(sc, Some(sd_addr));
        let d = RudpConn::new(sd, Some(sc_addr));
        c.enable_mux();
        d.enable_mux();
        c.start();
        d.start();
        c.close_substream(0);
        let n = tokio::time::timeout(Duration::from_secs(5), d.read(&mut buf))
            .await
            .expect("非复用 EOF 读超时")
            .unwrap();
        assert_eq!(n, 0);
        let n = tokio::time::timeout(Duration::from_millis(500), d.read(&mut buf))
            .await
            .expect("非复用 EOF 后应立即返回")
            .unwrap();
        assert_eq!(n, 0, "非复用模式 EOF 永久生效");
        a.close().unwrap();
        b.close().unwrap();
        c.close().unwrap();
        d.close().unwrap();
    }

    // ---- KEEPALIVE / PUNCH / RESTART / VOICE / DISCONNECT ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keepalive_roundtrip() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        let first = recv_frame_of_type(&sb, Duration::from_secs(5), RUDP_TYPE_KEEPALIVE)
            .await
            .expect("初始 KEEPALIVE");
        assert_eq!(first.ack, 0);

        // 收到必回一个 KEEPALIVE（ack=nextExpected）
        let ka = RudpFrame {
            frame_type: RUDP_TYPE_KEEPALIVE,
            ack: 0,
            ..RudpFrame::new(RUDP_TYPE_KEEPALIVE)
        };
        let _ = sb.try_send_to(&encode_frame(&ka), sa_addr);
        let reply = recv_frame_of_type(&sb, Duration::from_secs(5), RUDP_TYPE_KEEPALIVE)
            .await
            .expect("KEEPALIVE 应必回");
        assert_eq!(reply.ack, 0);
        c.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_frame_replies_punch_ack() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        let _ = recv_frame(&sb, Duration::from_secs(5)).await; // 排掉初始 KEEPALIVE
        let punch = RudpFrame {
            frame_type: RUDP_TYPE_PUNCH,
            seq: 0x1234,
            ..RudpFrame::new(RUDP_TYPE_PUNCH)
        };
        let _ = sb.try_send_to(&encode_frame(&punch), sa_addr);
        let reply = recv_frame_of_type(&sb, Duration::from_secs(5), RUDP_TYPE_PUNCH_ACK)
            .await
            .expect("PUNCH 应回 PUNCH_ACK");
        assert_eq!(reply.frame_type, RUDP_TYPE_PUNCH_ACK);
        c.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_propagates_and_tasks_drain() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (a, b) = start_pair().await;
        let msg: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let msg2 = msg.clone();
        b.set_on_closed(Some(Arc::new(move |reason| {
            *msg2.lock().unwrap() = Some(reason.to_string());
        })));

        a.close().unwrap();
        // b 收到 DISCONNECT → 自行关闭并触发回调
        wait_until(
            Duration::from_secs(5),
            || msg.lock().unwrap().is_some(),
            "对端断开应触发 onClosed",
        )
        .await;
        assert_eq!(msg.lock().unwrap().as_deref(), Some("对端断开"));
        // 全部任务退出 + 套接字关闭（Close 无泄漏）
        wait_until(
            Duration::from_secs(3),
            || a.active_task_count() == 0 && b.active_task_count() == 0,
            "任务应全部退出",
        )
        .await;
        assert!(a.sock_slot().is_none());
        assert!(b.sock_slot().is_none());
        a.close().unwrap(); // 幂等
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_frame_triggers_ice_restart_once() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        c.set_on_ice_restart_requested(Some(Arc::new(move || {
            hits2.fetch_add(1, SeqCst);
        })));
        c.start();

        // 周期重推直到回调（单帧丢失不影响）；多次 RESTART 仍只触发一次
        let restart = RudpFrame::new(RUDP_TYPE_RESTART);
        let push_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < push_deadline && hits.load(SeqCst) == 0 {
            let _ = sb.try_send_to(&encode_frame(&restart), sa_addr);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(hits.load(SeqCst) >= 1, "RESTART 应触发 ICE 重启回调");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(hits.load(SeqCst), 1, "一条会话只触发一次 ICE 重启");
        c.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voice_frame_invokes_handler_and_marks_recv() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        let got: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let got2 = got.clone();
        c.set_voice_handler(Some(Arc::new(move |payload| {
            *got2.lock().unwrap() = Some(payload.to_vec());
        })));
        c.start();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let before = c.last_recv.load(SeqCst);

        let voice = RudpFrame {
            frame_type: RUDP_TYPE_VOICE,
            payload: b"vv".to_vec(),
            ..RudpFrame::new(RUDP_TYPE_VOICE)
        };
        let _ = sb.try_send_to(&encode_frame(&voice), sa_addr);
        wait_until(
            Duration::from_secs(5),
            || got.lock().unwrap().is_some(),
            "VOICE 回调未触发",
        )
        .await;
        assert_eq!(got.lock().unwrap().as_deref().unwrap(), &b"vv"[..]);
        assert!(c.last_recv.load(SeqCst) > before, "VOICE 应刷新 lastRecv");
        assert!(c.is_connected_strict());
        c.close().unwrap();
    }

    // ---- 认证与降级 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auth_strict_drop_and_downgrade() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        let key = punch_auth::derive_direct_key("ROOMX", "peerx").unwrap();
        c.set_auth_key(Some(&key), false);
        c.start();

        // 未认证帧：丢弃；带认证尾：交付
        let raw = encode_frame(&RudpFrame::data(0, 0, b"X"));
        let _ = sb.try_send_to(&raw, sa_addr);
        let signed = punch_auth::append_trailer_4(&key, &raw);
        let _ = sb.try_send_to(&signed, sa_addr);
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf))
            .await
            .expect("认证帧读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"X");

        // 允许降级：连续 3 帧未认证 → 回明文
        c.set_auth_key(Some(&key), true);
        for _ in 0..3 {
            let _ = sb.try_send_to(&raw, sa_addr);
        }
        wait_until(
            Duration::from_secs(5),
            || c.armed_auth_key().is_none(),
            "3 帧未认证应降级回明文",
        )
        .await;
        let plain = encode_frame(&RudpFrame::data(1, 1, b"Y"));
        let _ = sb.try_send_to(&plain, sa_addr);
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut buf))
            .await
            .expect("明文帧读超时")
            .unwrap();
        assert_eq!(&buf[..n], b"Y");
        c.close().unwrap();
    }

    // ---- 源地址漂移重绑（纯状态机）----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_rebind_state_machine() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let p1: SocketAddr = "127.0.0.1:40001".parse().unwrap();
        let p2: SocketAddr = "127.0.0.1:40002".parse().unwrap();
        let other_ip: SocketAddr = "10.9.8.7:40003".parse().unwrap();
        let c = RudpConn::new(sa, Some(p1));

        // 首帧异端口 → 只记候选，不切
        c.maybe_rebind_remote(p2);
        assert_eq!(c.remote_addr(), Some(p1));
        assert_eq!(c.pending_rebind_port.load(SeqCst), 40002);
        // 确认窗内再次命中 → rebind
        c.maybe_rebind_remote(p2);
        assert_eq!(c.remote_addr(), Some(p2));
        assert_eq!(c.pending_rebind_port.load(SeqCst), -1);
        // 同端口 → 更新存活锚点
        c.maybe_rebind_remote(p2);
        assert!(c.last_current_port_recv.load(SeqCst) > 0);
        // 不同 IP → 忽略
        c.maybe_rebind_remote(other_ip);
        assert_eq!(c.remote_addr(), Some(p2));

        // 存活守卫：当前端口 6s 内活跃 → 绝不切
        let c2 = RudpConn::new(bind_local().await, Some(p1));
        c2.last_current_port_recv.store(now_ms(), SeqCst);
        c2.maybe_rebind_remote(p2);
        c2.maybe_rebind_remote(p2);
        assert_eq!(c2.remote_addr(), Some(p1));
    }

    // ---- RTO 估算 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rto_estimate_clamped() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let c = RudpConn::new(bind_local().await, None);
        let mut send = c.send.lock().unwrap();
        c.update_rto(&mut send, 50);
        assert_eq!(send.rto_ms, 150);
        c.update_rto(&mut send, 500);
        assert_eq!(send.rto_ms, 631);
        c.update_rto(&mut send, 100_000);
        assert_eq!(send.rto_ms, RUDP_RTO_MAX_MS);
        c.update_rto(&mut send, 0);
        assert_eq!(send.rto_ms, RUDP_RTO_MAX_MS);
    }

    // ---- 三连重复 ACK 快速重传 ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn triple_dup_ack_retransmits_oldest() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sa = bind_local().await;
        let sb = bind_local().await;
        let sa_addr = sock_addr(&sa);
        let c = RudpConn::new(sa, Some(sock_addr(&sb)));
        c.start();

        c.write(b"D").await.unwrap();

        let dup = RudpFrame {
            frame_type: RUDP_TYPE_ACK,
            ack: 0,
            ..RudpFrame::new(RUDP_TYPE_ACK)
        };
        for _ in 0..3 {
            let _ = sb.try_send_to(&encode_frame(&dup), sa_addr);
        }
        // seq0 至少 3 次：首发 + 50ms 小包复制 + 快速重传
        let got = collect_seqs(&sb, Duration::from_secs(3)).await;
        assert!(
            got.len() >= 3,
            "快速重传未发生（seq0 只到 {} 次）",
            got.len()
        );
        c.close().unwrap();
    }

    // ---- 纯单元 ----

    #[test]
    fn reason_is_dead_prefix_list() {
        assert!(reason_is_dead("单向死: 心跳连续 5 拍零入站"));
        assert!(reason_is_dead("传输停滞"));
        assert!(reason_is_dead("静默超60s"));
        assert!(reason_is_dead("静默超24s且有待确认包"));
        assert!(reason_is_dead("seq 12 重传超限"));
        assert!(!reason_is_dead("对端断开"));
        assert!(!reason_is_dead("closed"));
    }

    #[test]
    fn peer_caps_and_punch_ack_constant() {
        assert!(peer_caps_list_contains(
            &["relayMuxV1"],
            RELAY_MUX_CAPABILITY
        ));
        assert!(!peer_caps_list_contains(&["other"], RELAY_MUX_CAPABILITY));
        assert_eq!(RUDP_PUNCH_ACK_PB, [0x56, 0x4C, RUDP_TYPE_PUNCH_ACK, 0, 0]);
    }
}
