//! bridge.rs — 本地端口桥 / 载具热切 / journal / 中继转发（bridge.go 迁移）。
//!
//! - guest 桥：绑 127.0.0.1 随机端口，单客户端语义；
//! - host 桥：等隧道首包才拨本地 MC 端口，30s 空闲拆桥；
//! - joiner 热切：暂停泵 → 排干 → 换载具 → 种子重放 → 重启 journal；
//! - 中继转发 v2：只做流↔流搬运，子通道腿不动父传输。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU16, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::LogFn;
use crate::transport::rudp_conn::DoneSignal;
use crate::transport::{RudpConn, RudpError, RudpSubstream};

// ---- 常量（逐个照抄 bridge.go:25-35）----

pub const BRIDGE_BUF_SIZE: usize = 32 * 1024;
pub const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const BRIDGE_DIAL_WINDOW: Duration = Duration::from_secs(10);
pub const BRIDGE_DIAL_RETRY: Duration = Duration::from_secs(1);
pub const BRIDGE_DIAL_FIRST: Duration = Duration::from_millis(100);
pub const BRIDGE_DIAL_TIMEOUT: Duration = Duration::from_secs(2);
/// 模组 RelayBridge.RELAY_BUFFER_SIZE
pub const RELAY_BUFFER_SIZE: usize = 65536;

/// 排干/暂停预算（bridge.go:61-68）
pub const JOINER_SWAP_DRAIN_PHASE2_MS: u64 = 3000;
pub const JOINER_SWAP_DRAIN_POLL_MS: u64 = 20;
pub const JOINER_SWAP_DRAIN_PHASE3_MS: u64 = 1000;
pub const JOINER_PUMP_WAIT_MS: u64 = 200;
pub const JOINER_SWAP_DEAD_WAIT_MS: i64 = 15000;
/// 连接期上行日志上限（PB:942）
pub const JOINER_JOURNAL_MAX_BYTES: usize = 262144;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---- 桥一端字节流 ----

/// 桥一端的字节流：整传输或 mux 子通道。
#[derive(Clone)]
pub enum BridgeStream {
    Whole(Arc<RudpConn>),
    Mux {
        conn: Arc<RudpConn>,
        sub: Arc<RudpSubstream>,
        chan: i32,
    },
}

impl BridgeStream {
    pub fn whole(conn: Arc<RudpConn>) -> Self {
        Self::Whole(conn)
    }

    /// mux 子通道腿：收尾只关子通道，绝不关父传输。
    pub fn mux(conn: Arc<RudpConn>, chan: i32) -> Self {
        let sub = conn.substream(chan);
        Self::Mux { conn, sub, chan }
    }

    pub async fn read(
        &self,
        buf: &mut [u8],
        abort: Option<&DoneSignal>,
    ) -> Result<usize, RudpError> {
        match self {
            Self::Whole(conn) => conn.read_abort(buf, abort).await,
            Self::Mux { sub, .. } => sub.read_abort(buf, abort).await,
        }
    }

    pub async fn write(&self, data: &[u8]) -> Result<usize, RudpError> {
        match self {
            Self::Whole(conn) => conn.write(data).await,
            Self::Mux { sub, .. } => sub.write(data).await,
        }
    }

    /// 会话级收尾：整传输关隧道，子通道只 close_substream。
    pub fn close(&self) {
        match self {
            Self::Whole(conn) => {
                let _ = conn.close();
            }
            Self::Mux { conn, chan, .. } => conn.close_substream(*chan),
        }
    }

    /// 只结束「本次会话」，不销毁承载：向对端发一个子通道 EOF 标记。
    ///
    /// 这是"先进服务器列表、再点加入"能成立的关键原语。本地桥常驻后，一条 MC 连接结束
    /// 必须让下游（中继者转发器 / 房主侧桥）知道"这段结束了、准备接下一段"，
    /// 否则下游无法区分"这次会话正常收尾"与"链路断了"，只能二选一：
    /// 要么立刻拆腿（ping 就摧毁整条中继），要么傻等（新会话字节被投进旧连接）。
    ///
    /// 语义边界（三个分支，都与旧版逐字节兼容）：
    ///  - mux 子通道腿：close_substream(chan)，对端看到该 chan 的 EOF，父传输不受影响。
    ///  - 整传输腿且已 mux：close_substream(0)。1.2.1 起接收侧就把 1 字节载荷识别为
    ///    chan0 的 EOF，所以这对 1.2.1/1.2.2/1.2.3 全部兼容，不是新协议。
    ///    配合 reusable_main_stream（EOF 消费即复位），同一载具继续服务下一条连接。
    ///  - 整传输腿且未 mux（对方是 1.2.0 或更早）：没有任何带内通道能承载边界标记，
    ///    **不发任何字节、也不关传输**。载具保持存活（桥常驻目标不被破坏），
    ///    对端靠传输层的静默判死/重传超限自然收敛。旧版收到的字节流与以前完全一致。
    pub fn end_session(&self) {
        match self {
            Self::Whole(conn) => {
                if conn.is_mux_enabled() {
                    conn.close_substream(0);
                }
                // 非 mux：静默。不发帧、不关传输——发帧会污染旧版的字节流，
                // 关传输会把常驻桥一起带走，两者都是退步。
            }
            Self::Mux { conn, chan, .. } => conn.close_substream(*chan),
        }
    }

    /// 承载是否已终止。
    pub fn ended(&self) -> bool {
        match self {
            Self::Whole(conn) => !conn.is_connected(),
            Self::Mux { conn, chan, .. } => !conn.is_connected() || conn.is_substream_eof(*chan),
        }
    }

    /// 承载**连接**是否还活着（不看本次会话是否结束）。
    ///
    /// 与 `ended()` 的区别是判断维度：`ended()` 把"本次会话 EOF"也算结束，
    /// 而本方法只关心传输入口本身是否还在——用来区分"对端结束了一次会话"
    /// （仍存活 → 该等下一段）与"腿真的死了"（不存活 → 该收尾）。
    pub fn alive(&self) -> bool {
        match self {
            Self::Whole(conn) => conn.is_connected(),
            Self::Mux { conn, .. } => conn.is_connected(),
        }
    }

    /// 这条腿能否跨多条 MC 会话复用：整传输腿 + 已 mux。
    /// 只有 mux 能表达会话边界（chan0 的 1 字节 EOF），没有它"本次会话结束"无从通知对端，
    /// 一条腿只能服务一次会话（历史形态）。子通道腿（被中继会话）天生一次性。
    pub fn reusable_sessions(&self) -> bool {
        match self {
            Self::Whole(conn) => conn.is_mux_enabled(),
            Self::Mux { .. } => false,
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Whole(a), Self::Whole(b)) => Arc::ptr_eq(a, b),
            (
                Self::Mux {
                    conn: c1, chan: n1, ..
                },
                Self::Mux {
                    conn: c2, chan: n2, ..
                },
            ) => Arc::ptr_eq(c1, c2) && n1 == n2,
            _ => false,
        }
    }
}

// ---- 上行日志（PB:938-990）----

struct Journal {
    buf: Vec<u8>,
    opened: bool,
    active: AtomicBool,
    overflow: AtomicBool,
}

static JOURNAL: OnceLock<Mutex<Journal>> = OnceLock::new();

fn journal() -> &'static Mutex<Journal> {
    JOURNAL.get_or_init(|| {
        Mutex::new(Journal {
            buf: Vec::new(),
            opened: false,
            active: AtomicBool::new(false),
            overflow: AtomicBool::new(false),
        })
    })
}

/// 开账（PB:948-954）：清缓冲 + 记账 + 清溢出位。
pub fn start_joiner_journal() {
    let mut guard = journal().lock().unwrap();
    guard.buf.clear();
    guard.opened = true;
    guard.active.store(true, SeqCst);
    guard.overflow.store(false, SeqCst);
}

/// 停账（PB:956-958），不清缓冲。
pub fn stop_joiner_journal() {
    journal().lock().unwrap().active.store(false, SeqCst);
}

/// 取快照（PB:960-968）：溢出 → None；未开账/空账 → Some(空)。
pub fn take_joiner_uplink_journal() -> Option<Vec<u8>> {
    let guard = journal().lock().unwrap();
    if guard.overflow.load(SeqCst) {
        return None;
    }
    Some(guard.buf.clone())
}

/// 记账（PB:970-986）：超 256KB 置溢出并停账。
pub fn journal_uplink(data: &[u8]) {
    let state = journal();
    if !state.lock().unwrap().active.load(SeqCst) {
        return;
    }
    let mut guard = state.lock().unwrap();
    if !guard.active.load(SeqCst) || guard.overflow.load(SeqCst) {
        return;
    }
    if guard.buf.len() + data.len() > JOINER_JOURNAL_MAX_BYTES {
        guard.overflow.store(true, SeqCst);
        guard.active.store(false, SeqCst);
        joiner_log(
            "warn",
            &format!(
                "[Bridge] joiner uplink journal overflow ({}B), relay swap disabled this session",
                JOINER_JOURNAL_MAX_BYTES
            ),
        );
        return;
    }
    guard.buf.extend_from_slice(data);
}

/// 下行首包标志（PB:926-936）。
static JOINER_DOWNLINK_SEEN: AtomicBool = AtomicBool::new(false);

pub fn mark_joiner_downlink() {
    JOINER_DOWNLINK_SEEN.store(true, SeqCst);
}

pub fn has_joiner_downlink() -> bool {
    JOINER_DOWNLINK_SEEN.load(SeqCst)
}

pub fn reset_joiner_downlink() {
    JOINER_DOWNLINK_SEEN.store(false, SeqCst);
}

// ---- 单条 MC 连接的存活探针 ----
// 房主侧（模组 P2PBridge 的 legacy 载具）是"一条传输只承载一条 MC 会话"：
// 列表 ping 结束就会把那条腿带走。本地桥常驻后，玩家点"加入"是第二条连接，
// 它必须能触发一次新的承载协商，否则永远等不到下行。这里按连接记录
// 起点与首次下行时刻，供引擎的零下行看门狗判定"这条连接是不是死的"。

static JOINER_CONN_START_MS: AtomicI64 = AtomicI64::new(0);
static JOINER_CONN_DOWN_MS: AtomicI64 = AtomicI64::new(0);
/// 本地映射端口（跨重建粘住）。
static LAST_JOINER_PORT: AtomicU16 = AtomicU16::new(0);

pub fn joiner_conn_started_ms() -> i64 {
    JOINER_CONN_START_MS.load(SeqCst)
}

pub fn joiner_conn_down_ms() -> i64 {
    JOINER_CONN_DOWN_MS.load(SeqCst)
}

/// 新 MC 连接接入：清零本条连接的下行标记。
pub fn note_joiner_conn_start() {
    JOINER_CONN_START_MS.store(now_ms(), SeqCst);
    JOINER_CONN_DOWN_MS.store(0, SeqCst);
}

pub fn note_joiner_conn_down() {
    JOINER_CONN_DOWN_MS.store(now_ms(), SeqCst);
}

/// 供看门狗在重建承载后复位，避免同一条连接反复触发。
pub fn reset_joiner_conn_probe() {
    JOINER_CONN_START_MS.store(0, SeqCst);
    JOINER_CONN_DOWN_MS.store(0, SeqCst);
}

// ---- 桥级日志 ----

static JOINER_LOG: OnceLock<Mutex<Option<LogFn>>> = OnceLock::new();

