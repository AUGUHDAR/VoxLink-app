//! 标准 TURN 客户端（Go std_turn.go 逐函数迁移，RFC 5766/8656 + RFC 5389）：
//! 401 探 realm/nonce → 带凭证 Allocate → CreatePermission + ChannelBind →
//! Refresh 保活 240s。报文编解码复用 protocol/turn.rs，本文件不出现第二份实现。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU16, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use super::turn::{
    decode_xor_address, long_term_key, parse_message, ChannelDataCodec, MessageBuilder,
    TurnMessage, ATTR_CHANNEL_NUMBER, ATTR_LIFETIME, ATTR_NONCE, ATTR_REALM,
    ATTR_REQUESTED_TRANSPORT, ATTR_SOFTWARE, ATTR_USERNAME, ATTR_XOR_PEER_ADDRESS,
    ATTR_XOR_RELAYED_ADDRESS, DEFAULT_LIFETIME, MT_ALLOCATE_ERROR, MT_ALLOCATE_REQUEST,
    MT_ALLOCATE_SUCCESS, MT_CHANNEL_BIND_REQUEST, MT_CHANNEL_BIND_SUCCESS,
    MT_CREATE_PERMISSION_REQUEST, MT_CREATE_PERMISSION_SUCCESS, MT_REFRESH_REQUEST, TRANSPORT_UDP,
};
use crate::transport::rudp_conn::{udp_send_to, LogFn};

// ---- 常量（逐条抄录）----

pub const STD_TURN_CHANNEL_BASE: u16 = 0x4000;
pub const STD_TURN_TX_MAX_ROUNDS: usize = 4;
pub const STD_TURN_TX_RTO: Duration = Duration::from_millis(500);
pub const STD_TURN_PROBE_TRIES: usize = 3;
pub const STD_TURN_PROBE_ROUND_BUDGET: Duration = Duration::from_secs(3);
pub const STD_TURN_RECV_BUF_LEN: usize = 2048;
pub const STD_TURN_SOFTWARE: &str = "voxlink";

/// 标准 TURN 会话：Allocate 成功即持有 relay 地址；ChannelBind 后进入数据面。
pub struct StdTurnSession {
    pub sock: Arc<UdpSocket>,
    pub server_addr: SocketAddr,
    pub username: String,
    pub auth_key: Vec<u8>,
    pub realm: String,
    pub nonce: String,
    relay_addr: Mutex<Option<SocketAddr>>,
    peer_addr: Mutex<Option<SocketAddr>>,
    channel: AtomicU16,
    lifetime_sec: AtomicI64,
}

impl StdTurnSession {
    /// 会话端点（节点地址）。
    pub fn endpoint(&self) -> SocketAddr {
        self.server_addr
    }

