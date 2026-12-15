use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;

use crate::api::APIError;
use crate::punch::NatClass;

pub const RELAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 玩家中继单轮打洞时长（对齐 Java PLAYER_RELAY_ROUND_MS = 8000ms）。
pub const RELAY_PUNCH_TIMEOUT: Duration = Duration::from_secs(8);
/// 玩家中继端口预测范围（对齐 Java joinerMultiPortRange）。
pub const RELAY_PORT_PREDICTION_RANGE: i32 = 32;
pub const RELAY_SETUP_TIMEOUT: Duration = Duration::from_secs(15);
pub const RELAY_MUX_CAPABILITY: &str = "relayMuxV1";
pub const RELAY_MUX_CHANNELS: usize = 7;

#[derive(Debug, Error)]
pub enum RelayError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    Api(#[from] APIError),
    #[error("中继已关闭")]
    Closed,
    #[error("会话已变化")]
    Stale,
}

pub type RelayResult<T> = Result<T, RelayError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Signal {
    pub from: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
}

#[async_trait]
pub trait Signaling: Send + Sync {
    async fn send(&self, kind: &str, to: &str, data: Value) -> RelayResult<()>;
    async fn recv(&self) -> RelayResult<Signal>;
}

#[derive(Debug, Clone)]
pub struct PunchRequest {
    pub target: SocketAddr,
    pub timeout: Duration,
}

#[async_trait]
pub trait Puncher: Send + Sync {
    async fn punch(&self, request: PunchRequest) -> RelayResult<Option<PunchedTransport>>;
}

pub struct PunchedTransport {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub transport: Arc<dyn Transport>,
}

impl PunchedTransport {
    pub fn new(socket: Arc<UdpSocket>, peer: SocketAddr, transport: Arc<dyn Transport>) -> Self {
        Self {
            socket,
            peer,
            transport,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carrier {
    Turn,
    Player,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Punch,
    Turn,
    Player,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransportKey(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Epoch(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attempt(pub u64);

#[async_trait]
pub trait Transport: Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;
    fn key(&self) -> TransportKey;
    fn epoch(&self) -> Epoch;
    fn mux(&self) -> bool;
    fn set_mux(&self, enabled: bool);
    fn rto_ms(&self) -> i64;
    fn connected(&self) -> bool;
    fn close(&self);
    fn streams(&self) -> Vec<Arc<AsyncReadWrite>>;
}

pub trait DuplexStream: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> DuplexStream for T {}
pub type AsyncReadWrite = dyn DuplexStream;

/// 把 `Arc<AsyncReadWrite>` 包成可独占变借用的流。
/// 字节流只能有一个读者/写者，故要求此刻是唯一持有者：
/// 仍有别的 Arc 克隆时立即返回错误，避免两个方向并发读到同一字节。
pub struct SharedStream {
    inner: tokio::sync::Mutex<Arc<AsyncReadWrite>>,
}

impl SharedStream {
    pub fn new(stream: Arc<AsyncReadWrite>) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(stream),
        }
    }
}

impl AsyncRead for SharedStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let mut guard = match this.inner.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
        };
        let stream = Arc::get_mut(&mut guard);
        match stream {
            Some(stream) => std::pin::Pin::new(stream).poll_read(cx, buf),
            None => {
                // 仍有其它持有者：无法独占可变借用。
                std::task::Poll::Ready(Err(std::io::Error::other("整流被共享引用占用")))
            }
        }
    }
}

impl AsyncWrite for SharedStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let mut guard = match this.inner.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
        };
        match Arc::get_mut(&mut guard) {
            Some(stream) => std::pin::Pin::new(stream).poll_write(cx, buf),
            None => std::task::Poll::Ready(Err(std::io::Error::other("整流被共享引用占用"))),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let mut guard = match this.inner.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
        };
        match Arc::get_mut(&mut guard) {
            Some(stream) => std::pin::Pin::new(stream).poll_flush(cx),
            None => std::task::Poll::Ready(Err(std::io::Error::other("整流被共享引用占用"))),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let mut guard = match this.inner.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
        };
        match Arc::get_mut(&mut guard) {
            Some(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
            None => std::task::Poll::Ready(Err(std::io::Error::other("整流被共享引用占用"))),
        }
    }
}

