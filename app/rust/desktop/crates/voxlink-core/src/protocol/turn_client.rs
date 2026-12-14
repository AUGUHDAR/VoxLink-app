//! 自定义 TURN 协议 v1 客户端（Go turn_client.go 逐函数迁移）：
//! 拉节点列表 → 应用层 UDP PING 测延迟 → 选最低 → allocate → BIND（3 轮×5 发 +
//! TCP 兜底）→ 会话保活 15s；rudp 帧经 TurnPathCodec 包进 TURN DATA。

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::net::UdpSocket;

use super::turn::TurnCredential;
use super::turn_tcp::TurnTcpChannel;
use crate::api::{ApiClient, QueryValues};
use crate::transport::rudp_conn::{udp_send_to, LogFn, PathCodec};

// ---- 常量（逐条抄录，不得改数值）----

pub const TURN_PROTOCOL_VERSION: u8 = 1;

pub const TURN_TYPE_PING: u8 = 1;
pub const TURN_TYPE_PONG: u8 = 2;
pub const TURN_TYPE_BIND: u8 = 3;
pub const TURN_TYPE_BIND_RESULT: u8 = 4;
pub const TURN_TYPE_DATA: u8 = 5;
pub const TURN_TYPE_KEEPALIVE: u8 = 6;
pub const TURN_TYPE_KEEPALIVE_ACK: u8 = 7;
pub const TURN_TYPE_UNBIND: u8 = 8;

pub const TURN_ROLE_HOST: u8 = 1;
pub const TURN_ROLE_GUEST: u8 = 2;

pub const TURN_BIND_OK: i32 = 0;
pub const TURN_BIND_BAD_TICKET: i32 = 1;
pub const TURN_BIND_TICKET_EXPIRED: i32 = 2;
pub const TURN_BIND_SESSION_FULL: i32 = 3;
pub const TURN_BIND_ROLE_CONFLICT: i32 = 4;
pub const TURN_BIND_SERVER_BUSY: i32 = 5;

pub const TURN_PING_PROBE_COUNT: usize = 6;
pub const TURN_PING_TIMEOUT: Duration = Duration::from_millis(800);
pub const TURN_PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(4);
pub const TURN_BIND_TIMEOUT: Duration = Duration::from_millis(4600);
pub const TURN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
pub const TURN_FETCH_MAX_ATTEMPTS: usize = 4;
pub const TURN_FETCH_RETRY_DELAY: Duration = Duration::from_millis(800);
pub const TURN_NODE_CACHE_TTL: Duration = Duration::from_secs(60);
pub const TURN_PROBE_MAX_NODES: usize = 8;
pub const TURN_STICKY_DISCOUNT: f64 = 0.8;

/// BIND 单轮重发间隔（0/900/1800/2700/3600ms）。
pub const TURN_BIND_RESEND_MS: u64 = 900;
/// BIND 单轮最多发 5 次。
pub const TURN_BIND_MAX_SENDS: usize = 5;
/// BIND 接收轮询粒度（sock.SetReadDeadline(100ms)）。
pub const TURN_BIND_POLL: Duration = Duration::from_millis(100);
/// 整轮失败后的间隔。
pub const TURN_BIND_ROUND_DELAY: Duration = Duration::from_secs(1);
/// TCP 兜底后的重试轮数。
pub const TURN_TCP_BIND_ROUNDS: usize = 2;

// ---- 节点信息 ----

/// 一个 TURN 节点。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnNodeInfo {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: i32,
    pub std_turn_port: i32,
    pub sessions: i32,
    pub max_sessions: i32,
}

/// 单节点探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnProbeResult {
    pub node: TurnNodeInfo,
    pub rtt_ms: i32,
}

#[derive(Debug, Deserialize)]
struct RelayListPayload {
    #[serde(default)]
    nodes: Vec<RelayListNode>,
}

#[derive(Debug, Deserialize)]
struct RelayListNode {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: i32,
    #[serde(default, rename = "stdTurnPort")]
    std_turn_port: i32,
    #[serde(default)]
    sessions: i32,
    #[serde(default, rename = "maxSessions")]
    max_sessions: i32,
}

// ---- 节点缓存与粘性节点（进程级全局，对齐 Go 包级变量）----

#[derive(Default)]
struct NodeCache {
    nodes: Vec<TurnNodeInfo>,
    base: String,
    at: Option<Instant>,
}

static NODE_CACHE: Mutex<NodeCache> = Mutex::new(NodeCache {
    nodes: Vec::new(),
    base: String::new(),
    at: None,
});

static STICKY_NODE: RwLock<Option<String>> = RwLock::new(None);

/// 预热探测缓存有效期。
pub const TURN_PREWARM_REFRESH: Duration = Duration::from_secs(20);

#[derive(Default)]
struct ProbeCache {
    base: String,
    results: Vec<TurnProbeResult>,
    at: Option<Instant>,
}

