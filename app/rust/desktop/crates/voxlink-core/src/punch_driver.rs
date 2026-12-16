//! punch.go 打洞驱动器（逐值迁移）。
//!
//! 复用 crate::punch 纯算法、crate::punch_profile 档位、
//! crate::protocol::punch_auth 认证与 transport 的 udp_send_to。

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use rand::Rng;
use tokio::net::UdpSocket;
use tokio::sync::{watch, Notify};

use crate::protocol::punch_auth;
use crate::punch_profile::{
    punch_params_from_profile, punch_profile_now, PunchParams, PunchProfile, PunchResult,
};
use crate::transport::rudp_conn::{udp_send_to, LogFn};

// ---- 控制包常量 ----

pub const PUNCH_TYPE_PUNCH: u8 = 1;
pub const PUNCH_TYPE_PUNCH_ACK: u8 = 2;
pub const PUNCH_MAGIC_0: u8 = 0x56;
pub const PUNCH_MAGIC_1: u8 = 0x4c;
pub const PUNCH_CONTROL_PLAIN_LEN: usize = 5;
pub const PUNCH_CONTROL_AUTH_LEN: usize = 9;

/// 接收循环退出等待上限（Go 2s）。
pub const RECV_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// 对端回调类型（Go func(*net.UDPAddr)）。
pub type PeerFn = Arc<dyn Fn(SocketAddr) + Send + Sync>;

// ---- PPS 限速 ----

/// Go ppsLimiter 的令牌算式（纯函数便于逐值测试）。
pub fn pps_sleep_needed(sent: i64, elapsed_nanos: i64, max_pps: i64) -> Duration {
    let max_pps = max_pps.max(1);
    let allowed = elapsed_nanos.saturating_mul(max_pps) / 1_000_000_000;
    if sent > allowed {
        let nanos = (sent - allowed).saturating_mul(1_000_000_000) / max_pps;
        Duration::from_nanos(nanos.max(0) as u64)
    } else {
        Duration::ZERO
    }
}

/// 每秒发包上限（UdpHolePuncher.PpsLimiter 同款）。
pub struct PpsLimiter {
    max_pps: i64,
    start: Instant,
    sent: i64,
}

impl PpsLimiter {
    pub fn new(max_pps: i32) -> Self {
        Self {
            max_pps: i64::from(max_pps.max(1)),
            start: Instant::now(),
            sent: 0,
        }
    }

    /// 发前限速：先记一发，再补足应等时长。
    pub async fn before_send(&mut self) {
        self.sent += 1;
        let elapsed = self.start.elapsed().as_nanos() as i64;
        let sleep = pps_sleep_needed(self.sent, elapsed, self.max_pps);
        if !sleep.is_zero() {
            tokio::time::sleep(sleep).await;
        }
    }
}

// ---- 控制包 ----

/// 构造控制包：明文 5 字节，有 key 时追加 4 字节 MAC。
pub fn build_punch_control(typ: u8, nonce: u16, auth_key: Option<&[u8]>) -> Vec<u8> {
    let base = vec![
        PUNCH_MAGIC_0,
        PUNCH_MAGIC_1,
        typ,
        (nonce >> 8) as u8,
        nonce as u8,
    ];
    match auth_key {
        Some(key) => punch_auth::append_trailer_4(key, &base),
        None => base,
    }
}

/// 校验魔数与类型，允许可选认证尾；返回 type。
pub fn parse_punch_control(bytes: &[u8]) -> Option<u8> {
    if bytes.len() < PUNCH_CONTROL_PLAIN_LEN
        || bytes[0] != PUNCH_MAGIC_0
        || bytes[1] != PUNCH_MAGIC_1
    {
        return None;
    }
    if bytes[2] != PUNCH_TYPE_PUNCH && bytes[2] != PUNCH_TYPE_PUNCH_ACK {
        return None;
    }
    if bytes.len() > PUNCH_CONTROL_PLAIN_LEN && bytes.len() != PUNCH_CONTROL_AUTH_LEN {
        return None;
    }
    Some(bytes[2])
}