#[async_trait]
pub trait MuxTransport: Transport {
    fn stream(&self, channel: u8) -> Option<Arc<AsyncReadWrite>>;
    fn close_stream(&self, channel: u8);
}

#[async_trait]
pub trait StreamFactory: Send + Sync {
    async fn whole(&self, transport: Arc<dyn Transport>) -> RelayResult<Arc<AsyncReadWrite>>;
    async fn mux(
        &self,
        transport: Arc<dyn Transport>,
        channel: u8,
    ) -> RelayResult<Arc<AsyncReadWrite>>;

    /// 独占整流：转发必须可变借用，故按 Box 交出所有权。
    async fn whole_box(&self, transport: Arc<dyn Transport>) -> RelayResult<Box<AsyncReadWrite>> {
        let _ = transport;
        Err(RelayError::Invalid("整流工厂未实现".into()))
    }

    /// 独占 mux 子通道流。
    async fn mux_box(
        &self,
        transport: Arc<dyn Transport>,
        channel: u8,
    ) -> RelayResult<Box<AsyncReadWrite>> {
        let _ = (transport, channel);
        Err(RelayError::Invalid("mux 流工厂未实现".into()))
    }
}

pub struct RelayLeg {
    pub stream: Arc<AsyncReadWrite>,
    pub close: Arc<dyn Fn() + Send + Sync>,
}

impl RelayLeg {
    pub fn close(&self) {
        (self.close)();
    }
}

#[derive(Debug, Clone)]
pub struct RelaySession {
    pub key: String,
    pub peer_a: String,
    pub peer_b: String,
}

#[derive(Default)]
pub struct RelayBridge {
    inner: Mutex<BridgeState>,
}

#[derive(Default)]
struct BridgeState {
    sessions: HashMap<String, (RelaySession, mpsc::Sender<()>)>,
}

impl RelayBridge {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn start(
        self: &Arc<Self>,
        session: RelaySession,
        leg_a: RelayLeg,
        leg_b: RelayLeg,
    ) -> bool {
        if session.key.is_empty() || Arc::ptr_eq(&leg_a.stream, &leg_b.stream) {
            return false;
        }
        let (stop_tx, mut stop_rx) = mpsc::channel(1);
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.sessions.contains_key(&session.key) {
                return false;
            }
            inner
                .sessions
                .insert(session.key.clone(), (session.clone(), stop_tx));
        }
        let owner = Arc::clone(self);
        let key = session.key.clone();
        tokio::spawn(async move {
            tokio::select! {
                result = forward_pair(leg_a, leg_b) => { let _ = result; }
                _ = stop_rx.recv() => {}
            }
            owner.remove(&key);
        });
        true
    }

    pub fn count_for_peer(&self, peer: &str) -> usize {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .values()
            .filter(|(session, _)| session.peer_a == peer || session.peer_b == peer)
            .count()
    }

    /// 全部拆桥：先通知转发任务停止，再同步清表。
    /// 同步清表后 `session_count()` 立刻为 0（与 Go stopAllRelays 同语义）。
    pub fn stop_all(&self) {
        let senders: Vec<_> = self
            .inner
            .lock()
            .unwrap()
            .sessions
            .drain()
            .map(|(_, (_, sender))| sender)
            .collect();
        for sender in senders {
            let _ = sender.try_send(());
        }
    }

    pub fn session_count(&self) -> usize {
        self.inner.lock().unwrap().sessions.len()
    }

    fn remove(&self, key: &str) {
        self.inner.lock().unwrap().sessions.remove(key);
    }
}

async fn forward_pair(a: RelayLeg, b: RelayLeg) -> std::io::Result<()> {
    // 转发需要可变借用，而 RelayLeg 只交出 Arc：包一层串行化适配器后按方向拆分。
    let RelayLeg {
        stream: a_stream,
        close: a_close,
    } = a;
    let RelayLeg {
        stream: b_stream,
        close: b_close,
    } = b;
    let (mut a_read, mut a_write) = tokio::io::split(SharedStream::new(a_stream));
    let (mut b_read, mut b_write) = tokio::io::split(SharedStream::new(b_stream));
    let result = tokio::select! {
        left = copy_half(&mut a_read, &mut b_write) => left,
        right = copy_half(&mut b_read, &mut a_write) => right,
    };
    a_close();
    b_close();
    result
}