pub fn set_joiner_bridge_log(f: Option<LogFn>) {
    if let Ok(mut slot) = JOINER_LOG.get_or_init(|| Mutex::new(None)).lock() {
        *slot = f;
    }
}

/// 桥日志的第二出口：直接落盘，不依赖引擎是否绑定了会话。
/// 排查"第二条连接为什么挂"的时候，日志必须先看得见。
static BRIDGE_FILE_LOG: OnceLock<Mutex<Option<Arc<dyn Fn(&str, &str) + Send + Sync>>>> =
    OnceLock::new();

pub fn set_bridge_file_log(f: Option<Arc<dyn Fn(&str, &str) + Send + Sync>>) {
    if let Ok(mut slot) = BRIDGE_FILE_LOG.get_or_init(|| Mutex::new(None)).lock() {
        *slot = f;
    }
}

fn joiner_log(level: &str, msg: &str) {
    if let Ok(slot) = JOINER_LOG.get_or_init(|| Mutex::new(None)).lock() {
        if let Some(f) = slot.as_ref() {
            f(level, msg);
        }
    }
    if let Ok(slot) = BRIDGE_FILE_LOG.get_or_init(|| Mutex::new(None)).lock() {
        if let Some(f) = slot.as_ref() {
            f(level, msg);
        }
    }
}

// ---- 热切全局态（Java 静态字段的落位）----

struct JoinerState {
    /// Java JOINER_SWAP_LOCK 监视器
    monitor: tokio::sync::Mutex<()>,
    /// notifyAll 形态：版本号自增
    wake: watch::Sender<u64>,
    carrier: Mutex<Option<Arc<RudpConn>>>,
    /// 这条腿是否已经被一条 MC 会话用掉（房主侧一条腿只承载一条会话）。
    carrier_consumed: AtomicBool,
    pump_paused: AtomicBool,
    session_alive: AtomicBool,
    server_present: AtomicBool,
    server_port: AtomicI32,
    /// 当前登记的 joiner 桥（弱引用，避免环）
    bridge: Mutex<Option<Weak<TcpBridge>>>,
}

impl JoinerState {
    fn new() -> Self {
        let (wake, _rx) = watch::channel(0u64);
        Self {
            monitor: tokio::sync::Mutex::new(()),
            wake,
            carrier: Mutex::new(None),
            carrier_consumed: AtomicBool::new(false),
            pump_paused: AtomicBool::new(false),
            session_alive: AtomicBool::new(false),
            server_present: AtomicBool::new(false),
            server_port: AtomicI32::new(-1),
            bridge: Mutex::new(None),
        }
    }

    /// notifyAll：唤醒全部等待方（须持监视器）。
    fn notify_all(&self) {
        let next = self.wake.borrow().wrapping_add(1);
        self.wake.send_replace(next);
    }

    /// 监视器 wait(ms)：释放锁 → 等待 → 重新持锁。
    async fn wait<'a>(
        &'a self,
        guard: tokio::sync::MutexGuard<'a, ()>,
        ms: u64,
    ) -> tokio::sync::MutexGuard<'a, ()> {
        let mut rx = self.wake.subscribe();
        drop(guard);
        let _ = tokio::time::timeout(Duration::from_millis(ms), rx.changed()).await;
        self.monitor.lock().await
    }

    fn carrier(&self) -> Option<Arc<RudpConn>> {
        self.carrier.lock().unwrap().clone()
    }

    fn set_carrier(&self, conn: Option<Arc<RudpConn>>) {
        // 新腿到位 = 又能承载一条新会话了。
        self.carrier_consumed.store(false, SeqCst);
        *self.carrier.lock().unwrap() = conn;
    }

    fn bridge_ref(&self) -> Option<Arc<TcpBridge>> {
        self.bridge.lock().unwrap().as_ref().and_then(Weak::upgrade)
    }
}

fn joiner_state() -> &'static JoinerState {
    static STATE: OnceLock<JoinerState> = OnceLock::new();
    STATE.get_or_init(JoinerState::new)
}

/// 房主声明了常驻桥能力（residentBridgeV1）：由引擎在每次建/换 guest 桥前同步。
/// 只有它声明了，单条 MC 会话结束后载具才值得留着——旧房主收到 chan0 EOF 会把整条腿拆掉。
static HOST_RESIDENT_CAPABLE: AtomicBool = AtomicBool::new(false);

pub fn set_host_resident_capable(capable: bool) {
    HOST_RESIDENT_CAPABLE.store(capable, SeqCst);
}

/// 当前常驻腿是否可跨多条 MC 会话复用：房主支持常驻桥 + 载具 mux 已开且仍连着。
fn carrier_resident_ok() -> bool {
    if !HOST_RESIDENT_CAPABLE.load(SeqCst) {
        return false;
    }
    match joiner_state().carrier() {
        Some(carrier) => carrier.is_connected() && carrier.is_mux_enabled(),
        None => false,
    }
}

/// 同一载具同一时刻只能跑一条 MC 会话：并发 accept 下，登录连接在这里排队。
pub(crate) fn joiner_session_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// joiner 桥当前承载（无桥 = None）。
pub fn joiner_carrier() -> Option<Arc<RudpConn>> {
    joiner_state().carrier()
}

/// 本地桥端口（未登记 = -1）。
pub fn joiner_port() -> i32 {
    let state = joiner_state();
    if state.server_present.load(SeqCst) {
        state.server_port.load(SeqCst)
    } else {
        -1
    }
}

/// 会话是否在跑（PB joinerSessionAlive）。
pub fn joiner_session_alive() -> bool {
    joiner_state().session_alive.load(SeqCst)
}

/// disconnect() 清会话存活位（PB:774）。
pub fn stop_joiner_session() {
    joiner_state().session_alive.store(false, SeqCst);
}

/// 复位全部热切全局态（用例间互不污染）。
pub fn reset_joiner_state() {
    let state = joiner_state();
    HOST_RESIDENT_CAPABLE.store(false, SeqCst);
    state.pump_paused.store(false, SeqCst);
    state.session_alive.store(false, SeqCst);
    state.server_present.store(false, SeqCst);
    state.server_port.store(-1, SeqCst);
    *state.bridge.lock().unwrap() = None;
    state.set_carrier(None);
    state.notify_all();
    reset_joiner_downlink();
    let mut guard = journal().lock().unwrap();
    guard.buf.clear();
    guard.opened = false;
    guard.active.store(false, SeqCst);
    guard.overflow.store(false, SeqCst);
}

// ---- TCP 桥 ----

pub type DownCb = Arc<dyn Fn() + Send + Sync>;

/// 一条 MC TCP 连接 ↔ 隧道流的搬运桥。
pub struct TcpBridge {
    id: u64,
    stream: BridgeStream,
    last_act: AtomicI64,
    stop: Arc<DoneSignal>,
    down_cb: Option<DownCb>,
    joiner: bool,
    /// joiner 泵在跑（MC 会话进行中）
    pump_live: AtomicBool,
    /// joiner 泵自己绑定的承载
    own_car: Option<Arc<RudpConn>>,
}

static NEXT_BRIDGE_ID: AtomicU64 = AtomicU64::new(1);

