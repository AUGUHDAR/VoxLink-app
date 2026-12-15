//! bridge.rs — 本地端口桥 / 载具热切 / journal / 中继转发（bridge.go 迁移）。
//!
//! - guest 桥：绑 127.0.0.1 随机端口，单客户端语义；
//! - host 桥：等隧道首包才拨本地 MC 端口，30s 空闲拆桥；
//! - joiner 热切：暂停泵 → 排干 → 换载具 → 种子重放 → 重启 journal；
//! - 中继转发 v2：只做流↔流搬运，子通道腿不动父传输。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU64, Ordering::SeqCst};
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

// ---- 桥级日志 ----

static JOINER_LOG: OnceLock<Mutex<Option<LogFn>>> = OnceLock::new();

pub fn set_joiner_bridge_log(f: Option<LogFn>) {
    if let Ok(mut slot) = JOINER_LOG.get_or_init(|| Mutex::new(None)).lock() {
        *slot = f;
    }
}

fn joiner_log(level: &str, msg: &str) {
    if let Ok(slot) = JOINER_LOG.get_or_init(|| Mutex::new(None)).lock() {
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

    /// 是否走 joiner 热切纪律。
    pub fn is_joiner(&self) -> bool {
        self.joiner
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
            if bridge.pump_live.load(SeqCst) && reason != "closed" {
                return;
            }
            bridge.stop();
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
    async fn pump_joiner(self: &Arc<Self>, conn: TcpStream) {
        let (reader, writer) = conn.into_split();
        let stop = Arc::clone(&self.stop);
        self.pump_live.store(true, SeqCst);
        let up = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move { bridge.joiner_uplink(reader, stop).await })
        };
        let down = {
            let bridge = Arc::clone(self);
            let stop = Arc::clone(&stop);
            tokio::spawn(async move { bridge.joiner_downlink(writer, stop).await })
        };
        tokio::select! {
            _ = up => {}
            _ = down => {}
        }
        // 收尾同模组 finally：writer（OwnedWriteHalf）drop 自带 shutdown() 发 FIN，
        // 等价模组 mcSocket.shutdownOutput()；MC 先收到优雅 FIN 而不是 RST。
        //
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
pub async fn start_guest_bridge(
    rc: Arc<RudpConn>,
    down_cb: Option<DownCb>,
) -> std::io::Result<(std::net::SocketAddr, Arc<TcpBridge>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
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
            // 本连接走完（MC 断开 / 单次 ping 结束）后回到循环，桥与端口继续存活。
            accept_bridge.pump(conn).await;
            // 单条 MC 连接结束 ≠ 会话结束：不动 stop、不注销登记，直接接下一条。
            joiner_log("info", "MC 连接结束，本地桥保持常驻等待下一条连接");
        }
    });
    Ok((address, bridge))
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
                    // 读到 EOF 有两种来源，处理方式完全不同：
                    //  ① 对端结束了**本次 MC 会话**（列表 ping 结束 / 玩家退出世界）而承载还活着
                    //     → 收尾本地 MC 连接，回到循环开头等下一段首包。这条中继/直连链路继续服务。
                    //  ② 承载真的死了 → 收尾整条桥并回调 on_close。
                    // 旧形态把两者都当②，于是列表 ping 直接把整条中继拆掉。
                    if stream.alive() {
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
            let up = {
                let bridge = Arc::clone(&bridge);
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
                let bridge = Arc::clone(&bridge);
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
            // 30s 零流量：拆桥回到等待下一段 DATA
            let idle = bridge.watchdog_once().await;
            bridge.stop();
            let _ = up.await;
            let _ = down.await;
            drop(bridge);
            if !idle {
                if let Some(cb) = &on_close {
                    cb();
                }
                return;
            }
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

    async fn wait_until(ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cond()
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
}