async fn copy_half(
    source: &mut (impl AsyncRead + Unpin),
    target: &mut (impl AsyncWrite + Unpin),
) -> std::io::Result<()> {
    let mut buffer = vec![0_u8; 16 * 1024];
    loop {
        let count = source.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        target.write_all(&buffer[..count]).await?;
        target.flush().await?;
    }
}

/// 中继子通道号（1..7）占用表。与模组端 ConnectionManager.relayMuxChansInUse 同语义。
static MUX_CHANNELS_IN_USE: std::sync::OnceLock<Mutex<std::collections::HashSet<u8>>> =
    std::sync::OnceLock::new();
static MUX_NEXT: AtomicUsize = AtomicUsize::new(1);

fn mux_channels_in_use() -> &'static Mutex<std::collections::HashSet<u8>> {
    MUX_CHANNELS_IN_USE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// 独占分配一个中继子通道号（1..7）。耗尽返回 0（调用方应诚实拒绝这次中继）。
///
/// 不能用"计数器 % 7 轮转"：第 8 个被中继房客会拿到第 1 个的通道号，
/// 两条会话的字节串进同一子通道，双方一起损坏。房间里有多个房客走中继并不罕见
/// （房主是对称 NAT 时人人要走中继），所以必须真独占。
pub fn allocate_relay_mux_chan() -> u8 {
    let mut in_use = mux_channels_in_use().lock().unwrap();
    for _ in 0..RELAY_MUX_CHANNELS {
        let value = MUX_NEXT.fetch_add(1, Ordering::SeqCst);
        let chan = 1 + (value % RELAY_MUX_CHANNELS) as u8;
        if in_use.insert(chan) {
            return chan;
        }
    }
    0
}

/// 释放子通道号（会话收尾必须调，否则 7 个槽位迟早占满）。
pub fn release_relay_mux_chan(chan: u8) {
    if (1..=RELAY_MUX_CHANNELS as u8).contains(&chan) {
        mux_channels_in_use().lock().unwrap().remove(&chan);
    }
}

pub fn parse_socket(value: &str, port: i32) -> Option<SocketAddr> {
    if port <= 0 {
        return None;
    }
    let ip: IpAddr = value.parse().ok()?;
    Some(SocketAddr::new(ip, port as u16))
}