impl TcpBridge {
    fn build(
        stream: BridgeStream,
        down_cb: Option<DownCb>,
        joiner: bool,
        own_car: Option<Arc<RudpConn>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_BRIDGE_ID.fetch_add(1, SeqCst),
            stream,
            last_act: AtomicI64::new(now_ms()),
            stop: Arc::new(DoneSignal::new()),
            down_cb,
            joiner,
            pump_live: AtomicBool::new(false),
            own_car,
        })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.is_closed()
    }

    fn touch(&self) {
        self.last_act.store(now_ms(), SeqCst);
    }

    /// 距最近一次流量的毫秒数。
    pub fn idle_ms(&self) -> i64 {
        now_ms() - self.last_act.load(SeqCst)
    }

    /// 关闭桥（不动隧道本身）。幂等。
    pub fn stop(&self) {
        self.stop.close();
    }

    /// 该桥是否仍是登记的 joiner 桥。
    pub fn is_current_joiner_bridge(&self) -> bool {
        let state = joiner_state();
        if !state.server_present.load(SeqCst) {
            return false;
        }
        match state.bridge_ref() {
            Some(bridge) => std::ptr::eq(Arc::as_ptr(&bridge), self as *const Self),
            None => false,
        }
    }

    /// 该承载此刻是否仍是本桥的当前载具。
    pub fn joiner_carrier_current(&self, rc: &Arc<RudpConn>) -> bool {
        if !self.is_current_joiner_bridge() {
            return false;
        }
        match joiner_state().carrier() {
            Some(carrier) => Arc::ptr_eq(&carrier, rc),
            None => false,
        }
    }

    /// 该泵此刻应使用的承载（须持监视器）。
    fn current_carrier_locked(&self) -> Option<Arc<RudpConn>> {
        if self.is_current_joiner_bridge() {
            joiner_state().carrier()
        } else {
            self.own_car.clone()
        }
    }

    async fn current_carrier(&self) -> Option<Arc<RudpConn>> {
        let state = joiner_state();
        let _guard = state.monitor.lock().await;
        self.current_carrier_locked()
    }

    /// 给载具挂关闭钩子：判死时按泵纪律决定是否拆桥。
    fn install_carrier_hook(self: &Arc<Self>, rc: &Arc<RudpConn>) {
        let weak = Arc::downgrade(self);
        let hook_carrier = Arc::clone(rc);
        rc.set_on_closed(Some(Arc::new(move |reason: &str| {
            let Some(bridge) = weak.upgrade() else {
                return;
            };
            if !bridge.joiner_carrier_current(&hook_carrier) {
                return;
            }
            // joiner 桥常驻：载具关闭只代表"这条腿没了"，监听与端口必须留着。
            // 旧形态在这里 stop()，等于把刚建好的本地端口一起带走（玩家再也连不上）。
            // 会话级自愈由引擎的"本连接零下行"看门狗负责：换新载具后热切回来。
            joiner_log(
                "warn",
                &format!("joiner carrier closed: {reason} (local bridge kept)"),
            );
        })));
    }

    /// 双向搬运（非 joiner 形态）。
    ///
    /// 收尾语义对齐模组 P2PBridge：各泵 finally 里的 `mcSocket.shutdownOutput()`
    /// 在 Go 移植时未能复刻（bridge.go 注释承认），直接 close 会让 MC 收到 RST
    /// 而不是优雅 FIN——12-01 生产日志 "MC->P2P closed" 343 次/110 房间疑似同源。
    /// 这里在停桥前对 MC 写侧发 FIN，让 MC 把残余数据读完再断。
    ///
    /// 注意：本方法只服务**非 joiner** 形态（host 侧转发腿、RelayBridge 配对腿）。
    /// guest 本地桥 `joiner=true`，走 pump_joiner——那条路径禁止在此收尾停桥，
    /// 因为它的监听要跨多条 MC 连接常驻（详见 start_guest_bridge）。
    async fn pump(self: &Arc<Self>, conn: TcpStream) {
        if self.joiner {
            self.pump_joiner(conn).await;
            return;
        }
        let (mut reader, mut writer) = conn.into_split();
        let stop = Arc::clone(&self.stop);
        let up = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move {
                let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
                loop {
                    let count = tokio::select! {
                        _ = stop.wait() => return,
                        result = reader.read(&mut buf) => match result {
                            Ok(count) => count,
                            Err(_) => return,
                        },
                    };
                    if count == 0 {
                        return;
                    }
                    bridge.touch();
                    if bridge.stream.write(&buf[..count]).await.is_err() {
                        return;
                    }
                }
            })
        };
        let down = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move {
                let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
                loop {
                    let count = match bridge.stream.read(&mut buf, Some(&stop)).await {
                        Ok(0) | Err(_) => return,
                        Ok(count) => count,
                    };
                    bridge.touch();
                    if writer.write_all(&buf[..count]).await.is_err() {
                        return;
                    }
                    let _ = writer.flush().await;
                }
            })
        };
        tokio::select! {
            _ = up => {}
            _ = down => {}
        }
        // 任一方向收尾 → 双向退出（不再 poll 已完成的 JoinHandle）。
        // 收尾的 FIN 由 writer（OwnedWriteHalf）drop 自带：tokio 约定 drop 即
        // shutdown()，等价模组 finally 里的 mcSocket.shutdownOutput()——
        // MC 会先收到优雅 FIN 而不是 RST。Go 移植报告承认的"未能复刻"在
        // Rust 这层由所有权语义天然补上（见 tests::bridge_end_sends_fin_to_mc）。
        self.stop();
        if let Some(cb) = &self.down_cb {
            cb();
        }
    }

    /// joiner 泵：热切纪律版双向搬运（PB:1123-1127）。
    async fn pump_prefixed(self: &Arc<Self>, conn: TcpStream, prefix: Vec<u8>) {
        if self.joiner {
            self.pump_joiner_prefixed(conn, prefix).await;
            return;
        }
        self.pump(conn).await;
    }

    async fn pump_joiner(self: &Arc<Self>, conn: TcpStream) {
        self.pump_joiner_prefixed(conn, Vec::new()).await;
    }

    async fn pump_joiner_prefixed(self: &Arc<Self>, conn: TcpStream, prefix: Vec<u8>) {
        let (reader, writer) = conn.into_split();
        let stop = Arc::clone(&self.stop);
        self.pump_live.store(true, SeqCst);
        note_joiner_conn_start();
        let mut up = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move {
                if !prefix.is_empty() {
                    bridge.touch();
                    bridge.journal_uplink_if_current(&prefix[..]);
                    if !bridge.joiner_write(&prefix[..], &stop).await {
                        return;
                    }
                }
                bridge.joiner_uplink(reader, stop).await
            })
        };
        let mut down = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move { bridge.joiner_downlink(writer, stop).await })
        };
        tokio::select! {
            _ = &mut up => {}
            _ = &mut down => {}
        }
        // 任一方向收尾即本次 MC 会话结束。另一方向必须立刻停掉并等它退出——
        // 旧形态不 abort：MC 先关时 downlink 继续挂在载具上读字节，下一条会话
        // 一开跑它会把新会话的首包抢走写进已经断掉的旧连接。
        // 收尾同模组 finally：writer（OwnedWriteHalf）drop 自带 shutdown() 发 FIN，
        // 等价模组 mcSocket.shutdownOutput()；MC 先收到优雅 FIN 而不是 RST。
        if !up.is_finished() {
            up.abort();
            let _ = up.await;
        }
        if !down.is_finished() {
            down.abort();
            let _ = down.await;
        }
        // 此处**不再 stop 桥**：单条 MC 连接结束（列表 ping、退出世界、重连）只是本次会话
        // 收尾，监听端口与登记必须留到下一条连接/会话真正结束。历史形态在这里 stop()，
        // 与 accept 循环只跑一轮叠加，导致端口在第一次连接后彻底消失。
        self.pump_live.store(false, SeqCst);
        // down_cb 也不在这里触发：它语义是"桥断开/隧道关"，不是"某条 MC 连接结束"。
        // 桥级别的收尾由 install_carrier_hook / stop 路径统一负责。
    }

    /// joiner 上行泵（PB:1218-1291）：MC → 中继/host。
    async fn joiner_uplink(&self, mut reader: OwnedReadHalf, stop: Arc<DoneSignal>) {
        let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
        while !stop.is_closed() {
            let result = tokio::select! {
                _ = stop.wait() => return,
                result = reader.read(&mut buf) => result,
            };
            match result {
                Ok(count) if count > 0 => {
                    self.touch();
                    self.journal_uplink_if_current(&buf[..count]);
                    if !self.joiner_write(&buf[..count], &stop).await {
                        return;
                    }
                }
                Ok(_) => {
                    // MC 侧断开只代表"这一条 MC 连接结束了"（列表 ping、退出世界、重连都走这里）。
                    // 载具属于整个会话，绝不能让单条 MC 连接的 EOF 把它关掉——旧形态正是这样：
                    // 一次列表 ping 就把 rudp 载具拆了，玩家再点"加入"时桥已经没了。
                    //
                    // 但光"停手"不够：下游（中继者转发器 / 房主侧桥）必须知道"这段结束了、
                    // 准备接下一段"，否则它无法区分"本次会话正常收尾"与"链路断了"，
                    // 只能二选一——要么立刻拆腿（ping 就摧毁整条中继），要么傻等
                    // （新会话的握手字节被投进旧的 MC 连接里，协议直接错乱）。
                    // end_session() 就是那个边界信号：mux 下发 chan0 的 EOF，
                    // 对端读到后复位、继续等下一条会话；非 mux（旧版对端）退化为关传输，
                    // 与历史行为逐字节一致。
                    self.stream.end_session();
                    joiner_log(
                        "info",
                        "MC->UDP joiner pump end: MC closed (session boundary sent, carrier kept alive)",
                    );
                    return;
                }
                Err(error) => {
                    if stop.is_closed() {
                        return;
                    }
                    joiner_log("info", &format!("MC->UDP joiner pump closed: {}", error));
                    return;
                }
            }
        }
    }

    fn journal_uplink_if_current(&self, data: &[u8]) {
        if self.is_current_joiner_bridge() {
            journal_uplink(data);
        }
    }

    /// 上行写出口（PB:1244-1284）：全程持监视器；false 表示泵退出。
    async fn joiner_write(&self, data: &[u8], stop: &Arc<DoneSignal>) -> bool {
        let state = joiner_state();
        let mut guard = state.monitor.lock().await;
        let registered = self.is_current_joiner_bridge();
        if registered {
            while state.pump_paused.load(SeqCst) && !stop.is_closed() {
                guard = state.wait(guard, JOINER_PUMP_WAIT_MS).await;
            }
        }
        let Some(carrier) = self.current_carrier_locked() else {
            return true;
        };
        if carrier.write(data).await.is_ok() {
            return true;
        }
        // 热切竞速：绝不向新载具重发本段
        let still_current = match state.carrier() {
            Some(current) => Arc::ptr_eq(&current, &carrier),
            None => false,
        };
        if !still_current {
            return true;
        }
        if registered {
            // 载具死亡：锁内等换载最多 15s（字节已在 journal 里）
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(JOINER_SWAP_DEAD_WAIT_MS as u64)
                && !stop.is_closed()
                && state.session_alive.load(SeqCst)
            {
                let same = match state.carrier() {
                    Some(current) => Arc::ptr_eq(&current, &carrier),
                    None => false,
                };
                if !same {
                    break;
                }
                guard = state.wait(guard, JOINER_PUMP_WAIT_MS).await;
            }
            let swapped = match state.carrier() {
                Some(current) => !Arc::ptr_eq(&current, &carrier),
                None => true,
            };
            if swapped {
                return true;
            }
        }
        joiner_log("info", "MC->UDP joiner pump end: carrier write failed");
        false
    }

    /// joiner 下行泵（PB:1150-1215）：中继/host → MC。
    async fn joiner_downlink(&self, mut writer: OwnedWriteHalf, stop: Arc<DoneSignal>) {
        let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
        let mut carrier_dead_since: i64 = 0;
        while !stop.is_closed() {
            let Some(carrier) = self.current_carrier().await else {
                if !sleep_or_stop(&stop, 50).await {
                    return;
                }
                continue;
            };
            let result = carrier.read_abort(&mut buf, Some(&stop)).await;
            let count = match result {
                Ok(count) if count > 0 => count,
                Ok(_) => {
                    if stop.is_closed() {
                        return;
                    }
                    // 读到的 0/EOF 有两种来源，语义完全不同：
                    //  ① 对端关闭了"本次 MC 会话"（房主侧桥收尾 / 应用端单条会话结束）
                    //     → 载具仍连，本地桥要留着接下一条连接；
                    //  ② 载具本身死亡（沉默判死/重传超限）→ is_connected()=false，走 15s 换道窗。
                    // 旧形态把两者混为一谈，把"一次会话正常结束"当成"载具死亡"，
                    // 于是列表 ping 结束就把整座桥拆了。
                    if carrier.is_connected() {
                        joiner_log(
                            "info",
                            "UDP->MC joiner pump end: peer closed this MC session (carrier alive, bridge resident)",
                        );
                        return;
                    }
                    if !self
                        .recover_dead_carrier(&carrier, &mut carrier_dead_since, &stop)
                        .await
                    {
                        return;
                    }
                    continue;
                }
                Err(error) => {
                    if stop.is_closed() || matches!(error, RudpError::Aborted) {
                        return;
                    }
                    if !self
                        .recover_dead_carrier(&carrier, &mut carrier_dead_since, &stop)
                        .await
                    {
                        return;
                    }
                    continue;
                }
            };
            carrier_dead_since = 0;
            if self.is_current_joiner_bridge() {
                mark_joiner_downlink();
                note_joiner_conn_down();
            }
            self.touch();
            if writer.write_all(&buf[..count]).await.is_err() {
                if !stop.is_closed() {
                    joiner_log("info", "UDP->MC joiner pump closed: write failed");
                }
                return;
            }
            let _ = writer.flush().await;
        }
    }

    /// 载具死亡处置（PB:1177-1195）：已换道重取；否则等 15s。
    async fn recover_dead_carrier(
        &self,
        carrier: &Arc<RudpConn>,
        dead_since: &mut i64,
        stop: &Arc<DoneSignal>,
    ) -> bool {
        let state = joiner_state();
        let still_current = match state.carrier() {
            Some(current) => Arc::ptr_eq(&current, carrier),
            None => false,
        };
        if !still_current {
            *dead_since = 0;
            return true;
        }
        if *dead_since == 0 {
            *dead_since = now_ms();
        }
        if now_ms() - *dead_since < JOINER_SWAP_DEAD_WAIT_MS
            && !stop.is_closed()
            && state.session_alive.load(SeqCst)
        {
            return sleep_or_stop(stop, 100).await;
        }
        joiner_log(
            "info",
            "UDP->MC joiner pump end: carrier dead, no swap in 15s",
        );
        false
    }

    /// 每 5s 检查一次：30s 零流量返回 true；桥停止返回 false。
    async fn watchdog_once(&self) -> bool {
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(5),
        );
        loop {
            tokio::select! {
                _ = self.stop.wait() => return false,
                _ = ticker.tick() => {
                    if self.idle_ms() > BRIDGE_IDLE_TIMEOUT.as_millis() as i64 {
                        return true;
                    }
                }
            }
        }
    }
}

/// 睡眠 ms 毫秒；停止信号先到返回 false。
async fn sleep_or_stop(stop: &DoneSignal, ms: u64) -> bool {
    tokio::select! {
        _ = stop.wait() => false,
        _ = tokio::time::sleep(Duration::from_millis(ms)) => true,
    }
}

// ---- guest 桥 ----

/// 登记 joiner 桥（PB:872-896）。
fn register_joiner_bridge(bridge: &Arc<TcpBridge>, port: i32, rc: Arc<RudpConn>) {
    let state = joiner_state();
    reset_joiner_downlink();
    state.session_alive.store(true, SeqCst);
    state.set_carrier(Some(rc));
    state.server_present.store(true, SeqCst);
    state.server_port.store(port, SeqCst);
    *state.bridge.lock().unwrap() = Some(Arc::downgrade(bridge));
}