/// 端口转 u16：越界返回 None（Go 侧 WriteToUDP 直接失败且吞错）。
pub fn port_u16(port: i32) -> Option<u16> {
    if (0..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

/// 每个 puncher 一个随机 nonce（大端两字节）。
pub fn random_nonce() -> u16 {
    let b: [u8; 2] = punch_auth::random_bytes();
    u16::from_be_bytes(b)
}

// ---- 渐进扫窗（punch_groups.go:progressiveSweepRange） ----

/// UHP:163-166 effectivePortRange()。
pub fn profile_effective_port_range(profile: &PunchProfile, params: &PunchParams) -> i32 {
    if params.port_range > 0 {
        return params.port_range;
    }
    profile.port_prediction_max_range
}

/// UHP:1253-1258：渐进窗受对端上报窗口封顶。
pub fn progressive_sweep_range(
    profile: &PunchProfile,
    params: &PunchParams,
    cycle: i32,
    peer_range: i32,
) -> i32 {
    if profile.progressive_ranges.is_empty() {
        return 0;
    }
    let mut idx = cycle / profile.cycles_per_range.max(1);
    if idx >= profile.progressive_ranges.len() as i32 {
        idx = profile.progressive_ranges.len() as i32 - 1;
    }
    let mut upper = peer_range;
    if upper <= 0 {
        upper = profile_effective_port_range(profile, params);
    }
    profile.progressive_ranges[idx as usize].min(upper)
}

/// 端口预测扇出：预测值 ±置信范围，上下交替。
pub fn plan_target_ports(samples: &[i32], max_range: i32) -> Vec<i32> {
    let prediction = crate::punch::predict(samples);
    let range = if max_range > 0 {
        prediction.range_half.min(max_range)
    } else {
        prediction.range_half
    };
    crate::punch::generate_target_ports(prediction.predicted_port, range)
}

// ---- 结果 ----

/// 结束状态（Go 用 nil 表示超时）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchEnd {
    Success,
    Failed,
    Timeout,
    Cancelled,
}

/// Go punchResult + winConn/actualAddr。
#[derive(Debug, Clone)]
pub struct PunchOutcome {
    pub end: PunchEnd,
    pub result: PunchResult,
    /// 成功 socket（成功时非空）。
    pub win_conn: Option<Arc<UdpSocket>>,
    /// 对端实际地址。
    pub actual_addr: Option<SocketAddr>,
}

impl PunchOutcome {
    pub fn success(&self) -> bool {
        self.end == PunchEnd::Success
    }

    fn empty(end: PunchEnd) -> Self {
        Self {
            end,
            result: PunchResult::default(),
            win_conn: None,
            actual_addr: None,
        }
    }
}

struct SprayTable {
    table: Vec<i32>,
    cur: usize,
}

// ---- Puncher ----

struct Shared {
    conn: Mutex<Option<Arc<UdpSocket>>>,
    params: Mutex<PunchParams>,
    remote: Mutex<Option<SocketAddr>>,
    on_peer: Mutex<Option<PeerFn>>,
    logf: Mutex<Option<LogFn>>,

    punching: AtomicBool,
    hole_open: AtomicBool,
    completed: AtomicBool,
    remote_recv: AtomicBool,
    local_conf: AtomicBool,
    recv_punch: AtomicI32,
    recv_ack: AtomicI32,
    peer_notified: AtomicBool,
    /// 累计打洞发包出口。
    sent_counter: std::sync::OnceLock<Arc<AtomicU32>>,

    stop_tx: watch::Sender<bool>,
    stopped: AtomicBool,

    result: Mutex<Option<PunchOutcome>>,
    result_notify: Notify,

    recv_active: AtomicUsize,
    recv_idle: Notify,

    group: Mutex<Vec<Arc<UdpSocket>>>,
    win_conn: Mutex<Option<Arc<UdpSocket>>>,
    actual_addr: Mutex<Option<SocketAddr>>,
    spray: Mutex<Option<SprayTable>>,
}

impl Shared {
    async fn take_result(&self) -> PunchOutcome {
        loop {
            if let Some(outcome) = self.result.lock().unwrap().take() {
                return outcome;
            }
            self.result_notify.notified().await;
        }
    }
}

/// 一次打洞尝试（Go puncher）。
#[derive(Clone)]
pub struct Puncher {
    shared: Arc<Shared>,
    nonce: u16,
    profile: &'static PunchProfile,
    auth_key: Option<Vec<u8>>,
    skip_firewall_detection: bool,
}

impl Puncher {
    /// newPuncher：profile/params 缺省走当前档位。
    pub fn new_puncher(
        conn: Option<Arc<UdpSocket>>,
        profile: Option<&'static PunchProfile>,
        params: Option<PunchParams>,
        auth_key: Option<Vec<u8>>,
    ) -> Puncher {
        let profile = profile.unwrap_or_else(punch_profile_now);
        let params = params.unwrap_or_else(|| punch_params_from_profile(profile));
        let (stop_tx, _) = watch::channel(false);
        Puncher {
            shared: Arc::new(Shared {
                conn: Mutex::new(conn),
                params: Mutex::new(params),
                remote: Mutex::new(None),
                on_peer: Mutex::new(None),
                logf: Mutex::new(None),
                punching: AtomicBool::new(false),
                hole_open: AtomicBool::new(false),
                completed: AtomicBool::new(false),
                remote_recv: AtomicBool::new(false),
                local_conf: AtomicBool::new(false),
                recv_punch: AtomicI32::new(0),
                recv_ack: AtomicI32::new(0),
                peer_notified: AtomicBool::new(false),
                sent_counter: std::sync::OnceLock::new(),
                stop_tx,
                stopped: AtomicBool::new(false),
                result: Mutex::new(None),
                result_notify: Notify::new(),
                recv_active: AtomicUsize::new(0),
                recv_idle: Notify::new(),
                group: Mutex::new(Vec::new()),
                win_conn: Mutex::new(None),
                actual_addr: Mutex::new(None),
                spray: Mutex::new(None),
            }),
            nonce: random_nonce(),
            profile,
            auth_key,
            skip_firewall_detection: false,
        }
    }

    pub fn set_logf(&self, f: LogFn) {
        *self.shared.logf.lock().unwrap() = Some(f);
    }

    /// 绑定跨周期发包计数。
    pub fn set_sent_counter(&self, counter: Arc<AtomicU32>) {
        let _ = self.shared.sent_counter.set(counter);
    }

    fn count_sent(&self) {
        if let Some(counter) = self.shared.sent_counter.get() {
            counter.fetch_add(1, SeqCst);
        }
    }

    pub fn log(&self, level: &str, msg: &str) {
        let f = self.shared.logf.lock().unwrap().clone();
        if let Some(f) = f {
            f(level, msg);
        }
    }

    /// 注册首个对端有效包回调（只触发一次）。
    pub fn set_on_peer(&self, f: PeerFn) {
        *self.shared.on_peer.lock().unwrap() = Some(f);
    }

    pub fn set_target(&self, addr: SocketAddr) {
        *self.shared.remote.lock().unwrap() = Some(addr);
    }

    pub fn target(&self) -> Option<SocketAddr> {
        *self.shared.remote.lock().unwrap()
    }

    pub fn profile(&self) -> &'static PunchProfile {
        self.profile
    }

    pub fn params(&self) -> PunchParams {
        self.shared.params.lock().unwrap().clone()
    }

    pub fn nonce(&self) -> u16 {
        self.nonce
    }

    pub fn conn(&self) -> Option<Arc<UdpSocket>> {
        self.shared.conn.lock().unwrap().clone()
    }

    // ---- effective* ----

    pub fn effective_timeout_ms(&self) -> i32 {
        let params = self.shared.params.lock().unwrap();
        if params.timeout_ms > 0 {
            params.timeout_ms
        } else {
            self.profile.punch_timeout_ms
        }
    }

    pub fn effective_port_range(&self) -> i32 {
        let params = self.shared.params.lock().unwrap();
        if params.port_range > 0 {
            params.port_range
        } else {
            self.profile.port_prediction_max_range
        }
    }

    pub fn effective_send_interval(&self) -> i32 {
        let params = self.shared.params.lock().unwrap();
        if params.send_interval > 0 {
            params.send_interval
        } else {
            self.profile.send.interval_ms
        }
    }

    pub fn effective_min_rounds(&self) -> i32 {
        let params = self.shared.params.lock().unwrap();
        if params.send_min_rounds > 0 {
            params.send_min_rounds
        } else {
            self.profile.send.min_rounds
        }
    }

    pub fn effective_min_pass(&self) -> i32 {
        let params = self.shared.params.lock().unwrap();
        if params.send_min_pass > 0 {
            params.send_min_pass
        } else {
            self.profile.send.min_pass
        }
    }

    pub fn effective_skip_direct_punch(&self) -> bool {
        self.shared.params.lock().unwrap().skip_direct_punch
    }

    // ---- 控制包 ----

    pub fn build_control(&self, typ: u8) -> Vec<u8> {
        build_punch_control(typ, self.nonce, self.auth_key.as_deref())
    }

    /// 来源判定：同 IP 恒收；非认证 /16 一致判 CGNAT 并纠偏。
    pub fn accept(&self, from: SocketAddr, typ: u8, authenticated: bool) -> bool {
        let remote = self.target();
        let Some(remote) = remote else {
            return false;
        };
        if remote.ip() == from.ip() {
            return true;
        }
        if !authenticated
            && (typ == PUNCH_TYPE_PUNCH || typ == PUNCH_TYPE_PUNCH_ACK)
            && self.shared.punching.load(SeqCst)
        {
            if let (IpAddr::V4(a), IpAddr::V4(b)) = (remote.ip(), from.ip()) {
                let (a, b) = (a.octets(), b.octets());
                if a[0] == b[0] && a[1] == b[1] {
                    *self.shared.remote.lock().unwrap() =
                        Some(SocketAddr::new(from.ip(), remote.port()));
                    return true;
                }
            }
        }
        false
    }

    // ---- 接收 / 判赢 ----

    /// startRecv：每 socket 一个接收循环（先计数再起任务）。
    pub fn start_recv(&self, sock: Arc<UdpSocket>) {
        self.shared.recv_active.fetch_add(1, SeqCst);
        let me = self.clone();
        tokio::spawn(async move {
            me.recv_loop(sock).await;
            me.shared.recv_active.fetch_sub(1, SeqCst);
            me.shared.recv_idle.notify_one();
        });
    }

    async fn recv_loop(&self, sock: Arc<UdpSocket>) {
        let mut buf = [0u8; 128];
        let mut stop_rx = self.shared.stop_tx.subscribe();
        // Go 每次迭代设读超时，到点重查 punching/holeOpen
        let read_timeout = Duration::from_millis(self.profile.send.socket_timeout_ms.max(1) as u64);
        while self.shared.punching.load(SeqCst) && !self.shared.hole_open.load(SeqCst) {
            let received = tokio::select! {
                _ = stop_rx.wait_for(|v| *v) => break,
                res = tokio::time::timeout(read_timeout, sock.recv_from(&mut buf)) => match res {
                    Ok(v) => v,
                    Err(_) => continue, // 读超时：回到 while 重查
                },
            };
            let (n, from) = match received {
                Ok(v) => v,
                Err(_) => {
                    if !self.shared.punching.load(SeqCst) {
                        break;
                    }
                    // ECONNRESET 等一律继续（Go 同款）
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    continue;
                }
            };
            if n < 3 || buf[0] != PUNCH_MAGIC_0 || buf[1] != PUNCH_MAGIC_1 {
                continue;
            }
            let typ = buf[2];
            if typ != PUNCH_TYPE_PUNCH && typ != PUNCH_TYPE_PUNCH_ACK {
                continue;
            }
            let mut authenticated = false;
            if let Some(key) = self.auth_key.as_deref() {
                if n < PUNCH_CONTROL_AUTH_LEN || !punch_auth::verify_trailer_4(key, &buf[..n]) {
                    continue;
                }
                authenticated = true;
            }
            if !self.accept(from, typ, authenticated) {
                continue;
            }
            udp_send_to(Some(&sock), &self.build_control(PUNCH_TYPE_PUNCH_ACK), from);

            if typ == PUNCH_TYPE_PUNCH {
                self.shared.recv_punch.fetch_add(1, SeqCst);
                self.shared.remote_recv.store(true, SeqCst);
            } else {
                self.shared.recv_ack.fetch_add(1, SeqCst);
                self.shared.local_conf.store(true, SeqCst);
            }

            if !self.shared.peer_notified.swap(true, SeqCst) {
                let f = self.shared.on_peer.lock().unwrap().clone();
                if let Some(f) = f {
                    tokio::spawn(async move { f(from) });
                }
            }

            // 判赢单向：PUNCH 或 ACK 任一即成功
            if !self.shared.completed.swap(true, SeqCst) {
                self.shared.hole_open.store(true, SeqCst);
                self.shared.punching.store(false, SeqCst);
                *self.shared.win_conn.lock().unwrap() = Some(sock.clone());
                *self.shared.actual_addr.lock().unwrap() = Some(from);
                let result = PunchResult {
                    success: true,
                    sockets_tried: 1,
                    recv_punch: self.shared.recv_punch.load(SeqCst),
                    recv_ack: self.shared.recv_ack.load(SeqCst),
                    ..PunchResult::default()
                };
                self.notify_result(result);
            }
        }
    }

    fn notify_result(&self, result: PunchResult) {
        let outcome = PunchOutcome {
            end: if result.success {
                PunchEnd::Success
            } else {
                PunchEnd::Failed
            },
            result,
            win_conn: self.shared.win_conn.lock().unwrap().clone(),
            actual_addr: *self.shared.actual_addr.lock().unwrap(),
        };
        let mut slot = self.shared.result.lock().unwrap();
        if slot.is_none() {
            *slot = Some(outcome);
            drop(slot);
            self.shared.result_notify.notify_one();
        }
    }

    /// begin：复位状态并进入 punching。
    pub fn begin(&self) {
        self.shared.punching.store(true, SeqCst);
        self.shared.hole_open.store(false, SeqCst);
        self.shared.completed.store(false, SeqCst);
        self.shared.remote_recv.store(false, SeqCst);
        self.shared.local_conf.store(false, SeqCst);
        self.shared.recv_punch.store(0, SeqCst);
        self.shared.recv_ack.store(0, SeqCst);
        self.shared.peer_notified.store(false, SeqCst);
    }

    /// waitResult：等结果后确保接收循环退出。
    pub async fn wait_result(&self) -> PunchOutcome {
        let outcome = self.shared.take_result().await;
        self.stop();
        self.wait_recv_stopped(RECV_STOP_TIMEOUT).await;
        outcome
    }

    /// waitResultTimeout：与 Go 同序，先等结果再 stop。
    pub async fn wait_result_timeout(&self, d: Duration) -> PunchOutcome {
        let deadline = tokio::time::sleep(d);
        tokio::pin!(deadline);
        let outcome = tokio::select! {
            r = self.shared.take_result() => Some(r),
            _ = &mut deadline => None,
        };
        let was_interrupted = self.interrupted();
        self.stop();
        self.wait_recv_stopped(RECV_STOP_TIMEOUT).await;
        match outcome {
            Some(o) => o,
            None if was_interrupted => PunchOutcome::empty(PunchEnd::Cancelled),
            None => PunchOutcome::empty(PunchEnd::Timeout),
        }
    }

    /// waitRecvStopped：等接收任务退出（上限 timeout）。
    pub async fn wait_recv_stopped(&self, timeout: Duration) {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            let idle = self.shared.recv_idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.shared.recv_active.load(SeqCst) == 0 {
                return;
            }
            tokio::select! {
                _ = &mut deadline => return,
                _ = &mut idle => {}
            }
        }
    }

    /// stop：停收发循环，不关 socket。幂等。
    pub fn stop(&self) {
        if !self.shared.stopped.swap(true, SeqCst) {
            self.shared.punching.store(false, SeqCst);
            self.shared.stop_tx.send_replace(true);
        }
    }

    /// cancel：停止并回收组内附加 socket。幂等。
    pub fn cancel(&self) {
        self.stop();
        let group = std::mem::take(&mut *self.shared.group.lock().unwrap());
        let win = self.shared.win_conn.lock().unwrap().clone();
        let main = self.conn();
        for sock in group {
            let keep = win.as_ref().is_some_and(|w| Arc::ptr_eq(w, &sock))
                || main.as_ref().is_some_and(|m| Arc::ptr_eq(m, &sock));
            if !keep {
                drop(sock);
            }
        }
    }

    /// win：赢 socket 与对端实际地址。
    pub fn win(&self) -> (Option<Arc<UdpSocket>>, Option<SocketAddr>) {
        (
            self.shared.win_conn.lock().unwrap().clone(),
            *self.shared.actual_addr.lock().unwrap(),
        )
    }

    pub fn recv_counts(&self) -> (i32, i32) {
        (
            self.shared.recv_punch.load(SeqCst),
            self.shared.recv_ack.load(SeqCst),
        )
    }

    pub fn hole_open(&self) -> bool {
        self.shared.hole_open.load(SeqCst)
    }

    pub fn punching(&self) -> bool {
        self.shared.punching.load(SeqCst)
    }

    pub fn interrupted(&self) -> bool {
        self.shared.stopped.load(SeqCst)
    }

    /// sleepInterruptible：被 stop 打断返回 false。
    pub async fn sleep_interruptible(&self, d: Duration) -> bool {
        if d.is_zero() {
            return !self.interrupted();
        }
        let mut rx = self.shared.stop_tx.subscribe();
        tokio::select! {
            _ = rx.wait_for(|v| *v) => false,
            _ = tokio::time::sleep(d) => true,
        }
    }

    // ---- 入口 ----

    /// punchPrediction：单 socket 端口预测模式。
    pub async fn punch_prediction(
        &self,
        base_port: i32,
        port_range: i32,
        fixed_range: bool,
    ) -> PunchOutcome {
        let Some(mut target) = self.target() else {
            return PunchOutcome {
                end: PunchEnd::Failed,
                result: PunchResult {
                    sockets_tried: 1,
                    ..PunchResult::default()
                },
                win_conn: None,
                actual_addr: None,
            };
        };
        // Go 直接 cp.Port = basePort，不做钳制
        match port_u16(base_port) {
            Some(port) => target.set_port(port),
            None => return PunchOutcome::empty(PunchEnd::Failed),
        }
        self.set_target(target);

        let Some(conn) = self.conn() else {
            return PunchOutcome::empty(PunchEnd::Failed);
        };
        self.begin();
        self.start_recv(conn.clone());
        let me = self.clone();
        tokio::spawn(async move { me.send_loop_prediction(port_range, fixed_range).await });
        let wait = Duration::from_millis(i64::from(
            self.effective_timeout_ms() + self.profile.send.extra_wait_ms,
        ) as u64);
        self.wait_result_timeout(wait).await
    }

    /// punchPorts：固定端口表模式。
    pub async fn punch_ports(&self, ports: Vec<i32>) -> PunchOutcome {
        if ports.is_empty() {
            return PunchOutcome {
                end: PunchEnd::Failed,
                result: PunchResult::default(),
                win_conn: None,
                actual_addr: None,
            };
        }
        let Some(conn) = self.conn() else {
            return PunchOutcome::empty(PunchEnd::Failed);
        };
        self.begin();
        self.start_recv(conn);
        let me = self.clone();
        tokio::spawn(async move { me.send_loop_ports(&ports).await });
        let wait = Duration::from_millis(i64::from(
            self.effective_timeout_ms() + self.profile.send.extra_wait_long_ms,
        ) as u64);
        self.wait_result_timeout(wait).await
    }

    /// punchGroup：多 socket 组模式（spray/bomb/classic）。
    pub async fn punch_group(&self, conns: Vec<Arc<UdpSocket>>, sweep_spread: i32) -> PunchOutcome {
        if conns.is_empty() {
            return PunchOutcome::empty(PunchEnd::Failed);
        }
        *self.shared.group.lock().unwrap() = conns.clone();
        self.begin();
        for sock in &conns {
            self.start_recv(sock.clone());
        }
        let me = self.clone();
        tokio::spawn(async move { me.send_loop_group(conns, sweep_spread).await });
        let wait = Duration::from_millis(i64::from(
            self.effective_timeout_ms() + self.profile.send.extra_wait_ms,
        ) as u64);
        self.wait_result_timeout(wait).await
    }

    /// punchEasySymDual：双易对称多 socket 对轰。
    pub async fn punch_easy_sym_dual(&self, target: SocketAddr) -> PunchOutcome {
        let count = self.profile.easy_sym_dual_socket_count.max(0) as usize;
        let mut conns: Vec<Arc<UdpSocket>> = Vec::with_capacity(count.max(1));
        if let Some(conn) = self.conn() {
            conns.push(conn);
        }
        while conns.len() < count {
            match punch_listen(0) {
                Ok(sock) => conns.push(sock),
                Err(_) => break,
            }
        }
        if conns.is_empty() {
            return PunchOutcome::empty(PunchEnd::Failed);
        }
        if self.conn().is_none() {
            *self.shared.conn.lock().unwrap() = Some(conns[0].clone());
        }
        *self.shared.group.lock().unwrap() = conns.clone();
        self.set_target(target);

        let mut bomb = self.params();
        bomb.easy_sym_bomb = true;
        bomb.bomb_window = self.profile.sym.easy_sym_bomb_window;
        bomb.bomb_round_interval_ms = self.profile.sym.easy_sym_round_interval_ms;
        bomb.bomb_duration_ms = self.profile.sym.easy_sym_bomb_duration_ms;
        *self.shared.params.lock().unwrap() = bomb;

        self.begin();
        for sock in &conns {
            self.start_recv(sock.clone());
        }
        let me = self.clone();
        tokio::spawn(async move { me.send_loop_group(conns, 0).await });
        let wait = Duration::from_millis(i64::from(
            self.effective_timeout_ms() + self.profile.send.extra_wait_ms,
        ) as u64);
        self.wait_result_timeout(wait).await
    }

    // ---- 发送循环 ----

    async fn send_loop_prediction(&self, port_range: i32, fixed_range: bool) {
        if port_range <= 0 {
            self.send_loop_single_fast().await;
            return;
        }
        let base = self.effective_send_interval().max(1);
        let timeout_ms = i64::from(self.effective_timeout_ms());
        let start = Instant::now();
        while self.shared.punching.load(SeqCst)
            && !self.shared.hole_open.load(SeqCst)
            && !self.interrupted()
            && (start.elapsed().as_millis() as i64) < timeout_ms
        {
            if self.effective_skip_direct_punch() {
                let interval = Duration::from_millis(self.effective_send_interval().max(0) as u64);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
                continue;
            }
            let elapsed_ms = start.elapsed().as_millis() as i64;
            // 逻辑轮数按原间隔换算，扫宽推进不变。
            let cycle = (elapsed_ms / i64::from(base)) as i32;
            let current = if fixed_range {
                port_range
            } else {
                let params = self.params();
                progressive_sweep_range(self.profile, &params, cycle, port_range)
            };
            self.send_control_multi_port(current, cycle).await;
            let interval_ms = crate::punch_profile::group_round_interval_ms(base, elapsed_ms);
            let interval = Duration::from_millis(interval_ms.max(0) as u64);
            if !self.sleep_interruptible(interval).await {
                return;
            }
        }
        let elapsed = start.elapsed().as_millis() as i64;
        self.fail_if_running(elapsed, false, port_range > 0);
    }

    /// 单目标：全程 50ms，总时长与终局判定不变。
    async fn send_loop_single_fast(&self) {
        let base = self.effective_send_interval().max(1);
        let spacing = crate::punch_profile::fast_start_spacing_ms(base);
        let timeout_ms = i64::from(self.effective_timeout_ms());
        let start = Instant::now();
        while self.shared.punching.load(SeqCst)
            && !self.shared.hole_open.load(SeqCst)
            && !self.interrupted()
            && (start.elapsed().as_millis() as i64) < timeout_ms
        {
            if self.effective_skip_direct_punch() {
                let interval = Duration::from_millis(base as u64);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
                continue;
            }
            self.send_control_single();
            let wait = Duration::from_millis(spacing.max(0) as u64);
            if !self.sleep_interruptible(wait).await {
                return;
            }
        }
        let elapsed = start.elapsed().as_millis() as i64;
        self.fail_if_running(elapsed, false, false);
    }

    async fn send_loop_ports(&self, ports: &[i32]) {
        let base = self.effective_send_interval().max(1);
        let timeout_ms = i64::from(self.effective_timeout_ms());
        let start = Instant::now();
        while self.shared.punching.load(SeqCst)
            && !self.shared.hole_open.load(SeqCst)
            && !self.interrupted()
            && (start.elapsed().as_millis() as i64) < timeout_ms
        {
            if self.effective_skip_direct_punch() {
                let interval = Duration::from_millis(base as u64);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
                continue;
            }
            let elapsed_ms = start.elapsed().as_millis() as i64;
            for port in ports {
                self.send_to(*port);
            }
            let interval = Duration::from_millis(
                crate::punch_profile::group_round_interval_ms(base, elapsed_ms).max(0) as u64,
            );
            if !self.sleep_interruptible(interval).await {
                return;
            }
        }
        let elapsed = start.elapsed().as_millis() as i64;
        self.fail_if_running(elapsed, false, false);
    }

    async fn send_loop_group(&self, conns: Vec<Arc<UdpSocket>>, sweep_spread: i32) {
        let params = self.params();
        let spray_mode = params.hard_sym_spray;
        let bomb_mode = params.easy_sym_bomb;
        let bomb_window = params.bomb_window;
        let bomb_interval = params.bomb_round_interval_ms;
        let bomb_duration = i64::from(params.bomb_duration_ms);

        let mut limiter = PpsLimiter::new(self.profile.sym.max_pps);
        let base_interval = self.effective_send_interval().max(1);
        let mut round_interval = base_interval;
        if bomb_mode {
            round_interval = round_interval.min(bomb_interval.max(1));
        }
        let timeout_ms = i64::from(self.effective_timeout_ms());
        let skip_firewall = conns.len() <= 1 || self.skip_firewall_detection;
        let start = Instant::now();

        while self.shared.punching.load(SeqCst)
            && !self.shared.hole_open.load(SeqCst)
            && !self.interrupted()
            && (start.elapsed().as_millis() as i64) < timeout_ms
        {
            let elapsed_ms = start.elapsed().as_millis() as i64;
            if !skip_firewall
                && elapsed_ms
                    >= i64::from(self.profile.firewall_detect_cycles) * i64::from(base_interval)
                && !self.shared.remote_recv.load(SeqCst)
            {
                let elapsed = elapsed_ms;
                self.log(
                    "warn",
                    "multi-socket firewall check: no reply to punches, aborting early",
                );
                self.complete_failure(PunchResult {
                    sockets_tried: conns.len() as i32,
                    recv_punch: self.shared.recv_punch.load(SeqCst),
                    recv_ack: self.shared.recv_ack.load(SeqCst),
                    elapsed_ms: elapsed,
                    firewall_detected: true,
                    ..PunchResult::default()
                });
                return;
            }
            let fast_round =
                crate::punch_profile::group_round_interval_ms(round_interval, elapsed_ms).max(0)
                    as u64;
            if self.effective_skip_direct_punch() {
                let interval = Duration::from_millis(fast_round);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
                continue;
            }

            if spray_mode {
                // 喷洒衰减按逻辑轮计，避免快速起步放大衰减。
                let logical_round = (elapsed_ms / i64::from(base_interval) + 1) as i32;
                if !self.spray_round(&conns, logical_round, &mut limiter).await {
                    return;
                }
                let interval = Duration::from_millis(fast_round);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
                continue;
            }

            if bomb_mode {
                for sock in &conns {
                    for off in -bomb_window..=bomb_window {
                        let dest = self.clamped_remote_port(off);
                        self.send_conn_to(sock, dest);
                        limiter.before_send().await;
                    }
                }
            } else {
                let sweep_span = if sweep_spread > 0 {
                    sweep_spread * 2 + 1
                } else {
                    0
                };
                let mut sweep_idx = 0;
                for sock in &conns {
                    let mut dest_port = self.remote_port();
                    if sweep_spread > 0 {
                        dest_port = self.clamped_remote_port(sweep_idx % sweep_span - sweep_spread);
                        sweep_idx += 1;
                    }
                    for _ in 0..3 {
                        self.send_conn_to(sock, dest_port);
                    }
                }
            }

            let elapsed_now = start.elapsed().as_millis() as i64;
            let mut sleep_ms = crate::punch_profile::group_round_interval_ms(
                self.effective_send_interval(),
                elapsed_now,
            );
            if bomb_mode && elapsed_now < bomb_duration {
                sleep_ms = bomb_interval;
            }
            let interval = Duration::from_millis(sleep_ms.max(0) as u64);
            if !self.sleep_interruptible(interval).await {
                return;
            }
        }
        let elapsed = start.elapsed().as_millis() as i64;
        self.fail_if_running_n(conns.len() as i32, elapsed, false, false);
    }

    /// sprayRound：洗牌表全端口喷洒；false 表示被打断。
    async fn spray_round(
        &self,
        conns: &[Arc<UdpSocket>],
        round: i32,
        limiter: &mut PpsLimiter,
    ) -> bool {
        if conns.is_empty() || !self.ensure_spray_table() {
            return false;
        }
        let params = self.params();
        for _ in 0..params.spray_packets_per_port {
            limiter.before_send().await;
            self.send_to(self.remote_port());
        }
        let span = (params.spray_port_count_max - params.spray_port_count_min + 1).max(1);
        let base = params.spray_port_count_min + rand::rng().random_range(0..span);
        let mut count = base;
        if round > 2 {
            count = (base * params.spray_decay_numerator / round).max(params.spray_decay_floor);
        }
        for i in 0..count.max(0) {
            let port = self.next_spray_port();
            let sock = &conns[i as usize % conns.len()];
            for _ in 0..params.spray_packets_per_port {
                limiter.before_send().await;
                self.send_conn_to(sock, port);
            }
            if params.spray_port_interval_ms > 0 {
                let interval = Duration::from_millis(params.spray_port_interval_ms as u64);
                if !self.sleep_interruptible(interval).await {
                    return false;
                }
            }
        }
        true
    }

    fn ensure_spray_table(&self) -> bool {
        let mut guard = self.shared.spray.lock().unwrap();
        if guard.is_none() {
            let mut table: Vec<i32> = (1..=65535).collect();
            let mut rng = rand::rng();
            table.shuffle(&mut rng);
            *guard = Some(SprayTable { table, cur: 0 });
        }
        let table = guard.as_mut().unwrap();
        !table.table.is_empty()
    }

    fn next_spray_port(&self) -> i32 {
        let mut guard = self.shared.spray.lock().unwrap();
        let Some(table) = guard.as_mut() else {
            return 0;
        };
        let idx = table.cur % table.table.len();
        table.cur = idx + 1;
        table.table[idx]
    }

    /// sendControlMultiPort：扫窗发送（随机窗或上下交替）。
    async fn send_control_multi_port(&self, port_range: i32, _round: i32) {
        let data = self.build_control(PUNCH_TYPE_PUNCH);
        let Some(remote) = self.target() else {
            return;
        };
        let center = i32::from(remote.port());
        let use_random_scan = port_range > 20;
        let mut ports_to_send = vec![center];
        if use_random_scan {
            let low = 1.max(center - port_range);
            let high = 65535.min(center + port_range);
            let range_size = high - low + 1;
            let max_random = self
                .profile
                .send
                .sweep_window_size
                .min(range_size - 1)
                .max(0);
            let mut chosen: HashSet<i32> = HashSet::new();
            chosen.insert(center);
            let mut rng = rand::rng();
            while chosen.len() < max_random as usize + 1 {
                chosen.insert(low + rng.random_range(0..range_size));
            }
            let mut rest: Vec<i32> = chosen.into_iter().filter(|p| *p != center).collect();
            rest.shuffle(&mut rng);
            ports_to_send.extend(rest);
        } else {
            for off in 1..=port_range {
                let lo = center - off;
                if lo > 0 {
                    ports_to_send.push(lo);
                }
                let hi = center + off;
                if hi <= 65535 {
                    ports_to_send.push(hi);
                }
            }
        }

        let min_rounds = self.effective_min_rounds();
        let min_pass = self.effective_min_pass();
        let sleep_short = self.profile.send.sleep_short_ms;
        let sleep_long = self.profile.send.sleep_long_ms;
        for round_pass in 0..min_rounds {
            let Some(remote) = self.target() else {
                return;
            };
            let conn = self.conn();
            for (i, port) in ports_to_send.iter().enumerate() {
                let Some(port) = port_u16(*port) else {
                    continue;
                };
                let addr = SocketAddr::new(remote.ip(), port);
                for _ in 0..min_pass {
                    self.count_sent();
                    udp_send_to(conn.as_ref(), &data, addr);
                }
                if i + 1 < ports_to_send.len() && sleep_short > 0 {
                    let interval = Duration::from_millis(sleep_short as u64);
                    if !self.sleep_interruptible(interval).await {
                        return;
                    }
                }
            }
            if round_pass < 2 && sleep_long > 0 {
                let interval = Duration::from_millis(sleep_long as u64);
                if !self.sleep_interruptible(interval).await {
                    return;
                }
            }
        }
    }

    fn send_control_single(&self) {
        self.send_to(self.remote_port());
    }

    pub fn remote_port(&self) -> i32 {
        self.target().map(|t| i32::from(t.port())).unwrap_or(0)
    }

    pub fn clamped_remote_port(&self, off: i32) -> i32 {
        (self.remote_port() + off).clamp(1, 65535)
    }

    pub fn send_to(&self, port: i32) {
        let Some(remote) = self.target() else {
            return;
        };
        let Some(port) = port_u16(port) else {
            return;
        };
        let addr = SocketAddr::new(remote.ip(), port);
        let conn = self.conn();
        self.count_sent();
        udp_send_to(conn.as_ref(), &self.build_control(PUNCH_TYPE_PUNCH), addr);
    }

    pub fn send_conn_to(&self, conn: &Arc<UdpSocket>, port: i32) {
        let Some(remote) = self.target() else {
            return;
        };
        let Some(port) = port_u16(port) else {
            return;
        };
        let addr = SocketAddr::new(remote.ip(), port);
        self.count_sent();
        udp_send_to(Some(conn), &self.build_control(PUNCH_TYPE_PUNCH), addr);
    }

    // ---- 收尾 ----

    fn complete_failure(&self, result: PunchResult) {
        if !self.shared.completed.swap(true, SeqCst) {
            self.shared.punching.store(false, SeqCst);
            self.notify_result(result);
        }
    }

    fn fail_if_running(&self, elapsed_ms: i64, firewall: bool, prediction: bool) {
        self.fail_if_running_n(1, elapsed_ms, firewall, prediction);
    }

    fn fail_if_running_n(&self, tried: i32, elapsed_ms: i64, firewall: bool, prediction: bool) {
        if !self.shared.hole_open.load(SeqCst) && self.shared.punching.load(SeqCst) {
            let mut result = PunchResult {
                sockets_tried: tried,
                recv_punch: self.shared.recv_punch.load(SeqCst),
                recv_ack: self.shared.recv_ack.load(SeqCst),
                elapsed_ms,
                firewall_detected: firewall,
                ..PunchResult::default()
            };
            if prediction {
                result = result.with_port_prediction();
            }
            self.complete_failure(result);
        }
    }
}