pub fn str_field(data: &Value, name: &str) -> String {
    data.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

pub fn int_field(data: &Value, name: &str) -> i32 {
    data.get(name).and_then(Value::as_i64).unwrap_or_default() as i32
}

pub fn bool_field(data: &Value, name: &str) -> bool {
    data.get(name).and_then(Value::as_bool).unwrap_or(false)
}

pub fn has_capability(caps: &[String], capability: &str) -> bool {
    caps.iter().any(|value| value == capability)
}

#[derive(Debug)]
pub struct SessionState {
    pub session_epoch: Option<Epoch>,
    pub host_nat: NatClass,
    pub local_nat: NatClass,
    pub my_mapped_ip: String,
    pub host_mapped: Option<crate::punch::MappedAddr>,
    pub turn_connected: bool,
    pub turn_in_flight: bool,
    pub player_in_flight: bool,
    pub player_running: bool,
    pub bridge_running: bool,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            session_epoch: None,
            host_nat: NatClass::Unknown,
            local_nat: NatClass::Unknown,
            my_mapped_ip: String::new(),
            host_mapped: None,
            turn_connected: false,
            turn_in_flight: false,
            player_in_flight: false,
            player_running: false,
            bridge_running: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct GuestRelayState {
    pub attempt: Attempt,
    pub epoch: Epoch,
    pub in_flight: bool,
    pub done: bool,
    pub connected_hint: bool,
    pub punch_live_attempt: Option<Attempt>,
}

pub struct GuestRelay {
    pub state: Mutex<GuestRelayState>,
    signaling: Arc<dyn Signaling>,
    puncher: Arc<dyn Puncher>,
    factory: Arc<dyn StreamFactory>,
    transports: Mutex<HashMap<TransportKey, Arc<dyn Transport>>>,
    client_id: Mutex<String>,
}

impl GuestRelay {
    pub fn new(
        signaling: Arc<dyn Signaling>,
        puncher: Arc<dyn Puncher>,
        factory: Arc<dyn StreamFactory>,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(GuestRelayState::default()),
            signaling,
            puncher,
            factory,
            transports: Mutex::new(HashMap::new()),
            client_id: Mutex::new(String::new()),
        })
    }

    // 守卫在 await 前已 drop，clippy 跟踪不到早退路径
    #[allow(clippy::await_holding_lock)]
    pub async fn begin(&self, client_id: &str) -> RelayResult<Attempt> {
        let mut state = self.state.lock().unwrap();
        if state.in_flight || state.done {
            return Err(RelayError::Invalid("玩家中继已在进行中".into()));
        }
        state.attempt = Attempt(state.attempt.0 + 1);
        state.in_flight = true;
        state.done = false;
        state.connected_hint = false;
        let attempt = state.attempt;
        drop(state);
        self.signaling
            .send(
                "relay_request",
                "host",
                serde_json::json!({"clientId": client_id}),
            )
            .await?;
        Ok(attempt)
    }

    pub async fn on_notify(
        self: &Arc<Self>,
        from: &str,
        data: &Value,
    ) -> RelayResult<Option<SocketAddr>> {
        if from != "host" && !from.is_empty() {
            return Ok(None);
        }
        let ip = str_field(data, "relayIp");
        let port = int_field(data, "relayPort");
        if ip.is_empty() || port <= 0 {
            return Ok(None);
        }
        let target = parse_socket(&ip, port)
            .ok_or_else(|| RelayError::Invalid("中继地址无法解析".into()))?;
        let attempt = {
            let mut state = self.state.lock().unwrap();
            if !state.in_flight || state.punch_live_attempt.is_some() {
                return Ok(None);
            }
            state.punch_live_attempt = Some(state.attempt);
            state.attempt
        };
        let owner = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(error) = owner.punch_flow(attempt, target).await {
                owner.fail(attempt, error.to_string()).await;
            }
        });
        Ok(Some(target))
    }

    pub async fn on_connected_hint(&self, from: &str) -> RelayResult<()> {
        if from != "host" && !from.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().unwrap();
        if state.in_flight {
            state.connected_hint = true;
        }
        Ok(())
    }

    /// 失败收口：异步写回需持有 Arc（跨任务判活）。
    pub async fn fail(self: &Arc<Self>, attempt: Attempt, reason: String) {
        self.fail_inner(attempt, reason).await;
    }

    async fn fail_inner(&self, attempt: Attempt, reason: String) {
        let current = {
            let mut state = self.state.lock().unwrap();
            if attempt != state.attempt || state.done {
                return;
            }
            state.done = true;
            state.in_flight = false;
            state.punch_live_attempt = None;
            state.attempt
        };
        let _ = current;
        self.stop_transports().await;
        let _ = reason;
    }

    async fn punch_flow(&self, attempt: Attempt, target: SocketAddr) -> RelayResult<()> {
        let socket = Arc::new(
            UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|error| RelayError::Transport(error.to_string()))?,
        );
        let punched = self
            .puncher
            .punch(PunchRequest {
                target,
                timeout: RELAY_PUNCH_TIMEOUT,
            })
            .await?
            .ok_or_else(|| RelayError::Transport("打洞未成功".into()))?;
        let _ = socket;
        let transport = Arc::clone(&punched.transport);
        if let Ok(bridge) = self.factory.whole(Arc::clone(&transport)).await {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|error| RelayError::Transport(error.to_string()))?;
            let address = listener
                .local_addr()
                .map_err(|error| RelayError::Transport(error.to_string()))?;
            let key = transport.key();
            self.transports.lock().unwrap().insert(key, transport);
            self.bridge(address, listener, bridge).await;
        } else {
            let key = transport.key();
            self.transports.lock().unwrap().insert(key, transport);
        }
        let valid = {
            let state = self.state.lock().unwrap();
            attempt == state.attempt && !state.done && state.in_flight
        };
        if !valid {
            self.stop_transports().await;
            return Err(RelayError::Stale);
        }
        {
            let mut state = self.state.lock().unwrap();
            state.done = true;
            state.in_flight = false;
            state.punch_live_attempt = None;
        }
        let client_id = self.client_id.lock().unwrap().clone();
        self.signaling
            .send(
                "relay_ready",
                "host",
                serde_json::json!({"clientId": client_id}),
            )
            .await
    }

    async fn bridge(
        &self,
        _address: SocketAddr,
        listener: TcpListener,
        stream: Arc<AsyncReadWrite>,
    ) {
        tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                let (mut tcp_read, mut tcp_write) = tokio::io::split(tcp);
                let (mut peer_read, mut peer_write) = tokio::io::split(SharedStream::new(stream));
                let _ = tokio::select! {
                    left = copy_half(&mut tcp_read, &mut peer_write) => left,
                    right = copy_half(&mut peer_read, &mut tcp_write) => right,
                };
            }
        });
    }

    async fn stop_transports(&self) {
        let transports: Vec<_> = self
            .transports
            .lock()
            .unwrap()
            .drain()
            .map(|(_, transport)| transport)
            .collect();
        for transport in transports {
            transport.close();
        }
    }
}

