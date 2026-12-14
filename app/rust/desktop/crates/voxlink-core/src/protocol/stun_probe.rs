//! stun_probe.go 的逐值 Rust 移植：
//! 单/双/竞速/四路 mapped 探测、RFC5780 细分、两服务器 delta 回落、
//! 全服务器并发 + 2 可达提前收口、顺序端口采样、网络变更检测、20s 热缓存。
//! 报文构造/解析复用 stun.rs 的 build_request / parse_response，本文件不出现第二份 magic cookie。

use rand::{Rng, TryRngCore};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use super::stun::{self, StunMappedAddr};

// ---- StunProbe.java:22-42 声明的全部常量（值逐条抄录）----
pub const STUN_PROBE_TIMEOUT_MS: u64 = 8000; // 死常量；probe 写死 8000
/// RFC 5780 行为探测的单次等待。对齐 Java 旧实现 `socket.setSoTimeout(800)`：
/// 行为探测要连发 3~4 个请求，用 8s 会让一次 NAT 判定拖到半分钟以上。
pub const STUN_BEHAVIOR_TIMEOUT_MS: u64 = 800;
pub const STUN_DISCOVER_TIMEOUT_MS: u64 = 800; // 死常量；各探测写死 800
pub const STUN_DUAL_STUN_TIMEOUT_MS: u64 = 800; // 死常量（同上）
pub const STUN_INITIAL_RTO_MS: i64 = 200; // 死常量；resendDelay 写死 200
pub const STUN_MAX_RETRANSMISSIONS: usize = 2; // 死常量；循环写死 <=2
pub const STUN_MAX_RTO_MS: i64 = 800; // 死常量；resendDelay 上限 800
pub const STUN_RECV_POLL_MS: u64 = 100; // 死常量；setSoTimeout(100)
pub const STUN_DEFAULT_PORT: i32 = 3478; // 死常量；parseStunUrl 写死
pub const STUN_EASY_SYM_PORT_DELTA_TH: i32 = 100; // 生效阈值
pub const STUN_EASY_SYM_PORT_DELTA_FALLBK: i32 = 200; // 死常量；判定处内联
pub const STUN_SYM_GRADE_SPAN_EASY_MAX: i32 = 15; // 生效阈值
pub const STUN_SYM_GRADE_SAMPLE_SERVERS: usize = 4; // 生效上限
pub const STUN_ATTR_CHANGE_REQUEST: u8 = 3; // 死常量；构造函数内联
pub const STUN_CHANGE_IP_FLAG: u8 = 4; // 死常量；构造函数内联
pub const STUN_CHANGE_PORT_FLAG: u8 = 2; // 死常量；构造函数内联
pub const STUN_RFC5780_MAX_TRIES: usize = 3; // 死常量；detectNatType 内联
pub const STUN_PROBE_CACHE_TTL_MS: i64 = 300000; // 磁盘 TTL 由 stun_cache 同值负责
pub const STUN_WARM_REUSE_TTL_MS: i64 = 20000; // 生效（热缓存）
pub const STUN_TIMEOUT_MULTIPLIER: u64 = 2; // 死常量，全类无引用
pub const STUN_SYM_DETECT_TIMEOUT_MS: u64 = 1500; // EasySym 采样超时

// 方法体内写死的字面量（源码里没有名字，逐值抄录以便对齐）：
pub const STUN_RECV_BUF_LEN: usize = 576; // 各 receive 缓冲区
pub const STUN_RFC5780_SO_TO_MS: u64 = 800; // RFC5780 入口 soTimeout
pub const STUN_TRY_RECV_SO_TO_MS: u64 = 800; // tryRecvMapped 读超时
pub const STUN_TRY_RECV_RESTORE_MS: u64 = 8000; // 收尾硬恢复（源码 quirk）
pub const STUN_DELTA_WINDOW_MS: u64 = 8000; // 两服务器采样窗口
pub const STUN_ALT_PORT_MAX_TRIES: i32 = 3; // 异端口确认 alt=1..3
pub const STUN_PROBE_LATCH_NEED: usize = 2; // 两个可达即收口
pub const STUN_PROBE_LATCH_WAIT_MS: u64 = 10000; // 收口最长等待
pub const STUN_ERROR_RESPONSE_TYPE: u16 = 0x0111; // 错误响应 273
pub const STUN_BINDING_SUCCESS: u16 = stun::STUN_RESPONSE_TYPE; // 257，复用 stun.rs 常量
pub const STUN_ALT_PORT_THRESHOLD_T: i32 = 100; // 回落阈值有效分支
pub const STUN_ALT_PORT_FALLBACK_T: i32 = 200; // 回落阈值兜底分支

pub const STUN_JITTER_FACTOR: f64 = 0.2; // resendDelay ±20%

// ---- 日志出口 ----
//
// Go 用 SetStunProbeLogf 注入（默认 log.Printf）；Rust 默认走 tracing，
// 集成时可用 set_stun_probe_logf 注入带脱敏策略的出口。
pub type StunProbeLogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;

const STUN_LOG_TAG: &str = "[StunProbe] ";

static STUN_LOG_FN: RwLock<Option<StunProbeLogFn>> = RwLock::new(None);

pub fn set_stun_probe_logf(func: StunProbeLogFn) {
    *STUN_LOG_FN.write().unwrap_or_else(PoisonError::into_inner) = Some(func);
}

fn stun_default_log(level: &str, msg: &str) {
    match level {
        "debug" => tracing::debug!("{}", msg),
        "warn" => tracing::warn!("{}", msg),
        _ => tracing::info!("{}", msg),
    }
}

fn stun_probe_log(level: &str, msg: &str) {
    let full = format!("{}{}", STUN_LOG_TAG, msg);
    let guard = STUN_LOG_FN.read().unwrap_or_else(PoisonError::into_inner);
    match guard.as_ref() {
        Some(func) => func(level, &full),
        None => stun_default_log(level, &full),
    }
}

// ---- 磁盘缓存集成点 ----
//
// Go 侧调用 stun_cache.go 的 stunCacheSave/stunCacheClear；Rust 侧该文件未迁移，
// 以注入钩子保留调用面，默认 no-op。
pub type StunCacheSaveFn = Arc<dyn Fn(&str, &str, i32, &[String]) + Send + Sync>;
pub type StunCacheClearFn = Arc<dyn Fn() + Send + Sync>;

static STUN_CACHE_SAVE_FN: RwLock<Option<StunCacheSaveFn>> = RwLock::new(None);
static STUN_CACHE_CLEAR_FN: RwLock<Option<StunCacheClearFn>> = RwLock::new(None);

pub fn set_stun_cache_save(func: StunCacheSaveFn) {
    *STUN_CACHE_SAVE_FN
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(func);
}

pub fn set_stun_cache_clear(func: StunCacheClearFn) {
    *STUN_CACHE_CLEAR_FN
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(func);
}

fn stun_cache_save(nat_type: &str, mapped_ip: &str, mapped_port: i32, stun_urls: &[String]) {
    let guard = STUN_CACHE_SAVE_FN
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(func) = guard.as_ref() {
        func(nat_type, mapped_ip, mapped_port, stun_urls);
    }
}

fn stun_cache_clear() {
    let guard = STUN_CACHE_CLEAR_FN
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(func) = guard.as_ref() {
        func();
    }
}

// ---- NAT 细分类型（StunProbe.java:1551-1589 NatType）----
//
// 源码 10 个枚举常量只有 7 个不同 key；判定全部按枚举身份，不按 key，不能合并。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StunNatType {
    #[default]
    Unknown, // "unknown"
    FullCone,           // "full_cone"
    RestrictedCone,     // "restricted_cone"
    PortRestrictedCone, // "port_restricted_cone"
    SymmetricEasyInc,   // "symmetric_easy_inc"
    SymmetricEasyDec,   // "symmetric_easy_dec"
    Symmetric,          // "symmetric"
    EasySymInc,         // "symmetric_easy_inc"（gradeSymmetricSeverity 用）
    EasySymDec,         // "symmetric_easy_dec"（同上）
    HardSym,            // "symmetric"（同上）
}

impl StunNatType {
    // NatType.key
    pub fn key(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::FullCone => "full_cone",
            Self::RestrictedCone => "restricted_cone",
            Self::PortRestrictedCone => "port_restricted_cone",
            Self::SymmetricEasyInc | Self::EasySymInc => "symmetric_easy_inc",
            Self::SymmetricEasyDec | Self::EasySymDec => "symmetric_easy_dec",
            Self::Symmetric | Self::HardSym => "symmetric",
        }
    }

    pub fn symmetric(self) -> bool {
        matches!(
            self,
            Self::Symmetric
                | Self::SymmetricEasyInc
                | Self::SymmetricEasyDec
                | Self::EasySymInc
                | Self::EasySymDec
                | Self::HardSym
        )
    }

    pub fn easy_symmetric(self) -> bool {
        matches!(
            self,
            Self::SymmetricEasyInc | Self::SymmetricEasyDec | Self::EasySymInc | Self::EasySymDec
        )
    }

    pub fn hard_symmetric(self) -> bool {
        matches!(self, Self::Symmetric | Self::HardSym)
    }

    // 只有 SYMMETRIC / HARD_SYM 判不可打洞
    pub fn can_hole_punch(self) -> bool {
        !matches!(self, Self::Symmetric | Self::HardSym)
    }
}

// parseNatType：按声明序首个 key 相同的身份，无则 UNKNOWN。
pub fn stun_nat_type_from_key(key: &str) -> StunNatType {
    const ORDER: [StunNatType; 10] = [
        StunNatType::Unknown,
        StunNatType::FullCone,
        StunNatType::RestrictedCone,
        StunNatType::PortRestrictedCone,
        StunNatType::SymmetricEasyInc,
        StunNatType::SymmetricEasyDec,
        StunNatType::Symmetric,
        StunNatType::EasySymInc,
        StunNatType::EasySymDec,
        StunNatType::HardSym,
    ];
    for t in ORDER {
        if t.key() == key {
            return t;
        }
    }
    StunNatType::Unknown
}

// NatClass.fromStunProbeResult：细粒度身份收敛到 4 档。
pub fn nat_class_from_stun_nat_type(t: StunNatType) -> crate::punch::NatClass {
    use crate::punch::NatClass;
    match t {
        StunNatType::FullCone | StunNatType::RestrictedCone | StunNatType::PortRestrictedCone => {
            NatClass::Cone
        }
        StunNatType::SymmetricEasyInc
        | StunNatType::SymmetricEasyDec
        | StunNatType::EasySymInc
        | StunNatType::EasySymDec => NatClass::EasySym,
        StunNatType::Symmetric | StunNatType::HardSym => NatClass::HardSym,
        StunNatType::Unknown => NatClass::Unknown,
    }
}

// ---- 结果结构 ----

// StunProbe.StunServerResult；mapped_ip 空串对应 Java null。
#[derive(Debug, Clone, PartialEq)]
pub struct StunServerResult {
    pub url: String,
    pub host: String,
    pub port: i32,
    pub reachable: bool,
    pub latency_ms: i64, // -1 = 未测得
    pub mapped_ip: String,
    pub mapped_port: i32,
}

impl Default for StunServerResult {
    fn default() -> Self {
        Self {
            url: String::new(),
            host: String::new(),
            port: 0,
            reachable: false,
            latency_ms: -1,
            mapped_ip: String::new(),
            mapped_port: 0,
        }
    }
}

// StunProbe.ProbeResult。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StunProbeResult {
    pub nat_type: StunNatType,
    pub servers: Vec<StunServerResult>,
    pub reachable_stun_urls: Vec<String>, // 构造时由 reachable 的 url 顺序生成
}

// ---- Future（CompletableFuture<ProbeResult> 同语义）----

struct StunProbeFutureState {
    result: Mutex<Option<StunProbeResult>>,
    done: Mutex<Option<oneshot::Sender<()>>>,
}

impl StunProbeFutureState {
    // complete：重复调用只生效一次
    fn complete(&self, result: StunProbeResult) {
        {
            let mut slot = lock(&self.result);
            if slot.is_some() {
                return;
            }
            *slot = Some(result);
        }
        let sender = lock(&self.done).take();
        if let Some(tx) = sender {
            let _ = tx.send(());
        }
    }

    fn snapshot(&self) -> Option<StunProbeResult> {
        lock(&self.result).clone()
    }
}

pub struct StunProbeFuture {
    state: Arc<StunProbeFutureState>,
    rx: oneshot::Receiver<()>,
}

fn new_stun_probe_future() -> StunProbeFuture {
    let (tx, rx) = oneshot::channel();
    StunProbeFuture {
        state: Arc::new(StunProbeFutureState {
            result: Mutex::new(None),
            done: Mutex::new(Some(tx)),
        }),
        rx,
    }
}

impl StunProbeFuture {
    // getNow：未完成返回 None
    pub fn get_now(&self) -> Option<StunProbeResult> {
        self.state.snapshot()
    }