// ---- socket 辅助 ----

/// 打洞 socket：preferred>0 优先绑定，失败退随机端口。
pub fn punch_listen(preferred_port: i32) -> std::io::Result<Arc<UdpSocket>> {
    if preferred_port > 0 && preferred_port <= 65535 {
        if let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, preferred_port as u16))
        {
            return adopt_std_socket(sock);
        }
    }
    let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    adopt_std_socket(sock)
}

/// std socket 转 tokio：必须先 set_nonblocking(true)。
pub fn adopt_std_socket(sock: std::net::UdpSocket) -> std::io::Result<Arc<UdpSocket>> {
    sock.set_nonblocking(true)?;
    Ok(Arc::new(UdpSocket::from_std(sock)?))
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::punch_profile::{PUNCH_DEFAULT, PUNCH_HARD_SYM, SEND_DEFAULT};

    fn quiet_params(timeout_ms: i32) -> PunchParams {
        let mut params = punch_params_from_profile(&PUNCH_DEFAULT);
        params.timeout_ms = timeout_ms;
        params.send_interval = 50;
        params
    }

    #[test]
    fn control_packet_bytes_match_go() {
        let plain = build_punch_control(PUNCH_TYPE_PUNCH, 0x1234, None);
        assert_eq!(plain, vec![0x56, 0x4c, 1, 0x12, 0x34]);
        assert_eq!(parse_punch_control(&plain), Some(1));
        let ack = build_punch_control(PUNCH_TYPE_PUNCH_ACK, 0x00ff, None);
        assert_eq!(ack, vec![0x56, 0x4c, 2, 0x00, 0xff]);
        assert_eq!(parse_punch_control(&ack), Some(2));
    }

    #[test]
    fn control_packet_auth_trailer_matches_go() {
        let key = punch_auth::derive_direct_key("ROOM1", "peer-a").unwrap();
        let signed = build_punch_control(PUNCH_TYPE_PUNCH, 0xabcd, Some(&key));
        assert_eq!(signed.len(), PUNCH_CONTROL_AUTH_LEN);
        assert_eq!(&signed[..5], &[0x56, 0x4c, 1, 0xab, 0xcd]);
        assert!(punch_auth::verify_trailer_4(&key, &signed));
        assert_eq!(parse_punch_control(&signed), Some(1));
        let mut tampered = signed.clone();
        tampered[4] ^= 0xff;
        assert!(!punch_auth::verify_trailer_4(&key, &tampered));
    }

    #[test]
    fn parse_control_rejects_bad_shapes() {
        assert_eq!(parse_punch_control(&[]), None);
        assert_eq!(parse_punch_control(&[0x56, 0x4c, 1, 0]), None);
        assert_eq!(parse_punch_control(&[0x00, 0x4c, 1, 0, 0]), None);
        assert_eq!(parse_punch_control(&[0x56, 0x00, 1, 0, 0]), None);
        assert_eq!(parse_punch_control(&[0x56, 0x4c, 3, 0, 0]), None);
        assert_eq!(parse_punch_control(&[0x56, 0x4c, 1, 0, 0, 0]), None);
        assert_eq!(parse_punch_control(&[0x56, 0x4c, 1, 0, 0, 0, 0, 0]), None);
        assert_eq!(
            parse_punch_control(&[0x56, 0x4c, 1, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
    }

    #[test]
    fn pps_limiter_formula_matches_go() {
        assert_eq!(pps_sleep_needed(5, 0, 1000), Duration::from_millis(5));
        assert_eq!(pps_sleep_needed(1, 0, 3000), Duration::from_nanos(333_333));
        assert_eq!(pps_sleep_needed(2, 1_000_000_000, 3000), Duration::ZERO);
        assert_eq!(pps_sleep_needed(1, 0, 0), Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pps_limiter_throttles_burst() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let mut limiter = PpsLimiter::new(200);
        let start = Instant::now();
        for _ in 0..20 {
            limiter.before_send().await;
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(85), "elapsed {elapsed:?}");
    }

    #[test]
    fn effective_values_follow_params_then_profile() {
        let mut params = punch_params_from_profile(&PUNCH_HARD_SYM);
        params.timeout_ms = 0;
        params.port_range = 0;
        params.send_interval = 0;
        params.send_min_rounds = 0;
        params.send_min_pass = 0;
        let p = Puncher::new_puncher(None, Some(&PUNCH_HARD_SYM), Some(params), None);
        assert_eq!(p.effective_timeout_ms(), PUNCH_HARD_SYM.punch_timeout_ms);
        assert_eq!(p.effective_port_range(), 500);
        assert_eq!(p.effective_send_interval(), 150);
        assert_eq!(p.effective_min_rounds(), 1);
        assert_eq!(p.effective_min_pass(), 2);
        assert!(!p.effective_skip_direct_punch());

        let mut override_params = punch_params_from_profile(&PUNCH_HARD_SYM);
        override_params.timeout_ms = 1234;
        override_params.port_range = 7;
        override_params.send_interval = 9;
        override_params.send_min_rounds = 4;
        override_params.send_min_pass = 5;
        override_params.skip_direct_punch = true;
        let q = Puncher::new_puncher(None, Some(&PUNCH_HARD_SYM), Some(override_params), None);
        assert_eq!(q.effective_timeout_ms(), 1234);
        assert_eq!(q.effective_port_range(), 7);
        assert_eq!(q.effective_send_interval(), 9);
        assert_eq!(q.effective_min_rounds(), 4);
        assert_eq!(q.effective_min_pass(), 5);
        assert!(q.effective_skip_direct_punch());
    }

    #[test]
    fn default_profile_params_are_used_when_omitted() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let params = p.params();
        assert_eq!(params.port_range, PUNCH_DEFAULT.port_prediction_max_range);
        assert_eq!(params.timeout_ms, PUNCH_DEFAULT.punch_timeout_ms);
        assert_eq!(params.send_interval, SEND_DEFAULT.interval_ms);
        assert_eq!(params.ack_retries, 1);
    }

    #[test]
    fn accept_same_ip_always_true() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.set_target("10.0.0.1:40000".parse().unwrap());
        assert!(p.accept("10.0.0.1:5555".parse().unwrap(), PUNCH_TYPE_PUNCH, false));
        assert!(!p.accept("10.0.0.2:5555".parse().unwrap(), PUNCH_TYPE_PUNCH, false));
    }

    #[test]
    fn accept_cgnat_corrects_peer_ip_while_punching() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.set_target("100.64.1.10:40000".parse().unwrap());
        let other = "100.64.9.20:40000".parse().unwrap();
        // 未 punching：不纠偏
        assert!(!p.accept(other, PUNCH_TYPE_PUNCH, false));
        p.begin();
        assert!(p.accept(other, PUNCH_TYPE_PUNCH, false));
        let updated = p.target().unwrap();
        assert_eq!(updated.ip().to_string(), "100.64.9.20");
        assert_eq!(updated.port(), 40000);
        // 认证模式不纠偏
        p.set_target("100.64.1.10:40000".parse().unwrap());
        assert!(!p.accept(other, PUNCH_TYPE_PUNCH, true));
        // 不同 /16 不接受
        let far = "100.65.9.20:40000".parse().unwrap();
        assert!(!p.accept(far, PUNCH_TYPE_PUNCH, false));
    }

    #[test]
    fn accept_without_target_is_false() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        assert!(!p.accept("127.0.0.1:1".parse().unwrap(), PUNCH_TYPE_PUNCH, false));
    }

    #[test]
    fn clamped_remote_port_bounds() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.set_target("127.0.0.1:2".parse().unwrap());
        assert_eq!(p.clamped_remote_port(-50), 1);
        p.set_target("127.0.0.1:65534".parse().unwrap());
        assert_eq!(p.clamped_remote_port(50), 65535);
        p.set_target("127.0.0.1:40000".parse().unwrap());
        assert_eq!(p.clamped_remote_port(5), 40005);
    }

    #[test]
    fn progressive_sweep_range_caps_by_peer_window() {
        let params = punch_params_from_profile(&PUNCH_HARD_SYM);
        assert_eq!(
            progressive_sweep_range(&PUNCH_HARD_SYM, &params, 0, 500),
            20
        );
        assert_eq!(
            progressive_sweep_range(&PUNCH_HARD_SYM, &params, 2, 500),
            50
        );
        assert_eq!(
            progressive_sweep_range(&PUNCH_HARD_SYM, &params, 999, 500),
            500
        );
        // 对端窗口更窄时封顶
        assert_eq!(progressive_sweep_range(&PUNCH_HARD_SYM, &params, 4, 30), 30);
        // peer_range<=0 回落到本端窗口
        assert_eq!(progressive_sweep_range(&PUNCH_HARD_SYM, &params, 0, 0), 20);
    }

    #[test]
    fn target_port_fanout_uses_prediction() {
        let ports = plan_target_ports(&[40000, 40002, 40004], 40);
        assert!(ports.contains(&40006));
        assert!(ports.len() > 1);
        // 单样本：中心即样本
        let single = plan_target_ports(&[40000], 40);
        assert_eq!(single[0], 40000);
    }

    #[test]
    fn port_u16_rejects_out_of_range() {
        assert_eq!(port_u16(0), Some(0));
        assert_eq!(port_u16(65535), Some(65535));
        assert_eq!(port_u16(-1), None);
        assert_eq!(port_u16(65536), None);
    }

    #[test]
    fn nonce_is_used_by_build_control() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let packet = p.build_control(PUNCH_TYPE_PUNCH);
        let nonce = u16::from_be_bytes([packet[3], packet[4]]);
        assert_eq!(nonce, p.nonce());
    }

    #[test]
    fn spray_table_covers_all_ports_once() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_HARD_SYM), None, None);
        assert!(p.ensure_spray_table());
        let mut seen = HashSet::new();
        for _ in 0..65535 {
            let port = p.next_spray_port();
            assert!((1..=65535).contains(&port));
            assert!(seen.insert(port), "duplicate {port}");
        }
        assert_eq!(seen.len(), 65535);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn adopt_std_socket_is_nonblocking() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let adopted = adopt_std_socket(sock).unwrap();
        let mut buf = [0u8; 16];
        let err = adopted.try_recv_from(&mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_result_timeout_reports_timeout_then_cancel() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.begin();
        let outcome = p.wait_result_timeout(Duration::from_millis(30)).await;
        assert_eq!(outcome.end, PunchEnd::Timeout);
        assert!(p.interrupted());

        let q = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        q.begin();
        q.stop();
        let outcome = q.wait_result_timeout(Duration::from_millis(30)).await;
        assert_eq!(outcome.end, PunchEnd::Cancelled);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sleep_interruptible_wakes_on_stop() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let me = p.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            me.stop();
        });
        let start = Instant::now();
        assert!(!p.sleep_interruptible(Duration::from_secs(5)).await);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(p.interrupted());
        assert!(!p.sleep_interruptible(Duration::ZERO).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_without_target_fails_fast() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let outcome = p.punch_prediction(40000, 0, false).await;
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert_eq!(outcome.result.sockets_tried, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_against_silent_peer_fails_with_no_reply() {
        let _guard = crate::loopback_test_lock().await;
        let silent = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let peer_addr = silent.local_addr().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let p = Puncher::new_puncher(
            Some(sock),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(150)),
            None,
        );
        p.set_target(peer_addr);
        let outcome = p
            .punch_prediction(i32::from(peer_addr.port()), 0, false)
            .await;
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert_eq!(outcome.result.recv_punch, 0);
        assert_eq!(outcome.result.recv_ack, 0);
        assert!(!outcome.success());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_plain_punch_succeeds_both_sides() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let a = Puncher::new_puncher(
            Some(sock_a),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        a.set_target(addr_b);
        b.set_target(addr_a);

        let peer_seen = Arc::new(Notify::new());
        let seen = peer_seen.clone();
        b.set_on_peer(Arc::new(move |_addr| {
            seen.notify_one();
        }));

        let b_task = {
            let b = b.clone();
            let port = i32::from(addr_a.port());
            tokio::spawn(async move { b.punch_prediction(port, 0, false).await })
        };
        let a_outcome = a.punch_prediction(i32::from(addr_b.port()), 0, false).await;
        let b_outcome = b_task.await.unwrap();

        assert_eq!(a_outcome.end, PunchEnd::Success, "a={a_outcome:?}");
        assert_eq!(b_outcome.end, PunchEnd::Success, "b={b_outcome:?}");
        assert!(a_outcome.win_conn.is_some());
        assert_eq!(a_outcome.actual_addr.map(|a| a.port()), Some(addr_b.port()));
        assert!(!a.punching());
        assert!(a.hole_open());
        tokio::time::timeout(Duration::from_secs(1), peer_seen.notified())
            .await
            .expect("on_peer callback");
        a.cancel();
        b.cancel();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_auth_mismatch_receives_nothing() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let key_a = punch_auth::derive_direct_key("ROOM1", "peer-a").unwrap();
        let key_b = punch_auth::derive_direct_key("ROOM1", "peer-b").unwrap();
        let a = Puncher::new_puncher(
            Some(sock_a),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(200)),
            Some(key_a.to_vec()),
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(200)),
            Some(key_b.to_vec()),
        );
        a.set_target(addr_b);
        b.set_target(addr_a);

        let b_task = {
            let b = b.clone();
            let port = i32::from(addr_a.port());
            tokio::spawn(async move { b.punch_prediction(port, 0, false).await })
        };
        let a_outcome = a.punch_prediction(i32::from(addr_b.port()), 0, false).await;
        let b_outcome = b_task.await.unwrap();
        assert_eq!(a_outcome.end, PunchEnd::Failed);
        assert_eq!(b_outcome.end, PunchEnd::Failed);
        assert_eq!(a.recv_counts(), (0, 0));
        assert_eq!(b.recv_counts(), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loopback_auth_match_succeeds() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let key = punch_auth::derive_direct_key("ROOM2", "guest-1").unwrap();
        let a = Puncher::new_puncher(
            Some(sock_a),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            Some(key.to_vec()),
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            Some(key.to_vec()),
        );
        a.set_target(addr_b);
        b.set_target(addr_a);

        let b_task = {
            let b = b.clone();
            let port = i32::from(addr_a.port());
            tokio::spawn(async move { b.punch_prediction(port, 0, false).await })
        };
        let a_outcome = a.punch_prediction(i32::from(addr_b.port()), 0, false).await;
        let b_outcome = b_task.await.unwrap();
        assert_eq!(a_outcome.end, PunchEnd::Success);
        assert_eq!(b_outcome.end, PunchEnd::Success);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_ports_succeeds_on_loopback() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let a = Puncher::new_puncher(
            Some(sock_a),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        a.set_target(addr_b);
        b.set_target(addr_a);
        // 走端口表模式，端口表含对端真实端口
        let b_task = {
            let b = b.clone();
            let port = i32::from(addr_a.port());
            tokio::spawn(async move { b.punch_ports(vec![port, port + 1]).await })
        };
        let a_outcome = a.punch_ports(vec![i32::from(addr_b.port())]).await;
        let b_outcome = b_task.await.unwrap();
        assert_eq!(a_outcome.end, PunchEnd::Success);
        assert_eq!(b_outcome.end, PunchEnd::Success);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_group_classic_succeeds_on_loopback() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_a2 = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let a = Puncher::new_puncher(
            Some(sock_a.clone()),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(2000)),
            None,
        );
        a.set_target(addr_b);
        b.set_target(addr_a);

        let b_task = {
            let b = b.clone();
            let port = i32::from(addr_a.port());
            tokio::spawn(async move { b.punch_prediction(port, 0, false).await })
        };
        let a_outcome = a.punch_group(vec![sock_a, sock_a2], 0).await;
        let b_outcome = b_task.await.unwrap();
        assert_eq!(a_outcome.end, PunchEnd::Success);
        assert_eq!(b_outcome.end, PunchEnd::Success);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn firewall_detection_fires_for_silent_group() {
        let _guard = crate::loopback_test_lock().await;
        let silent = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let peer_addr = silent.local_addr().unwrap();
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_a2 = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();

        // 小档位：firewallDetectCycles 调小便于快速失败
        static TINY: std::sync::OnceLock<PunchProfile> = std::sync::OnceLock::new();
        let profile = TINY.get_or_init(|| {
            let mut v = [0i32; 33];
            v[0] = 400;
            v[1] = 2;
            v[2] = 10;
            v[23] = 0;
            let mut p = PunchProfile::new("TINY_FW", v, &[5], SEND_DEFAULT);
            p.send.interval_ms = 20;
            p.send.extra_wait_ms = 0;
            p
        });
        let p = Puncher::new_puncher(Some(sock_a), Some(profile), None, None);
        p.set_target(peer_addr);
        let outcome = p.punch_group(vec![p.conn().unwrap(), sock_a2], 0).await;
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert!(outcome.result.firewall_detected, "{outcome:?}");
        assert_eq!(outcome.result.recv_punch, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn easy_sym_dual_builds_group_and_punches() {
        let _guard = crate::loopback_test_lock().await;
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let a = Puncher::new_puncher(
            Some(sock_a),
            Some(&crate::punch_profile::PUNCH_EASY_SYM_DUAL),
            Some(quiet_params(2000)),
            None,
        );
        let b = Puncher::new_puncher(
            Some(sock_b),
            Some(&crate::punch_profile::PUNCH_EASY_SYM_DUAL),
            Some(quiet_params(2000)),
            None,
        );
        a.set_target(addr_b);
        b.set_target(addr_a);

        let b_task = {
            let b = b.clone();
            tokio::spawn(async move { b.punch_easy_sym_dual(addr_a).await })
        };
        let a_outcome = a.punch_easy_sym_dual(addr_b).await;
        let b_outcome = b_task.await.unwrap();
        assert!(a.params().easy_sym_bomb);
        assert_eq!(a_outcome.end, PunchEnd::Success);
        assert_eq!(b_outcome.end, PunchEnd::Success);
        // cancel 回收附加 socket
        a.cancel();
        b.cancel();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_listen_prefers_requested_port() {
        let _guard = crate::loopback_test_lock().await;
        let first = punch_listen(0).unwrap();
        let port = i32::from(first.local_addr().unwrap().port());
        drop(first);
        let preferred = punch_listen(port).unwrap();
        assert_eq!(i32::from(preferred.local_addr().unwrap().port()), port);
        // 端口已被占用时退随机端口
        let fallback = punch_listen(port).unwrap();
        assert_ne!(i32::from(fallback.local_addr().unwrap().port()), port);
    }

    #[test]
    fn local_conf_and_remote_recv_reset_on_begin() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.shared.remote_recv.store(true, SeqCst);
        p.shared.local_conf.store(true, SeqCst);
        p.shared.recv_punch.store(3, SeqCst);
        p.begin();
        assert!(!p.shared.remote_recv.load(SeqCst));
        assert!(!p.shared.local_conf.load(SeqCst));
        assert_eq!(p.recv_counts(), (0, 0));
    }

    #[test]
    fn log_forwards_to_registered_logf_only() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        // 未注册：不 panic
        p.log("info", "no listener");

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        p.set_logf(Arc::new(move |level: &str, msg: &str| {
            sink.lock()
                .unwrap()
                .push((level.to_string(), msg.to_string()));
        }));
        p.log("warn", "hello");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("warn".to_string(), "hello".to_string())]
        );
    }

    #[test]
    fn on_peer_and_target_roundtrip() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        assert!(p.target().is_none());
        p.set_target("1.2.3.4:5678".parse().unwrap());
        assert_eq!(p.target().unwrap().to_string(), "1.2.3.4:5678");

        let hits = Arc::new(AtomicI32::new(0));
        let counter = hits.clone();
        p.set_on_peer(Arc::new(move |_addr| {
            counter.fetch_add(1, SeqCst);
        }));
        let f = p.shared.on_peer.lock().unwrap().clone().unwrap();
        f("9.9.9.9:1".parse().unwrap());
        assert_eq!(hits.load(SeqCst), 1);
    }

    #[test]
    fn cancel_and_stop_are_idempotent() {
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.begin();
        assert!(!p.interrupted());
        p.stop();
        assert!(p.interrupted());
        assert!(!p.punching());
        p.stop();
        p.cancel();
        p.cancel();
        assert!(p.interrupted());
        assert!(p.win().0.is_none());
        assert!(p.win().1.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_result_returns_notified_outcome() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        p.begin();
        let me = p.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            me.complete_failure(PunchResult {
                sockets_tried: 2,
                recv_punch: 1,
                recv_ack: 0,
                elapsed_ms: 20,
                ..PunchResult::default()
            });
        });
        let outcome = tokio::time::timeout(Duration::from_secs(2), p.wait_result())
            .await
            .expect("wait_result must resolve");
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert_eq!(outcome.result.sockets_tried, 2);
        assert_eq!(outcome.result.recv_punch, 1);
        // wait_result 内部 stop
        assert!(p.interrupted());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_ports_empty_list_fails() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let outcome = p.punch_ports(Vec::new()).await;
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert_eq!(outcome.result.sockets_tried, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punch_group_without_sockets_fails() {
        let _guard = crate::loopback_test_lock().await;
        let p = Puncher::new_puncher(None, Some(&PUNCH_DEFAULT), None, None);
        let outcome = p.punch_group(Vec::new(), 0).await;
        assert_eq!(outcome.end, PunchEnd::Failed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_target_keeps_fifty_ms_after_first_second() {
        let _guard = crate::loopback_test_lock().await;
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let mut params = punch_params_from_profile(&PUNCH_DEFAULT);
        params.timeout_ms = 2_600;
        params.send_interval = 200;
        let p = Puncher::new_puncher(Some(sock), Some(&PUNCH_DEFAULT), Some(params), None);
        p.set_target(peer_addr);
        let collector = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let mut stamps = Vec::new();
            loop {
                match tokio::time::timeout(Duration::from_millis(1_400), peer.recv_from(&mut buf))
                    .await
                {
                    Ok(Ok(_)) => stamps.push(Instant::now()),
                    _ => return stamps,
                }
            }
        });
        let punch = tokio::spawn(async move {
            p.punch_prediction(i32::from(peer_addr.port()), 0, false)
                .await
        });
        let stamps = collector.await.unwrap();
        punch.abort();
        let last = stamps.last().copied().unwrap();
        let late: Vec<f64> = stamps
            .windows(2)
            .filter(|pair| pair[0].duration_since(stamps[0]) > Duration::from_secs(1))
            .filter(|pair| pair[1].duration_since(stamps[0]) < Duration::from_secs(2))
            .map(|pair| pair[1].duration_since(pair[0]).as_secs_f64() * 1_000.0)
            .collect();
        assert!(last.duration_since(stamps[0]) > Duration::from_secs(1));
        assert!(!late.is_empty(), "第 1 秒之后仍应有包");
        let avg = late.iter().sum::<f64>() / late.len() as f64;
        assert!(
            (30.0..=120.0).contains(&avg),
            "第 1 秒后间隔应仍约 50ms，实测均值 {avg}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_port_rounds_fast_then_revert() {
        let _guard = crate::loopback_test_lock().await;
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let mut params = punch_params_from_profile(&PUNCH_DEFAULT);
        params.timeout_ms = 10_000;
        params.send_interval = 200;
        let p = Puncher::new_puncher(Some(sock), Some(&PUNCH_DEFAULT), Some(params), None);
        p.set_target(peer_addr);
        let collector = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let mut stamps = Vec::new();
            loop {
                match tokio::time::timeout(Duration::from_millis(3_200), peer.recv_from(&mut buf))
                    .await
                {
                    Ok(Ok(_)) => stamps.push(Instant::now()),
                    _ => return stamps,
                }
            }
        });
        let ports = vec![i32::from(peer_addr.port()), i32::from(peer_addr.port())];
        let punch = tokio::spawn(async move { p.punch_ports(ports).await });
        let stamps = collector.await.unwrap();
        punch.abort();
        let base = stamps[0];
        // 同轮多包合并为一个时间点。
        let mut rounds: Vec<Instant> = Vec::new();
        for stamp in &stamps {
            let same_round = rounds
                .last()
                .is_some_and(|prev| stamp.duration_since(*prev) < Duration::from_millis(10));
            if !same_round {
                rounds.push(*stamp);
            }
        }
        let gaps = |from_ms: u64, to_ms: u64| -> Vec<f64> {
            rounds
                .windows(2)
                .filter(|pair| pair[0].duration_since(base) >= Duration::from_millis(from_ms))
                .filter(|pair| pair[1].duration_since(base) < Duration::from_millis(to_ms))
                .map(|pair| pair[1].duration_since(pair[0]).as_secs_f64() * 1_000.0)
                .collect()
        };
        let early = gaps(100, 1_900);
        assert!(!early.is_empty());
        assert!(
            early.iter().all(|gap| *gap < 120.0),
            "前 2 秒轮间隔应约 50ms: {early:?}"
        );
        let late = gaps(2_200, 3_200);
        assert!(!late.is_empty());
        let avg = late.iter().sum::<f64>() / late.len() as f64;
        assert!(avg > 150.0, "2 秒后应回到原间隔，实测 {avg}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_control_sends_exact_punch_packet() {
        let _guard = crate::loopback_test_lock().await;
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let p = Puncher::new_puncher(Some(sock), Some(&PUNCH_DEFAULT), None, None);
        p.set_target(peer_addr);
        p.send_control_single();
        let expect = p.build_control(PUNCH_TYPE_PUNCH);
        let nonce = p.nonce();
        // Linux 的 UDP 端口可被立即复用：本 socket 可能先收到上一个用例迟到的包。
        // 按 nonce 挑出属于本次的包（nonce 是每 puncher 随机的两字节）。
        let mut buf = [0u8; 64];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut got: Option<(usize, SocketAddr)> = None;
        while tokio::time::Instant::now() < deadline {
            let Ok(Ok((n, from))) =
                tokio::time::timeout(Duration::from_millis(500), peer.recv_from(&mut buf)).await
            else {
                continue;
            };
            if n >= PUNCH_CONTROL_PLAIN_LEN && buf[2] == PUNCH_TYPE_PUNCH {
                let got_nonce = u16::from_be_bytes([buf[3], buf[4]]);
                if got_nonce == nonce {
                    got = Some((n, from));
                    break;
                }
            }
        }
        let (n, from) = got.expect("本 puncher 的 punch 控制包必须到达");
        assert_eq!(&buf[..n], expect.as_slice());
        assert_eq!(n, PUNCH_CONTROL_PLAIN_LEN);
        assert_eq!(
            i32::from(from.port()),
            i32::from(p.conn().unwrap().local_addr().unwrap().port())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn punching_group_sockets_stay_in_group_until_cancel() {
        let _guard = crate::loopback_test_lock().await;
        let s1 = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let s2 = UdpSocket::bind("127.0.0.1:0").await.map(Arc::new).unwrap();
        let p = Puncher::new_puncher(
            Some(s1.clone()),
            Some(&PUNCH_DEFAULT),
            Some(quiet_params(60)),
            None,
        );
        p.set_target("127.0.0.1:9".parse().unwrap());
        let outcome = p.punch_group(vec![s1, s2.clone()], 0).await;
        assert_eq!(outcome.end, PunchEnd::Failed);
        assert_eq!(p.shared.group.lock().unwrap().len(), 2);
        p.cancel();
        assert!(p.shared.group.lock().unwrap().is_empty());
    }
}