static PROBE_CACHE: Mutex<ProbeCache> = Mutex::new(ProbeCache {
    base: String::new(),
    results: Vec::new(),
    at: None,
});

/// 记下预热探测结果。
pub fn turn_store_probe_results(base: &str, results: &[TurnProbeResult]) {
    let mut cache = PROBE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.base = base.to_owned();
    cache.results = results.to_vec();
    cache.at = Some(Instant::now());
}

/// 取预热探测结果（20s 内有效）。
pub fn turn_cached_probe_results(base: &str) -> Option<Vec<TurnProbeResult>> {
    let cache = PROBE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.base != base {
        return None;
    }
    let fresh = cache
        .at
        .is_some_and(|at| at.elapsed() < TURN_PREWARM_REFRESH);
    (fresh && !cache.results.is_empty()).then(|| cache.results.clone())
}

pub fn turn_reset_probe_cache() {
    let mut cache = PROBE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.base.clear();
    cache.results.clear();
    cache.at = None;
}

/// UDP 全阻时优先 TCP 承载节点。
pub fn turn_prefer_tcp_carrier(results: &mut [TurnProbeResult]) {
    results.sort_by(|left, right| {
        let left_tcp = i32::from(left.node.std_turn_port > 0);
        let right_tcp = i32::from(right.node.std_turn_port > 0);
        right_tcp.cmp(&left_tcp).then_with(|| {
            turn_probe_score(left)
                .partial_cmp(&turn_probe_score(right))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
}

/// 记下本次选中的节点（模组 rememberGoodNode）。
pub fn turn_remember_good_node(node_id: &str) {
    *STICKY_NODE.write().unwrap_or_else(PoisonError::into_inner) = Some(node_id.to_owned());
}

fn turn_sticky_node_id() -> Option<String> {
    STICKY_NODE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// 清空粘性节点（仅供用例隔离）。
pub fn turn_reset_sticky_node() {
    *STICKY_NODE.write().unwrap_or_else(PoisonError::into_inner) = None;
}

/// 负载比 sessions/maxSessions；无负载数据按 0。
pub fn turn_load_rank(node: &TurnNodeInfo) -> f64 {
    if node.max_sessions <= 0 {
        return 0.0;
    }
    f64::from(node.sessions) / f64::from(node.max_sessions)
}

/// 选优评分 = rtt × (1 + 负载比) × (粘性 ? 0.8 : 1)。
pub fn turn_probe_score(result: &TurnProbeResult) -> f64 {
    if result.rtt_ms < 0 {
        return f64::MAX;
    }
    let mut score = f64::from(result.rtt_ms) * (1.0 + turn_load_rank(&result.node));
    let sticky =
        !result.node.id.is_empty() && turn_sticky_node_id().is_some_and(|id| id == result.node.id);
    if sticky {
        score *= TURN_STICKY_DISCOUNT;
    }
    score
}

// ---- 节点列表拉取 ----

/// 拉节点列表（带 60s 缓存、4 次重试、全败回退旧缓存）。
pub async fn turn_fetch_node_list(
    api: &ApiClient,
    base_url: &str,
) -> Result<Vec<TurnNodeInfo>, String> {
    turn_fetch_node_list_base(api, base_url).await
}

/// 显式指定基址（用例注入假服务器用）。
pub async fn turn_fetch_node_list_base(
    api: &ApiClient,
    base: &str,
) -> Result<Vec<TurnNodeInfo>, String> {
    turn_fetch_node_list_mode(api, base, true).await
}

/// 跳过 60s 缓存（预热周期刷新用）。
pub async fn turn_fetch_node_list_refresh(
    api: &ApiClient,
    base: &str,
) -> Result<Vec<TurnNodeInfo>, String> {
    turn_fetch_node_list_mode(api, base, false).await
}

async fn turn_fetch_node_list_mode(
    api: &ApiClient,
    base: &str,
    use_cache: bool,
) -> Result<Vec<TurnNodeInfo>, String> {
    if use_cache {
        let cache = NODE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.base == base
            && cache
                .at
                .is_some_and(|at| at.elapsed() < TURN_NODE_CACHE_TTL)
            && !cache.nodes.is_empty()
        {
            return Ok(cache.nodes.clone());
        }
    }

    let mut last_err: Option<String> = None;
    for attempt in 1..=TURN_FETCH_MAX_ATTEMPTS {
        let mut query = QueryValues::new();
        // full=1：服务端不截断，交由客户端按负载+延迟自测选优
        query.set("full", "1");
        let fetched: Result<RelayListPayload, _> = api
            .get(base, "/relay/list", &query)
            .await
            .map_err(|error| error.to_string());
        match fetched {
            Err(err) => last_err = Some(err),
            Ok(payload) => {
                let nodes: Vec<TurnNodeInfo> = payload
                    .nodes
                    .into_iter()
                    .filter(|node| !node.id.is_empty() && !node.host.is_empty() && node.port > 0)
                    .map(|node| TurnNodeInfo {
                        name: if node.name.is_empty() {
                            node.id.clone()
                        } else {
                            node.name
                        },
                        id: node.id,
                        host: node.host,
                        port: node.port,
                        std_turn_port: node.std_turn_port,
                        sessions: node.sessions,
                        max_sessions: node.max_sessions,
                    })
                    .collect();
                if !nodes.is_empty() {
                    let mut cache = NODE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
                    cache.nodes = nodes.clone();
                    cache.base = base.to_owned();
                    cache.at = Some(Instant::now());
                    return Ok(nodes);
                }
                last_err = Some("relay_list 为空".to_owned());
            }
        }
        if attempt < TURN_FETCH_MAX_ATTEMPTS {
            tokio::time::sleep(TURN_FETCH_RETRY_DELAY).await;
        }
    }

    // 全败回退旧缓存
    let cache = NODE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.base == base && !cache.nodes.is_empty() {
        return Ok(cache.nodes.clone());
    }
    Err(last_err.unwrap_or_else(|| "无可用 TURN 节点".to_owned()))
}

/// 清空节点缓存（仅供用例隔离）。
pub fn turn_reset_node_cache() {
    let mut cache = NODE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.nodes.clear();
    cache.base.clear();
    cache.at = None;
}

// ---- 并行探测 ----

/// 并行探测候选：每节点 6 次 PING 取最小 RTT；不通 rtt=-1。
/// 返回按 probe_score 升序（不可达恒沉底但仍可被选中）。
pub async fn turn_probe_nodes(nodes: &[TurnNodeInfo]) -> Vec<TurnProbeResult> {
    let mut candidates: Vec<TurnNodeInfo> = nodes.to_vec();
    if nodes.len() > TURN_PROBE_MAX_NODES {
        let mut sorted = nodes.to_vec();
        // 稳定排序：负载比升序（等价 sort.SliceStable）
        sorted.sort_by(|left, right| {
            turn_load_rank(left)
                .partial_cmp(&turn_load_rank(right))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        candidates = sorted[..TURN_PROBE_MAX_NODES].to_vec();
        // 粘性节点保送：即便负载不在前 N 也要参与探测
        if let Some(sticky) = turn_sticky_node_id() {
            if !sticky.is_empty() && !candidates.iter().any(|node| node.id == sticky) {
                if let Some(found) = nodes.iter().find(|node| node.id == sticky) {
                    candidates.push(found.clone());
                }
            }
        }
    }

    let mut tasks = Vec::with_capacity(candidates.len());
    for node in candidates {
        tasks.push(tokio::spawn(async move { turn_probe_one(node).await }));
    }
    let mut results = Vec::with_capacity(tasks.len());
    for task in tasks {
        if let Ok(result) = task.await {
            results.push(result);
        }
    }
    // 稳定排序：probe_score 升序
    results.sort_by(|left, right| {
        turn_probe_score(left)
            .partial_cmp(&turn_probe_score(right))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results
}

/// 单节点 6 次探测取最小；每次独立 socket，超时/异常算不通。
pub async fn turn_probe_one(node: TurnNodeInfo) -> TurnProbeResult {
    let mut best: i32 = -1;
    let deadline = Instant::now() + TURN_PROBE_TOTAL_BUDGET;
    let mut index = 0;
    while index < TURN_PING_PROBE_COUNT && Instant::now() < deadline {
        index += 1;
        let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
            continue;
        };
        let target: SocketAddr = match format!("{}:{}", node.host, node.port).parse() {
            Ok(addr) => addr,
            Err(_) => {
                // 端口 0/越界的 host:port 直接解不出
                continue;
            }
        };
        let nonce: [u8; 4] = crate::protocol::punch_auth::random_bytes();
        let nonce_value = u32::from_be_bytes(nonce);
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        let mut packet = [0u8; 20];
        turn_pack_header(&mut packet, TURN_TYPE_PING);
        packet[4..8].copy_from_slice(&nonce_value.to_be_bytes());
        packet[8..16].copy_from_slice(&timestamp_ms.to_be_bytes());
        let started = Instant::now();
        if socket.send_to(&packet, target).await.is_err() {
            continue;
        }
        let mut buf = [0u8; 64];
        loop {
            let elapsed = started.elapsed();
            if elapsed >= TURN_PING_TIMEOUT {
                break;
            }
            let wait = TURN_PING_TIMEOUT - elapsed;
            let Ok(received) = tokio::time::timeout(wait, socket.recv_from(&mut buf)).await else {
                break;
            };
            let (n, _) = match received {
                Ok(value) => value,
                Err(_) => break,
            };
            if n >= 24
                && buf[0] == 0x56
                && buf[1] == 0x4C
                && buf[3] == TURN_TYPE_PONG
                && u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) == nonce_value
            {
                let rtt = started.elapsed().as_millis() as i32;
                if best < 0 || rtt < best {
                    best = rtt;
                }
                break;
            }
        }
    }
    TurnProbeResult { node, rtt_ms: best }
}

// ---- allocate / release（HTTP）----

/// allocate 响应。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnAllocation {
    pub session_id_hex: String,
    pub host: String,
    pub port: i32,
    pub host_ticket: String,
    pub guest_ticket: String,
    pub expire_sec: i64,
}

#[derive(Debug, Deserialize)]
struct AllocatePayload {
    #[serde(default, rename = "sessionId")]
    session_id_hex: String,
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: i32,
    #[serde(default, rename = "hostTicket")]
    host_ticket: String,
    #[serde(default, rename = "guestTicket")]
    guest_ticket: String,
    #[serde(default)]
    expire: i64,
}

#[derive(Debug, serde::Serialize)]
struct AllocateBody<'a> {
    #[serde(rename = "roomCode")]
    room_code: &'a str,
    #[serde(rename = "clientId")]
    client_id: &'a str,
    token: &'a str,
    #[serde(rename = "nodeId")]
    node_id: &'a str,
}

#[derive(Debug, serde::Serialize)]
struct ReleaseBody<'a> {
    #[serde(rename = "roomCode")]
    room_code: &'a str,
    #[serde(rename = "clientId")]
    client_id: &'a str,
    token: &'a str,
    #[serde(rename = "sessionId")]
    session_id: &'a str,
}

/// 申请 TURN 会话（失败/响应不完整返回 None）。
pub async fn turn_allocate(
    api: &ApiClient,
    base_url: &str,
    room_code: &str,
    client_id: &str,
    token: &str,
    node_id: &str,
) -> Option<TurnAllocation> {
    let body = AllocateBody {
        room_code,
        client_id,
        token,
        node_id,
    };
    let data: AllocatePayload = api.post(base_url, "/relay/allocate", &body).await.ok()?;
    if data.session_id_hex.len() != 32
        || data.host.is_empty()
        || data.port <= 0
        || data.guest_ticket.is_empty()
        || data.host_ticket.is_empty()
    {
        return None;
    }
    Some(TurnAllocation {
        session_id_hex: data.session_id_hex,
        host: data.host,
        port: data.port,
        host_ticket: data.host_ticket,
        guest_ticket: data.guest_ticket,
        expire_sec: data.expire,
    })
}

/// 释放 TURN 会话（错误静默）。
pub async fn turn_release(
    api: &ApiClient,
    base_url: &str,
    room_code: &str,
    client_id: &str,
    token: &str,
    session_id_hex: &str,
) {
    let body = ReleaseBody {
        room_code,
        client_id,
        token,
        session_id: session_id_hex,
    };
    let _: Result<serde_json::Value, _> = api.post(base_url, "/relay/release", &body).await;
}

// ---- 会话与 BIND ----

#[derive(Debug, Clone)]
struct SessionData {
    sock: Option<Arc<UdpSocket>>,
    host: String,
    port: i32,
    bound: bool,
}

/// 一条 v1 TURN 会话。
pub struct TurnSession {
    session_id_hex: String,
    session_id: [u8; 16],
    role: u8,
    ticket: String,
    expire_sec: i64,
    data: Mutex<SessionData>,
    tcp: Mutex<Option<Arc<TurnTcpChannel>>>,
}

impl TurnSession {
    /// 按 allocation 建会话并绑定本地 UDP 口。
    pub async fn new(allocation: &TurnAllocation, role: u8, ticket: &str) -> Arc<Self> {
        let mut session_id = [0u8; 16];
        if let Ok(decoded) = hex::decode(&allocation.session_id_hex) {
            let take = decoded.len().min(16);
            session_id[..take].copy_from_slice(&decoded[..take]);
        }
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok();
        Arc::new(Self {
            session_id_hex: allocation.session_id_hex.clone(),
            session_id,
            role,
            ticket: ticket.to_owned(),
            expire_sec: allocation.expire_sec,
            data: Mutex::new(SessionData {
                sock: sock.map(Arc::new),
                host: allocation.host.clone(),
                port: allocation.port,
                bound: false,
            }),
            tcp: Mutex::new(None),
        })
    }

    pub fn session_id_hex(&self) -> &str {
        &self.session_id_hex
    }

    pub fn session_id(&self) -> &[u8; 16] {
        &self.session_id
    }

    pub fn role(&self) -> u8 {
        self.role
    }

    pub fn expire_sec(&self) -> i64 {
        self.expire_sec
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SessionData> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 当前 TURN 节点端点（TCP 兜底后为 shim 回环口）。
    pub fn endpoint(&self) -> Option<SocketAddr> {
        let data = self.lock();
        turn_endpoint_locked(&data)
    }

    /// 当前数据面 socket（TCP 兜底激活后为 shim 回环口）。
    pub fn socket(&self) -> Option<Arc<UdpSocket>> {
        self.lock().sock.clone()
    }

    pub fn is_bound(&self) -> bool {
        self.lock().bound
    }

    /// 会话保活（节点 90s 无包踢角色）。
    pub fn send_keepalive(&self) {
        let (sock, endpoint) = {
            let data = self.lock();
            if !data.bound {
                return;
            }
            let Some(sock) = data.sock.clone() else {
                return;
            };
            (sock, turn_endpoint_locked(&data))
        };
        let Some(endpoint) = endpoint else {
            return;
        };
        let mut packet = [0u8; 21];
        turn_pack_header(&mut packet, TURN_TYPE_KEEPALIVE);
        packet[4..20].copy_from_slice(&self.session_id);
        packet[20] = self.role;
        udp_send_to(Some(&sock), &packet, endpoint);
    }

    /// 发 UNBIND 并关 socket（切换成功释放 / 断线清理共用）。
    pub fn unbind(&self) {
        let (sock, endpoint, was_bound) = {
            let mut data = self.lock();
            let sock = data.sock.take();
            let endpoint = turn_endpoint_locked(&data);
            let was_bound = std::mem::replace(&mut data.bound, false);
            (sock, endpoint, was_bound)
        };
        if let (Some(sock), Some(endpoint)) = (sock, endpoint) {
            if was_bound {
                let mut packet = [0u8; 21];
                turn_pack_header(&mut packet, TURN_TYPE_UNBIND);
                packet[4..20].copy_from_slice(&self.session_id);
                packet[20] = self.role;
                udp_send_to(Some(&sock), &packet, endpoint);
            }
        }
        if let Some(tcp) = self
            .tcp
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            tcp.close();
        }
    }
}

fn turn_endpoint_locked(data: &SessionData) -> Option<SocketAddr> {
    let ip: IpAddr = data.host.parse().ok()?;
    if !(1..=65535).contains(&data.port) {
        return None;
    }
    Some(SocketAddr::new(ip, data.port as u16))
}

/// 带外层重试的 BIND：整轮失败隔 1s 再来一轮；UDP 轮次耗尽 → TCP 兜底。
pub async fn turn_bind_with_retry(
    session: &Arc<TurnSession>,
    rounds: usize,
    logf: Option<&LogFn>,
) -> i32 {
    let rounds = rounds.max(1);
    if session.socket().is_none() {
        return TURN_BIND_SERVER_BUSY;
    }
    let mut code = TURN_BIND_SERVER_BUSY;
    for attempt in 1..=rounds {
        code = turn_bind_once(session).await;
        if code != TURN_BIND_SERVER_BUSY {
            return code;
        }
        if attempt < rounds {
            if let Some(logf) = logf {
                logf(
                    "warn",
                    &format!("TURN bind 整轮丢包（{attempt}/{rounds}），1s 后重试"),
                );
            }
            tokio::time::sleep(TURN_BIND_ROUND_DELAY).await;
        }
    }
    turn_engage_tcp_fallback(session, code, logf).await
}

/// TCP 兜底：UDP 全丢时经本地 shim 转走 TCP 长连接（只改 sock/host/port）。
pub async fn turn_engage_tcp_fallback(
    session: &Arc<TurnSession>,
    udp_code: i32,
    logf: Option<&LogFn>,
) -> i32 {
    let (existing_tcp, prefer_port, host, port, sock) = {
        let data = session.lock();
        let prefer_port = data
            .sock
            .as_ref()
            .and_then(|sock| sock.local_addr().ok())
            .map(|addr| i32::from(addr.port()))
            .unwrap_or(0);
        (
            session
                .tcp
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            prefer_port,
            data.host.clone(),
            data.port,
            data.sock.clone(),
        )
    };
    if existing_tcp.is_some() {
        return udp_code;
    }
    if let Some(logf) = logf {
        logf("warn", "TURN UDP bind 无响应，启用 TCP 兜底承载");
    }
    drop(sock);
    let channel = match super::turn_tcp::turn_tcp_open(&host, port, prefer_port).await {
        Ok(channel) => channel,
        Err(err) => {
            if let Some(logf) = logf {
                logf("warn", &format!("TURN TCP 兜底连接失败: {err}"));
            }
            return udp_code;
        }
    };
    let shim_port = channel.shim_port();
    {
        let mut data = session.lock();
        data.sock = Some(channel.client_socket());
        data.host = "127.0.0.1".to_owned();
        data.port = shim_port;
    }
    *session.tcp.lock().unwrap_or_else(PoisonError::into_inner) = Some(channel);

    let mut code = TURN_BIND_SERVER_BUSY;
    for attempt in 1..=TURN_TCP_BIND_ROUNDS {
        code = turn_bind_once(session).await;
        if code != TURN_BIND_SERVER_BUSY {
            break;
        }
        if attempt < TURN_TCP_BIND_ROUNDS {
            tokio::time::sleep(TURN_BIND_ROUND_DELAY).await;
        }
    }
    if let Some(logf) = logf {
        if code == TURN_BIND_OK {
            logf("warn", "TURN TCP 兜底 bind 成功（UDP 通路已死）");
        } else {
            logf("warn", &format!("TURN TCP 兜底 bind 失败 code={code}"));
        }
    }
    code
}

/// 单轮 BIND：0/900/1800/2700/3600ms 五次重发，总窗口 4.6s。
pub async fn turn_bind_once(session: &Arc<TurnSession>) -> i32 {
    let (sock, endpoint, ticket) = {
        let data = session.lock();
        let Some(sock) = data.sock.clone() else {
            return TURN_BIND_SERVER_BUSY;
        };
        let endpoint = turn_endpoint_locked(&data);
        (sock, endpoint, session.ticket.clone())
    };
    let Some(endpoint) = endpoint else {
        return TURN_BIND_SERVER_BUSY;
    };

    let ticket_bytes = ticket.as_bytes();
    let mut packet = vec![0u8; 4 + 16 + 1 + 2 + ticket_bytes.len()];
    turn_pack_header(&mut packet, TURN_TYPE_BIND);
    packet[4..20].copy_from_slice(&session.session_id);
    packet[20] = session.role;
    packet[21..23].copy_from_slice(&(ticket_bytes.len() as u16).to_be_bytes());
    packet[23..].copy_from_slice(ticket_bytes);

    let deadline = Instant::now() + TURN_BIND_TIMEOUT;
    let mut buf = [0u8; 64];
    let mut sent = 0usize;
    let mut next_send_at = Instant::now();
    while Instant::now() < deadline {
        let now = Instant::now();
        if sent < TURN_BIND_MAX_SENDS && now >= next_send_at {
            udp_send_to(Some(&sock), &packet, endpoint);
            sent += 1;
            next_send_at = now + Duration::from_millis(TURN_BIND_RESEND_MS);
        }
        let wait = TURN_BIND_POLL.min(deadline.saturating_duration_since(Instant::now()));
        if wait.is_zero() {
            break;
        }
        let Ok(received) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await else {
            continue;
        };
        let Ok((n, _)) = received else {
            continue;
        };
        if n >= 22 && buf[0] == 0x56 && buf[1] == 0x4C && buf[3] == TURN_TYPE_BIND_RESULT {
            let mut sid = [0u8; 16];
            sid.copy_from_slice(&buf[4..20]);
            if sid == session.session_id && buf[20] == session.role {
                let code = i32::from(buf[21]);
                session.lock().bound = code == TURN_BIND_OK;
                return code;
            }
        }
    }
    TURN_BIND_SERVER_BUSY
}

// ---- UdpPath 编解码：rudp 帧 ↔ TURN DATA ----

/// v1 DATA 包封（24 字节头 + 载荷）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnPathCodec {
    pub session_id: [u8; 16],
    pub from_role: u8,
    pub to_role: u8,
}

impl PathCodec for TurnPathCodec {
    fn encode(&self, frame: &[u8]) -> Vec<u8> {
        TurnPathCodec::encode(self, frame)
    }

    fn decode(&self, packet: &[u8]) -> Option<Vec<u8>> {
        TurnPathCodec::decode(self, packet)
    }
}

impl TurnPathCodec {
    pub fn encode(&self, frame: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 4 + 16 + 1 + 1 + 2 + frame.len()];
        turn_pack_header(&mut out, TURN_TYPE_DATA);
        out[4..20].copy_from_slice(&self.session_id);
        out[20] = self.from_role;
        out[21] = self.to_role;
        out[22..24].copy_from_slice(&(frame.len() as u16).to_be_bytes());
        out[24..].copy_from_slice(frame);
        out
    }

    pub fn decode(&self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 24
            || packet[0] != 0x56
            || packet[1] != 0x4C
            || packet[3] != TURN_TYPE_DATA
        {
            return None;
        }
        if packet[4..20] != self.session_id {
            return None;
        }
        let payload_len = usize::from(u16::from_be_bytes([packet[22], packet[23]]));
        if 24 + payload_len > packet.len() {
            return None;
        }
        Some(packet[24..24 + payload_len].to_vec())
    }
}

/// 4 字节头：56 4C <version> <type>。
pub fn turn_pack_header(buf: &mut [u8], packet_type: u8) {
    buf[0] = 0x56;
    buf[1] = 0x4C;
    buf[2] = TURN_PROTOCOL_VERSION;
    buf[3] = packet_type;
}

/// 由 host:port 构造 UDP 目标（解析失败返回 None）。
pub fn turn_udp_addr_host_port(host: &str, port: i32) -> Option<SocketAddr> {
    let ip: IpAddr = host.parse().ok()?;
    if port <= 0 {
        return None;
    }
    Some(SocketAddr::new(ip, port as u16))
}

// ---- 保活开关（会话外部持有）----

/// TURN 会话保活定时器（15s 一拍）。
pub struct TurnKeepalive {
    done: Arc<AtomicBool>,
}

impl TurnKeepalive {
    /// 起保活循环：每 15s 调一次 send_keepalive。
    pub fn start(session: Arc<TurnSession>) -> Arc<Self> {
        let flag = Arc::new(AtomicBool::new(false));
        let handle = Self { done: flag.clone() };
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(TURN_KEEPALIVE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // 首拍立即触发与 Go ticker 一致（Go 首拍在间隔后，这里跳过一拍）
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if flag.load(SeqCst) {
                    return;
                }
                session.send_keepalive();
            }
        });
        Arc::new(handle)
    }

    /// 停保活循环（幂等）。
    pub fn stop(&self) {
        self.done.store(true, SeqCst);
    }
}