/// 摘除登记：只有仍是这一条桥才摘（PB:1142-1146）。
fn unregister_joiner_bridge(bridge: &Arc<TcpBridge>) {
    let state = joiner_state();
    if !bridge.is_current_joiner_bridge() {
        return;
    }
    state.server_present.store(false, SeqCst);
    state.server_port.store(-1, SeqCst);
    state.session_alive.store(false, SeqCst);
    *state.bridge.lock().unwrap() = None;
}

/// guest 侧：监听 127.0.0.1 随机端口，返回本地代理地址。
///
/// accept 循环是**会话期常驻**的：一条 MC 连接走完就回到 accept 等下一条，
/// 直到桥被显式停止（会话结束/载具死亡/用户退房）。
///
/// 历史形态只 accept 一次（`select!` 只跑一轮，pump 完就 `stop()` + 注销），
/// 等于把"代码里立即 connectToServer"的模组假设套到了要交给玩家手填端口到 MC 的场景上。
/// 结果是：本地桥端口随第一次连接一起消失。而 MC 客户端在服务器列表里对条目做一次
/// 状态 ping 就是一次独立 TCP 连接——它吃掉唯一名额后，玩家真正点"加入"时端口已经关了，
/// 表现就是"给了 127.0.0.1:xxxx 但根本进不去"。
///
/// 串行 accept 是复用的前提：同一载具同一时刻只能有一条 MC 会话的字节在流上，
/// 两条会话握手字节交错会直接损坏协议（因此这里不做并发 accept）。
/// 登录连接等载具的就绪窗口：MC 客户端登录超时约 30s，留一点余量。
pub const GUEST_CARRIER_WAIT_MS: i64 = 25000;
/// 等待期间请求重建的最小间隔（引擎侧另有冷却）。
const GUEST_REBUILD_REQUEST_GAP_MS: i64 = 8000;

fn rebuild_hook() -> &'static Mutex<Option<Arc<dyn Fn() + Send + Sync>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 注册"重建承载"回调：本地桥需要一条新腿时用它去驱动 TURN/打洞重建。
pub fn set_carrier_rebuild_hook(hook: Option<Arc<dyn Fn() + Send + Sync>>) {
    *rebuild_hook().lock().unwrap() = hook;
}

fn request_carrier_rebuild() {
    let hook = rebuild_hook().lock().unwrap().clone();
    if let Some(hook) = hook {
        hook();
    }
}

/// 上一次给玩家看的本地映射端口（直连桥也共用，保证换承载不变地址）。
pub fn sticky_guest_port() -> u16 {
    LAST_JOINER_PORT.load(SeqCst)
}

pub fn remember_guest_port(port: u16) {
    LAST_JOINER_PORT.store(port, SeqCst);
}

fn carrier_ready() -> bool {
    let state = joiner_state();
    if state.carrier_consumed.load(SeqCst) {
        return false;
    }
    match state.carrier() {
        Some(carrier) => carrier.is_connected(),
        None => false,
    }
}

/// 一条 MC 会话用掉了这条腿：房主侧一条腿只服务一条会话，必须换新的。
fn mark_carrier_consumed() {
    joiner_state().carrier_consumed.store(true, SeqCst);
}

/// 载具是否可用；不可用就催一条新的。返回是否已就绪。
fn ensure_carrier() -> bool {
    if carrier_ready() {
        return true;
    }
    request_carrier_rebuild();
    false
}

/// 登录连接专用：等一条可用载具，超时返回 false。
async fn wait_carrier_ready(timeout_ms: i64) -> bool {
    let started = now_ms();
    let mut last_request = 0i64;
    loop {
        if carrier_ready() {
            return true;
        }
        let now = now_ms();
        if now - last_request >= GUEST_REBUILD_REQUEST_GAP_MS {
            last_request = now;
            request_carrier_rebuild();
        }
        if now - started > timeout_ms {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn resident_guest_bridge() -> &'static Mutex<Option<Arc<TcpBridge>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<TcpBridge>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 会话真正结束（退房/退出）时收掉常驻监听：端口与登记一起释放。
pub fn stop_guest_bridge() {
    let bridge = resident_guest_bridge().lock().unwrap().take();
    if let Some(bridge) = bridge {
        bridge.stop();
    }
    stop_joiner_session();
}

/// 直连 TCP 桥接管本地端口前，停掉旧常驻桥（UDP/TURN）让监听释放。
pub fn stop_resident_guest_bridge() {
    let bridge = resident_guest_bridge().lock().unwrap().take();
    if let Some(bridge) = bridge {
        bridge.stop();
    }
}

pub async fn start_guest_bridge(
    rc: Arc<RudpConn>,
    down_cb: Option<DownCb>,
) -> std::io::Result<(std::net::SocketAddr, Arc<TcpBridge>)> {
    // 端口粘性：映射端口一旦给过玩家就不能变。旧形态每次 bind(0) 都换新端口，
    // 传输判死/换道重建后玩家手里那条地址立刻失效（陶瓦是固定端口映射）。
    // 先停旧常驻桥再 bind：旧 accept 任务还握着监听时直接 bind 会失败，
    // 旧实现因此静默落到随机端口，玩家手里的端口被悄悄换掉。
    let preferred = LAST_JOINER_PORT.load(SeqCst);
    let previous = resident_guest_bridge().lock().unwrap().take();
    if let Some(previous) = previous {
        previous.stop();
    }
    let listener = if preferred != 0 {
        let mut bound = None;
        for attempt in 0..40 {
            match TcpListener::bind(("127.0.0.1", preferred)).await {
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
            None => TcpListener::bind(("127.0.0.1", 0)).await?,
        }
    } else {
        TcpListener::bind(("127.0.0.1", 0)).await?
    };
    let address = listener.local_addr()?;
    LAST_JOINER_PORT.store(address.port(), SeqCst);
    // 桥常驻 = 载具要跨多条 MC 连接复用：单次会话的 EOF 不能把读侧永久关死。
    rc.enable_reusable_main_stream();
    let bridge = TcpBridge::build(
        BridgeStream::whole(Arc::clone(&rc)),
        down_cb,
        true,
        Some(Arc::clone(&rc)),
    );
    bridge.install_carrier_hook(&rc);
    register_joiner_bridge(&bridge, address.port() as i32, Arc::clone(&rc));
    *resident_guest_bridge().lock().unwrap() = Some(Arc::clone(&bridge));

    let accept_bridge = Arc::clone(&bridge);
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = accept_bridge.stop.wait() => None,
                result = listener.accept() => result.ok(),
            };
            let Some((conn, _)) = accepted else {
                // 监听被关闭 / 桥已停止：这是唯一退出路径
                unregister_joiner_bridge(&accept_bridge);
                return;
            };
            let _ = conn.set_nodelay(true);
            // 每条连接独立任务：列表 ping 与登录可能并发（玩家开着服务器列表就点加入），
            // 旧形态串行 await 会让后一条连接挂在 backlog 里一字节都收不到。
            let conn_bridge = Arc::clone(&accept_bridge);
            tokio::spawn(async move {
                serve_joiner_conn(conn_bridge, conn).await;
            });
        }
    });
    Ok((address, bridge))
}

/// 单条 MC 连接的前置处理：
/// - status 请求（next_state=1）→ 本地应答，**不消耗载具**，顺手预热一条新腿；
/// - 登录（next_state=2）→ 等载具就绪后把首包补发进桥；
/// - 非 MC 流量 → 保持旧行为，原样转给桥。
async fn serve_joiner_conn(bridge: Arc<TcpBridge>, mut conn: TcpStream) {
    let probe = crate::net::mc_status::peek_handshake(&mut conn).await;
    joiner_log(
        "info",
        &format!(
            "本地桥接新连接：{}",
            match &probe {
                crate::net::mc_status::Probe::Handshake {
                    protocol,
                    next_state,
                    ..
                } => format!("MC 握手 protocol={protocol} next_state={next_state}"),
                crate::net::mc_status::Probe::Legacy => "老版 0xFE 探测".to_owned(),
                crate::net::mc_status::Probe::Unknown { buffered } =>
                    format!("非 MC 流量（已缓存 {} 字节，原样转发）", buffered.len()),
            }
        ),
    );
    match probe {
        crate::net::mc_status::Probe::Handshake {
            protocol,
            next_state: 1,
            ..
        } => {
            joiner_log(
                "info",
                "本地应答服务器列表 ping（不消耗载具），并预热下一条承载",
            );
            crate::net::mc_status::answer_status(&mut conn, protocol).await;
            let _ = ensure_carrier();
        }
        crate::net::mc_status::Probe::Handshake {
            next_state, raw, ..
        } => {
            joiner_log(
                "info",
                &format!("MC 登录连接到达（next_state={}），等待承载就绪", next_state),
            );
            // 同一载具同一时刻只能跑一条 MC 会话（两条会话字节交错会直接损坏协议）。
            // accept 是每连接一个任务的并发形态，这里串行化登录会话：后来的连接排队等前一条收尾。
            let _session = joiner_session_lock().lock().await;
            if !wait_carrier_ready(GUEST_CARRIER_WAIT_MS).await {
                joiner_log(
                    "warn",
                    "承载在等待窗口内未就绪，断开本条连接（请重试或换房间）",
                );
                return;
            }
            bridge.pump_prefixed(conn, raw).await;
            if carrier_resident_ok() {
                // 房主侧桥常驻（1.2.4+）：同一条载具直接接下一条 MC 连接，
                // 不标耗尽、不申请重建——退出世界再进/断线重连零等待。
                joiner_log(
                    "info",
                    "MC 连接结束，常驻腿继续服务下一条连接（不重建承载）",
                );
            } else {
                // 旧房主（一条腿只服务一条会话）：这条会话收了就换新腿，
                // 否则玩家退出世界再进（或断线重连）会打到一条已经死掉的腿上。
                mark_carrier_consumed();
                request_carrier_rebuild();
                joiner_log("info", "MC 连接结束，本地桥保持常驻，已申请新承载");
            }
        }
        crate::net::mc_status::Probe::Legacy => {
            crate::net::mc_status::answer_legacy(&mut conn).await;
        }
        crate::net::mc_status::Probe::Unknown { buffered } => {
            // 不是 MC 协议（或首包读失败）：把已经读掉的字节原样补回去再转发。
            bridge.pump_prefixed(conn, buffered).await;
        }
    }
}

// ---- host lazy 桥 ----

/// host 侧：等隧道首包才拨号本地 MC 端口。
pub fn start_host_lazy_bridge(
    rc: Arc<RudpConn>,
    host_port: u16,
    logf: Option<LogFn>,
) -> JoinHandle<()> {
    // 房主侧同样要跨多条 MC 会话复用同一条腿：对端发来的 chan0 EOF 只是"本次会话结束"，
    // 读侧消费后必须复位，否则下一条会话的首包读不出来。
    rc.enable_reusable_main_stream();
    start_host_lazy_bridge_on_stream(BridgeStream::whole(rc), host_port, logf, None)
}

/// host 侧被中继房客桥：子通道腿，桥死只收尾子通道。
pub fn start_host_mux_relay_bridge(
    rc: Arc<RudpConn>,
    mux_chan: i32,
    host_port: u16,
    logf: Option<LogFn>,
    on_close: Option<DownCb>,
) -> JoinHandle<()> {
    start_host_lazy_bridge_on_stream(BridgeStream::mux(rc, mux_chan), host_port, logf, on_close)
}