    pub fn relay_addr(&self) -> Option<SocketAddr> {
        *self
            .relay_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn peer_addr(&self) -> Option<SocketAddr> {
        *self
            .peer_addr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn channel(&self) -> u16 {
        self.channel.load(SeqCst)
    }

    pub fn lifetime_sec(&self) -> i64 {
        self.lifetime_sec.load(SeqCst)
    }
}

/// 单次事务结果；`None` 表示超时/无匹配响应。
fn std_turn_transact(
    sock: &Arc<UdpSocket>,
    server_addr: SocketAddr,
    request: &MessageBuilder,
    integrity_key: Option<&[u8]>,
    total_budget: Duration,
) -> Option<TurnMessage> {
    let packet = request.build(integrity_key);
    let deadline = Instant::now() + total_budget;
    let mut buf = vec![0u8; STD_TURN_RECV_BUF_LEN];
    let mut rto = STD_TURN_TX_RTO;
    let mut round = 0usize;

    while Instant::now() < deadline && round < STD_TURN_TX_MAX_ROUNDS {
        udp_send_to(Some(sock), &packet, server_addr);
        round += 1;
        let round_end = (Instant::now() + rto).min(deadline);
        while Instant::now() < round_end {
            // 同步轮询：Go 用 SetReadDeadline(roundEnd) + 阻塞读。
            let wait = round_end.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            let Ok(received) = poll_once(sock, &mut buf, wait) else {
                break;
            };
            let Some((n, _)) = received else {
                break;
            };
            if let Some(message) = parse_message(&buf[..n]) {
                if message.transaction_id == *request.transaction_id() {
                    return Some(message);
                }
            }
        }
        rto *= 3;
    }
    None
}

/// 单次非阻塞尝试：在 `wait` 内收一个包（超时返回 Ok(None)）。
fn poll_once(
    sock: &Arc<UdpSocket>,
    buf: &mut [u8],
    wait: Duration,
) -> Result<Option<(usize, SocketAddr)>, ()> {
    // try_recv_from 免阻塞；忙等粒度 1ms，与 Go 的 100ms 读超时同量级
    let deadline = Instant::now() + wait;
    loop {
        match sock.try_recv_from(buf) {
            Ok(value) => return Ok(Some(value)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return Err(()),
        }
    }
}

/// 异步版事务（供 async 上下文调用；语义与同步版一致）。
async fn std_turn_transact_async(
    sock: &Arc<UdpSocket>,
    server_addr: SocketAddr,
    request: &MessageBuilder,
    integrity_key: Option<&[u8]>,
    total_budget: Duration,
) -> Option<TurnMessage> {
    let packet = request.build(integrity_key);
    let deadline = Instant::now() + total_budget;
    let mut buf = vec![0u8; STD_TURN_RECV_BUF_LEN];
    let mut rto = STD_TURN_TX_RTO;
    let mut round = 0usize;

    while Instant::now() < deadline && round < STD_TURN_TX_MAX_ROUNDS {
        udp_send_to(Some(sock), &packet, server_addr);
        round += 1;
        let round_end = (Instant::now() + rto).min(deadline);
        loop {
            let wait = round_end.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            let Ok(received) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await else {
                break;
            };
            let Ok((n, _)) = received else {
                break;
            };
            if let Some(message) = parse_message(&buf[..n]) {
                if message.transaction_id == *request.transaction_id() {
                    return Some(message);
                }
            }
        }
        rto *= 3;
    }
    None
}

// ---- 公开 API ----

/// Allocate：无凭证探 401 拿 realm/nonce（最多 3 发）→ 带凭证重试 → relay 地址。
pub async fn std_turn_allocate(
    host: &str,
    port: i32,
    username: &str,
    password: &str,
    timeout_ms: i32,
) -> Option<Arc<StdTurnSession>> {
    if !(1..=65535).contains(&port) {
        return None;
    }
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let sock = Arc::new(sock);
    let server_addr: SocketAddr = format!("{host}:{port}").parse().ok()?;
    let budget = Duration::from_millis(u64::try_from(timeout_ms.max(0)).unwrap_or(0));

    // 第一轮：无凭证 → 401 + REALM + NONCE（单发会被 CGNAT 丢包判死，故最多 3 发）
    let mut challenge: Option<TurnMessage> = None;
    let probe_budget = budget.min(STD_TURN_PROBE_ROUND_BUDGET);
    for _ in 0..STD_TURN_PROBE_TRIES {
        if challenge.is_some() {
            break;
        }
        let mut probe = MessageBuilder::new(MT_ALLOCATE_REQUEST);
        probe.put_u32(ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP << 24);
        probe.put_str(ATTR_SOFTWARE, STD_TURN_SOFTWARE);
        challenge = std_turn_transact_async(&sock, server_addr, &probe, None, probe_budget).await;
    }
    let challenge = challenge?;
    if challenge.message_type != MT_ALLOCATE_ERROR || challenge.error_code != 401 {
        return None;
    }
    let realm = String::from_utf8_lossy(challenge.attr(ATTR_REALM)?).into_owned();
    let nonce = String::from_utf8_lossy(challenge.attr(ATTR_NONCE)?).into_owned();
    let key = long_term_key(username, &realm, password);

    // 第二轮：带凭证 Allocate
    let mut request = MessageBuilder::new(MT_ALLOCATE_REQUEST);
    request.put_u32(ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP << 24);
    request.put_str(ATTR_USERNAME, username);
    request.put_str(ATTR_REALM, &realm);
    request.put_str(ATTR_NONCE, &nonce);
    request.put_str(ATTR_SOFTWARE, STD_TURN_SOFTWARE);
    let ok = std_turn_transact_async(&sock, server_addr, &request, Some(&key), budget).await?;
    if ok.message_type != MT_ALLOCATE_SUCCESS {
        return None;
    }
    let relayed = ok.attr(ATTR_XOR_RELAYED_ADDRESS)?;
    let relay_addr = decode_xor_address(relayed, &ok.transaction_id)?;

    let lifetime = match ok.attr(ATTR_LIFETIME) {
        Some(value) if value.len() == 4 => {
            i64::from(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
        }
        _ => i64::from(DEFAULT_LIFETIME),
    };
    Some(Arc::new(StdTurnSession {
        sock,
        server_addr,
        username: username.to_owned(),
        auth_key: key.to_vec(),
        realm,
        nonce,
        relay_addr: Mutex::new(Some(relay_addr)),
        peer_addr: Mutex::new(None),
        channel: AtomicU16::new(0),
        lifetime_sec: AtomicI64::new(lifetime),
    }))
}

/// CreatePermission（对端 relay IP）+ ChannelBind（对端 relay 地址 → channel）。
pub async fn std_turn_channel_bind(
    session: &Arc<StdTurnSession>,
    peer_addr: SocketAddr,
    channel: u16,
    timeout_ms: i32,
) -> bool {
    let budget = Duration::from_millis(u64::try_from(timeout_ms.max(0)).unwrap_or(0));

    let mut permission = MessageBuilder::new(MT_CREATE_PERMISSION_REQUEST);
    permission.put_str(ATTR_USERNAME, &session.username);
    permission.put_str(ATTR_REALM, &session.realm);
    permission.put_str(ATTR_NONCE, &session.nonce);
    // CreatePermission 只带 IP，端口清零（RFC 5766 §9.2）
    let permission_peer = SocketAddr::new(peer_addr.ip(), 0);
    permission.put_xor_address(ATTR_XOR_PEER_ADDRESS, permission_peer);
    let permission_reply = std_turn_transact_async(
        &session.sock,
        session.server_addr,
        &permission,
        Some(&session.auth_key),
        budget,
    )
    .await;
    match permission_reply {
        Some(reply) if reply.message_type == MT_CREATE_PERMISSION_SUCCESS => {}
        _ => return false,
    }

    let mut bind = MessageBuilder::new(MT_CHANNEL_BIND_REQUEST);
    bind.put_str(ATTR_USERNAME, &session.username);
    bind.put_str(ATTR_REALM, &session.realm);
    bind.put_str(ATTR_NONCE, &session.nonce);
    let mut channel_number = [0u8; 4];
    channel_number[..2].copy_from_slice(&channel.to_be_bytes());
    bind.put(ATTR_CHANNEL_NUMBER, &channel_number);
    bind.put_xor_address(ATTR_XOR_PEER_ADDRESS, peer_addr);
    let bind_reply = std_turn_transact_async(
        &session.sock,
        session.server_addr,
        &bind,
        Some(&session.auth_key),
        budget,
    )
    .await;
    match bind_reply {
        Some(reply) if reply.message_type == MT_CHANNEL_BIND_SUCCESS => {
            *session
                .peer_addr
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(peer_addr);
            session.channel.store(channel, SeqCst);
            true
        }
        _ => false,
    }
}

/// Refresh 保活（发了就算；lifetime_sec=0 即删除 allocation）。
pub fn std_turn_refresh_quiet(session: &Arc<StdTurnSession>, lifetime_sec: u32) {
    let mut request = MessageBuilder::new(MT_REFRESH_REQUEST);
    request.put_str(ATTR_USERNAME, &session.username);
    request.put_str(ATTR_REALM, &session.realm);
    request.put_str(ATTR_NONCE, &session.nonce);
    request.put_u32(ATTR_LIFETIME, lifetime_sec);
    let packet = request.build(Some(&session.auth_key));
    udp_send_to(Some(&session.sock), &packet, session.server_addr);
}

/// ChannelBind 保活重发（channel 10min 幂等刷新）。
pub fn std_turn_channel_bind_quiet(session: &Arc<StdTurnSession>) {
    let peer_addr = session.peer_addr();
    let channel = session.channel();
    let (Some(peer_addr), true) = (peer_addr, channel != 0) else {
        return;
    };
    let mut bind = MessageBuilder::new(MT_CHANNEL_BIND_REQUEST);
    bind.put_str(ATTR_USERNAME, &session.username);
    bind.put_str(ATTR_REALM, &session.realm);
    bind.put_str(ATTR_NONCE, &session.nonce);
    let mut channel_number = [0u8; 4];
    channel_number[..2].copy_from_slice(&channel.to_be_bytes());
    bind.put(ATTR_CHANNEL_NUMBER, &channel_number);
    bind.put_xor_address(ATTR_XOR_PEER_ADDRESS, peer_addr);
    let packet = bind.build(Some(&session.auth_key));
    udp_send_to(Some(&session.sock), &packet, session.server_addr);
}

/// 拆除：Refresh(lifetime=0)（socket 由调用方关闭，与 Go 一致）。
pub fn std_turn_close(session: &Arc<StdTurnSession>) {
    std_turn_refresh_quiet(session, 0);
}

/// ChannelData 包封（复用 turn.rs 的 ChannelDataCodec）。
pub fn std_turn_path_codec(channel: u16) -> ChannelDataCodec {
    ChannelDataCodec::new(channel)
}

// ---- 保活定时器（240s Refresh + ChannelBind）----

/// 标准 TURN 保活间隔（stdTurnKeepaliveEvery）。
pub const STD_TURN_KEEPALIVE_EVERY: Duration = Duration::from_secs(240);

/// 标准 TURN 保活循环句柄。
pub struct StdTurnKeepalive {
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl StdTurnKeepalive {
    /// 起保活：每 240s 发 Refresh(600) + ChannelBind（发了就算）。
    pub fn start(session: Arc<StdTurnSession>) -> Arc<Self> {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(STD_TURN_KEEPALIVE_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if flag.load(SeqCst) {
                    return;
                }
                std_turn_refresh_quiet(&session, DEFAULT_LIFETIME);
                std_turn_channel_bind_quiet(&session);
            }
        });
        Arc::new(Self { stop })
    }

    /// 停保活（幂等）。
    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
    }
}

/// 同步事务的公开薄封装（用例/同步上下文用）。
pub fn std_turn_transact_blocking(
    session: &Arc<StdTurnSession>,
    request: &MessageBuilder,
    integrity_key: Option<&[u8]>,
    total_budget: Duration,
) -> Option<TurnMessage> {
    std_turn_transact(
        &session.sock,
        session.server_addr,
        request,
        integrity_key,
        total_budget,
    )
}

/// 日志用：把凭证错误码落到 net log（调用点统一口径）。
pub fn log_std_turn_cred_rejected(logf: Option<&LogFn>, code: &str, message: &str) {
    if let Some(logf) = logf {
        logf(
            "warn",
            &format!("标准 TURN 凭证被拒: error={code} message={message}"),
        );
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket as TokioUdpSocket;

    #[test]
    fn constants_match_go_values() {
        assert_eq!(STD_TURN_CHANNEL_BASE, 0x4000);
        assert_eq!(STD_TURN_TX_MAX_ROUNDS, 4);
        assert_eq!(STD_TURN_TX_RTO, Duration::from_millis(500));
        assert_eq!(STD_TURN_PROBE_TRIES, 3);
        assert_eq!(STD_TURN_PROBE_ROUND_BUDGET, Duration::from_secs(3));
        assert_eq!(STD_TURN_RECV_BUF_LEN, 2048);
        assert_eq!(STD_TURN_KEEPALIVE_EVERY, Duration::from_secs(240));
        assert_eq!(DEFAULT_LIFETIME, 600);
    }

    #[test]
    fn channel_data_codec_is_reused_from_turn_module() {
        let codec = std_turn_path_codec(STD_TURN_CHANNEL_BASE);
        let packet = codec.encode(b"frame");
        assert_eq!(codec.decode(&packet), Some(b"frame".to_vec()));
        // 异通道必须被拒（ChannelBind 之后只有本通道有效）
        assert_eq!(std_turn_path_codec(0x4001).decode(&packet), None);
        assert_eq!(codec.decode(&[0x3f, 0xff, 0, 1, 9]), None);
    }

    /// 假 TURN 节点：401 挑战 → 凭证 Allocate 成功。
    async fn spawn_fake_node(
        drop_probes: usize,
    ) -> (
        Arc<TokioUdpSocket>,
        usize,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let socket = Arc::new(TokioUdpSocket::bind("127.0.0.1:0").await.unwrap());
        let port = socket.local_addr().unwrap().port() as usize;
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = socket.clone();
        let counter = probes.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let Ok((n, from)) = served.recv_from(&mut buf).await else {
                    return;
                };
                let Some(message) = parse_message(&buf[..n]) else {
                    continue;
                };
                if message.message_type != MT_ALLOCATE_REQUEST {
                    continue;
                }
                if message.attr(ATTR_USERNAME).is_none() {
                    let seen = counter.fetch_add(1, SeqCst);
                    if seen < drop_probes {
                        continue; // 模拟 CGNAT 丢包
                    }
                    let mut challenge = MessageBuilder::with_transaction_id(
                        MT_ALLOCATE_ERROR,
                        message.transaction_id,
                    );
                    challenge.put(0x0009, &[0, 0, 4, 1, b'4', b'0', b'1']);
                    challenge.put_str(ATTR_REALM, "voxlink");
                    challenge.put_str(ATTR_NONCE, "nonce-1");
                    let _ = served.send_to(&challenge.build(None), from).await;
                    continue;
                }
                let mut ok = MessageBuilder::with_transaction_id(
                    MT_ALLOCATE_SUCCESS,
                    message.transaction_id,
                );
                ok.put_xor_address(
                    ATTR_XOR_RELAYED_ADDRESS,
                    "198.51.100.7:40000".parse().unwrap(),
                );
                ok.put_u32(ATTR_LIFETIME, DEFAULT_LIFETIME);
                let _ = served.send_to(&ok.build(None), from).await;
            }
        });
        (socket, port, probes)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allocate_retries_lost_probe_and_reads_relay() {
        // 回环用例串行，避免互抢端口
        let _serial = crate::loopback_test_lock().await;
        let (socket, port, probes) = spawn_fake_node(2).await;
        // 探测窗口给 800ms：前两发被"丢包"模拟吞掉时要等满窗口才重试，
        // 400ms 在 CI 机器负载高时会连带把第三发也超时（已知偶发）。
        let session =
            std_turn_allocate("127.0.0.1", port as i32, "1789000000:alice", "s3cr3t", 800)
                .await
                .expect("前两发被吞仍要重试到第三发并成功");
        assert_eq!(probes.load(SeqCst), 3);
        assert_eq!(
            session.relay_addr(),
            Some("198.51.100.7:40000".parse().unwrap())
        );
        assert_eq!(session.lifetime_sec(), 600);
        assert_eq!(session.endpoint(), socket.local_addr().unwrap());
        assert_eq!(session.realm, "voxlink");
        assert_eq!(session.nonce, "nonce-1");
        std_turn_close(&session);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allocate_probe_is_bounded_when_node_is_silent() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (socket, port, probes) = spawn_fake_node(usize::MAX).await;
        let started = Instant::now();
        assert!(std_turn_allocate("127.0.0.1", port as i32, "u", "p", 400)
            .await
            .is_none());
        assert!(
            probes.load(SeqCst) <= STD_TURN_PROBE_TRIES,
            "探包次数必须有上界"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "探测必须收敛");
        drop(socket);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allocate_rejects_unreachable_and_invalid_port() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        // 未监听的端口必须失败（本机回环，无公网访问）
        let socket = TokioUdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        assert!(std_turn_allocate("127.0.0.1", port as i32, "u", "p", 300)
            .await
            .is_none());
        assert!(std_turn_allocate("127.0.0.1", 0, "u", "p", 300)
            .await
            .is_none());
    }
}