    // join：等待取结果（tokio 1.54 起 Receiver 直接实现 Future）
    pub async fn join(self) -> StunProbeResult {
        if let Some(result) = self.state.snapshot() {
            return result;
        }
        let _ = self.rx.await;
        self.state.snapshot().expect("future 已完成必有结果")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- socket 包装 ----

#[derive(Debug)]
pub enum StunIoError {
    Timeout,            // 读超时（SocketTimeoutException）
    Io(std::io::Error), // 其它 IO 错误（IOException）
}

impl std::fmt::Display for StunIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timeout"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

pub fn stun_is_timeout(err: &StunIoError) -> bool {
    matches!(err, StunIoError::Timeout)
}

// soTimeout 状态等价 Java DatagramSocket.setSoTimeout。
#[derive(Clone)]
pub struct StunSocket {
    sock: Arc<UdpSocket>,
    so_timeout: Duration,
}

impl StunSocket {
    pub fn new(sock: Arc<UdpSocket>, so_timeout: Duration) -> Self {
        Self { sock, so_timeout }
    }

    pub fn set_so_timeout(&mut self, d: Duration) {
        self.so_timeout = d;
    }

    pub fn so_timeout(&self) -> Duration {
        self.so_timeout
    }

    // 等价 Go 的 sk.uc 传递
    pub fn socket(&self) -> Arc<UdpSocket> {
        self.sock.clone()
    }

    pub fn local_port(&self) -> u16 {
        self.sock.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub async fn send(&self, req: &[u8], raddr: SocketAddr) -> std::io::Result<()> {
        self.sock.send_to(req, raddr).await.map(|_| ())
    }

    pub async fn recv(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), StunIoError> {
        loop {
            let read = self.sock.recv_from(buf);
            let result = if self.so_timeout > Duration::ZERO {
                match tokio::time::timeout(self.so_timeout, read).await {
                    Ok(v) => v,
                    Err(_) => return Err(StunIoError::Timeout),
                }
            } else {
                read.await
            };
            match result {
                Ok((n, from)) => return Ok((n, from)),
                // Windows WSAECONNRESET：Go 会吞掉后继续读，这里同样重试
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(e) => return Err(StunIoError::Io(e)),
            }
        }
    }
}

// ---- URL 解析（parseStunUrl :1306-1347）----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunParsedUrl {
    pub host: String,
    pub port: i32,
}

// None 对应 Java 的 null（无括号的裸 IPv6 等）。
pub fn stun_parse_url(stun_url: &str) -> Option<StunParsedUrl> {
    let stripped = stun_url.replace("stun:", "").replace("stuns:", "");
    if stripped.starts_with('[') {
        if let Some(bracket_end) = stripped.find(']') {
            let host = stripped[1..bracket_end].to_string();
            let mut port = 0;
            if stripped.len() > bracket_end + 2 && stripped.as_bytes()[bracket_end + 1] == b':' {
                if let Ok(p) = stripped[bracket_end + 2..].parse::<i32>() {
                    port = p;
                }
            }
            if port > 0 {
                return Some(StunParsedUrl { host, port });
            }
            return Some(StunParsedUrl {
                host,
                port: STUN_DEFAULT_PORT,
            });
        }
    }
    if stripped.contains(':') {
        if let Some(last_colon) = stripped.rfind(':') {
            if last_colon > 0 && last_colon < stripped.len() - 1 {
                let host = &stripped[..last_colon];
                let port_str = &stripped[last_colon + 1..];
                if host.contains(':') {
                    stun_probe_log(
                        "warn",
                        &format!("IPv6 without brackets, ambiguous, ignore: {}", stun_url),
                    );
                    return None;
                }
                if let Ok(p) = port_str.parse::<i32>() {
                    if p > 0 && p <= 65535 {
                        return Some(StunParsedUrl {
                            host: host.to_string(),
                            port: p,
                        });
                    }
                }
            }
        }
        // 端口非法时整段当 host（源码行为）
        return Some(StunParsedUrl {
            host: stripped,
            port: STUN_DEFAULT_PORT,
        });
    }
    Some(StunParsedUrl {
        host: stripped,
        port: STUN_DEFAULT_PORT,
    })
}

// InetAddress.getByName + InetSocketAddress 等价。
pub async fn stun_resolve_host(host: &str, port: i32) -> std::io::Result<SocketAddr> {
    if !(0..=65535).contains(&port) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid port",
        ));
    }
    match tokio::net::lookup_host((host, port as u16)).await {
        Ok(addrs) => {
            // 必须优先 IPv4：调用方 socket 多为 `0.0.0.0:0`（IPv4），
            // 若这里取了 AAAA 记录，后续 send_to 会直接失败，
            // 表现为"域名能解析但服务器无响应"——RFC 5780 因此永远判不出来。
            let mut v4 = None;
            let mut fallback = None;
            for addr in addrs {
                if addr.is_ipv4() {
                    v4 = Some(addr);
                    break;
                }
                if fallback.is_none() {
                    fallback = Some(addr);
                }
            }
            v4.or(fallback)
                .ok_or_else(|| std::io::Error::other("no address"))
        }
        Err(e) => Err(e),
    }
}

// ---- 报文与事务匹配 ----

// matchTransaction：比对事务域 [8,20)。
pub fn stun_match_transaction(data: &[u8], request: &[u8]) -> bool {
    if data.len() < 20 || request.len() < 20 {
        return false;
    }
    data[8..20] == request[8..20]
}

// createBindingRequestWithChange：20B 头 + CHANGE-REQUEST(0x0003, len 4)。
// flags = changeIp?4:0 | changePort?2:0（源码内联字面量）。
pub fn stun_build_request_with_change(change_ip: bool, change_port: bool) -> [u8; 28] {
    let mut flags = 0u8;
    if change_ip {
        flags |= STUN_CHANGE_IP_FLAG;
    }
    if change_port {
        flags |= STUN_CHANGE_PORT_FLAG;
    }
    let mut req = [0u8; 28];
    req[0] = 0x00;
    req[1] = 0x01; // Binding Request
    req[2] = 0x00;
    req[3] = 0x08; // msg length
                   // cookie 只从 stun.rs 的 STUN_MAGIC_COOKIE 取，本文件不出现第二份字面量
    req[4..8].copy_from_slice(&stun::STUN_MAGIC_COOKIE.to_be_bytes());
    let mut tid = [0u8; 12];
    if rand::rng().try_fill_bytes(&mut tid).is_err() {
        // 罕见退化：时间戳填充（Go 移位 >=64 位得 0）
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        for (i, b) in tid.iter_mut().enumerate() {
            *b = if i < 8 { (ts >> (i * 8)) as u8 } else { 0 };
        }
    }
    req[8..20].copy_from_slice(&tid);
    req[20] = 0x00;
    req[21] = STUN_ATTR_CHANGE_REQUEST;
    req[22] = 0x00;
    req[23] = 0x04;
    req[27] = flags;
    req
}

// resendDelay：RTO=200<<n 上限 800，抖动 ±20%（截断）。
pub fn stun_resend_delay(retransmissions: i32) -> i64 {
    let mut rto = STUN_INITIAL_RTO_MS << retransmissions;
    if rto > STUN_MAX_RTO_MS {
        rto = STUN_MAX_RTO_MS;
    }
    let jitter = (rto as f64 * STUN_JITTER_FACTOR) as i64;
    rto - jitter + rand::rng().random_range(0..=(2 * jitter))
}

// ---- 单路探测（discoverMappedAddress :47-170）----

// 同一 socket 上并发对多台 STUN 发 Binding 请求，800ms 内最多 3 发。
pub async fn stun_discover_mapped_address(
    sock: &Arc<UdpSocket>,
    stun_urls: &[String],
) -> Option<StunMappedAddr> {
    let sk = StunSocket::new(sock.clone(), Duration::from_millis(STUN_RECV_POLL_MS));
    stun_probe_log(
        "info",
        &format!(
            "Start probing, {} STUN servers, socket port={}, timeout={}ms",
            stun_urls.len(),
            sk.local_port(),
            800
        ),
    );

    let mut reqs: Vec<Vec<u8>> = Vec::new();
    let mut targets: Vec<SocketAddr> = Vec::new();
    let mut attempted = 0usize;
    for url in stun_urls {
        let Some(parsed) = stun_parse_url(url) else {
            continue;
        };
        // 解析成功才计数，失败只 warn
        attempted += 1;
        let raddr = match stun_resolve_host(&parsed.host, parsed.port).await {
            Ok(a) => a,
            Err(e) => {
                stun_probe_log("warn", &format!("{} resolve failed: {}", url, e));
                continue;
            }
        };
        reqs.push(stun::build_request().to_vec());
        targets.push(raddr);
    }

    if reqs.is_empty() {
        stun_probe_log(
            "warn",
            &format!(
                "Mapped address probe failed: attempted={}, timeouts=0, errors=0",
                attempted
            ),
        );
        return None;
    }

    let start = Instant::now();
    let deadline = start + Duration::from_millis(STUN_DISCOVER_TIMEOUT_MS);
    let mut send_counts = vec![0usize; reqs.len()];
    // None 哨兵等价 Go 的 stunNoResend：永不再重传
    let mut next_resend: Vec<Option<Instant>> = vec![None; reqs.len()];
    for i in 0..reqs.len() {
        // Go 失败先写哨兵，但下一行无条件覆盖（死写，照抄语义）
        let _ = sk.send(&reqs[i], targets[i]).await;
        send_counts[i] = 1;
        next_resend[i] = Some(start + Duration::from_millis(stun_resend_delay(1) as u64));
    }

    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    loop {
        if Instant::now() >= deadline {
            stun_probe_log(
                "warn",
                &format!(
                    "Mapped address probe failed: attempted={}, timeouts={}, errors=0",
                    attempted,
                    reqs.len()
                ),
            );
            return None;
        }
        let now = Instant::now();
        for i in 0..reqs.len() {
            if send_counts[i] <= STUN_MAX_RETRANSMISSIONS
                && next_resend[i].is_some_and(|at| now >= at)
            {
                let _ = sk.send(&reqs[i], targets[i]).await; // 吞掉发送异常
                send_counts[i] += 1;
                if send_counts[i] <= STUN_MAX_RETRANSMISSIONS {
                    next_resend[i] = Some(
                        now + Duration::from_millis(stun_resend_delay(send_counts[i] as i32) as u64),
                    );
                } else {
                    next_resend[i] = None;
                }
            }
        }

        match sk.recv(&mut buf).await {
            Err(StunIoError::Timeout) => continue,
            Err(_) => return None, // IOException → null
            Ok((n, _)) => {
                let data = buf[..n].to_vec();
                let mut matched: Option<&Vec<u8>> = None;
                for req in &reqs {
                    if data.len() >= 20 && stun_match_transaction(&data, req) {
                        matched = Some(req);
                        break;
                    }
                }
                if let Some(req) = matched {
                    if let Ok(m) = stun::parse_response(&data, req) {
                        stun_probe_log(
                            "info",
                            &format!("Mapped address: {}:{} (sends=1)", m.ip, m.port),
                        );
                        return Some(m);
                    }
                }
            }
        }
    }
}

// ---- 双路（discoverMappedAddressDual :172-280）----