fn start_host_lazy_bridge_on_stream(
    stream: BridgeStream,
    host_port: u16,
    logf: Option<LogFn>,
    on_close: Option<DownCb>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
        loop {
            let count = match stream.read(&mut buf, None).await {
                Ok(0) => {
                    // 读到 0 有三种来源，处理方式完全不同：
                    //  ① 对端结束了**本次 MC 会话**（chan0 EOF 边界）而承载还活着
                    //     → 回到循环开头等下一段首包（只对可复用的整传输腿成立）；
                    //  ② 子通道腿（被中继会话）的 EOF：一条流只服务一次会话 → 收尾；
                    //  ③ 承载真的死了 → 收尾整条桥并回调 on_close。
                    if stream.reusable_sessions() && stream.alive() {
                        if let Some(f) = &logf {
                            f(
                                "info",
                                "host 桥：对端结束本次会话，承载仍活，等待下一段首包",
                            );
                        }
                        continue;
                    }
                    if let Some(cb) = &on_close {
                        cb();
                    }
                    return;
                }
                Err(_) => {
                    if let Some(cb) = &on_close {
                        cb();
                    }
                    return;
                }
                Ok(count) => count,
            };
            let Some(conn) = b_dial_local_mc(host_port, &stream, &logf).await else {
                if let Some(f) = &logf {
                    f("error", "host 桥：无法连接本地 MC 端口，关闭该条隧道");
                }
                stream.close();
                if let Some(cb) = &on_close {
                    cb();
                }
                return;
            };
            let (mut reader, mut writer) = conn.into_split();
            if writer.write_all(&buf[..count]).await.is_err() {
                stream.close();
                if let Some(cb) = &on_close {
                    cb();
                }
                return;
            }
            let bridge = TcpBridge::build(stream.clone(), None, false, None);
            bridge.touch();
            let stop = Arc::clone(&bridge.stop);
            // 上行：本地 MC → 载具。返回码 1 = 本地 MC 关了（或写载具失败），0 = 被 stop。
            let mut up = {
                let bridge = Arc::clone(&bridge);
                let stop = Arc::clone(&stop);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
                    loop {
                        let count = tokio::select! {
                            _ = stop.wait() => return 0u8,
                            result = reader.read(&mut buf) => match result {
                                Ok(count) => count,
                                Err(_) => return 1u8,
                            },
                        };
                        if count == 0 {
                            return 1u8;
                        }
                        bridge.touch();
                        if bridge.stream.write(&buf[..count]).await.is_err() {
                            return 1u8;
                        }
                    }
                })
            };
            // 下行：载具 → 本地 MC。返回码 1 = 对端会话边界 (Ok(0))，2 = 传输错误，
            // 3 = 本地 MC 写失败（MC 关了），0 = 被 stop。
            let mut down = {
                let bridge = Arc::clone(&bridge);
                let stop = Arc::clone(&stop);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; BRIDGE_BUF_SIZE];
                    loop {
                        let count = match bridge.stream.read(&mut buf, Some(&stop)).await {
                            Ok(0) => return 1u8,
                            Err(_) => return 2u8,
                            Ok(count) => count,
                        };
                        bridge.touch();
                        if writer.write_all(&buf[..count]).await.is_err() {
                            return 3u8;
                        }
                        let _ = writer.flush().await;
                    }
                })
            };
            // 三个收尾条件先到先算：上行结束 / 下行结束 / 30s 零流量。
            // 旧形态只等 watchdog：MC 先关时上行早就结束了，桥却要干等 30s 才回到外层，
            // 这期间载具上的新会话字节会被旧下行泵写进已经断掉的 MC 连接。
            let mut up_res = None;
            let mut down_res = None;
            tokio::select! {
                r = &mut up => up_res = Some(r),
                r = &mut down => down_res = Some(r),
                _ = bridge.watchdog_once() => {}
            }
            bridge.stop();
            // select 已经轮询完的 JoinHandle 不能再 await（tokio 会 panic），用捕获的结果
            let up_code = match up_res {
                Some(Ok(code)) => Some(code),
                Some(Err(_)) => None,
                None => up.await.ok(),
            };
            let down_code = match down_res {
                Some(Ok(code)) => Some(code),
                Some(Err(_)) => None,
                None => down.await.ok(),
            };
            drop(bridge);
            if !stream.alive() {
                if let Some(cb) = &on_close {
                    cb();
                }
                return;
            }
            if !stream.reusable_sessions() {
                // 非 mux（旧对端）：边界不可表达，一条腿只服务一次会话（历史形态）。
                stream.close();
                if let Some(cb) = &on_close {
                    cb();
                }
                return;
            }
            let peer_boundary = down_code == Some(1);
            let local_mc_closed = up_code == Some(1) || down_code == Some(3);
            if peer_boundary {
                // 对端结束本次会话：本地 MC 连接已随下行泵收尾（writer drop 发 FIN）。
                // 不回声边界（会误伤对端已经开始的下一会话），载具保持常驻。
                if let Some(f) = &logf {
                    f(
                        "info",
                        "host 桥：对端结束本次会话，本地 MC 已收尾，等待下一段首包",
                    );
                }
                continue;
            }
            if local_mc_closed {
                // 本地 MC 先断（踢人/服关）：给对端发会话边界，载具保持常驻接下一条。
                stream.end_session();
                if let Some(f) = &logf {
                    f(
                        "info",
                        "host 桥：本地 MC 会话结束，已发会话边界，等待下一段首包",
                    );
                }
                continue;
            }
            // 其余 = 30s 零流量空闲拆桥：回到外层等下一段首包（与历史一致）。
            if let Some(f) = &logf {
                f("info", "host 桥：长时间无流量，拆桥待重拨");
            }
        }
    })
}

/// 拨号本地 MC 端口：前密后疏退避，总窗口 10s。
async fn b_dial_local_mc(
    host_port: u16,
    stream: &BridgeStream,
    logf: &Option<LogFn>,
) -> Option<TcpStream> {
    let deadline = Instant::now() + BRIDGE_DIAL_WINDOW;
    let mut attempt = 0u32;
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        let window = BRIDGE_DIAL_TIMEOUT.min(remain);
        if window.is_zero() {
            return None;
        }
        if let Ok(Ok(conn)) =
            tokio::time::timeout(window, TcpStream::connect(("127.0.0.1", host_port))).await
        {
            let _ = conn.set_nodelay(true);
            return Some(conn);
        }
        attempt += 1;
        let delay = bridge_dial_retry_delay(attempt);
        if let Some(f) = logf {
            f(
                "warn",
                &format!("host 桥：连接本地 MC 端口失败，{:?} 后重试", delay),
            );
        }
        if Instant::now() + delay > deadline {
            return None;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_stream_ended(stream) => return None,
        }
    }
}

/// 等承载终止（20ms 轮询）。
async fn wait_stream_ended(stream: &BridgeStream) {
    while !stream.ended() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 第 n 次（1 起）重试前等待：100/200/400/800/1000 封顶。
pub fn bridge_dial_retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    (BRIDGE_DIAL_FIRST * (1u32 << shift)).min(BRIDGE_DIAL_RETRY)
}

// ---- 载具热切 ----

/// 热切 joiner 桥承载（PB:1003-1076）。
pub async fn swap_joiner_carrier(
    new_transport: Option<Arc<RudpConn>>,
    seed_journal: Option<Vec<u8>>,
) -> bool {
    let Some(new_transport) = new_transport else {
        return false;
    };
    let state = joiner_state();
    let guard = state.monitor.lock().await;
    if !state.server_present.load(SeqCst) || state.server_port.load(SeqCst) <= 0 {
        return false;
    }
    let mut old = state.carrier();
    if let Some(current) = &old {
        if Arc::ptr_eq(current, &new_transport) {
            return true; // 同载具幂等
        }
    }
    // 阶段1：暂停泵
    state.pump_paused.store(true, SeqCst);
    drop(guard);

    // 阶段2：锁外排干旧出口积压
    old = state.carrier();
    if let Some(current) = &old {
        if current.is_connected_strict() && current.has_pending_outbound() {
            let deadline = Instant::now() + Duration::from_millis(JOINER_SWAP_DRAIN_PHASE2_MS);
            while current.is_connected_strict()
                && current.has_pending_outbound()
                && Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(JOINER_SWAP_DRAIN_POLL_MS)).await;
            }
        }
    }

    // 阶段3：重新进锁
    let mut guard = state.monitor.lock().await;
    old = state.carrier();
    if let Some(current) = &old {
        if !Arc::ptr_eq(current, &new_transport)
            && current.is_connected_strict()
            && current.has_pending_outbound()
        {
            let deadline = Instant::now() + Duration::from_millis(JOINER_SWAP_DRAIN_PHASE3_MS);
            while current.is_connected_strict()
                && current.has_pending_outbound()
                && Instant::now() < deadline
            {
                guard = state.wait(guard, JOINER_SWAP_DRAIN_POLL_MS).await;
            }
        }
    }
    state.set_carrier(Some(Arc::clone(&new_transport)));
    if let Some(bridge) = state.bridge_ref() {
        bridge.install_carrier_hook(&new_transport);
    }
    // 换道后的新载具同样要跨会话复用（chan0 EOF 只报告一次边界，不永久关读）。
    new_transport.enable_reusable_main_stream();
    if !new_transport.started.load(SeqCst) && !new_transport.closed.is_closed() {
        new_transport.start();
    }
    // 种子重放：泵仍暂停，字节序 = 旧道已交付 + 种子 + 后续写入
    if let Some(seed) = seed_journal.as_ref().filter(|seed| !seed.is_empty()) {
        match new_transport.write(seed).await {
            Ok(_) => joiner_log(
                "info",
                &format!(
                    "[Bridge] joiner carrier seeded with {} journal bytes",
                    seed.len()
                ),
            ),
            Err(error) => joiner_log(
                "warn",
                &format!("[Bridge] journal seed write failed: {}", error),
            ),
        }
    }
    start_joiner_journal();
    let closed_old = match &old {
        Some(current) => !Arc::ptr_eq(current, &new_transport),
        None => false,
    };
    state.pump_paused.store(false, SeqCst);
    state.notify_all();
    if closed_old {
        if let Some(current) = &old {
            let _ = current.close();
        }
    }
    drop(guard);
    joiner_log(
        "info",
        "[Bridge] joiner carrier swapped (old pending drained)",
    );
    true
}

// ---- 中继转发 v2（RelayBridge.java）----

/// 一条被转发的腿。
#[derive(Clone)]
pub struct RelayLeg {
    pub stream: BridgeStream,
}

impl RelayLeg {
    pub fn of(stream: BridgeStream) -> Self {
        Self { stream }
    }
    pub fn close(&self) {
        self.stream.close();
    }
}

/// A↔B 一条转发会话。
pub struct RelaySession {
    owner: Weak<RelayBridge>,
    key: String,
    peer_a: String,
    peer_b: String,
    leg_a: RelayLeg,
    leg_b: RelayLeg,
    forwarding: AtomicBool,
    done: DoneSignal,
}

impl RelaySession {
    fn start_forwarding(self: &Arc<Self>) {
        self.forwarding.store(true, SeqCst);
        let a = Arc::clone(self);
        tokio::spawn(async move { a.pump("A->B", a.leg_a.clone(), a.leg_b.clone()).await });
        let b = Arc::clone(self);
        tokio::spawn(async move { b.pump("B->A", b.leg_b.clone(), b.leg_a.clone()).await });
    }