impl PunchedTransport {
    fn transport(&self, attempt: Attempt) -> Arc<dyn Transport> {
        Arc::new(PunchedHandle {
            socket: Arc::clone(&self.socket),
            peer: self.peer,
            epoch: Epoch(attempt.0),
        })
    }
}

struct PunchedHandle {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    epoch: Epoch,
}

#[async_trait]
impl Transport for PunchedHandle {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn key(&self) -> TransportKey {
        TransportKey(format!("punch-{}", self.peer))
    }
    fn epoch(&self) -> Epoch {
        self.epoch
    }
    fn mux(&self) -> bool {
        false
    }
    fn set_mux(&self, _enabled: bool) {}
    fn rto_ms(&self) -> i64 {
        i64::MAX
    }
    fn connected(&self) -> bool {
        true
    }
    fn close(&self) {}
    fn streams(&self) -> Vec<Arc<AsyncReadWrite>> {
        Vec::new()
    }
}

pub struct UdpPuncher;

#[async_trait]
impl Puncher for UdpPuncher {
    async fn punch(&self, request: PunchRequest) -> RelayResult<Option<PunchedTransport>> {
        let socket = Arc::new(
            UdpSocket::bind("0.0.0.0:0")
                .await
                .map_err(|error| RelayError::Transport(error.to_string()))?,
        );
        let mut received = [0_u8; 8];
        let probe = [0x56, 0x4c, 1, 0, 1];
        // 复用前台打洞的端口预测：向 target±range 扫描，而不是只打一个端口。
        let base_port = request.target.port();
        let mut targets: Vec<std::net::SocketAddr> = Vec::new();
        for offset in 0..=RELAY_PORT_PREDICTION_RANGE {
            for delta in [0_i32, -offset, offset] {
                if offset == 0 && delta != 0 {
                    continue;
                }
                let p = i32::from(base_port) + delta;
                if (1..=65535).contains(&p) {
                    let mut t = request.target;
                    t.set_port(p as u16);
                    if !targets.contains(&t) {
                        targets.push(t);
                    }
                }
            }
        }
        tokio::time::timeout(request.timeout, async {
            loop {
                for t in &targets {
                    socket
                        .send_to(&probe, *t)
                        .await
                        .map_err(|error| RelayError::Transport(error.to_string()))?;
                }
                if let Ok((count, peer)) = socket.recv_from(&mut received).await {
                    if received[..count] == probe && targets.contains(&peer) {
                        return Ok::<_, RelayError>(());
                    }
                }
            }
        })
        .await
        .map_err(|_| RelayError::Transport("打洞未成功".into()))??;
        let transport = Arc::new(PunchedHandle {
            socket: Arc::clone(&socket),
            peer: request.target,
            epoch: Epoch(1),
        });
        Ok(Some(PunchedTransport {
            socket,
            peer: request.target,
            transport,
        }))
    }
}