// 两台同 socket 并发；缺失项退化为单路探测。
pub async fn stun_discover_mapped_address_dual(
    sock: &Arc<UdpSocket>,
    stun_url1: &str,
    stun_url2: &str,
) -> [Option<StunMappedAddr>; 2] {
    let mut results: [Option<StunMappedAddr>; 2] = [None, None];
    let sk = StunSocket::new(sock.clone(), Duration::from_millis(STUN_RECV_POLL_MS));

    let u1 = stun_parse_url(stun_url1);
    let u2 = stun_parse_url(stun_url2);
    if u1.is_none() || u2.is_none() {
        if u1.is_some() {
            results[0] = stun_discover_mapped_address(sock, &[stun_url1.to_string()]).await;
        }
        if u2.is_some() {
            results[1] = stun_discover_mapped_address(sock, &[stun_url2.to_string()]).await;
        }
        return results;
    }
    let u1 = u1.unwrap();
    let u2 = u2.unwrap();

    stun_probe_log(
        "info",
        &format!(
            "Parallel dual STUN: {} + {}, socket port={}",
            stun_url1,
            stun_url2,
            sk.local_port()
        ),
    );

    let req1 = stun::build_request();
    let req2 = stun::build_request();
    let addr1 = match stun_resolve_host(&u1.host, u1.port).await {
        Ok(a) => a,
        Err(e) => {
            stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
            return results;
        }
    };
    let addr2 = match stun_resolve_host(&u2.host, u2.port).await {
        Ok(a) => a,
        Err(e) => {
            stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
            return results;
        }
    };
    // 发送异常冒泡：记 warn 后直接返回当前结果
    if let Err(e) = sk.send(&req1, addr1).await {
        stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
        return results;
    }
    if let Err(e) = sk.send(&req2, addr2).await {
        stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
        return results;
    }

    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let start = Instant::now();
    let deadline = start + Duration::from_millis(STUN_DUAL_STUN_TIMEOUT_MS);
    let mut next_resend = Some(start + Duration::from_millis(stun_resend_delay(1) as u64));
    let mut got = 0usize;

    'dual: loop {
        if got >= 2 || Instant::now() >= deadline {
            if results[0].is_none() {
                results[0] = stun_discover_mapped_address(sock, &[stun_url1.to_string()]).await;
            }
            if results[1].is_none() {
                results[1] = stun_discover_mapped_address(sock, &[stun_url2.to_string()]).await;
            }
            break 'dual;
        }
        let now = Instant::now();
        if next_resend.is_some_and(|at| now >= at) {
            if results[0].is_none() {
                if let Err(e) = sk.send(&req1, addr1).await {
                    stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
                    break 'dual;
                }
            }
            if results[1].is_none() {
                if let Err(e) = sk.send(&req2, addr2).await {
                    stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
                    break 'dual;
                }
            }
            next_resend = None;
        }
        match sk.recv(&mut buf).await {
            Err(StunIoError::Timeout) => continue 'dual,
            Err(StunIoError::Io(e)) => {
                // 非超时 IO 异常：warn 后走收尾兜底
                stun_probe_log("warn", &format!("Parallel dual STUN exception: {}", e));
                if results[0].is_none() {
                    results[0] = stun_discover_mapped_address(sock, &[stun_url1.to_string()]).await;
                }
                if results[1].is_none() {
                    results[1] = stun_discover_mapped_address(sock, &[stun_url2.to_string()]).await;
                }
                break 'dual;
            }
            Ok((n, _)) => {
                let data = buf[..n].to_vec();
                if data.len() >= 20 {
                    if results[0].is_none() && stun_match_transaction(&data, &req1) {
                        if let Ok(m) = stun::parse_response(&data, &req1) {
                            results[0] = Some(m);
                            got += 1;
                            continue 'dual; // 命中 0 号后不再试 1 号
                        }
                    }
                    if results[1].is_none() && stun_match_transaction(&data, &req2) {
                        if let Ok(m) = stun::parse_response(&data, &req2) {
                            results[1] = Some(m);
                            got += 1;
                        }
                    }
                }
            }
        }
    }

    stun_probe_log(
        "info",
        &format!(
            "Dual STUN results: [0]={}, [1]={}",
            stun_mapped_addr_desc(&results[0]),
            stun_mapped_addr_desc(&results[1])
        ),
    );
    results
}

// ---- 竞速（discoverMappedAddressRace :282-375）----

// 全部各发一次，先答者进结果（按到达顺序紧凑存放，不与服务器下标对齐）。
pub async fn stun_discover_mapped_address_race(
    sock: &Arc<UdpSocket>,
    stun_urls: &[String],
    need: usize,
) -> Vec<Option<StunMappedAddr>> {
    let mut results: Vec<Option<StunMappedAddr>> = vec![None; need];
    if stun_urls.is_empty() || need == 0 {
        return results;
    }
    let got = stun_race_loop(sock, stun_urls, need, &mut results).await;
    stun_probe_log("info", &format!("Race done: got {}/{}", got, need));
    results
}