    /// 单向搬运。
    ///
    /// 读到 EOF 时不能一律拆腿——本地桥常驻后，"一段字节流读完"可能只是**本次 MC 会话结束**
    /// （玩家在服务器列表里 ping 一下又退出来、或退出世界准备重连），后面还会有下一条连接。
    /// 旧形态只要任一方向读到 EOF 就 stop() 整个会话、关掉双腿，于是列表 ping 直接把
    /// 整条中继摧毁，玩家再点"加入"时链路已经没了。
    ///
    /// 这里按"载荷是否还活着"分流：
    ///  - 腿承载仍存活（read 返回 Ok(0) 但传输没死）→ 这是对端主动结束本次会话，
    ///    把边界信号转发给另一条腿（让房主侧也回到等首包状态），自己回到循环开头继续等下一段。
    ///  - 腿承载已死（is_connected()=false）或读出错 → 真断，收尾整个会话。
    async fn pump(&self, dir: &str, from: RelayLeg, to: RelayLeg) {
        let mut buf = vec![0u8; RELAY_BUFFER_SIZE];
        while self.forwarding.load(SeqCst) {
            let failure = match from.stream.read(&mut buf, Some(&self.done)).await {
                Ok(0) => {
                    // 对端结束了本次会话。承载是否还活着决定这是"会话边界"还是"腿死亡"。
                    if from.stream.alive() {
                        // 把边界转发给另一条腿：让房主侧桥收尾当前 MC 连接、回到等首包。
                        to.stream.end_session();
                        self.log(
                            "info",
                            &format!(
                                "[Relay] {} session boundary forwarded (leg alive, waiting next)",
                                dir
                            ),
                        );
                        continue;
                    }
                    Some("EOF(leg dead)".to_string())
                }
                Ok(count) => match to.stream.write(&buf[..count]).await {
                    Ok(_) => None,
                    Err(error) => Some(error.to_string()),
                },
                Err(error) => Some(error.to_string()),
            };
            if let Some(reason) = failure {
                if self.forwarding.load(SeqCst) {
                    self.log("warn", &format!("[Relay] {} end: {}", dir, reason));
                }
                break;
            }
        }
        self.stop();
    }

    fn log(&self, level: &str, msg: &str) {
        if let Some(owner) = self.owner.upgrade() {
            owner.log(level, msg);
        }
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    /// 会话收尾：CAS 幂等，关双腿、摘表、打断另一条泵。
    pub fn stop(&self) {
        if self.forwarding.swap(false, SeqCst) {
            self.log(
                "info",
                &format!("[Relay] Relay session stopped: {}", self.key),
            );
            self.leg_a.close();
            self.leg_b.close();
            if let Some(owner) = self.owner.upgrade() {
                owner.remove_session(&self.key);
            }
        }
        self.done.close();
    }
}

impl std::fmt::Debug for RelaySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySession")
            .field("key", &self.key)
            .field("peer_a", &self.peer_a)
            .field("peer_b", &self.peer_b)
            .finish()
    }
}

/// 中继转发会话表（模组 RelayBridge 单例）。
pub struct RelayBridge {
    logf: Option<LogFn>,
    active: Mutex<HashMap<String, Arc<RelaySession>>>,
}

static RELAY_SINGLETON: OnceLock<Mutex<Option<Arc<RelayBridge>>>> = OnceLock::new();

fn relay_slot() -> &'static Mutex<Option<Arc<RelayBridge>>> {
    RELAY_SINGLETON.get_or_init(|| Mutex::new(None))
}

/// 进程内单例（首次调用者定 logger）。
pub fn relay_bridge(logf: Option<LogFn>) -> Arc<RelayBridge> {
    let mut guard = relay_slot().lock().unwrap();
    if let Some(bridge) = guard.as_ref() {
        return Arc::clone(bridge);
    }
    let bridge = Arc::new(RelayBridge {
        logf,
        active: Mutex::new(HashMap::new()),
    });
    *guard = Some(Arc::clone(&bridge));
    bridge
}

/// 实例已建则返回（未建 = 从没当中继节点）。
pub fn relay_bridge_if_started() -> Option<Arc<RelayBridge>> {
    relay_slot().lock().unwrap().clone()
}

impl RelayBridge {
    pub fn new(logf: Option<LogFn>) -> Arc<Self> {
        Arc::new(Self {
            logf,
            active: Mutex::new(HashMap::new()),
        })
    }

    fn log(&self, level: &str, msg: &str) {
        if let Some(f) = &self.logf {
            f(level, msg);
        }
    }

    /// 建立一条中继转发会话；重复 key 静默忽略。
    pub fn start_relay(
        self: &Arc<Self>,
        relay_key: &str,
        peer_a: &str,
        peer_b: &str,
        leg_a: RelayLeg,
        leg_b: RelayLeg,
    ) -> bool {
        if relay_key.is_empty() || leg_a.stream.same(&leg_b.stream) {
            self.log(
                "warn",
                &format!("[Relay] Reject invalid relay session: {}", relay_key),
            );
            return false;
        }
        let session = Arc::new(RelaySession {
            owner: Arc::downgrade(self),
            key: relay_key.to_string(),
            peer_a: peer_a.to_string(),
            peer_b: peer_b.to_string(),
            leg_a,
            leg_b,
            forwarding: AtomicBool::new(false),
            done: DoneSignal::new(),
        });
        {
            let mut active = self.active.lock().unwrap();
            if active.contains_key(relay_key) {
                drop(active);
                self.log(
                    "info",
                    &format!("[Relay] Relay session already exists: {}", relay_key),
                );
                return false;
            }
            active.insert(relay_key.to_string(), Arc::clone(&session));
        }
        session.start_forwarding();
        self.log(
            "info",
            &format!(
                "[Relay] Relay started: {} (A={}, B={})",
                relay_key, peer_a, peer_b
            ),
        );
        true
    }

    /// 该对端当前在转发几条会话。
    pub fn relay_count_for_peer(&self, peer_id: &str) -> usize {
        self.active
            .lock()
            .unwrap()
            .values()
            .filter(|session| session.peer_a == peer_id || session.peer_b == peer_id)
            .count()
    }

    /// 拆掉全部中继会话。
    pub fn stop_all_relays(&self) {
        let sessions: Vec<_> = self.active.lock().unwrap().values().cloned().collect();
        if sessions.is_empty() {
            return;
        }
        self.log(
            "info",
            &format!("[Relay] Stopping {} relay sessions", sessions.len()),
        );
        for session in sessions {
            session.stop();
        }
        self.active.lock().unwrap().clear();
    }

    pub fn session_count(&self) -> usize {
        self.active.lock().unwrap().len()
    }

    fn remove_session(&self, key: &str) {
        self.active.lock().unwrap().remove(key);
    }
}