// ---- 标准 TURN 凭证拉取（/relay/stdturn/cred）----

#[derive(Debug, serde::Serialize)]
struct CredBody<'a> {
    #[serde(rename = "roomCode")]
    room_code: &'a str,
    #[serde(rename = "clientId")]
    client_id: &'a str,
    token: &'a str,
    #[serde(rename = "nodeId")]
    node_id: &'a str,
}

/// 拉取标准 TURN 凭证（失败落 net log 并返回 None）。
pub async fn std_turn_fetch_cred(
    api: &ApiClient,
    base_url: &str,
    room_code: &str,
    client_id: &str,
    token: &str,
    node_id: &str,
    logf: Option<&LogFn>,
) -> Option<TurnCredential> {
    let body = CredBody {
        room_code,
        client_id,
        token,
        node_id,
    };
    match api
        .post::<TurnCredential>(base_url, "/relay/stdturn/cred", &body)
        .await
    {
        Err(error) => {
            // 错误码（MISSING_FIELDS/INVALID_TOKEN/NODE_OFFLINE/RATE_LIMITED）是唯一线索
            let code = if error.code.is_empty() {
                "NETWORK".to_owned()
            } else {
                error.code.clone()
            };
            if let Some(logf) = logf {
                logf(
                    "warn",
                    &format!("标准 TURN 凭证被拒: error={code} message={}", error.message),
                );
            }
            None
        }
        Ok(credential) => {
            if credential.host.is_empty()
                || credential.port <= 0
                || credential.username.is_empty()
                || credential.password.is_empty()
            {
                if let Some(logf) = logf {
                    logf("warn", "标准 TURN 凭证字段不全");
                }
                return None;
            }
            Some(credential)
        }
    }
}