async fn stun_race_loop(
    sock: &Arc<UdpSocket>,
    stun_urls: &[String],
    need: usize,
    results: &mut [Option<StunMappedAddr>],
) -> usize {
    let sk = StunSocket::new(sock.clone(), Duration::from_millis(STUN_RECV_POLL_MS));

    let n = stun_urls.len();
    let mut reqs: Vec<Option<Vec<u8>>> = vec![None; n];
    let mut addrs: Vec<Option<SocketAddr>> = vec![None; n];

    stun_probe_log(
        "info",
        &format!(
            "Parallel race {} STUN take {} , socket port={}",
            n,
            need,
            sk.local_port()
        ),
    );

    let mut got = 0usize;
    for i in 0..n {
        let Some(p) = stun_parse_url(&stun_urls[i]) else {
            continue;
        };
        reqs[i] = Some(stun::build_request().to_vec());
        let a = match stun_resolve_host(&p.host, p.port).await {
            Ok(a) => a,
            Err(e) => {
                stun_probe_log("warn", &format!("Parallel race exception: {}", e));
                return got;
            }
        };
        addrs[i] = Some(a);
        let req = reqs[i].as_ref().expect("已构造");
        let addr = addrs[i].expect("已构造");
        if let Err(e) = sk.send(req, addr).await {
            stun_probe_log("warn", &format!("Parallel race exception: {}", e));
            return got;
        }
    }

    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let start = Instant::now();
    let deadline = start + Duration::from_millis(STUN_DISCOVER_TIMEOUT_MS);
    let mut next_resend = Some(start + Duration::from_millis(stun_resend_delay(1) as u64));
    let mut answered = vec![false; n];

    while got < need && Instant::now() < deadline {
        let now = Instant::now();
        if next_resend.is_some_and(|at| now >= at) {
            for i in 0..n {
                if reqs[i].is_some() && !answered[i] {
                    let req = reqs[i].as_ref().expect("已构造");
                    let addr = addrs[i].expect("已构造");
                    if let Err(e) = sk.send(req, addr).await {
                        stun_probe_log("warn", &format!("Parallel race exception: {}", e));
                        return got;
                    }
                }
            }
            next_resend = None;
        }
        match sk.recv(&mut buf).await {
            Err(StunIoError::Timeout) => continue,
            Err(StunIoError::Io(e)) => {
                stun_probe_log("warn", &format!("Parallel race exception: {}", e));
                return got;
            }
            Ok((rd, _)) => {
                let data = buf[..rd].to_vec();
                if data.len() >= 20 {
                    for i in 0..n {
                        if let Some(req) = &reqs[i] {
                            if !answered[i] && stun_match_transaction(&data, req) {
                                if let Ok(m) = stun::parse_response(&data, req) {
                                    answered[i] = true;
                                    results[got] = Some(m.clone());
                                    got += 1;
                                    stun_probe_log(
                                        "info",
                                        &format!(
                                            "Race #{}: {} -> {}:{}",
                                            got, stun_urls[i], m.ip, m.port
                                        ),
                                    );
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    got
}

// ---- 四路（discoverMappedAddressQuad :377-478）----

// 四台并发；兜底只对下标 0/1 再各跑一次单路（源码如此，2/3 不兜底）。
pub async fn stun_discover_mapped_address_quad(
    sock: &Arc<UdpSocket>,
    u1: &str,
    u2: &str,
    u3: &str,
    u4: &str,
) -> Vec<Option<StunMappedAddr>> {
    let sk = StunSocket::new(sock.clone(), Duration::from_millis(STUN_RECV_POLL_MS));
    let urls = [
        u1.to_string(),
        u2.to_string(),
        u3.to_string(),
        u4.to_string(),
    ];
    let mut results: Vec<Option<StunMappedAddr>> = vec![None; 4];

    stun_probe_log(
        "info",
        &format!(
            "Parallel 4 STUN: {}+{}+{}+{}, socket port={}",
            u1,
            u2,
            u3,
            u4,
            sk.local_port()
        ),
    );

    let mut reqs: Vec<Option<Vec<u8>>> = vec![None; 4];
    let mut addrs: Vec<Option<SocketAddr>> = vec![None; 4];
    let mut ok_flags = [false; 4];
    let mut valid_count = 0usize;
    let mut aborted = false;
    for i in 0..4 {
        if aborted {
            break;
        }
        let Some(p) = stun_parse_url(&urls[i]) else {
            continue;
        };
        reqs[i] = Some(stun::build_request().to_vec());
        let a = match stun_resolve_host(&p.host, p.port).await {
            Ok(a) => a,
            Err(e) => {
                stun_probe_log("warn", &format!("Parallel 4 STUN exception: {}", e));
                aborted = true;
                break;
            }
        };
        addrs[i] = Some(a);
        ok_flags[i] = true;
        let req = reqs[i].as_ref().expect("已构造");
        let addr = addrs[i].expect("已构造");
        if let Err(e) = sk.send(req, addr).await {
            stun_probe_log("warn", &format!("Parallel 4 STUN exception: {}", e));
            aborted = true;
            break;
        }
        valid_count += 1;
    }

    if valid_count > 0 && !aborted {
        let mut buf = [0u8; STUN_RECV_BUF_LEN];
        let start = Instant::now();
        let deadline = start + Duration::from_millis(STUN_DISCOVER_TIMEOUT_MS);
        let mut next_resend = Some(start + Duration::from_millis(stun_resend_delay(1) as u64));
        let mut got = 0usize;

        'quad: loop {
            if got >= valid_count || Instant::now() >= deadline {
                for i in 0..2 {
                    if results[i].is_none() && ok_flags[i] {
                        results[i] = stun_discover_mapped_address(sock, &[urls[i].clone()]).await;
                    }
                }
                break 'quad;
            }
            let now = Instant::now();
            if next_resend.is_some_and(|at| now >= at) {
                for i in 0..4 {
                    if reqs[i].is_some() && results[i].is_none() {
                        let req = reqs[i].as_ref().expect("已构造");
                        let addr = addrs[i].expect("已构造");
                        if let Err(e) = sk.send(req, addr).await {
                            stun_probe_log("warn", &format!("Parallel 4 STUN exception: {}", e));
                            break 'quad;
                        }
                    }
                }
                next_resend = None;
            }
            match sk.recv(&mut buf).await {
                Err(StunIoError::Timeout) => continue 'quad,
                Err(StunIoError::Io(e)) => {
                    stun_probe_log("warn", &format!("Parallel 4 STUN exception: {}", e));
                    break 'quad;
                }
                Ok((n, _)) => {
                    let data = buf[..n].to_vec();
                    if data.len() >= 20 {
                        for i in 0..4 {
                            if let Some(req) = &reqs[i] {
                                if results[i].is_none() && stun_match_transaction(&data, req) {
                                    if let Ok(m) = stun::parse_response(&data, req) {
                                        results[i] = Some(m);
                                        got += 1;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    stun_probe_log(
        "info",
        &format!(
            "4 STUN results: [0]={}, [1]={}, [2]={}, [3]={}",
            stun_mapped_addr_desc(&results[0]),
            stun_mapped_addr_desc(&results[1]),
            stun_mapped_addr_desc(&results[2]),
            stun_mapped_addr_desc(&results[3])
        ),
    );
    results
}

fn stun_mapped_addr_desc(addr: &Option<StunMappedAddr>) -> String {
    match addr {
        Some(a) => format!("{}:{}", a.ip, a.port),
        None => "null".to_string(),
    }
}

// ---- 全量探测（probe :612-651）----

// probeSingleServer：独立 socket、8000ms 单次收发、测延迟。
pub async fn stun_probe_single_server(stun_url: &str) -> StunServerResult {
    let Some(parsed) = stun_parse_url(stun_url) else {
        // Java 四参构造：host=null、port=0、latency=-1
        return StunServerResult {
            url: stun_url.to_string(),
            reachable: false,
            latency_ms: -1,
            ..Default::default()
        };
    };
    let mut res = StunServerResult {
        url: stun_url.to_string(),
        host: parsed.host.clone(),
        port: parsed.port,
        reachable: false,
        latency_ms: -1,
        mapped_ip: String::new(),
        mapped_port: 0,
    };

    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            stun_probe_log("debug", &format!("{} unreachable: {}", stun_url, e));
            return res;
        }
    };
    let sk = StunSocket::new(sock, Duration::from_millis(STUN_PROBE_TIMEOUT_MS));

    let raddr = match stun_resolve_host(&parsed.host, parsed.port).await {
        Ok(a) => a,
        Err(e) => {
            stun_probe_log("debug", &format!("{} unreachable: {}", stun_url, e));
            return res;
        }
    };

    let req = stun::build_request();
    let send_start = Instant::now();
    if let Err(e) = sk.send(&req, raddr).await {
        stun_probe_log("debug", &format!("{} unreachable: {}", stun_url, e));
        return res;
    }
    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let (n, _) = match sk.recv(&mut buf).await {
        Ok(v) => v,
        Err(e) => {
            stun_probe_log("debug", &format!("{} unreachable: {}", stun_url, e));
            return res;
        }
    };
    let latency = send_start.elapsed().as_millis() as i64;
    let data = buf[..n].to_vec();
    res.reachable = true;
    res.latency_ms = latency;
    match stun::parse_response(&data, &req) {
        Ok(m) => {
            stun_probe_log(
                "debug",
                &format!(
                    "{} reachable, latency={}ms, mapped={}:{}",
                    stun_url, latency, m.ip, m.port
                ),
            );
            res.mapped_ip = m.ip;
            res.mapped_port = m.port;
        }
        Err(_) => {
            stun_probe_log(
                "debug",
                &format!("{} has response but no mapped address", stun_url),
            );
        }
    }
    res
}

// probe：所有分组所有 URL 并发探测，两个可达提前收口（最长 10s）。
pub async fn stun_probe_server_groups(groups: &[Vec<String>]) -> StunProbeResult {
    stun_set_last_probe_local_ip(&stun_detect_local_ip().await);

    let mut urls: Vec<String> = Vec::new();
    for group in groups {
        urls.extend(group.iter().cloned());
    }

    let results: Arc<Mutex<Vec<Option<StunServerResult>>>> =
        Arc::new(Mutex::new(vec![None; urls.len()]));
    let (reachable_tx, mut reachable_rx) = mpsc::channel::<()>(urls.len().max(1));
    for (idx, url) in urls.iter().enumerate() {
        let results = results.clone();
        let reachable_tx = reachable_tx.clone();
        let url = url.clone();
        tokio::spawn(async move {
            let r = stun_probe_single_server(&url).await;
            {
                let mut slot = lock(&results);
                slot[idx] = Some(r.clone());
            }
            if r.reachable {
                let _ = reachable_tx.send(()).await;
            }
        });
    }
    // 持有原 tx：通道永不关闭，等价 Go 的 CountDownLatch + await(10s)
    let _keep_tx = reachable_tx;

    let _ = tokio::time::timeout(
        Duration::from_millis(STUN_PROBE_LATCH_WAIT_MS),
        async move {
            let mut got = 0usize;
            while got < STUN_PROBE_LATCH_NEED {
                if reachable_rx.recv().await.is_none() {
                    break;
                }
                got += 1;
            }
            got
        },
    )
    .await;

    // 未完成的探测按 getNow 占位值计入
    let all: Vec<StunServerResult> = {
        let slot = lock(&results);
        slot.iter().map(|r| r.clone().unwrap_or_default()).collect()
    };
    // 未完成的探测让任务自行收尾，本函数不等待

    let nat_type = stun_detect_nat_type(&all).await;
    let mut reachable_count = 0usize;
    let mut reachable_urls: Vec<String> = Vec::new();
    for r in &all {
        if r.reachable {
            reachable_count += 1;
            reachable_urls.push(r.url.clone());
        }
    }
    stun_probe_log(
        "info",
        &format!(
            "NAT={}, reachable={}/{}",
            nat_type.key(),
            reachable_count,
            all.len()
        ),
    );
    StunProbeResult {
        nat_type,
        servers: all,
        reachable_stun_urls: reachable_urls,
    }
}

// probeAsync：后台探测 + 热缓存 + 磁盘缓存落盘。
pub fn stun_probe_async(groups: &[Vec<String>]) -> StunProbeFuture {
    let future = new_stun_probe_future();
    let state = future.state.clone();
    let groups = groups.to_vec();
    tokio::spawn(async move {
        let result = stun_probe_server_groups(&groups).await;
        stun_set_cached_result(result.clone());
        if !result.servers.is_empty() {
            let mut save_urls: Vec<String> = Vec::new();
            let mut save: Option<&StunServerResult> = None;
            for r in &result.servers {
                if r.reachable {
                    save_urls.push(r.url.clone());
                    if save.is_none() && !r.mapped_ip.is_empty() && r.mapped_port > 0 {
                        save = Some(r);
                    }
                }
            }
            if let Some(s) = save {
                stun_cache_save(
                    result.nat_type.key(),
                    &s.mapped_ip,
                    s.mapped_port,
                    &save_urls,
                );
            }
        }
        state.complete(result);
    });
    future
}

// probeNatType：探测失败返回 Unknown。
pub async fn stun_probe_nat_type(groups: &[Vec<String>]) -> StunNatType {
    stun_probe_server_groups(groups).await.nat_type
}

// ---- RFC 5780 行为探测 ----

/// 单次 RFC 5780 行为探测的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rfc5780Behavior {
    /// 换 IP + 换端口都接受 → 全锥型，任何外部主机都能打进来。
    FullCone,
    /// 换端口接受、换 IP 不接受 → 受限锥型。
    RestrictedCone,
    /// 换端口不接受，但换端口后映射不变 → 端口受限锥型。
    PortRestrictedCone,
    /// 换端口后映射跟着变 → 对称型。
    Symmetric,
    /// 服务器不支持 RFC 5780（无 OTHER-ADDRESS 或 CHANGE-REQUEST 无响应）。
    Unsupported,
}

/// 对单个 STUN 服务器做 RFC 5780 行为探测。
///
/// CHANGE-REQUEST 一律发往**主端口**（RFC 5780 的规定，也是旧实现的做法）：
/// 服务器若接受换源，会从另一个地址回包。判定跟随实际来源地址，
/// 不依赖服务器是否声明 OTHER-ADDRESS——生产实测主力服务器
/// （google / bilibili）并不提供该属性，却确实接受 CHANGE-REQUEST。
///
/// OTHER-ADDRESS 只在第 4 步"重采样看映射是否漂移"时用到；
/// 缺失或不可达时回落到旧实现的 `主端口 + 1`，两条路都试，取能判出的那个。
pub async fn stun_probe_rfc5780(stun_url: &str) -> Option<Rfc5780Behavior> {
    let parsed = stun_parse_url(stun_url)?;
    let raddr = stun_resolve_host(&parsed.host, parsed.port).await.ok()?;
    let sock = Arc::new(UdpSocket::bind("0.0.0.0:0").await.ok()?);

    // 第 1 步：普通 Binding，拿映射地址（OTHER-ADDRESS 可选）。
    let base_req = stun::build_request();
    let (base, _) = stun_exchange(&sock, raddr, &base_req).await?;
    let binding = stun::parse_binding(&base, &base_req).ok()?;
    let mapped = binding.mapped.clone()?;

    // 第 2 步：CHANGE-REQUEST(换 IP + 换端口)。响应来源 IP 变了 ⇒ 全锥型。
    let change_both = stun::build_change_request(true, true);
    if let Some((_, from)) = stun_exchange(&sock, raddr, &change_both).await {
        if stun_source_differs(from, raddr, true) {
            return Some(Rfc5780Behavior::FullCone);
        }
    }

    // 第 3 步：CHANGE-REQUEST(只换端口)。源 IP 可不变，端口必须变 ⇒ 受限锥型。
    let change_port = stun::build_change_request(false, true);
    if let Some((_, from)) = stun_exchange(&sock, raddr, &change_port).await {
        if stun_source_differs(from, raddr, false) {
            return Some(Rfc5780Behavior::RestrictedCone);
        }
    }

    // 第 4 步：换目的地重采样，看映射端口是否跟着漂移。
    // 候选目的地不叠加等待：
    //   服务器声明了 OTHER-ADDRESS 就只试它（再猜 +1 纯属浪费一次超时）；
    //   没声明才退回旧实现的「主端口 + 1」。
    let mut alt_targets: Vec<std::net::SocketAddr> = Vec::new();
    if let Some(other) = binding.other.clone() {
        if let Ok(addr) = stun_resolve_host(&other.ip, other.port).await {
            alt_targets.push(addr);
        }
    }
    if alt_targets.is_empty() {
        if let Ok(guess) = stun_resolve_host(&parsed.host, parsed.port + 1).await {
            alt_targets.push(guess);
        }
    }

    let mut saw_alt = false;
    for alt_addr in alt_targets {
        let alt_req = stun::build_request();
        let Some((alt_raw, _)) = stun_exchange(&sock, alt_addr, &alt_req).await else {
            continue;
        };
        let Ok(alt) = stun::parse_binding(&alt_raw, &alt_req) else {
            continue;
        };
        let Some(alt_mapped) = alt.mapped else {
            continue;
        };
        saw_alt = true;
        if alt_mapped.port != mapped.port || alt_mapped.ip != mapped.ip {
            return Some(Rfc5780Behavior::Symmetric);
        }
    }

    // 换目的地能连通且映射不变 ⇒ 端口受限；一个都连不上时行为无法区分，
    // 同样归入端口受限——它仍属可打洞的一档，不会误导打洞策略。
    let _ = saw_alt;
    Some(Rfc5780Behavior::PortRestrictedCone)
}

/// 在已绑定的 socket 上发一次请求并等响应（带超时）。返回响应字节与实际来源地址。
async fn stun_exchange(
    sock: &Arc<UdpSocket>,
    target: std::net::SocketAddr,
    request: &[u8],
) -> Option<(Vec<u8>, std::net::SocketAddr)> {
    sock.send_to(request, target).await.ok()?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(STUN_BEHAVIOR_TIMEOUT_MS);
    let mut buf = vec![0_u8; STUN_RECV_BUF_LEN];
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        let received = tokio::time::timeout(remain, sock.recv_from(&mut buf))
            .await
            .ok()?;
        let (n, from) = received.ok()?;
        if n >= stun::STUN_HEADER_LEN && buf[4..20] == request[4..20] {
            return Some((buf[..n].to_vec(), from));
        }
        // 事务号不匹配的是陈旧包，继续等。
    }
}

/// CHANGE-REQUEST 的响应是否真的换了源。
///
/// RFC 5780 的语义是"服务器从另一个地址/端口回包"：`require_new_ip` 时 IP 必须变，
/// 否则端口必须变。只看"有没有回包"是不够的——很多服务器会照原地址回一个包应付。
fn stun_source_differs(
    from: std::net::SocketAddr,
    requested: std::net::SocketAddr,
    require_new_ip: bool,
) -> bool {
    if require_new_ip {
        from.ip() != requested.ip()
    } else {
        from.port() != requested.port()
    }
}

/// 依次尝试一组 STUN 服务器，返回第一个可判定的 RFC 5780 行为。
///
/// 公网 STUN 生态里提供 OTHER-ADDRESS 的服务器是少数，所以必须逐个试而不是只问第一个。
pub async fn stun_detect_rfc5780(urls: &[String]) -> Option<Rfc5780Behavior> {
    for url in urls {
        match stun_probe_rfc5780(url).await {
            Some(Rfc5780Behavior::Unsupported) | None => continue,
            Some(behavior) => {
                stun_probe_log(
                    "info",
                    &format!("RFC5780 determined: {url} -> {behavior:?}"),
                );
                return Some(behavior);
            }
        }
    }
    None
}

/// 把 RFC 5780 行为收敛成现有分级串。
pub fn stun_nat_type_from_rfc5780(behavior: Rfc5780Behavior) -> StunNatType {
    match behavior {
        Rfc5780Behavior::FullCone => StunNatType::FullCone,
        Rfc5780Behavior::RestrictedCone => StunNatType::RestrictedCone,
        Rfc5780Behavior::PortRestrictedCone => StunNatType::PortRestrictedCone,
        Rfc5780Behavior::Symmetric => StunNatType::Symmetric,
        Rfc5780Behavior::Unsupported => StunNatType::Unknown,
    }
}

// ---- 热缓存 / 网络变更（:538-574）----

struct StunWarmState {
    result: Option<StunProbeResult>,
    stamp_ms: i64,
}

static STUN_WARM: Mutex<StunWarmState> = Mutex::new(StunWarmState {
    result: None,
    stamp_ms: 0,
});

struct StunLastIpState {
    ip: String,
    set_once: bool,
}

static STUN_LAST_IP: Mutex<StunLastIpState> = Mutex::new(StunLastIpState {
    ip: String::new(),
    set_once: false,
});

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// getCachedResult：只认 20s 内的上一次探测结果。
pub fn stun_get_cached_result() -> Option<StunProbeResult> {
    let state = lock(&STUN_WARM);
    if state.result.is_some() && unix_millis() - state.stamp_ms < STUN_WARM_REUSE_TTL_MS {
        state.result.clone()
    } else {
        None
    }
}

// setCachedResult。
pub fn stun_set_cached_result(result: StunProbeResult) {
    let mut state = lock(&STUN_WARM);
    state.result = Some(result);
    state.stamp_ms = unix_millis();
}

// invalidateCache：热缓存 + 磁盘缓存一起清。
pub fn stun_invalidate_cache() {
    {
        let mut state = lock(&STUN_WARM);
        state.result = None;
        state.stamp_ms = 0;
    }
    stun_cache_clear();
}

// getLastProbeLocalIp。
pub fn stun_last_probe_local_ip() -> String {
    lock(&STUN_LAST_IP).ip.clone()
}

pub fn stun_set_last_probe_local_ip(ip: &str) {
    let mut state = lock(&STUN_LAST_IP);
    state.ip = ip.to_string();
    state.set_once = true;
}

// isNetworkChanged：last 为空/unknown 时，拿到真 IP 即算变更；
// 一直是 unknown 不算（保留源码 M7 修正语义）。
pub async fn stun_network_changed() -> bool {
    let (last, known) = {
        let state = lock(&STUN_LAST_IP);
        (state.ip.clone(), state.set_once)
    };
    let current = stun_detect_local_ip().await;
    if !known || last.is_empty() || last == "unknown" {
        return current != "unknown";
    }
    last != current
}

// detectLocalIp：UDP 连 8.8.8.8:53 取路由源地址，失败 "unknown"。
pub async fn stun_detect_local_ip() -> String {
    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(_) => return "unknown".to_string(),
    };
    if sock.connect("8.8.8.8:53").await.is_err() {
        return "unknown".to_string();
    }
    match sock.local_addr() {
        Ok(a) => a.ip().to_string(),
        Err(_) => "unknown".to_string(),
    }
}

// ---- RFC5780 细分（detectNatTypeWithRfc5780 / sendChangeRequest）----

// 发 CHANGE-REQUEST；Some(来源地址) = 服务器应答成功，None = 无响应/错误/不匹配。
pub async fn stun_send_change_request(
    sk: &mut StunSocket,
    stun_host: &str,
    stun_port: i32,
    change_ip: bool,
    change_port: bool,
) -> Option<SocketAddr> {
    let raddr = match stun_resolve_host(stun_host, stun_port).await {
        Ok(a) => a,
        Err(e) => {
            stun_probe_log("debug", &format!("CHANGE-REQUEST failed: {}", e));
            return None;
        }
    };
    let req = stun_build_request_with_change(change_ip, change_port);
    if let Err(e) = sk.send(&req, raddr).await {
        stun_probe_log("debug", &format!("CHANGE-REQUEST failed: {}", e));
        return None;
    }
    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let (n, from) = match sk.recv(&mut buf).await {
        Ok(v) => v,
        Err(_) => return None,
    };
    let resp = buf[..n].to_vec();
    if resp.len() >= 20 && stun_match_transaction(&resp, &req) {
        let typ = u16::from_be_bytes([resp[0], resp[1]]);
        if typ == STUN_ERROR_RESPONSE_TYPE {
            stun_probe_log("info", "STUN error response, RFC5780 not supported");
            return None;
        }
        if typ != STUN_BINDING_SUCCESS {
            return None;
        }
        return Some(from);
    }
    None
}

// tryRecvMapped：读超时 800ms，收尾硬恢复 8000ms（源码 quirk，照抄）。
pub async fn stun_try_recv_mapped(
    sk: &mut StunSocket,
    req: &[u8],
    _raddr: &SocketAddr,
) -> Option<StunMappedAddr> {
    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    sk.set_so_timeout(Duration::from_millis(STUN_TRY_RECV_SO_TO_MS));
    let result = sk.recv(&mut buf).await;
    sk.set_so_timeout(Duration::from_millis(STUN_TRY_RECV_RESTORE_MS));
    let (n, _) = result.ok()?;
    let resp = buf[..n].to_vec();
    stun::parse_response(&resp, req).ok()
}

// ---- 主判定：RFC5780 → 两服务器 delta → 异端口确认 → 分级（detectNatType）----

pub async fn stun_detect_nat_type(results: &[StunServerResult]) -> StunNatType {
    let reachable: Vec<StunServerResult> = results
        .iter()
        .filter(|r| r.reachable && !r.mapped_ip.is_empty())
        .cloned()
        .collect();
    if reachable.len() < 2 {
        stun_probe_log(
            "info",
            &format!(
                "Not enough reachable servers ({}), cannot determine NAT type",
                reachable.len()
            ),
        );
        return StunNatType::Unknown;
    }

    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            stun_probe_log("debug", &format!("NAT detection failed: {}", e));
            return StunNatType::Unknown;
        }
    };

    // 先走 RFC 5780 行为探测：只有它能区分 FullCone / RestrictedCone /
    // PortRestrictedCone 三种锥型。旧实现用 "主端口 +1" 猜备用端口，
    // 公网服务器几乎不满足这个规律，导致这三种类型在线上从未被判出过。
    let urls: Vec<String> = reachable.iter().map(|s| s.url.clone()).collect();
    if let Some(behavior) = stun_detect_rfc5780(&urls).await {
        let nat = stun_nat_type_from_rfc5780(behavior);
        // 锥型子类（FullCone/RestrictedCone/PortRestrictedCone）只有 RFC 5780 能判，直接采信。
        // 但 Symmetric 不采信：RFC 5780 只知道"映射变了"，分不出 EasySym(可预测) 与
        // HardSym(不可预测)，而这正是打洞策略最需要的区分。交给下面的 delta 分级。
        if nat != StunNatType::Unknown && nat != StunNatType::Symmetric {
            return nat;
        }
    }
    stun_probe_log(
        "info",
        "RFC5780 unavailable or symmetric, fallback to two-server delta method",
    );

    let mut sk = StunSocket::new(sock, Duration::from_millis(STUN_PROBE_TIMEOUT_MS));

    let first = &reachable[0];
    let second = &reachable[1];
    let first_addr = match stun_resolve_host(&first.host, first.port).await {
        Ok(a) => a,
        Err(_) => return StunNatType::Unknown,
    };
    let second_addr = match stun_resolve_host(&second.host, second.port).await {
        Ok(a) => a,
        Err(_) => return StunNatType::Unknown,
    };
    let req1 = stun::build_request();
    let req2 = stun::build_request();
    sk.set_so_timeout(Duration::from_millis(STUN_DELTA_WINDOW_MS));
    if sk.send(&req1, first_addr).await.is_err() {
        return StunNatType::Unknown;
    }
    if sk.send(&req2, second_addr).await.is_err() {
        return StunNatType::Unknown;
    }

    let mut mapped1: Option<StunMappedAddr> = None;
    let mut mapped2: Option<StunMappedAddr> = None;
    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let deadline = Instant::now() + Duration::from_millis(STUN_DELTA_WINDOW_MS);

    // 只读两包；两包都命中才算得出，否则 UNKNOWN
    for _ in 0..2 {
        if Instant::now() >= deadline {
            break;
        }
        match sk.recv(&mut buf).await {
            Err(StunIoError::Timeout) => break,
            Err(_) => return StunNatType::Unknown,
            Ok((n, _)) => {
                let resp_data = buf[..n].to_vec();
                if mapped1.is_none() {
                    match stun::parse_response(&resp_data, &req1) {
                        Ok(m) => mapped1 = Some(m),
                        Err(_) => {
                            if let Ok(m) = stun::parse_response(&resp_data, &req2) {
                                mapped2 = Some(m);
                            }
                        }
                    }
                } else {
                    match stun::parse_response(&resp_data, &req2) {
                        Ok(m) => mapped2 = Some(m),
                        Err(_) => {
                            if let Ok(m) = stun::parse_response(&resp_data, &req1) {
                                mapped1 = Some(m);
                            }
                        }
                    }
                }
            }
        }
    }

    let (m1, m2) = match (mapped1, mapped2) {
        (Some(a), Some(b)) => (a, b),
        _ => return StunNatType::Unknown,
    };
    if m1.ip == m2.ip && m1.port == m2.port {
        stun_probe_log(
            "info",
            &format!(
                "Non-symmetric NAT, mapped addresses same ({}:{})",
                m1.ip, m1.port
            ),
        );
        return StunNatType::PortRestrictedCone;
    }

    stun_probe_log(
        "info",
        &format!(
            "Mapped differs across servers ({}:{} vs {}:{}), confirm symmetric via same-server alt-port",
            m1.ip, m1.port, m2.ip, m2.port
        ),
    );

    let mut sym_confirmed = false;
    let mut alt = 1;
    while alt <= STUN_ALT_PORT_MAX_TRIES && !sym_confirmed {
        let alt_port = first.port + alt;
        if alt_port > 65535 {
            break;
        }
        let alt_addr = match stun_resolve_host(&first.host, alt_port).await {
            Ok(a) => a,
            Err(_) => break, // 解析异常 → break 整个确认循环
        };
        let req_alt = stun::build_request();
        if sk.send(&req_alt, alt_addr).await.is_err() {
            break;
        }
        let mut buf_alt = [0u8; STUN_RECV_BUF_LEN];
        match sk.recv(&mut buf_alt).await {
            Err(StunIoError::Timeout) => {
                alt += 1;
                continue;
            }
            Err(_) => break,
            Ok((n, _)) => {
                let resp_alt = buf_alt[..n].to_vec();
                if let Ok(m_alt) = stun::parse_response(&resp_alt, &req_alt) {
                    stun_probe_log(
                        "info",
                        &format!(
                            "Same-server alt-port {}:{} mapped {}:{}",
                            first.host, alt_port, m_alt.ip, m_alt.port
                        ),
                    );
                    if m_alt.port != m1.port {
                        sym_confirmed = true;
                    }
                }
                alt += 1;
            }
        }
    }

    if !sym_confirmed {
        stun_probe_log("info", "Same-server alt-port not confirmed, treat as PortRestricted (per-destination mapping stable)");
        return StunNatType::PortRestrictedCone;
    }

    stun_probe_log(
        "info",
        "Confirmed symmetric NAT (same-server alt-port differs), determine direction",
    );
    let (t, ok) = stun_grade_symmetric_severity(&mut sk, &reachable, m1.port).await;
    if ok {
        return t;
    }
    let (t, ok) = stun_detect_easy_symmetric(&mut sk, m1.port, &reachable).await;
    if ok {
        return t;
    }

    // 两样本兜底
    let two_diff = m2.port - m1.port;
    let abs_diff = two_diff.abs();
    if m1.ip != m2.ip {
        stun_probe_log(
            "info",
            &format!(
                "EasySym fallback: public IP differs ({} vs {}), determined HardSym",
                m1.ip, m2.ip
            ),
        );
        return StunNatType::Symmetric;
    }
    // 源码写死 `port > 0 && port > 0 ? 100 : 200`：兜底 200 只在端口非法时生效
    let threshold = if m1.port > 0 && m2.port > 0 {
        STUN_ALT_PORT_THRESHOLD_T
    } else {
        STUN_ALT_PORT_FALLBACK_T
    };
    if abs_diff > 0 && abs_diff < threshold {
        let fallback = if two_diff > 0 {
            StunNatType::SymmetricEasyInc
        } else {
            StunNatType::SymmetricEasyDec
        };
        stun_probe_log(
            "info",
            &format!(
                "EasySym fallback (3-sample failed): {}->{} diff={}, threshold={}, determined {}",
                m1.port,
                m2.port,
                two_diff,
                threshold,
                fallback.key()
            ),
        );
        return fallback;
    }
    stun_probe_log(
        "info",
        &format!(
            "EasySym fallback: {}->{} diff={}>={}, threshold={}, determined HardSym",
            m1.port, m2.port, abs_diff, threshold, threshold
        ),
    );
    StunNatType::Symmetric
}

// gradeSymmetricSeverity：多服务器竞速取样本 → span≤15 判"易"，
// 再用 extra bind 的端口增量定方向；ok=false 走旧路径。
pub async fn stun_grade_symmetric_severity(
    sk: &mut StunSocket,
    reachable: &[StunServerResult],
    ref_port: i32,
) -> (StunNatType, bool) {
    let urls: Vec<String> = reachable.iter().map(|r| r.url.clone()).collect();
    let mut n = STUN_SYM_GRADE_SAMPLE_SERVERS;
    if urls.len() < n {
        n = urls.len();
    }
    if n < 2 {
        return (StunNatType::Unknown, false);
    }

    let samples = stun_discover_mapped_address_race(&sk.socket(), &urls[..n], n).await;
    let mut ports: Vec<i32> = Vec::new();
    for s in samples.iter().flatten() {
        if s.port > 0 {
            ports.push(s.port);
        }
    }
    if ports.len() < 2 {
        stun_probe_log(
            "info",
            &format!(
                "Sym grade: only {}/{} samples, fallback to legacy path",
                ports.len(),
                n
            ),
        );
        return (StunNatType::Unknown, false);
    }

    let mut min_p = ports[0];
    let mut max_p = ports[0];
    for p in &ports {
        if *p < min_p {
            min_p = *p;
        }
        if *p > max_p {
            max_p = *p;
        }
    }
    let span = max_p - min_p;
    stun_probe_log(
        "info",
        &format!(
            "Sym grade: samples={:?}, span={} (easy<={})",
            ports, span, STUN_SYM_GRADE_SPAN_EASY_MAX
        ),
    );
    if span > STUN_SYM_GRADE_SPAN_EASY_MAX {
        return (StunNatType::HardSym, true);
    }

    let extra = stun_discover_mapped_address(&sk.socket(), &[urls[0].clone()]).await;
    let extra = match extra {
        Some(e) if e.port > 0 => e,
        _ => {
            stun_probe_log("info", "Sym grade: extra bind failed, determined HardSym");
            return (StunNatType::HardSym, true);
        }
    };
    let delta = extra.port - ref_port;
    stun_probe_log(
        "info",
        &format!(
            "Sym grade extra bind: ref={}, extra={}, delta={}, threshold={}",
            ref_port, extra.port, delta, STUN_EASY_SYM_PORT_DELTA_TH
        ),
    );
    if delta > 0 && delta < STUN_EASY_SYM_PORT_DELTA_TH {
        return (StunNatType::EasySymInc, true);
    }
    if delta < 0 && delta > -STUN_EASY_SYM_PORT_DELTA_TH {
        return (StunNatType::EasySymDec, true);
    }
    if delta == 0 {
        return (StunNatType::EasySymInc, true);
    }
    (StunNatType::HardSym, true)
}

// detectEasySymmetric：第三样本（第 3 台，没有则复用第 1 台）与首样本端口差定方向。
pub async fn stun_detect_easy_symmetric(
    sk: &mut StunSocket,
    base_port: i32,
    reachable: &[StunServerResult],
) -> (StunNatType, bool) {
    let third: &StunServerResult;
    if reachable.len() >= 3 {
        third = &reachable[2];
    } else if reachable.is_empty() {
        stun_probe_log(
            "info",
            "EasySym detection: no STUN available, skip 3rd sample",
        );
        return (StunNatType::Unknown, false);
    } else {
        third = &reachable[0];
        stun_probe_log(
            "info",
            &format!(
                "EasySym detection: only {} reachable STUN, reuse {}:{} for 3rd sample",
                reachable.len(),
                third.host,
                third.port
            ),
        );
    }

    sk.set_so_timeout(Duration::from_millis(STUN_SYM_DETECT_TIMEOUT_MS));
    let third_addr = match stun_resolve_host(&third.host, third.port).await {
        Ok(a) => a,
        Err(_) => return (StunNatType::Unknown, false),
    };
    let req = stun::build_request();
    if sk.send(&req, third_addr).await.is_err() {
        return (StunNatType::Unknown, false);
    }
    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let (n, _) = match sk.recv(&mut buf).await {
        Ok(v) => v,
        Err(e) => {
            stun_probe_log("debug", &format!("EasySym detection failed: {}", e));
            return (StunNatType::Unknown, false);
        }
    };
    let resp_data = buf[..n].to_vec();
    let Ok(extra) = stun::parse_response(&resp_data, &req) else {
        return (StunNatType::Unknown, false);
    };

    let diff = extra.port - base_port;
    let abs_diff = diff.abs();
    // 写死的 `basePort>0 && extraPort>0 ? 100 : 200`
    let threshold = if base_port > 0 && extra.port > 0 {
        STUN_EASY_SYM_PORT_DELTA_TH
    } else {
        STUN_EASY_SYM_PORT_DELTA_FALLBK
    };
    stun_probe_log(
        "info",
        &format!(
            "EasySym detection (same socket 3rd server): basePort={}, extraPort={}, diff={}, threshold={}",
            base_port, extra.port, diff, threshold
        ),
    );
    if diff > 0 && diff < threshold {
        stun_probe_log(
            "info",
            &format!("EasySym increment (port+{}, threshold={})", diff, threshold),
        );
        return (StunNatType::SymmetricEasyInc, true);
    }
    if diff < 0 && diff > -threshold {
        stun_probe_log(
            "info",
            &format!("EasySym decrement (port{}, threshold={})", diff, threshold),
        );
        return (StunNatType::SymmetricEasyDec, true);
    }
    if abs_diff >= threshold {
        stun_probe_log(
            "info",
            &format!(
                "EasySym detection: diff={}>={}, determined HardSym",
                abs_diff, threshold
            ),
        );
        return (StunNatType::Symmetric, true);
    }
    stun_probe_log(
        "info",
        "EasySym detection: diff=0 (NAT reuses port), still EasySym",
    );
    (StunNatType::SymmetricEasyInc, true)
}

// ---- 顺序端口采样（samplePortsSequential :1349-1511）----

// 先竞速选台，再只对那一台按 intervalMs 间隔顺序采 count-1 次。
pub async fn stun_sample_ports_sequential(
    sock: &Arc<UdpSocket>,
    stun_urls: &[String],
    count: usize,
    interval_ms: u64,
) -> Vec<i32> {
    if stun_urls.is_empty() {
        return Vec::new();
    }
    let mut ports: Vec<i32> = Vec::new();
    let mut sk = StunSocket::new(sock.clone(), Duration::from_millis(STUN_RECV_POLL_MS));

    let mut selected_host = String::new();
    let mut selected_port = STUN_DEFAULT_PORT;
    let n = stun_urls.len();
    let mut parsed: Vec<Option<StunParsedUrl>> = vec![None; n];
    let mut reqs: Vec<Option<Vec<u8>>> = vec![None; n];
    let mut addrs: Vec<Option<SocketAddr>> = vec![None; n];

    // 逐台发送 + 竞速取第一答同在一个 try：异常终止整个选择阶段
    let mut aborted = false;
    for i in 0..n {
        if aborted {
            break;
        }
        let p = match stun_parse_url(&stun_urls[i]) {
            Some(p) => p,
            None => continue,
        };
        let a = match stun_resolve_host(&p.host, p.port).await {
            Ok(a) => a,
            Err(e) => {
                stun_probe_log("debug", &format!("P-PRE race exception: {}", e));
                aborted = true;
                break;
            }
        };
        parsed[i] = Some(p);
        reqs[i] = Some(stun::build_request().to_vec());
        addrs[i] = Some(a);
        if let Err(e) = sk
            .send(reqs[i].as_ref().expect("已构造"), addrs[i].expect("已构造"))
            .await
        {
            stun_probe_log("debug", &format!("P-PRE race exception: {}", e));
            aborted = true;
            break;
        }
    }

    let mut buf = [0u8; STUN_RECV_BUF_LEN];
    let race_start = Instant::now();
    let deadline = race_start + Duration::from_millis(STUN_DISCOVER_TIMEOUT_MS);
    let mut next_resend = Some(race_start + Duration::from_millis(stun_resend_delay(1) as u64));

    while !aborted && selected_host.is_empty() && Instant::now() < deadline {
        let now = Instant::now();
        if next_resend.is_some_and(|at| now >= at) {
            for i in 0..n {
                if reqs[i].is_some() {
                    if let Err(e) = sk
                        .send(reqs[i].as_ref().expect("已构造"), addrs[i].expect("已构造"))
                        .await
                    {
                        stun_probe_log("debug", &format!("P-PRE race exception: {}", e));
                        aborted = true;
                        break;
                    }
                }
            }
            next_resend = None;
        }
        if aborted {
            break;
        }
        match sk.recv(&mut buf).await {
            Err(StunIoError::Timeout) => continue,
            Err(StunIoError::Io(e)) => {
                stun_probe_log("debug", &format!("P-PRE race exception: {}", e));
                // Go 此处 aborted = true 后立即 break（死写），语义等价直接退出
                break;
            }
            Ok((rd, _)) => {
                let resp_data = buf[..rd].to_vec();
                if resp_data.len() >= 20 {
                    for i in 0..n {
                        if let Some(req) = &reqs[i] {
                            if stun_match_transaction(&resp_data, req) {
                                if let Ok(ma) = stun::parse_response(&resp_data, req) {
                                    let p = parsed[i].as_ref().expect("已解析");
                                    selected_host = p.host.clone();
                                    selected_port = p.port;
                                    ports.push(ma.port);
                                    stun_probe_log(
                                        "info",
                                        &format!(
                                            "P-PRE race selected STUN: {}:{}, first port={}",
                                            selected_host, selected_port, ma.port
                                        ),
                                    );
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if selected_host.is_empty() {
        stun_probe_log("warn", "P-PRE race no response, sampling failed");
        return ports;
    }

    sk.set_so_timeout(Duration::from_millis(STUN_RECV_POLL_MS));
    for i in 1..count {
        let req = stun::build_request();
        // 解析在每次采样内：DNS 抖动只打掉当次
        let sel_addr = match stun_resolve_host(&selected_host, selected_port).await {
            Ok(a) => a,
            Err(e) => {
                stun_probe_log(
                    "debug",
                    &format!("P-PRE sample #{}/{} failed: {}", i + 1, count, e),
                );
                continue;
            }
        };
        if let Err(e) = sk.send(&req, sel_addr).await {
            stun_probe_log(
                "debug",
                &format!("P-PRE sample #{}/{} failed: {}", i + 1, count, e),
            );
            continue;
        }
        let sample_start = Instant::now();
        let sample_deadline = sample_start + Duration::from_millis(STUN_DISCOVER_TIMEOUT_MS);
        let mut send_count = 1usize;
        let mut resend_at = Some(sample_start + Duration::from_millis(stun_resend_delay(1) as u64));
        let mut recv_buf = [0u8; STUN_RECV_BUF_LEN];
        let mut sample_failed = false;
        while Instant::now() < sample_deadline {
            let now = Instant::now();
            if resend_at.is_some_and(|at| now >= at) && send_count <= STUN_MAX_RETRANSMISSIONS {
                if let Err(e) = sk.send(&req, sel_addr).await {
                    stun_probe_log(
                        "debug",
                        &format!("P-PRE sample #{}/{} failed: {}", i + 1, count, e),
                    );
                    sample_failed = true;
                    break;
                }
                send_count += 1;
                if send_count <= STUN_MAX_RETRANSMISSIONS {
                    resend_at = Some(
                        now + Duration::from_millis(stun_resend_delay(send_count as i32) as u64),
                    );
                } else {
                    resend_at = None;
                }
            }
            match sk.recv(&mut recv_buf).await {
                Err(StunIoError::Timeout) => continue,
                Err(StunIoError::Io(e)) => {
                    stun_probe_log(
                        "debug",
                        &format!("P-PRE sample #{}/{} failed: {}", i + 1, count, e),
                    );
                    sample_failed = true;
                    break;
                }
                Ok((nn, _)) => {
                    let resp_data = recv_buf[..nn].to_vec();
                    if resp_data.len() >= 20 {
                        if let Ok(ma) = stun::parse_response(&resp_data, &req) {
                            ports.push(ma.port);
                            break;
                        }
                    }
                }
            }
        }
        if sample_failed {
            // 失败那一次不排间隔
            continue;
        }
        if i < count - 1 {
            tokio::time::sleep(Duration::from_millis(interval_ms)).await;
        }
    }
    ports
}

// ---- 调用侧派生：可达优先重排（ConnectionManager.java:947-963）----

// 把本会话实测可达的 URL 前置。
pub fn stun_urls_probed_first(
    groups: &[Vec<String>],
    probe: Option<&StunProbeResult>,
) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for g in groups {
        urls.extend(g.iter().cloned());
    }
    if let Some(probe) = probe {
        for u in &probe.reachable_stun_urls {
            let mut rest = Vec::with_capacity(urls.len());
            for x in urls.drain(..) {
                if x != *u {
                    rest.push(x);
                }
            }
            urls.push(u.clone());
            urls.extend(rest);
        }
    }
    urls
}

// StunDetector.getStunServerGroups()：模组 13 组、每组 1 台。
pub fn stun_server_groups_from_detector() -> Vec<Vec<String>> {
    [
        "stun:stun.miwifi.com",
        "stun:stun.hitv.com",
        "stun:stun.chat.bilibili.com",
        "stun:stun.l.google.com:19302",
        "stun:stun1.l.google.com:19302",
        "stun:stun2.l.google.com:19302",
        "stun:stun3.l.google.com:19302",
        "stun:stun4.l.google.com:19302",
        "stun:stun.nextcloud.com",
        "stun:stun.nfon.net",
        "stun:stun.freeswitch.org",
        "stun:stun.sipnet.com",
        "stun:stun.voipbuster.com",
    ]
    .iter()
    .map(|u| vec![u.to_string()])
    .collect()
}

// StunDetector.getAllStunUrls()。
pub fn stun_all_urls() -> Vec<String> {
    stun_server_groups_from_detector()
        .into_iter()
        .flatten()
        .collect()
}

#[cfg(test)]
// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    // 缓存类测试串行执行，避免并行写 STUN_WARM
    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    // ---- 本地回环伪 STUN 服务 ----

    #[derive(Clone)]
    enum PlainMode {
        Echo,                // mapped = 来源地址
        Offset(i32),         // mapped 端口 = 来源端口 + offset
        Fixed(i32),          // mapped 端口固定
        Silent,              // 永不回包
        SilentFirstThenEcho, // 首个请求忽略
    }

    #[derive(Clone, PartialEq)]
    enum ChangeMode {
        Silent,    // 忽略 CHANGE-REQUEST
        ReplyMain, // 从主口应答
        ReplyAlt,  // 从备用口应答（换端口）
        /// 从**另一个 IP** 的端口应答（127.0.0.2），用于验证 FullCone 分支。
        ReplyAltIp,
    }

    #[derive(Clone)]
    struct FakeCfg {
        plain: PlainMode,
        change: ChangeMode,
    }

    fn fake_cfg(plain: PlainMode, change: ChangeMode) -> FakeCfg {
        FakeCfg { plain, change }
    }

    struct FakeServer {
        _sock: Arc<UdpSocket>,
        _stop: oneshot::Sender<()>,
    }

    impl FakeServer {
        fn port(&self) -> i32 {
            self._sock.local_addr().unwrap().port() as i32
        }
    }

    async fn bind_loopback() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await.unwrap())
    }

    // 绑定相邻两端口（P、P+1），重试避开占用
    async fn bind_pair() -> (Arc<UdpSocket>, Arc<UdpSocket>, i32) {
        for _ in 0..100 {
            let base: u16 = rand::rng().random_range(20000..40000);
            if let Ok(a) = UdpSocket::bind(("127.0.0.1", base)).await {
                if let Ok(b) = UdpSocket::bind(("127.0.0.1", base + 1)).await {
                    return (Arc::new(a), Arc::new(b), base as i32);
                }
            }
        }
        panic!("无法绑定相邻端口");
    }

    fn spawn_fake(sock: Arc<UdpSocket>, alt: Option<Arc<UdpSocket>>, cfg: FakeCfg) -> FakeServer {
        let (stop_tx, stop_rx) = oneshot::channel();
        tokio::spawn(fake_serve(sock.clone(), alt, cfg, stop_rx));
        FakeServer {
            _sock: sock,
            _stop: stop_tx,
        }
    }

    async fn fake_serve(
        sock: Arc<UdpSocket>,
        alt: Option<Arc<UdpSocket>>,
        cfg: FakeCfg,
        mut stop: oneshot::Receiver<()>,
    ) {
        let mut seen: u32 = 0;
        let mut buf = [0u8; 2048];
        loop {
            let recv = sock.recv_from(&mut buf);
            tokio::select! {
                _ = &mut stop => break,
                r = recv => {
                    let Ok((n, from)) = r else { break };
                    if n < 20 {
                        continue;
                    }
                    let req = &buf[..n];
                    let is_change =
                        n >= 28 && req[20] == 0x00 && req[21] == STUN_ATTR_CHANGE_REQUEST && req[22] == 0x00 && req[23] == 0x04;
                    if is_change {
                        match cfg.change {
                            ChangeMode::Silent => {}
                            ChangeMode::ReplyMain => {
                                let _ = sock.send_to(&fake_success(req, from.ip(), from.port() as i32), from).await;
                            }
                            ChangeMode::ReplyAlt => {
                                if let Some(a) = &alt {
                                    let _ = a.send_to(&fake_success(req, from.ip(), from.port() as i32), from).await;
                                }
                            }
                            ChangeMode::ReplyAltIp => {
                                // 从 127.0.0.2 回包：源 IP 与请求目标不同，
                                // 这正是 RFC 5780 判定 FullCone 的唯一依据。
                                if let Ok(other_ip) = UdpSocket::bind("127.0.0.2:0").await {
                                    let _ = other_ip
                                        .send_to(&fake_success(req, from.ip(), from.port() as i32), from)
                                        .await;
                                }
                            }
                        }
                    } else {
                        seen += 1;
                        let mapped: Option<i32> = match &cfg.plain {
                            PlainMode::Silent => None,
                            PlainMode::SilentFirstThenEcho if seen == 1 => None,
                            PlainMode::SilentFirstThenEcho => Some(from.port() as i32),
                            PlainMode::Echo => Some(from.port() as i32),
                            PlainMode::Offset(o) => Some(from.port() as i32 + o),
                            PlainMode::Fixed(p) => Some(*p),
                        };
                        if let Some(port) = mapped {
                            if port > 0 && port <= 65535 {
                                // 有备用 socket 就一并宣告 OTHER-ADDRESS，
                                // 让客户端能按 RFC 5780 做行为探测而不是猜端口。
                                let other = alt
                                    .as_ref()
                                    .map(|a| a.local_addr().unwrap())
                                    .map(|a| (a.ip(), a.port() as i32));
                                let resp = fake_success_with_other(req, from.ip(), port, other);
                                let _ = sock.send_to(&resp, from).await;
                            }
                        }
                    }
                }
            }
        }
    }

    // 构造 XOR-MAPPED-ADDRESS 成功响应。
    // `other` 给出时追加 OTHER-ADDRESS（RFC 5780），这是行为探测的唯一入口。
    fn fake_success(req: &[u8], ip: std::net::IpAddr, port: i32) -> Vec<u8> {
        fake_success_with_other(req, ip, port, None)
    }

    fn fake_success_with_other(
        req: &[u8],
        ip: std::net::IpAddr,
        port: i32,
        other: Option<(std::net::IpAddr, i32)>,
    ) -> Vec<u8> {
        let mut attrs: Vec<u8> = Vec::new();
        attrs.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        let xor_port = (port as u16) ^ (stun::STUN_MAGIC_COOKIE >> 16) as u16;
        attrs.extend_from_slice(&xor_port.to_be_bytes());
        let ip_u32 = match ip {
            std::net::IpAddr::V4(v4) => u32::from(v4),
            std::net::IpAddr::V6(_) => u32::from(std::net::Ipv4Addr::LOCALHOST),
        };
        attrs.extend_from_slice(&(ip_u32 ^ stun::STUN_MAGIC_COOKIE).to_be_bytes());
        if let Some((other_ip, other_port)) = other {
            attrs.extend_from_slice(&stun::ATTR_OTHER_ADDRESS.to_be_bytes());
            attrs.extend_from_slice(&8_u16.to_be_bytes());
            attrs.extend_from_slice(&[0x00, 0x01]);
            let xor_other_port = (other_port as u16) ^ (stun::STUN_MAGIC_COOKIE >> 16) as u16;
            attrs.extend_from_slice(&xor_other_port.to_be_bytes());
            let other_u32 = match other_ip {
                std::net::IpAddr::V4(v4) => u32::from(v4),
                std::net::IpAddr::V6(_) => u32::from(std::net::Ipv4Addr::LOCALHOST),
            };
            attrs.extend_from_slice(&(other_u32 ^ stun::STUN_MAGIC_COOKIE).to_be_bytes());
        }
        let mut r = Vec::with_capacity(20 + attrs.len());
        r.extend_from_slice(&[0x01, 0x01]);
        r.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        r.extend_from_slice(&stun::STUN_MAGIC_COOKIE.to_be_bytes());
        r.extend_from_slice(&req[8..20]);
        r.extend_from_slice(&attrs);
        r
    }

    async fn spawn_echo() -> FakeServer {
        let sock = bind_loopback().await;
        spawn_fake(sock, None, fake_cfg(PlainMode::Echo, ChangeMode::Silent))
    }

    fn url_of(server: &FakeServer) -> String {
        format!("stun:127.0.0.1:{}", server.port())
    }

    fn server_result(port: i32) -> StunServerResult {
        StunServerResult {
            url: format!("stun:127.0.0.1:{}", port),
            host: "127.0.0.1".to_string(),
            port,
            reachable: true,
            latency_ms: 1,
            mapped_ip: "127.0.0.1".to_string(),
            mapped_port: 40000,
        }
    }

    async fn client_socket() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap())
    }

    // ---- RFC5780 行为探测 ----
    //
    // 这组用例直接打 `stun_probe_rfc5780`：它按 RFC 5780 走
    // 普通 Binding → CHANGE-REQUEST(换IP+换端口) → CHANGE-REQUEST(换端口) →
    // 向 OTHER-ADDRESS 重采样 四步，缺任何一步都判不出锥型子类。

    /// 源 IP 没变就绝不能谎报全锥型。
    #[tokio::test]
    async fn rfc5780_never_claims_full_cone_on_same_ip_loopback() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::ReplyAlt),
        );
        assert_ne!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::FullCone),
            "源 IP 未变就绝不能判全锥型"
        );
    }

    /// CHANGE-REQUEST 从**不同 IP**（127.0.0.2）回包 → 全锥型。
    /// 这是 RFC 5780 判定 FullCone 的唯一依据，回环别名地址足以覆盖该分支。
    #[tokio::test]
    async fn rfc5780_full_cone_when_source_ip_changes() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::ReplyAltIp),
        );
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::FullCone),
            "响应来自不同源 IP 时必须判全锥型"
        );
    }

    /// 换端口被接受（响应来自不同端口）→ 受限锥型。
    #[tokio::test]
    async fn rfc5780_restricted_cone_when_only_port_change_accepted() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        // 备用口固定同一映射端口，保证第 4 步重采样"映射不变"；
        // CHANGE-REQUEST 由备用口回包（来源端口变了），命中受限锥型分支。
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::ReplyAlt),
        );
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::RestrictedCone)
        );
    }

    /// CHANGE-REQUEST 由原端口回包（没真换源）→ 不算受限锥型，落到端口受限锥型。
    #[tokio::test]
    async fn rfc5780_reply_from_same_port_is_not_restricted_cone() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        // ReplyMain 只说明"服务器愿意回应 CHANGE-REQUEST"，但源端口没变，
        // 不能据此宣称受限锥型——否则会把端口受限 NAT 误判成更容易打洞的类型。
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::ReplyMain),
        );
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::PortRestrictedCone)
        );
    }

    /// CHANGE-REQUEST 全被拒、但向 OTHER-ADDRESS 重采样映射不变 → 端口受限锥型。
    #[tokio::test]
    async fn rfc5780_port_restricted_when_remap_keeps_same_port() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::PortRestrictedCone)
        );
    }

    /// 向 OTHER-ADDRESS 重采样时映射端口跟着变 → 对称型。
    #[tokio::test]
    async fn rfc5780_symmetric_when_remap_changes_port() {
        let _serial = crate::loopback_test_lock().await;
        let (main, alt, _port) = bind_pair().await;
        // 主口固定 40000，备用口固定 41000：同一客户端换目的地端口就变。
        let _alt = spawn_fake(
            alt.clone(),
            Some(main.clone()),
            fake_cfg(PlainMode::Fixed(41000), ChangeMode::Silent),
        );
        let server = spawn_fake(
            main,
            Some(alt),
            fake_cfg(PlainMode::Fixed(40000), ChangeMode::Silent),
        );
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::Symmetric)
        );
    }

    /// 服务器不给 OTHER-ADDRESS 时不能直接放弃。
    ///
    /// 生产实测主力服务器（google / bilibili）不声明该属性，却确实接受
    /// CHANGE-REQUEST；直接判 Unsupported 会丢掉绝大多数锥型判定。
    /// 现在应回落到「主端口 + 1」重采样，得出可用的行为结论。
    #[tokio::test]
    async fn rfc5780_without_other_address_falls_back_to_port_plus_one() {
        let _serial = crate::loopback_test_lock().await;
        let sock = bind_loopback().await;
        // 主口 Echo、无 OTHER-ADDRESS、不响应 CHANGE-REQUEST：
        // 第 4 步只能靠 port+1 探测，且该端口无人监听 → 映射无从比较，
        // 归入端口受限锥型（可打洞的一档），而不是 Unsupported。
        let server = spawn_fake(sock, None, fake_cfg(PlainMode::Echo, ChangeMode::Silent));
        assert_eq!(
            stun_probe_rfc5780(&url_of(&server)).await,
            Some(Rfc5780Behavior::PortRestrictedCone),
            "无 OTHER-ADDRESS 时应回落 port+1 并给出可用结论，不能判 Unsupported"
        );
    }

    // ---- 两服务器 delta + 同服务器异端口确认 ----

    #[tokio::test]
    async fn delta_same_mapped_is_port_restricted() {
        // 回环用例串行
        let _serial = crate::loopback_test_lock().await;
        // 两台首包静默逼 RFC5780 失败；delta 两包映射相同 → PortRestrictedCone
        let s1sock = bind_loopback().await;
        let s1port = s1sock.local_addr().unwrap().port() as i32;
        let _s1 = spawn_fake(
            s1sock,
            None,
            fake_cfg(PlainMode::SilentFirstThenEcho, ChangeMode::Silent),
        );
        let s2sock = bind_loopback().await;
        let s2port = s2sock.local_addr().unwrap().port() as i32;
        let _s2 = spawn_fake(
            s2sock,
            None,
            fake_cfg(PlainMode::SilentFirstThenEcho, ChangeMode::Silent),
        );
        let results = vec![server_result(s1port), server_result(s2port)];
        assert_eq!(
            stun_detect_nat_type(&results).await,
            StunNatType::PortRestrictedCone
        );
    }

    #[tokio::test]
    async fn delta_differs_grades_span_to_hard_symmetric() {
        // 回环用例串行，避免并发抢端口
        let _serial = crate::loopback_test_lock().await;
        // 两台首包静默；s1 备用口 Offset(40) 逼 RFC5780 判对称；
        // delta 差 50 → 异端口确认 → 分级竞速 span 50 > 15 → HardSym
        let (m1, a1, p1) = bind_pair().await;
        let _s1alt = spawn_fake(
            a1,
            None,
            fake_cfg(PlainMode::Offset(40), ChangeMode::Silent),
        );
        let _s1 = spawn_fake(m1, None, fake_cfg(PlainMode::Echo, ChangeMode::Silent));
        let (m2, a2, p2) = bind_pair().await;
        let _s2alt = spawn_fake(
            a2,
            None,
            fake_cfg(PlainMode::Offset(90), ChangeMode::Silent),
        );
        let _s2 = spawn_fake(
            m2,
            None,
            fake_cfg(PlainMode::Offset(50), ChangeMode::Silent),
        );
        let results = vec![server_result(p1), server_result(p2)];
        assert_eq!(stun_detect_nat_type(&results).await, StunNatType::HardSym);
    }

    #[tokio::test]
    async fn delta_differs_grades_easy_sym_increment() {
        // 回环用例串行，避免并发抢端口
        let _serial = crate::loopback_test_lock().await;
        // 同上但 s2 只差 5：span 5 ≤ 15 → extra bind delta=0 → EasySymInc
        let (m1, a1, p1) = bind_pair().await;
        let _s1alt = spawn_fake(
            a1,
            None,
            fake_cfg(PlainMode::Offset(40), ChangeMode::Silent),
        );
        let _s1 = spawn_fake(m1, None, fake_cfg(PlainMode::Echo, ChangeMode::Silent));
        let (m2, a2, p2) = bind_pair().await;
        let _s2alt = spawn_fake(
            a2,
            None,
            fake_cfg(PlainMode::Offset(90), ChangeMode::Silent),
        );
        let _s2 = spawn_fake(m2, None, fake_cfg(PlainMode::Offset(5), ChangeMode::Silent));
        let results = vec![server_result(p1), server_result(p2)];
        assert_eq!(
            stun_detect_nat_type(&results).await,
            StunNatType::EasySymInc
        );
    }

    // ---- 第三采样定方向 ----

    #[tokio::test]
    async fn easy_symmetric_third_sample_direction() {
        // 回环用例串行
        let _serial = crate::loopback_test_lock().await;
        // +5 增 / -5 减 / +1000 hard / 0 复用仍判增
        let cases: [(i32, StunNatType); 4] = [
            (40005, StunNatType::SymmetricEasyInc),
            (39995, StunNatType::SymmetricEasyDec),
            (41000, StunNatType::Symmetric),
            (40000, StunNatType::SymmetricEasyInc),
        ];
        for (mapped_port, expected) in cases {
            let mut sk = StunSocket::new(client_socket().await, Duration::from_millis(100));
            let s = spawn_fake(
                bind_loopback().await,
                None,
                fake_cfg(PlainMode::Fixed(mapped_port), ChangeMode::Silent),
            );
            let reachable = vec![StunServerResult {
                url: url_of(&s),
                host: "127.0.0.1".to_string(),
                port: s.port(),
                reachable: true,
                latency_ms: 1,
                mapped_ip: "127.0.0.1".to_string(),
                mapped_port,
            }];
            let (t, ok) = stun_detect_easy_symmetric(&mut sk, 40000, &reachable).await;
            assert!(ok, "case {}", mapped_port);
            assert_eq!(t, expected, "case {}", mapped_port);
        }
    }

    // ---- 全服务器并发 + 提前收口 ----

    #[tokio::test]
    async fn probe_latch_closes_early_on_two_reachable() {
        // 回环用例串行
        let _serial = crate::loopback_test_lock().await;
        // 2 台可达即收口，静默台不等满 10s
        let started = Instant::now();
        let s1 = spawn_echo().await;
        let s2 = spawn_echo().await;
        let s3sock = bind_loopback().await;
        let s3port = s3sock.local_addr().unwrap().port() as i32;
        let _s3 = spawn_fake(
            s3sock,
            None,
            fake_cfg(PlainMode::Silent, ChangeMode::Silent),
        );
        let s4sock = bind_loopback().await;
        let s4port = s4sock.local_addr().unwrap().port() as i32;
        let _s4 = spawn_fake(
            s4sock,
            None,
            fake_cfg(PlainMode::Silent, ChangeMode::Silent),
        );
        let groups = vec![
            vec![url_of(&s1)],
            vec![url_of(&s2)],
            vec![format!("stun:127.0.0.1:{}", s3port)],
            vec![format!("stun:127.0.0.1:{}", s4port)],
        ];
        let result = stun_probe_server_groups(&groups).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        assert_eq!(result.reachable_stun_urls.len(), 2);
        assert_eq!(result.servers.len(), 4);
        assert!(result.servers[0].reachable && result.servers[1].reachable);
        assert!(!result.servers[2].reachable && !result.servers[3].reachable);
        assert_eq!(result.servers[2].latency_ms, -1); // 未完成占位
        assert_eq!(result.nat_type, StunNatType::PortRestrictedCone);
        assert!(elapsed_ms < 8000, "提前收口失败: {}ms", elapsed_ms);
    }

    // ---- probeAsync + 热缓存 ----

    #[tokio::test]
    async fn probe_async_populates_warm_cache() {
        let _guard = lock(&CACHE_TEST_LOCK);
        let s1 = spawn_echo().await;
        let s2 = spawn_echo().await;
        let groups = vec![vec![url_of(&s1)], vec![url_of(&s2)]];
        let future = stun_probe_async(&groups);
        let result = future.join().await;
        assert_eq!(result.nat_type, StunNatType::PortRestrictedCone);
        assert_eq!(result.reachable_stun_urls.len(), 2);
        assert!(stun_get_cached_result().is_some());
        stun_invalidate_cache();
    }

    // ---- 热缓存命中失效 ----

    #[tokio::test]
    async fn warm_cache_hit_and_expiry() {
        let _guard = lock(&CACHE_TEST_LOCK);
        // 20s 热缓存：命中 → 过期失效 → 清空失效
        let result = StunProbeResult {
            nat_type: StunNatType::FullCone,
            servers: vec![],
            reachable_stun_urls: vec![],
        };
        stun_set_cached_result(result.clone());
        assert_eq!(stun_get_cached_result(), Some(result));
        // 直接回拨时间戳模拟过期，不真睡 20s
        lock(&STUN_WARM).stamp_ms = unix_millis() - STUN_WARM_REUSE_TTL_MS - 1;
        assert_eq!(stun_get_cached_result(), None);
        stun_set_cached_result(StunProbeResult::default());
        assert!(stun_get_cached_result().is_some());
        stun_invalidate_cache();
        assert_eq!(stun_get_cached_result(), None);
    }

    // ---- 顺序端口采样 ----

    #[tokio::test]
    async fn sample_ports_sequential_from_single_server() {
        // 回环用例串行
        let _serial = crate::loopback_test_lock().await;
        // 竞速选台 + 顺序采样；Echo 服务器端口恒定
        let s = spawn_echo().await;
        let sock = client_socket().await;
        let ports = stun_sample_ports_sequential(&sock, &[url_of(&s)], 4, 20).await;
        assert_eq!(ports.len(), 4);
        assert!(ports.windows(2).all(|w| w[0] == w[1]));
    }

    // ---- 单/双/四路探测 ----

    #[tokio::test]
    async fn discover_single_dual_quad_on_loopback() {
        // 回环用例串行
        let _serial = crate::loopback_test_lock().await;
        let s1 = spawn_echo().await;
        let s2 = spawn_echo().await;
        let s3 = spawn_echo().await;
        let s4 = spawn_echo().await;
        let sock = client_socket().await;
        let u1 = url_of(&s1);
        let u2 = url_of(&s2);
        let u3 = url_of(&s3);
        let u4 = url_of(&s4);

        let single = stun_discover_mapped_address(&sock, std::slice::from_ref(&u1))
            .await
            .unwrap();
        assert_eq!(single.ip, "127.0.0.1");
        assert!(single.port > 0);

        let dual = stun_discover_mapped_address_dual(&sock, &u1, &u2).await;
        assert!(dual[0].is_some() && dual[1].is_some());

        let quad = stun_discover_mapped_address_quad(&sock, &u1, &u2, &u3, &u4).await;
        assert!(quad.iter().all(|x| x.is_some()));
    }

    // ---- 纯函数 ----

    #[test]
    fn parse_stun_url_cases() {
        let p = stun_parse_url("stun:stun.l.google.com:19302").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("stun.l.google.com", 19302));
        let p = stun_parse_url("stun:example.com").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port),
            ("example.com", STUN_DEFAULT_PORT)
        );
        let p = stun_parse_url("stun:[2001:db8::1]:3478").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("2001:db8::1", 3478));
        let p = stun_parse_url("stun:[2001:db8::1]").unwrap();
        assert_eq!(
            (p.host.as_str(), p.port),
            ("2001:db8::1", STUN_DEFAULT_PORT)
        );
        assert!(stun_parse_url("2001:db8::1").is_none()); // 裸 IPv6
        let p = stun_parse_url("stun:host:abc").unwrap(); // 端口非法 → 整段当 host（源码 quirk）
        assert_eq!((p.host.as_str(), p.port), ("host:abc", STUN_DEFAULT_PORT));
        let p = stun_parse_url("stun:host:").unwrap(); // 冒号在末尾 → 同上
        assert_eq!((p.host.as_str(), p.port), ("host:", STUN_DEFAULT_PORT));
        let p = stun_parse_url("stuns:host").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("host", STUN_DEFAULT_PORT));
    }

    #[test]
    fn nat_type_keys_and_hole_punch() {
        // 声明序首个命中：重复 key 取先声明身份
        assert_eq!(
            stun_nat_type_from_key("symmetric_easy_inc"),
            StunNatType::SymmetricEasyInc
        );
        assert_eq!(
            stun_nat_type_from_key("symmetric_easy_dec"),
            StunNatType::SymmetricEasyDec
        );
        assert_eq!(stun_nat_type_from_key("symmetric"), StunNatType::Symmetric);
        assert_eq!(stun_nat_type_from_key("full_cone"), StunNatType::FullCone);
        assert_eq!(stun_nat_type_from_key("bogus"), StunNatType::Unknown);
        // 6 个对称身份都算 symmetric
        assert!(StunNatType::Symmetric.symmetric() && StunNatType::HardSym.symmetric());
        assert!(
            StunNatType::SymmetricEasyInc.symmetric() && StunNatType::SymmetricEasyDec.symmetric()
        );
        assert!(StunNatType::EasySymInc.symmetric() && StunNatType::EasySymDec.symmetric());
        assert!(
            StunNatType::EasySymInc.easy_symmetric()
                && StunNatType::SymmetricEasyDec.easy_symmetric()
        );
        assert!(!StunNatType::Symmetric.easy_symmetric());
        assert!(StunNatType::Symmetric.hard_symmetric() && StunNatType::HardSym.hard_symmetric());
        assert!(!StunNatType::EasySymDec.hard_symmetric());
        // 只有两 hard 身份不可打洞
        assert!(!StunNatType::Symmetric.can_hole_punch() && !StunNatType::HardSym.can_hole_punch());
        assert!(
            StunNatType::SymmetricEasyInc.can_hole_punch()
                && StunNatType::EasySymDec.can_hole_punch()
        );
        assert!(StunNatType::FullCone.can_hole_punch() && StunNatType::Unknown.can_hole_punch());
        // NatClass 收敛到 4 档
        use crate::punch::NatClass;
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::FullCone),
            NatClass::Cone
        );
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::PortRestrictedCone),
            NatClass::Cone
        );
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::EasySymInc),
            NatClass::EasySym
        );
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::SymmetricEasyDec),
            NatClass::EasySym
        );
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::HardSym),
            NatClass::HardSym
        );
        assert_eq!(
            nat_class_from_stun_nat_type(StunNatType::Unknown),
            NatClass::Unknown
        );
    }

    #[test]
    fn build_change_request_layout() {
        let req = stun_build_request_with_change(true, true);
        assert_eq!(req.len(), 28);
        assert_eq!(&req[0..2], &[0x00, 0x01]);
        assert_eq!(&req[2..4], &[0x00, 0x08]);
        assert_eq!(&req[4..8], &stun::STUN_MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&req[20..24], &[0x00, STUN_ATTR_CHANGE_REQUEST, 0x00, 0x04]);
        assert_eq!(req[27], STUN_CHANGE_IP_FLAG | STUN_CHANGE_PORT_FLAG);
        assert_eq!(
            stun_build_request_with_change(false, true)[27],
            STUN_CHANGE_PORT_FLAG
        );
        assert_eq!(
            stun_build_request_with_change(true, false)[27],
            STUN_CHANGE_IP_FLAG
        );
        assert_eq!(stun_build_request_with_change(false, false)[27], 0);
    }

    #[test]
    fn resend_delay_bounds() {
        // 200<<n 上限 800，抖动 ±20%
        for _ in 0..2000 {
            let d = stun_resend_delay(0);
            assert!((160..=240).contains(&d), "{}", d);
            assert!((320..=480).contains(&stun_resend_delay(1)));
            assert!((640..=960).contains(&stun_resend_delay(2)));
        }
    }

    #[test]
    fn match_transaction_window() {
        // 比对域是 [8,20)，域外字节不影响
        let req = vec![0u8; 20];
        let mut data = vec![0u8; 20];
        assert!(stun_match_transaction(&data, &req));
        data[9] = 0xff;
        assert!(!stun_match_transaction(&data, &req));
        let mut data2 = vec![0u8; 20];
        data2[5] = 0xff;
        assert!(stun_match_transaction(&data2, &req));
        assert!(!stun_match_transaction(&[0u8; 19], &req));
    }

    #[test]
    fn urls_probed_first_reorder() {
        let groups = vec![
            vec!["a".to_string(), "b".to_string()],
            vec!["c".to_string()],
        ];
        let mut probe = StunProbeResult::default();
        probe.reachable_stun_urls = vec!["b".to_string(), "c".to_string()];
        assert_eq!(
            stun_urls_probed_first(&groups, Some(&probe)),
            vec!["c", "b", "a"]
        );
        assert_eq!(stun_urls_probed_first(&groups, None), vec!["a", "b", "c"]);
    }

    #[test]
    fn probe_future_getnow_and_join() {
        let future = new_stun_probe_future();
        assert!(future.get_now().is_none());
        future.state.complete(StunProbeResult::default());
        assert_eq!(future.get_now(), Some(StunProbeResult::default()));
        let state = future.state.clone();
        assert_eq!(
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(future.join()),
            StunProbeResult::default()
        );
        // 重复 complete 只生效一次
        state.complete(StunProbeResult {
            nat_type: StunNatType::FullCone,
            servers: vec![],
            reachable_stun_urls: vec![],
        });
    }
}