/// 复位中继单例（用例间互不污染）。
pub fn reset_relay_bridge() {
    if let Some(bridge) = relay_slot().lock().unwrap().take() {
        bridge.active.lock().unwrap().clear();
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::UdpSocket;

    async fn bind_udp() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    async fn rudp_pair() -> (Arc<RudpConn>, Arc<RudpConn>) {
        let sa = bind_udp().await;
        let sb = bind_udp().await;
        let addr_a = sa.local_addr().unwrap();
        let addr_b = sb.local_addr().unwrap();
        (
            RudpConn::new(sa, Some(addr_b)),
            RudpConn::new(sb, Some(addr_a)),
        )
    }

    #[test]
    fn dial_retry_delay_matches_go() {
        assert_eq!(bridge_dial_retry_delay(1), Duration::from_millis(100));
        assert_eq!(bridge_dial_retry_delay(2), Duration::from_millis(200));
        assert_eq!(bridge_dial_retry_delay(3), Duration::from_millis(400));
        assert_eq!(bridge_dial_retry_delay(4), Duration::from_millis(800));
        assert_eq!(bridge_dial_retry_delay(5), Duration::from_millis(1000));
        assert_eq!(bridge_dial_retry_delay(9), Duration::from_millis(1000));
        assert_eq!(bridge_dial_retry_delay(0), Duration::from_millis(100));
    }

    #[test]
    fn bridge_constants_match_go() {
        assert_eq!(BRIDGE_BUF_SIZE, 32 * 1024);
        assert_eq!(BRIDGE_IDLE_TIMEOUT, Duration::from_secs(30));
        assert_eq!(BRIDGE_DIAL_WINDOW, Duration::from_secs(10));
        assert_eq!(BRIDGE_DIAL_RETRY, Duration::from_secs(1));
        assert_eq!(BRIDGE_DIAL_FIRST, Duration::from_millis(100));
        assert_eq!(BRIDGE_DIAL_TIMEOUT, Duration::from_secs(2));
        assert_eq!(RELAY_BUFFER_SIZE, 65536);
        assert_eq!(JOINER_JOURNAL_MAX_BYTES, 262144);
        assert_eq!(JOINER_SWAP_DRAIN_PHASE2_MS, 3000);
        assert_eq!(JOINER_SWAP_DRAIN_POLL_MS, 20);
        assert_eq!(JOINER_SWAP_DRAIN_PHASE3_MS, 1000);
        assert_eq!(JOINER_PUMP_WAIT_MS, 200);
        assert_eq!(JOINER_SWAP_DEAD_WAIT_MS, 15000);
    }

    #[test]
    fn journal_nil_vs_empty_and_overflow() {
        let _serial = crate::loopback_test_mutex();
        reset_joiner_state();
        assert_eq!(take_joiner_uplink_journal(), Some(Vec::new()));
        start_joiner_journal();
        assert_eq!(take_joiner_uplink_journal(), Some(Vec::new()));
        journal_uplink(&[0x10, 0x00, 0x05]);
        assert_eq!(
            take_joiner_uplink_journal().unwrap(),
            vec![0x10, 0x00, 0x05]
        );
        journal_uplink(&[0x68]);
        assert_eq!(take_joiner_uplink_journal().unwrap().len(), 4);

        let big = vec![0u8; 200_000];
        start_joiner_journal();
        journal_uplink(&big);
        assert_eq!(take_joiner_uplink_journal().unwrap().len(), 200_000);
        journal_uplink(&big[..100_000]);
        assert_eq!(take_joiner_uplink_journal(), None);
        journal_uplink(&[1]);
        assert_eq!(take_joiner_uplink_journal(), None);

        start_joiner_journal();
        assert_eq!(take_joiner_uplink_journal(), Some(Vec::new()));
    }

    #[test]
    fn journal_inactive_is_noop() {
        let _serial = crate::loopback_test_mutex();
        reset_joiner_state();
        journal_uplink(&[1, 2, 3]);
        assert_eq!(take_joiner_uplink_journal(), Some(Vec::new()));
        start_joiner_journal();
        journal_uplink(&[9]);
        stop_joiner_journal();
        journal_uplink(&[9]);
        assert_eq!(take_joiner_uplink_journal(), Some(vec![9]));
    }

    #[test]
    fn downlink_flag_toggles() {
        reset_joiner_downlink();
        assert!(!has_joiner_downlink());
        mark_joiner_downlink();
        assert!(has_joiner_downlink());
        reset_joiner_downlink();
        assert!(!has_joiner_downlink());
    }

    /// 兼容性钉子：非 mux（1.2.0 及更早对端）时，会话边界信号不得关闭载具。
    /// "不发帧"由 transport 层既有测试保证（非 mux 下 close_substream 是 no-op，
    /// 见 transport::rudp_conn::tests::mux_early_eof_lands_and_garbage_chan_ignored 末段）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn end_session_is_silent_and_keeps_carrier_on_legacy_peer() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (local, _peer) = rudp_pair().await;
        // 不开 mux = 模拟旧版对端
        local.start();
        let stream = BridgeStream::whole(Arc::clone(&local));

        stream.end_session();

        // 不许关载具：桥常驻依赖它。旧形态在这里会 close()，直接把常驻桥带走。
        assert!(
            local.is_connected(),
            "非 mux 下 end_session 不得关闭传输（会连带把常驻桥带走）"
        );
        let _ = local.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn swap_guards_reject_nil_and_absent_bridge() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        assert!(!swap_joiner_carrier(None, None).await);
        let (a, _peer) = rudp_pair().await;
        assert!(!swap_joiner_carrier(Some(a), None).await, "无桥必须拒绝");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_bridge_answers_status_ping_without_touching_carrier() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (local, peer) = rudp_pair().await;
        local.enable_mux();
        peer.enable_mux();
        local.start();
        peer.start();
        let (address, bridge) = start_guest_bridge(Arc::clone(&local), None).await.unwrap();

        // 真实客户端的 status 握手：protocol 766 / next_state=1
        let mut handshake = vec![0x10, 0x00, 0xfe, 0x05, 9];
        handshake.extend_from_slice(b"127.0.0.1");
        handshake.extend_from_slice(&25565u16.to_be_bytes());
        handshake.push(1);
        assert_eq!(handshake[0] as usize, handshake.len() - 1);

        let mut tcp = TcpStream::connect(address).await.unwrap();
        tcp.write_all(&handshake).await.unwrap();
        tcp.write_all(&[0x01, 0x00]).await.unwrap(); // status request
        tcp.flush().await.unwrap();

        let mut head = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut head)).await;
        assert!(
            matches!(read, Ok(Ok(1))),
            "status ping 没有本地应答: {read:?}"
        );
        assert_ne!(head[0], 0, "应答首字节应是长度前缀（非 0）");
        // 载具侧一个字节都不该出现：ping 不能消耗承载
        let mut buf = vec![0u8; 64];
        let leaked = tokio::time::timeout(Duration::from_millis(300), peer.read(&mut buf)).await;
        assert!(
            leaked.is_err(),
            "status ping 不应该把字节写进载具，实际读到 {:?}",
            leaked.ok()
        );
        bridge.stop();
        stop_joiner_session();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_bridge_carries_bytes_both_ways() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (local, peer) = rudp_pair().await;
        // 真实链路一定开 mux：候选资格要求双方声明 relayMuxV1（1.2.1 起全部声明），
        // 直连/中继两条建链路径都会调 setup_relay_mux。会话边界信号正是靠 mux 子通道
        // 承载的，所以这个测试必须按真实条件开 mux，否则测的是一个不存在的场景。
        local.enable_mux();
        peer.enable_mux();
        local.start();
        peer.start();
        let down = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&down);
        let (address, bridge) = start_guest_bridge(
            Arc::clone(&local),
            Some(Arc::new(move || flag.store(true, SeqCst))),
        )
        .await
        .unwrap();
        assert!(joiner_port() > 0);
        let mut tcp = TcpStream::connect(address).await.unwrap();
        tcp.write_all(b"hello").await.unwrap();

        let mut buf = vec![0u8; 64];
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && got.len() < 5 {
            if let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_millis(200), peer.read(&mut buf)).await
            {
                if count > 0 {
                    got.extend_from_slice(&buf[..count]);
                }
            }
        }
        assert_eq!(got, b"hello");

        peer.write(b"world").await.unwrap();
        let mut inbound = [0u8; 16];
        let count = tokio::time::timeout(Duration::from_secs(3), tcp.read(&mut inbound))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&inbound[..count], b"world");
        assert!(has_joiner_downlink());

        drop(tcp);
        // 单条 MC 连接结束 ≠ 会话结束：桥必须保持常驻，端口与登记都留着，
        // 好让玩家随后真正点"加入"（或 MC 列表的下一次 ping）还能连进来。
        // 历史形态在这里断言 down 回调触发 + 桥停止 + 端口摘除——那正是
        // "给了 127.0.0.1:xxxx 却根本进不去"的根因，已随常驻化移除。
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!bridge.is_stopped(), "MC 断开后桥不得停止");
        assert!(joiner_port() > 0, "MC 断开后本地端口必须继续存在");
        assert!(!down.load(SeqCst), "单条 MC 连接结束不得触发桥断开回调");

        // 第二条连接必须能复用同一个端口与同一条载具
        let mut tcp2 = TcpStream::connect(address)
            .await
            .expect("常驻端口必须可再连");
        tcp2.write_all(b"again").await.unwrap();
        let mut got2 = Vec::new();
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 && got2.len() < 5 {
            if let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_millis(200), peer.read(&mut buf)).await
            {
                if count > 0 {
                    got2.extend_from_slice(&buf[..count]);
                }
            }
        }
        assert_eq!(got2, b"again", "第二条连接必须能在同一载具上跑通");

        drop(tcp2);
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn swap_replaces_carrier_and_seeds_journal() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (old, old_peer) = rudp_pair().await;
        let (next, next_peer) = rudp_pair().await;
        old.start();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let bridge = TcpBridge::build(
            BridgeStream::whole(Arc::clone(&old)),
            None,
            true,
            Some(Arc::clone(&old)),
        );
        bridge.install_carrier_hook(&old);
        register_joiner_bridge(&bridge, address.port() as i32, Arc::clone(&old));

        start_joiner_journal();
        journal_uplink(&[0x10, 0x00, 0x05, b'h', b'i']);
        let seed = take_joiner_uplink_journal();

        assert!(swap_joiner_carrier(Some(Arc::clone(&next)), seed).await);
        assert!(joiner_carrier()
            .map(|carrier| Arc::ptr_eq(&carrier, &next))
            .unwrap_or(false));
        assert!(next.started.load(SeqCst), "swap 必须启动新载具");
        assert!(
            next.reusable_main_stream(),
            "换道后的新载具必须开启主流复用（否则会话边界会把读侧永久关死）"
        );
        assert!(!joiner_state().pump_paused.load(SeqCst));
        assert!(!old.is_connected(), "旧载具必须被关");
        assert_eq!(take_joiner_uplink_journal(), Some(Vec::new()));
        journal_uplink(b"after");
        assert_eq!(take_joiner_uplink_journal().unwrap(), b"after".to_vec());

        unregister_joiner_bridge(&bridge);
        let _ = old_peer.close();
        let _ = next.close();
        let _ = next_peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn swap_same_carrier_is_idempotent() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (carrier, peer) = rudp_pair().await;
        carrier.start();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let bridge = TcpBridge::build(
            BridgeStream::whole(Arc::clone(&carrier)),
            None,
            true,
            Some(Arc::clone(&carrier)),
        );
        register_joiner_bridge(&bridge, address.port() as i32, Arc::clone(&carrier));
        assert!(swap_joiner_carrier(Some(Arc::clone(&carrier)), None).await);
        assert!(!joiner_state().pump_paused.load(SeqCst));
        unregister_joiner_bridge(&bridge);
        assert_eq!(joiner_port(), -1);
        let _ = carrier.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_lazy_bridge_dials_and_forwards() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (bridge_side, peer) = rudp_pair().await;
        bridge_side.start();
        peer.start();
        let mc = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mc_port = mc.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = mc.accept().await {
                let mut buf = [0u8; 64];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if stream.write_all(&buf[..count]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        let task = start_host_lazy_bridge(Arc::clone(&bridge_side), mc_port, None);
        peer.write(b"ping").await.unwrap();
        let mut buf = vec![0u8; 64];
        let mut echoed = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && echoed.len() < 4 {
            if let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_millis(200), peer.read(&mut buf)).await
            {
                if count > 0 {
                    echoed.extend_from_slice(&buf[..count]);
                }
            }
        }
        assert_eq!(echoed, b"ping");
        task.abort();
        let _ = bridge_side.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_bridge_retries_until_port_opens() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let (bridge_side, peer) = rudp_pair().await;
        bridge_side.start();
        peer.start();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if let Ok(mc) = TcpListener::bind(("127.0.0.1", port)).await {
                if let Ok((mut stream, _)) = mc.accept().await {
                    let mut buf = [0u8; 8];
                    let _ = stream.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        });
        let task = start_host_lazy_bridge(Arc::clone(&bridge_side), port, None);
        peer.write(b"ab").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        task.abort();
        let _ = bridge_side.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_bridge_forwards_and_dedups() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_relay_bridge();
        let owner = relay_bridge(None);
        let (a_local, a_peer) = rudp_pair().await;
        let (b_local, b_peer) = rudp_pair().await;
        a_local.start();
        b_local.start();
        a_peer.start();
        b_peer.start();
        let leg_a = RelayLeg::of(BridgeStream::whole(Arc::clone(&a_local)));
        let leg_b = RelayLeg::of(BridgeStream::whole(Arc::clone(&b_local)));
        assert!(owner.start_relay("k1", "pa", "pb", leg_a.clone(), leg_b.clone()));
        assert!(!owner.start_relay("k1", "pa", "pb", leg_a.clone(), leg_b.clone()));
        assert_eq!(owner.relay_count_for_peer("pa"), 1);

        a_peer.write(b"relay").await.unwrap();
        let mut buf = vec![0u8; 32];
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && got.len() < 5 {
            if let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_millis(200), b_peer.read(&mut buf)).await
            {
                if count > 0 {
                    got.extend_from_slice(&buf[..count]);
                }
            }
        }
        assert_eq!(got, b"relay");

        assert!(!owner.start_relay("k2", "pa", "pb", leg_a.clone(), leg_a.clone()));
        owner.stop_all_relays();
        assert_eq!(owner.session_count(), 0);
        let _ = a_local.close();
        let _ = b_local.close();
        reset_relay_bridge();
    }

    /// 实证：桥收尾（select 两方向退出 → writer drop）时 MC 对端收到的是优雅 FIN
    /// 还是 RST。模组 P2PBridge finally 的 shutdownOutput() 语义要求 FIN：
    /// MC 必须能把残余下行数据读完（read 到 EOF 0）而不是 ConnectionReset。
    ///
    /// 该用例同时钉住两件事：
    /// 1. tokio OwnedWriteHalf drop 自带 shutdown()（若 tokio 行为变化，这里先红）；
    /// 2. FIN 之前下行方向不得丢数据（先读到全部 payload 再读到 EOF）。
    #[tokio::test]
    async fn bridge_teardown_sends_fin_not_rst_to_mc() {
        // MC 侧监听；测试里桥作为客户端拨入（host 桥形态：MC=服务端）。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mc_addr = listener.local_addr().unwrap();
        let bridge_side = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(mc_addr),
        )
        .await
        .unwrap()
        .unwrap();
        let (mut mc_conn, _) = tokio::time::timeout(Duration::from_secs(2), async {
            listener.accept().await.unwrap()
        })
        .await
        .unwrap();

        // 隧道侧用真实 RUDP 对：桥 stream = a 侧，b 侧模拟远端数据源。
        let (ra, rb) = rudp_pair().await;
        ra.start();
        rb.start();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let bridge = TcpBridge::build(BridgeStream::whole(ra.clone()), None, false, None);
        let pump_conn = bridge_side;
        tokio::spawn(async move {
            bridge.pump(pump_conn).await;
        });

        // 远端 → 桥 → MC：写一段下行数据，等 MC 读到。
        let payload = vec![0xAB_u8; 512];
        rb.write(&payload).await.unwrap();
        let mut seen = vec![0u8; payload.len()];
        mc_conn
            .read_exact(&mut seen)
            .await
            .expect("MC 必须先完整读到下行数据");
        assert_eq!(seen, payload, "下行数据必须逐字节一致");

        // 远端关闭（模拟对端会话结束）→ 桥下行泵退出 → 收尾。
        rb.close().unwrap();
        // 收尾后 MC 读应返回 Ok(0)（优雅 FIN）而不是 Err(ConnectionReset)。
        let outcome = tokio::time::timeout(Duration::from_secs(3), async {
            let mut probe = [0u8; 1];
            mc_conn.read(&mut probe).await
        })
        .await
        .expect("3s 内必须收到收尾信号");
        assert_eq!(
            outcome.ok(),
            Some(0),
            "桥收尾必须以 FIN 优雅结束（读到 EOF），不得让 MC 吃 RST"
        );
    }

    async fn collect_n(conn: &Arc<crate::transport::RudpConn>, want: usize) -> Vec<u8> {
        let mut buf = vec![0u8; 256];
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && got.len() < want {
            if let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_millis(200), conn.read(&mut buf)).await
            {
                if count > 0 {
                    got.extend_from_slice(&buf[..count]);
                }
            }
        }
        got
    }

    fn login_handshake() -> Vec<u8> {
        // protocol 766 / 127.0.0.1:25565 / next_state=2（登录）
        let mut hs = vec![0x10, 0x00, 0xfe, 0x05, 9];
        hs.extend_from_slice(b"127.0.0.1");
        hs.extend_from_slice(&25565u16.to_be_bytes());
        hs.push(2);
        hs
    }

    /// 房主侧常驻桥：同一条 mux 载具跨多条 MC 会话。
    /// 列表 ping 吃掉会话 1 → 会话 2 仍能连上本地 MC；本地 MC 踢人（会话 3）→ 对端收到会话边界（Ok(0)）
    /// → 会话 4 仍在同一载具上连通。每条会话 = 一条新的本地 MC TCP 连接（accept 计数）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_lazy_bridge_is_resident_across_mc_sessions() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (bridge_side, peer) = rudp_pair().await;
        bridge_side.enable_mux();
        bridge_side.enable_reusable_main_stream();
        peer.enable_mux();
        peer.enable_reusable_main_stream();
        bridge_side.start();
        peer.start();

        let mc = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mc_port = mc.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let mc_handle = {
            let accepted = Arc::clone(&accepted);
            tokio::spawn(async move {
                for idx in 0..4usize {
                    let Ok((mut stream, _)) = mc.accept().await else {
                        return;
                    };
                    accepted.fetch_add(1, SeqCst);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 64];
                        let mut first = true;
                        loop {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if stream.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                    if idx == 2 && first {
                                        // 会话 3：本地 MC 回显首包后主动断开（模拟踢人/服关）
                                        tokio::time::sleep(Duration::from_millis(60)).await;
                                        break;
                                    }
                                    first = false;
                                }
                            }
                        }
                    });
                }
            })
        };
        let on_close = Arc::new(AtomicUsize::new(0));
        let oc = Arc::clone(&on_close);
        let _task = start_host_lazy_bridge_on_stream(
            BridgeStream::whole(Arc::clone(&bridge_side)),
            mc_port,
            None,
            Some(Arc::new(move || {
                oc.fetch_add(1, SeqCst);
            })),
        );

        // 会话 1
        peer.write(b"one").await.unwrap();
        assert_eq!(collect_n(&peer, 3).await, b"one");
        // 对端结束会话 1（列表 ping 结束）：chan0 EOF 边界
        peer.close_substream(0);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(on_close.load(SeqCst), 0, "会话边界不得触发 on_close");
        assert!(bridge_side.is_connected(), "载具必须保持常驻");

        // 会话 2：同一载具，新的首包 → 新的本地 MC 连接
        peer.write(b"two").await.unwrap();
        assert_eq!(collect_n(&peer, 3).await, b"two");
        assert_eq!(
            accepted.load(SeqCst),
            2,
            "会话 2 必须拨起第二条本地 MC 连接"
        );
        peer.close_substream(0);
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 会话 3：本地 MC 主动断 → 对端必须收到一次会话边界 Ok(0)
        peer.write(b"tri").await.unwrap();
        assert_eq!(collect_n(&peer, 3).await, b"tri");
        let mut probe = [0u8; 8];
        let boundary = tokio::time::timeout(Duration::from_secs(3), peer.read(&mut probe))
            .await
            .expect("3s 内应收到本地 MC 结束会话的边界");
        assert_eq!(boundary.unwrap(), 0, "对端应读到 Ok(0) 会话边界");
        assert_eq!(on_close.load(SeqCst), 0, "本地 MC 断开不得触发 on_close");

        // 会话 4：边界之后同一载具照常接下一条会话
        peer.write(b"for").await.unwrap();
        assert_eq!(collect_n(&peer, 3).await, b"for");
        assert_eq!(
            accepted.load(SeqCst),
            4,
            "会话 4 必须拨起第四条本地 MC 连接"
        );
        assert_eq!(on_close.load(SeqCst), 0);
        assert!(bridge_side.is_connected());

        mc_handle.abort();
        let _ = bridge_side.close();
        let _ = peer.close();
    }

    /// 应用端 guest 桥：房主声明 residentBridgeV1 时，一条常驻腿连续服务两条登录会话——
    /// 会话结束（对端发边界）局部 MC 连接收到 FIN/FIN 正常断开，但承载不复位、不申请重建；
    /// 第二条连接在同一载具上直接跑通。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_bridge_resident_host_reuses_carrier_across_logins() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (local, peer) = rudp_pair().await;
        local.enable_mux();
        peer.enable_mux();
        peer.enable_reusable_main_stream();
        local.start();
        peer.start();
        set_host_resident_capable(true);
        let rebuilds = Arc::new(AtomicUsize::new(0));
        let rb = Arc::clone(&rebuilds);
        set_carrier_rebuild_hook(Some(Arc::new(move || {
            rb.fetch_add(1, SeqCst);
        })));
        let (address, bridge) = start_guest_bridge(Arc::clone(&local), None).await.unwrap();
        let hs = login_handshake();

        // ---- 登录会话 1 ----
        let mut tcp1 = TcpStream::connect(address).await.unwrap();
        tcp1.write_all(&hs).await.unwrap();
        tcp1.write_all(b"LOGIN-ONE").await.unwrap();
        tcp1.flush().await.unwrap();
        assert_eq!(collect_n(&peer, hs.len()).await, hs, "握手必须原样送到载具");
        assert_eq!(collect_n(&peer, 9).await, b"LOGIN-ONE");
        peer.write(b"WELCOME1").await.unwrap();
        let mut buf = [0u8; 32];
        let n = tokio::time::timeout(Duration::from_secs(3), tcp1.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"WELCOME1");

        // 房主结束会话 1（chan0 EOF）→ 本地 MC 连接收到 EOF，但桥与载具保持
        peer.close_substream(0);
        let end = tokio::time::timeout(Duration::from_secs(3), tcp1.read(&mut buf))
            .await
            .expect("3s 内本地 MC 连接应被收尾");
        assert_eq!(end.unwrap(), 0, "对端结束会话后本地 MC 连接应收到 FIN");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!bridge.is_stopped(), "桥必须保持常驻");
        assert!(
            !joiner_state().carrier_consumed.load(SeqCst),
            "常驻腿不得被标耗尽"
        );
        assert_eq!(rebuilds.load(SeqCst), 0, "常驻腿会话结束不得申请重建承载");
        assert!(local.is_connected(), "载具必须保持连接");

        // ---- 登录会话 2：同一载具、同一端口 ----
        let mut tcp2 = TcpStream::connect(address).await.unwrap();
        tcp2.write_all(&hs).await.unwrap();
        tcp2.write_all(b"LOGIN-TWO").await.unwrap();
        tcp2.flush().await.unwrap();
        assert_eq!(collect_n(&peer, hs.len()).await, hs);
        assert_eq!(collect_n(&peer, 9).await, b"LOGIN-TWO");
        peer.write(b"WELCOME2").await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(3), tcp2.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"WELCOME2");

        // 客户端自己断开（退出世界）：上行泵发 chan0 EOF 边界，对端读到一次 Ok(0)
        drop(tcp2);
        let boundary = tokio::time::timeout(Duration::from_secs(3), peer.read(&mut buf))
            .await
            .expect("3s 内对端应收到会话边界");
        assert_eq!(boundary.unwrap(), 0, "客户端断开应对端报告 Ok(0) 边界");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!joiner_state().carrier_consumed.load(SeqCst));
        assert_eq!(rebuilds.load(SeqCst), 0);
        assert!(local.is_connected());

        set_carrier_rebuild_hook(None);
        bridge.stop();
        let _ = local.close();
        let _ = peer.close();
        reset_joiner_state();
    }

    /// 旧房主（不声明 residentBridgeV1）：登录会话结束后维持旧行为——标耗尽 + 申请重建承载，
    /// 绝不能拿一条旧房主已经拆掉的腿去接第二条连接。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_bridge_legacy_host_still_rebuilds_after_session() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (local, peer) = rudp_pair().await;
        local.enable_mux();
        peer.enable_mux();
        local.start();
        peer.start();
        // 默认：房主未声明常驻桥能力
        let rebuilds = Arc::new(AtomicUsize::new(0));
        let rb = Arc::clone(&rebuilds);
        set_carrier_rebuild_hook(Some(Arc::new(move || {
            rb.fetch_add(1, SeqCst);
        })));
        let (address, _bridge) = start_guest_bridge(Arc::clone(&local), None).await.unwrap();
        let hs = login_handshake();
        let mut tcp = TcpStream::connect(address).await.unwrap();
        tcp.write_all(&hs).await.unwrap();
        tcp.flush().await.unwrap();
        assert_eq!(collect_n(&peer, hs.len()).await, hs);
        drop(tcp);
        // 等会话收尾（上行发边界 + 桥判定非常驻）
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && rebuilds.load(SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(rebuilds.load(SeqCst), 1, "旧房主场景必须申请重建承载");
        assert!(joiner_state().carrier_consumed.load(SeqCst));
        set_carrier_rebuild_hook(None);
        stop_guest_bridge();
        let _ = local.close();
        let _ = peer.close();
        reset_joiner_state();
    }

    /// 承载重建（旧房主一会话一腿）替换常驻桥时，玩家手里的本地端口必须原样保留。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn guest_bridge_rebuild_keeps_sticky_port() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_joiner_state();
        let (local1, peer1) = rudp_pair().await;
        local1.start();
        peer1.start();
        let (address1, bridge1) = start_guest_bridge(Arc::clone(&local1), None).await.unwrap();

        // 旧桥还在监听时直接建新桥（模拟会话结束后换新承载）。
        let (local2, peer2) = rudp_pair().await;
        local2.start();
        peer2.start();
        let (address2, bridge2) = start_guest_bridge(Arc::clone(&local2), None).await.unwrap();
        assert_eq!(
            address1.port(),
            address2.port(),
            "重建常驻桥必须复用玩家手里的粘性端口"
        );
        assert!(bridge1.is_stopped(), "旧桥必须被停掉");

        bridge2.stop();
        stop_guest_bridge();
        let _ = local1.close();
        let _ = local2.close();
        let _ = peer1.close();
        let _ = peer2.close();
        reset_joiner_state();
    }
}