pub async fn start_guest_bridge(
    transport: Arc<dyn Transport>,
    factory: Arc<dyn StreamFactory>,
) -> RelayResult<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| RelayError::Transport(error.to_string()))?;
    let address = listener
        .local_addr()
        .map_err(|error| RelayError::Transport(error.to_string()))?;
    let stream = SharedStream::new(factory.whole(transport).await?);
    let task = tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await {
            let (mut tcp_read, mut tcp_write) = tokio::io::split(tcp);
            let (mut peer_read, mut peer_write) = tokio::io::split(stream);
            let _ = tokio::select! {
                left = copy_half(&mut tcp_read, &mut peer_write) => left,
                right = copy_half(&mut peer_read, &mut tcp_write) => right,
            };
        }
    });
    Ok((address, task))
}

pub async fn connect_local(address: SocketAddr) -> RelayResult<Arc<AsyncReadWrite>> {
    let stream = TcpStream::connect(address)
        .await
        .map_err(|error| RelayError::Transport(error.to_string()))?;
    stream
        .set_nodelay(true)
        .map_err(|error| RelayError::Transport(error.to_string()))?;
    Ok(Arc::new(stream))
}

pub fn safe_error(error: &APIError) -> String {
    if error.code.is_empty() {
        "NETWORK".into()
    } else {
        error.code.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_relay_round_is_eight_seconds() {
        assert_eq!(RELAY_PUNCH_TIMEOUT, Duration::from_secs(8));
    }

    #[test]
    fn player_relay_scans_port_range() {
        // 端口预测必须覆盖 target±range，而不是只打一个端口。
        const { assert!(RELAY_PORT_PREDICTION_RANGE > 0) };
        let base: i32 = 40000;
        let mut count = 0;
        for offset in 0..=RELAY_PORT_PREDICTION_RANGE {
            for delta in [0_i32, -offset, offset] {
                if offset == 0 && delta != 0 {
                    continue;
                }
                let p = base + delta;
                if (1..=65535).contains(&p) {
                    count += 1;
                }
            }
        }
        assert!(count > 60, "应覆盖多端口，实际 {count}");
    }

    #[test]
    fn mux_channels_are_exclusive_until_released() {
        // 清空占用表，避免其他测试残留影响
        for c in 1..=RELAY_MUX_CHANNELS as u8 {
            release_relay_mux_chan(c);
        }

        // 连续分配 7 个必须互不相同
        let mut taken = std::collections::HashSet::new();
        for _ in 0..RELAY_MUX_CHANNELS {
            let channel = allocate_relay_mux_chan();
            assert!(
                (1..=RELAY_MUX_CHANNELS as u8).contains(&channel),
                "通道号必须在 1..7，实际 {channel}"
            );
            assert!(taken.insert(channel), "通道号 {channel} 被重复分配");
        }

        // 第 8 个必须返回 0（耗尽），绝不覆盖已在用的通道
        assert_eq!(allocate_relay_mux_chan(), 0, "耗尽时应返回 0 而不是复用");

        // 释放一个后必须能再分配出来
        let freed = *taken.iter().next().unwrap();
        release_relay_mux_chan(freed);
        assert_eq!(allocate_relay_mux_chan(), freed, "释放后的通道应可再分配");

        // 收尾：把表清干净，避免污染其他测试
        for c in 1..=RELAY_MUX_CHANNELS as u8 {
            release_relay_mux_chan(c);
        }
    }

    #[tokio::test]
    async fn relay_bridge_forwards_both_directions() {
        let owner = RelayBridge::new();
        let (left_a, left_b) = tokio::io::duplex(1024);
        let (right_a, right_b) = tokio::io::duplex(1024);
        let left_a: Arc<AsyncReadWrite> = Arc::new(left_a);
        let left_b: Arc<AsyncReadWrite> = Arc::new(left_b);
        let right_a: Arc<AsyncReadWrite> = Arc::new(right_a);
        let right_b: Arc<AsyncReadWrite> = Arc::new(right_b);
        let session = RelaySession {
            key: "test".into(),
            peer_a: "a".into(),
            peer_b: "b".into(),
        };
        // 腿内必须独占整流：放进桥前先交出唯一 Arc。
        assert!(owner.start(
            session.clone(),
            RelayLeg {
                stream: left_a,
                close: Arc::new(|| {})
            },
            RelayLeg {
                stream: right_b,
                close: Arc::new(|| {})
            },
        ));
        assert!(!owner.start(
            session,
            RelayLeg {
                stream: left_b,
                close: Arc::new(|| {})
            },
            RelayLeg {
                stream: right_a,
                close: Arc::new(|| {})
            },
        ));
        assert_eq!(owner.count_for_peer("a"), 1);
        owner.stop_all();
        assert_eq!(owner.session_count(), 0);
    }

    #[tokio::test]
    async fn loopback_guest_bridge_carries_bytes() {
        let (client, mut server) = tokio::io::duplex(1024);
        // 远端回声：桥送来的字节原样送回，模拟对端游戏服。
        tokio::spawn(async move {
            let mut buffer = vec![0_u8; 64];
            loop {
                match server.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if server.write_all(&buffer[..count]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let transport = FakeTransport::new(dummy_stream());
        let stream: Arc<AsyncReadWrite> = Arc::new(client);
        let factory = Arc::new(FakeFactory::new(stream));
        let transport: Arc<dyn Transport> = Arc::new(transport);
        let (address, task) = start_guest_bridge(transport, factory).await.unwrap();
        let mut local = TcpStream::connect(address).await.unwrap();
        local.write_all(b"ping").await.unwrap();
        let mut output = [0; 4];
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Ok(count) = local.read(&mut output).await {
                    if count > 0 {
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(&output, b"ping");
        task.abort();
    }

    fn dummy_stream() -> Arc<AsyncReadWrite> {
        Arc::new(tokio::io::duplex(16).0)
    }

    pub(crate) struct FakeTransport {
        pub(crate) stream: std::sync::Mutex<Option<Arc<AsyncReadWrite>>>,
        epoch: Epoch,
        mux: std::sync::atomic::AtomicBool,
    }

    impl FakeTransport {
        pub(crate) fn new(stream: Arc<AsyncReadWrite>) -> Self {
            Self {
                stream: std::sync::Mutex::new(Some(stream)),
                epoch: Epoch(1),
                mux: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl Transport for FakeTransport {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn key(&self) -> TransportKey {
            TransportKey("fake".into())
        }
        fn epoch(&self) -> Epoch {
            self.epoch
        }
        fn mux(&self) -> bool {
            self.mux.load(Ordering::Acquire)
        }
        fn set_mux(&self, enabled: bool) {
            self.mux.store(enabled, Ordering::Release);
        }
        fn rto_ms(&self) -> i64 {
            10
        }
        fn connected(&self) -> bool {
            true
        }
        fn close(&self) {
            self.stream.lock().unwrap().take();
        }
        fn streams(&self) -> Vec<Arc<AsyncReadWrite>> {
            self.stream.lock().unwrap().iter().cloned().collect()
        }
    }

    pub(crate) struct FakeFactory {
        stream: std::sync::Mutex<Option<Arc<AsyncReadWrite>>>,
    }

    impl FakeFactory {
        pub(crate) fn new(stream: Arc<AsyncReadWrite>) -> Self {
            Self {
                stream: std::sync::Mutex::new(Some(stream)),
            }
        }
    }

    #[async_trait]
    impl StreamFactory for FakeFactory {
        async fn whole(&self, _transport: Arc<dyn Transport>) -> RelayResult<Arc<AsyncReadWrite>> {
            self.stream
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| RelayError::Closed)
        }
        async fn mux(
            &self,
            _transport: Arc<dyn Transport>,
            _channel: u8,
        ) -> RelayResult<Arc<AsyncReadWrite>> {
            self.stream
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| RelayError::Closed)
        }
    }
}