/// 供信令发送用的数据表（保持 Go map 语义：键序无关）。
pub type SignalData = BTreeMap<&'static str, serde_json::Value>;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_node(id: &str, sessions: i32, max_sessions: i32) -> TurnNodeInfo {
        TurnNodeInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 3478,
            std_turn_port: 0,
            sessions,
            max_sessions,
        }
    }

    #[test]
    fn constants_match_go_values() {
        assert_eq!(TURN_PROTOCOL_VERSION, 1);
        assert_eq!(TURN_KEEPALIVE_INTERVAL, Duration::from_secs(15));
        assert_eq!(TURN_PING_PROBE_COUNT, 6);
        assert_eq!(TURN_PING_TIMEOUT, Duration::from_millis(800));
        assert_eq!(TURN_PROBE_TOTAL_BUDGET, Duration::from_secs(4));
        assert_eq!(TURN_BIND_TIMEOUT, Duration::from_millis(4600));
        assert_eq!(TURN_FETCH_MAX_ATTEMPTS, 4);
        assert_eq!(TURN_FETCH_RETRY_DELAY, Duration::from_millis(800));
        assert_eq!(TURN_NODE_CACHE_TTL, Duration::from_secs(60));
        assert_eq!(TURN_PROBE_MAX_NODES, 8);
        assert!((TURN_STICKY_DISCOUNT - 0.8).abs() < f64::EPSILON);
        assert_eq!(TURN_BIND_ROUND_DELAY, Duration::from_secs(1));
        assert_eq!(TURN_TCP_BIND_ROUNDS, 2);
        assert_eq!(TURN_BIND_RESEND_MS, 900);
        assert_eq!(TURN_BIND_MAX_SENDS, 5);
    }

    #[test]
    fn bind_result_codes_match_mod() {
        assert_eq!(TURN_BIND_OK, 0);
        assert_eq!(TURN_BIND_BAD_TICKET, 1);
        assert_eq!(TURN_BIND_TICKET_EXPIRED, 2);
        assert_eq!(TURN_BIND_SESSION_FULL, 3);
        assert_eq!(TURN_BIND_ROLE_CONFLICT, 4);
        assert_eq!(TURN_BIND_SERVER_BUSY, 5);
    }

    #[test]
    fn load_rank_and_score_prefer_sticky_and_low_rtt() {
        assert_eq!(turn_load_rank(&sample_node("a", 3, 0)), 0.0);
        assert_eq!(turn_load_rank(&sample_node("a", 3, 4)), 0.75);

        turn_reset_sticky_node();
        let plain = TurnProbeResult {
            node: sample_node("a", 0, 0),
            rtt_ms: 100,
        };
        assert_eq!(turn_probe_score(&plain), 100.0);
        turn_remember_good_node("a");
        assert_eq!(turn_probe_score(&plain), 80.0);
        let unreachable = TurnProbeResult {
            node: sample_node("a", 0, 0),
            rtt_ms: -1,
        };
        assert_eq!(turn_probe_score(&unreachable), f64::MAX);
        // 负载比叠加：rtt × (1 + 0.75) × 0.8
        let loaded = TurnProbeResult {
            node: sample_node("a", 3, 4),
            rtt_ms: 100,
        };
        assert!((turn_probe_score(&loaded) - 140.0).abs() < 1e-9);
        turn_reset_sticky_node();
    }

    #[test]
    fn path_codec_matches_go_layout_and_rejects_foreign() {
        let mut session_id = [0u8; 16];
        for (index, byte) in session_id.iter_mut().enumerate() {
            *byte = (index + 1) as u8;
        }
        let codec = TurnPathCodec {
            session_id,
            from_role: TURN_ROLE_GUEST,
            to_role: TURN_ROLE_HOST,
        };
        let frame = [0x56, 0x4C, 0x03, 0, 0, 0, 1, 0, 0, 0, 2, 0, 3, b'a', b'b'];
        let packet = codec.encode(&frame);
        assert_eq!(packet.len(), 24 + frame.len());
        assert_eq!(
            &packet[..4],
            &[0x56, 0x4C, TURN_PROTOCOL_VERSION, TURN_TYPE_DATA]
        );
        assert_eq!(&packet[4..20], &session_id);
        assert_eq!(packet[20], TURN_ROLE_GUEST);
        assert_eq!(packet[21], TURN_ROLE_HOST);
        assert_eq!(
            u16::from_be_bytes([packet[22], packet[23]]) as usize,
            frame.len()
        );
        assert_eq!(codec.decode(&packet), Some(frame.to_vec()));

        // 负例：非本会话 / 非 DATA / 声明长度越界 / 过短
        let other = TurnPathCodec {
            session_id: [9u8; 16],
            ..codec
        };
        assert_eq!(other.decode(&packet), None);
        let mut bad_type = packet.clone();
        bad_type[3] = TURN_TYPE_KEEPALIVE;
        assert_eq!(codec.decode(&bad_type), None);
        assert_eq!(codec.decode(&packet[..30]), None);
        assert_eq!(codec.decode(&packet[..20]), None);
        assert_eq!(codec.decode(b"hello world, not turn"), None);
    }

    #[test]
    fn keepalive_and_bind_packet_layouts() {
        let mut packet = [0u8; 21];
        turn_pack_header(&mut packet, TURN_TYPE_KEEPALIVE);
        assert_eq!(&packet[..4], &[0x56, 0x4C, 1, TURN_TYPE_KEEPALIVE]);

        let ticket = b"tkt-123";
        let mut bind = vec![0u8; 4 + 16 + 1 + 2 + ticket.len()];
        turn_pack_header(&mut bind, TURN_TYPE_BIND);
        bind[20] = TURN_ROLE_GUEST;
        bind[21..23].copy_from_slice(&(ticket.len() as u16).to_be_bytes());
        bind[23..].copy_from_slice(ticket);
        assert_eq!(bind.len(), 4 + 16 + 1 + 2 + ticket.len());
        assert_eq!(
            u16::from_be_bytes([bind[21], bind[22]]) as usize,
            ticket.len()
        );
    }

    #[test]
    fn udp_addr_requires_valid_ip_and_positive_port() {
        assert_eq!(
            turn_udp_addr_host_port("203.0.113.7", 41240),
            Some("203.0.113.7:41240".parse().unwrap())
        );
        assert_eq!(turn_udp_addr_host_port("evil.com", 41240), None);
        assert_eq!(turn_udp_addr_host_port("203.0.113.7", 0), None);
        assert_eq!(
            turn_udp_addr_host_port("2001:db8::1", 40001).map(|a| a.port()),
            Some(40001)
        );
    }
}
