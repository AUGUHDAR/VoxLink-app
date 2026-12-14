//! 房客侧互通直连，逐函数迁移自 fed_connect.go。
//!
//! HL 房客只走 TCP fed 桥。
//! 不碰打洞、玩家中继与 TURN。

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{fed_dial, fed_strip_brackets, FedLog, FED_BRIDGE_BUFFER_SIZE, FED_LOCAL_HOST};
use crate::fed_state::{room_fed_address, room_is_happy_link, RoomMap};

/// conn:state 的互通阶段名。
pub const FED_PHASE: &str = "fed";
/// 连接中提示。
pub const FED_TEXT_SETUP: &str = "正在通过互通中继连接房间...";
/// 连接失败提示。
pub const FED_TEXT_FAILED: &str = "互通房间连接失败";

/// 单次连接上限。
pub const FED_JOINER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 内层拨号次数。
pub const FED_JOINER_INNER_ATTEMPTS: u32 = 3;
/// 内层退避步长。
pub const FED_JOINER_INNER_RETRY_STEP: Duration = Duration::from_millis(500);
/// 外层重试次数。
pub const FED_JOINER_OUTER_RETRIES: u32 = 3;
/// 外层退避步长。
pub const FED_JOINER_OUTER_RETRY_STEP: Duration = Duration::from_secs(1);
/// 本地监听 backlog。
pub const FED_JOINER_BACKLOG: u16 = 50;
/// 本地桥读空闲超时。
pub const FED_BRIDGE_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// 本地 accept 轮询间隔。
pub const FED_ACCEPT_POLL_TIMEOUT: Duration = Duration::from_secs(10);
/// 取消轮询粒度。
pub const FED_SLEEP_POLL: Duration = Duration::from_millis(100);

/// 互通连接状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FedStatus {
    Trying,
    Success,
    Failed,
}

/// 状态回调：状态、本地地址、文案。
pub type FedNotify = Arc<dyn Fn(FedStatus, &str, &str) + Send + Sync>;

/// 连接重试时序，默认值照抄 Go。
#[derive(Debug, Clone, Copy)]
pub struct FedRetryPolicy {
    pub connect_timeout: Duration,
    pub inner_attempts: u32,
    pub inner_step: Duration,
    pub outer_retries: u32,
    pub outer_step: Duration,
}

impl Default for FedRetryPolicy {
    fn default() -> Self {
        Self {
            connect_timeout: FED_JOINER_CONNECT_TIMEOUT,
            inner_attempts: FED_JOINER_INNER_ATTEMPTS,
            inner_step: FED_JOINER_INNER_RETRY_STEP,
            outer_retries: FED_JOINER_OUTER_RETRIES,
            outer_step: FED_JOINER_OUTER_RETRY_STEP,
        }
    }
}

/// 房客侧本地桥。
pub struct FedJoiner {
    log: Option<FedLog>,
    policy: FedRetryPolicy,
    running: AtomicBool,
    cancelled: AtomicBool,
    state: Mutex<JoinerState>,
}

struct JoinerState {
    next_generation: u64,
    active: Option<ActiveJoiner>,
    host: String,
    host_port: i32,
    pairs: HashMap<u64, CancellationToken>,
    next_pair: u64,
}

struct ActiveJoiner {
    generation: u64,
    token: CancellationToken,
    local_addr: String,
    port: i32,
}

impl FedJoiner {
    /// 建一份桥，重试时序取 Go 默认值。
    pub fn new(log: Option<FedLog>) -> Arc<Self> {
        Self::with_policy(log, FedRetryPolicy::default())
    }

    fn with_policy(log: Option<FedLog>, policy: FedRetryPolicy) -> Arc<Self> {
        Arc::new(Self {
            log,
            policy,
            running: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            state: Mutex::new(JoinerState {
                next_generation: 1,
                active: None,
                host: String::new(),
                host_port: 0,
                pairs: HashMap::new(),
                next_pair: 1,
            }),
        })
    }

    /// 是否仍在运行。
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// 当前本地桥端口，无桥为 -1。
    pub fn current_joiner_port(&self) -> i32 {
        self.state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .map(|active| active.port)
            .unwrap_or(-1)
    }

    /// 填进 MC 的本地地址。
    pub fn local_addr(&self) -> String {
        self.state
            .lock()
            .unwrap()
            .active
            .as_ref()
            .map(|active| active.local_addr.clone())
            .unwrap_or_default()
    }

    /// 建/复用本地桥，返回端口与地址。
    pub async fn connect_to_host(self: &Arc<Self>, host: &str, port: i32) -> Option<(i32, String)> {
        self.cancelled.store(false, Ordering::Relaxed);
        if self.running.load(Ordering::Relaxed) {
            let port = self.current_joiner_port();
            if port > 0 {
                return Some((port, self.local_addr()));
            }
            self.disconnect();
        }
        if host.contains(':') {
            let resolved = fed_strip_brackets(host);
            if tokio::net::lookup_host((resolved, 0u16)).await.is_err() {
                self.log("warn", "IPv6 地址预解析失败");
            }
        }
        self.connect_to_host_with_retry(host, port).await
    }

    async fn connect_to_host_with_retry(
        self: &Arc<Self>,
        host: &str,
        port: i32,
    ) -> Option<(i32, String)> {
        let mut attempt = 0;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if self.running.load(Ordering::Relaxed) {
                let current = self.current_joiner_port();
                if current > 0 {
                    return Some((current, self.local_addr()));
                }
            }
            self.running.store(true, Ordering::Relaxed);

            if let Some(result) = self.attempt_bridge(host, port, attempt).await {
                return Some(result);
            }
            if attempt >= self.policy.outer_retries || self.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            let delay = self.policy.outer_step * (attempt + 1);
            if !self.sleep_interruptible(delay).await {
                return None;
            }
            if self.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            attempt += 1;
        }
    }

    async fn attempt_bridge(
        self: &Arc<Self>,
        host: &str,
        port: i32,
        attempt: u32,
    ) -> Option<(i32, String)> {
        if self.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        self.log(
            "info",
            &format!(
                "互通 joiner：连接中继 {}:{}（第 {}/{} 轮）",
                host,
                port,
                attempt + 1,
                self.policy.outer_retries + 1
            ),
        );
        let Some(host_socket) = self.try_connect_with_retry(host, port).await else {
            self.log(
                "error",
                &format!("互通 joiner：无法连接中继 {}:{}", host, port),
            );
            self.running.store(false, Ordering::Relaxed);
            return None;
        };
        self.log("info", "互通 joiner：已连上中继");

        let (listener, local_port) = match self.listen_local().await {
            Ok(listening) => listening,
            Err(error) => {
                self.log("error", &format!("互通 joiner：本地桥创建失败: {error}"));
                self.running.store(false, Ordering::Relaxed);
                return None;
            }
        };
        let token = CancellationToken::new();
        let generation = self.set_joiner(&token, local_port, host, port);
        self.log("info", "互通 joiner：本地桥已就绪，转发至中继");
        // 复用前再设一次 nodelay
        let _ = host_socket.set_nodelay(true);

        let joiner = Arc::clone(self);
        tokio::spawn(async move {
            // 首个 MC 客户端复用这条预连中继
            joiner
                .accept_loop(listener, Some(host_socket), generation, token)
                .await;
        });
        Some((local_port, self.local_addr()))
    }

    async fn listen_local(&self) -> std::io::Result<(TcpListener, i32)> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port() as i32;
        Ok((listener, port))
    }

    async fn try_connect_with_retry(&self, host: &str, port: i32) -> Option<TcpStream> {
        if host.is_empty() {
            return None;
        }
        for attempt in 1..=self.policy.inner_attempts {
            self.log(
                "info",
                &format!(
                    "互通 joiner：拨号 {}:{}（{}/{}）",
                    host, port, attempt, self.policy.inner_attempts
                ),
            );
            match fed_dial(host, port, self.policy.connect_timeout).await {
                Ok(conn) => {
                    self.log("info", "互通 joiner：拨号成功");
                    return Some(conn);
                }
                Err(error) => {
                    self.log(
                        "warn",
                        &format!(
                            "互通 joiner：拨号失败（{}/{}）: {}",
                            attempt, self.policy.inner_attempts, error
                        ),
                    );
                    if attempt < self.policy.inner_attempts
                        && !self
                            .sleep_interruptible(self.policy.inner_step * attempt)
                            .await
                    {
                        return None;
                    }
                }
            }
        }
        None
    }

    /// 取消即短路的分段睡眠。
    async fn sleep_interruptible(&self, duration: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return false;
            }
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                return true;
            }
            tokio::time::sleep(remain.min(FED_SLEEP_POLL)).await;
        }
    }

    async fn accept_loop(
        self: Arc<Self>,
        listener: TcpListener,
        mut preconnected: Option<TcpStream>,
        generation: u64,
        token: CancellationToken,
    ) {
        let mut first = true;
        loop {
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            let accepted = tokio::select! {
                _ = token.cancelled() => break,
                outcome = tokio::time::timeout(FED_ACCEPT_POLL_TIMEOUT, listener.accept()) => {
                    match outcome {
                        Ok(Ok((stream, _))) => Some(stream),
                        Ok(Err(_)) => break,
                        Err(_) => None,
                    }
                }
            };
            let Some(client) = accepted else { continue };
            let _ = client.set_nodelay(true);
            self.log("info", "互通 joiner：MC 客户端已连入本地桥");

            let host_socket = if first && preconnected.is_some() {
                first = false;
                preconnected.take()
            } else {
                let (host, port) = self.current_target();
                self.try_connect_with_retry(&host, port).await
            };
            let Some(host_socket) = host_socket else {
                self.log("error", "互通 joiner：为该客户端建中继通道失败");
                drop(client);
                continue;
            };

            let pair = token.child_token();
            let id = self.add_pair(pair.clone());
            let (client_read, client_write) = client.into_split();
            let (host_read, host_write) = host_socket.into_split();
            tokio::spawn(bridge_direction(
                Arc::clone(&self),
                id,
                pair.clone(),
                client_read,
                host_write,
            ));
            tokio::spawn(bridge_direction(
                Arc::clone(&self),
                id,
                pair,
                host_read,
                client_write,
            ));
        }
        drop(preconnected);
        drop(listener);
        self.clear_joiner(generation);
    }

    /// 断桥并释放监听。
    pub fn disconnect(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.running.store(false, Ordering::Relaxed);
        let (pairs, active) = {
            let mut state = self.state.lock().unwrap();
            let pairs = state
                .pairs
                .drain()
                .map(|(_, token)| token)
                .collect::<Vec<_>>();
            (pairs, state.active.take())
        };
        for token in pairs {
            token.cancel();
        }
        if let Some(active) = active {
            active.token.cancel();
        }
    }

    fn set_joiner(
        &self,
        token: &CancellationToken,
        local_port: i32,
        host: &str,
        host_port: i32,
    ) -> u64 {
        let mut state = self.state.lock().unwrap();
        let generation = state.next_generation;
        state.next_generation += 1;
        state.active = Some(ActiveJoiner {
            generation,
            token: token.clone(),
            local_addr: format!("{}:{}", FED_LOCAL_HOST, local_port),
            port: local_port,
        });
        state.host = host.to_owned();
        state.host_port = host_port;
        generation
    }

    fn clear_joiner(&self, generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation)
        {
            state.active = None;
        }
    }

    fn current_target(&self) -> (String, i32) {
        let state = self.state.lock().unwrap();
        (state.host.clone(), state.host_port)
    }

    fn add_pair(&self, token: CancellationToken) -> u64 {
        let mut state = self.state.lock().unwrap();
        let id = state.next_pair;
        state.next_pair += 1;
        state.pairs.insert(id, token);
        id
    }

    fn remove_pair(&self, id: u64) {
        self.state.lock().unwrap().pairs.remove(&id);
    }

    fn log(&self, level: &str, message: &str) {
        if let Some(log) = &self.log {
            log(level, message);
        }
    }
}

/// 单向搬运，任一方向结束即成对关闭。
async fn bridge_direction(
    joiner: Arc<FedJoiner>,
    id: u64,
    pair: CancellationToken,
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
) {
    let mut buffer = vec![0u8; FED_BRIDGE_BUFFER_SIZE];
    loop {
        if !joiner.running.load(Ordering::Relaxed) {
            break;
        }
        let read = tokio::select! {
            _ = pair.cancelled() => break,
            outcome = tokio::time::timeout(FED_BRIDGE_READ_TIMEOUT, from.read(&mut buffer)) => outcome,
        };
        match read {
            Err(_) => continue,
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                let write = tokio::select! {
                    _ = pair.cancelled() => break,
                    result = to.write_all(&buffer[..n]) => result,
                };
                if write.is_err() {
                    break;
                }
            }
            Ok(Err(_)) => break,
        }
    }
    pair.cancel();
    joiner.remove_pair(id);
}

/// 末个冒号拆地址，容忍 IPv6（:10250-10258）。
pub fn split_fed_address(address: &str) -> Option<(String, i32)> {
    let separator = address.rfind(':')?;
    if separator == 0 || separator == address.len() - 1 {
        return None;
    }
    let port = address[separator + 1..].parse::<i32>().ok()?;
    Some((address[..separator].to_owned(), port))
}

/// 按远端地址族取日志标签（:421-431 Inet6Address 判定）。
pub fn fed_bridge_labels(peer: std::net::SocketAddr) -> (&'static str, &'static str) {
    if peer.is_ipv4() {
        ("MC->Host", "Host->MC")
    } else {
        ("MC->Host(IPv6)", "Host(IPv6)->MC")
    }
}

/// 校验地址后异步建桥。
pub fn connect_fed(
    joiner: &Arc<FedJoiner>,
    address: &str,
    notify: FedNotify,
) -> Option<JoinHandle<()>> {
    let Some((host, port)) = split_fed_address(address) else {
        notify(FedStatus::Failed, "", FED_TEXT_FAILED);
        return None;
    };
    notify(FedStatus::Trying, "", FED_TEXT_SETUP);
    let joiner = Arc::clone(joiner);
    Some(tokio::spawn(async move {
        match joiner.connect_to_host(&host, port).await {
            Some((port, local_addr)) if port > 0 => {
                joiner.log("info", "互通中继链路已建立");
                notify(FedStatus::Success, &local_addr, "");
            }
            _ => notify(FedStatus::Failed, "", FED_TEXT_FAILED),
        }
    }))
}

/// HL 房客入口：只走 fed 桥。
pub fn connect_fed_if_happy_link(
    joiner: &Arc<FedJoiner>,
    room: &RoomMap,
    notify: FedNotify,
) -> Option<JoinHandle<()>> {
    if !room_is_happy_link(room) {
        return None;
    }
    let address = room_fed_address(room);
    joiner.log(
        "info",
        &format!("[joinRoom] Relay-tunnel room: fedAddress={address}"),
    );
    connect_fed(joiner, &address, notify)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    fn fast_policy(outer_retries: u32) -> FedRetryPolicy {
        FedRetryPolicy {
            connect_timeout: Duration::from_millis(200),
            inner_attempts: FED_JOINER_INNER_ATTEMPTS,
            inner_step: Duration::from_millis(20),
            outer_retries,
            outer_step: Duration::from_millis(40),
        }
    }

    fn log_sink() -> (FedLog, Arc<Mutex<Vec<String>>>) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let sink_messages = Arc::clone(&messages);
        let sink: FedLog = Arc::new(move |_level, message| {
            sink_messages.lock().unwrap().push(message.to_owned());
        });
        (sink, messages)
    }

    fn notify_sink() -> (
        FedNotify,
        mpsc::UnboundedReceiver<(FedStatus, String, String)>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let sink: FedNotify = Arc::new(move |status, address, detail| {
            let _ = sender.send((status, address.to_owned(), detail.to_owned()));
        });
        (sink, receiver)
    }

    fn count_containing(messages: &Arc<Mutex<Vec<String>>>, needle: &str) -> usize {
        messages
            .lock()
            .unwrap()
            .iter()
            .filter(|message| message.contains(needle))
            .count()
    }

    async fn closed_port() -> i32 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port() as i32;
        drop(listener);
        port
    }

    async fn recv_status(
        receiver: &mut mpsc::UnboundedReceiver<(FedStatus, String, String)>,
    ) -> (FedStatus, String, String) {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("等状态超时")
            .expect("状态通道关闭")
    }

    #[test]
    fn constants_match_go() {
        assert_eq!(FED_JOINER_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(FED_JOINER_INNER_ATTEMPTS, 3);
        assert_eq!(FED_JOINER_INNER_RETRY_STEP, Duration::from_millis(500));
        assert_eq!(FED_JOINER_OUTER_RETRIES, 3);
        assert_eq!(FED_JOINER_OUTER_RETRY_STEP, Duration::from_secs(1));
        assert_eq!(FED_BRIDGE_BUFFER_SIZE, 32768);
        assert_eq!(FED_BRIDGE_READ_TIMEOUT, Duration::from_secs(60));
        assert_eq!(FED_ACCEPT_POLL_TIMEOUT, Duration::from_secs(10));
        assert_eq!(FED_LOCAL_HOST, "127.0.0.1");

        let policy = FedRetryPolicy::default();
        // 外层退避 1/2/3 秒，含首次共 4 轮
        for attempt in 1..=FED_JOINER_OUTER_RETRIES {
            assert_eq!(
                policy.outer_step * attempt,
                Duration::from_secs(attempt as u64)
            );
        }
        // 内层退避 500ms×attempt
        assert_eq!(policy.inner_step, Duration::from_millis(500));
        assert_eq!(policy.inner_step * 2, Duration::from_millis(1000));
    }

    #[test]
    fn address_split_uses_last_colon() {
        assert_eq!(
            split_fed_address("1.2.3.4:23471"),
            Some(("1.2.3.4".to_owned(), 23471))
        );
        assert_eq!(
            split_fed_address("[::1]:23471"),
            Some(("[::1]".to_owned(), 23471))
        );
        assert_eq!(
            split_fed_address("::1:23471"),
            Some(("::1".to_owned(), 23471))
        );
        // Go Atoi 放行越界端口，留给拨号层报错
        assert_eq!(
            split_fed_address("1.2.3.4:70000"),
            Some(("1.2.3.4".to_owned(), 70000))
        );
        for address in ["", "23471", ":23471", "1.2.3.4:", "1.2.3.4:port"] {
            assert_eq!(split_fed_address(address), None, "地址 {address}");
        }
    }

    #[test]
    fn bridge_labels_pick_address_family() {
        let v4: std::net::SocketAddr = "10.0.0.8:25565".parse().unwrap();
        assert_eq!(fed_bridge_labels(v4), ("MC->Host", "Host->MC"));
        let v6: std::net::SocketAddr = "[::1]:25565".parse().unwrap();
        assert_eq!(fed_bridge_labels(v6), ("MC->Host(IPv6)", "Host(IPv6)->MC"));
    }

    #[tokio::test]
    async fn inner_retry_dials_three_times_then_gives_up() {
        let (log, messages) = log_sink();
        let joiner = FedJoiner::with_policy(Some(log), fast_policy(0));
        let port = closed_port().await;

        let started = Instant::now();
        assert!(joiner.connect_to_host("127.0.0.1", port).await.is_none());
        let elapsed = started.elapsed();

        assert_eq!(count_containing(&messages, "拨号 127.0.0.1"), 3);
        // 500ms×attempt 的缩放版：20ms + 40ms
        assert!(
            elapsed >= Duration::from_millis(50),
            "退避未生效: {elapsed:?}"
        );
        assert!(!joiner.is_running());
        assert_eq!(joiner.current_joiner_port(), -1);
        assert!(joiner.local_addr().is_empty());
    }

    #[tokio::test]
    async fn outer_retry_runs_first_round_plus_three() {
        let (log, messages) = log_sink();
        let policy = FedRetryPolicy {
            connect_timeout: Duration::from_millis(200),
            inner_attempts: 1,
            inner_step: Duration::from_millis(1),
            outer_retries: FED_JOINER_OUTER_RETRIES,
            outer_step: Duration::from_millis(40),
        };
        let joiner = FedJoiner::with_policy(Some(log), policy);
        let port = closed_port().await;

        let started = Instant::now();
        assert!(joiner.connect_to_host("127.0.0.1", port).await.is_none());
        let elapsed = started.elapsed();

        assert_eq!(count_containing(&messages, "轮）"), 4);
        // 40 + 80 + 120ms
        assert!(
            elapsed >= Duration::from_millis(200),
            "退避未生效: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_short_circuits_retry_chain() {
        let (log, _messages) = log_sink();
        let joiner = FedJoiner::with_policy(Some(log), fast_policy(FED_JOINER_OUTER_RETRIES));
        let port = closed_port().await;

        let runner = Arc::clone(&joiner);
        let task = tokio::spawn(async move { runner.connect_to_host("127.0.0.1", port).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        joiner.disconnect();

        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("取消未生效")
            .unwrap();
        assert!(result.is_none());
        assert!(!joiner.is_running());
    }

    #[tokio::test]
    async fn invalid_fed_address_fails_without_dialing() {
        for address in ["", "23471", ":23471", "1.2.3.4:", "1.2.3.4:port"] {
            let joiner = FedJoiner::new(None);
            let (notify, mut statuses) = notify_sink();
            assert!(
                connect_fed(&joiner, address, notify).is_none(),
                "地址 {address}"
            );
            let (status, _address, detail) = recv_status(&mut statuses).await;
            assert_eq!(status, FedStatus::Failed);
            assert_eq!(detail, FED_TEXT_FAILED);
            assert!(!joiner.is_running());
        }
    }

    #[tokio::test]
    async fn happy_link_guest_reports_local_bridge_and_forwards() {
        let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let (forward_tx, mut forward_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (stream, _) = relay.accept().await.unwrap();
            let (mut read_half, mut write_half) = stream.into_split();
            let mut buffer = [0u8; 64];
            let n = read_half.read(&mut buffer).await.unwrap();
            forward_tx.send(buffer[..n].to_vec()).unwrap();
            write_half.write_all(b"relay-echo\n").await.unwrap();
            let n = read_half.read(&mut buffer).await.unwrap_or(0);
            forward_tx.send(buffer[..n].to_vec()).unwrap();
            let _ = read_half.read(&mut buffer).await;
        });

        let (notify, mut statuses) = notify_sink();
        let joiner = FedJoiner::with_policy(None, fast_policy(0));
        let mut room = RoomMap::new();
        room.insert("source".to_owned(), json!("happylink"));
        room.insert("fedAddress".to_owned(), json!(relay_addr.to_string()));

        let handle = connect_fed_if_happy_link(&joiner, &room, notify).expect("应发起直连桥");
        let (trying, _, trying_detail) = recv_status(&mut statuses).await;
        assert_eq!(trying, FedStatus::Trying);
        assert_eq!(trying_detail, FED_TEXT_SETUP);

        let (status, local_addr, detail) = recv_status(&mut statuses).await;
        assert_eq!(status, FedStatus::Success);
        assert_eq!(detail, "");
        assert!(
            local_addr.starts_with("127.0.0.1:"),
            "本地地址 {local_addr}"
        );
        handle.await.unwrap();

        let port: i32 = local_addr.rsplit(':').next().unwrap().parse().unwrap();
        assert_eq!(joiner.current_joiner_port(), port);
        assert_eq!(joiner.local_addr(), local_addr);
        assert!(joiner.is_running());

        let mut client = TcpStream::connect(local_addr.clone()).await.unwrap();
        client.write_all(b"mc-handshake\n").await.unwrap();
        let forwarded = tokio::time::timeout(Duration::from_secs(5), forward_rx.recv())
            .await
            .expect("中继收包超时")
            .unwrap();
        assert_eq!(forwarded, b"mc-handshake\n");

        let mut buffer = [0u8; 32];
        let n = client.read(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..n], b"relay-echo\n");

        joiner.disconnect();
        assert!(!joiner.is_running());
        assert_eq!(joiner.current_joiner_port(), -1);
    }

    #[tokio::test]
    async fn plain_room_never_arms_fed_bridge() {
        let joiner = FedJoiner::new(None);
        let (notify, mut statuses) = notify_sink();
        let mut room = RoomMap::new();
        room.insert("code".to_owned(), json!("K7M2QP"));
        assert!(connect_fed_if_happy_link(&joiner, &room, notify).is_none());
        assert!(statuses.try_recv().is_err());
        assert!(!joiner.is_running());
        assert_eq!(joiner.current_joiner_port(), -1);
    }

    #[tokio::test]
    async fn disconnect_closes_pairs_and_listener() {
        let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = relay.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 64];
                    while let Ok(n) = stream.read(&mut buffer).await {
                        if n == 0 {
                            break;
                        }
                    }
                });
            }
        });

        let joiner = FedJoiner::with_policy(None, fast_policy(0));
        let (port, local_addr) = joiner
            .connect_to_host("127.0.0.1", relay_addr.port() as i32)
            .await
            .expect("桥应建立");
        assert!(port > 0);

        let mut client = TcpStream::connect(local_addr.clone()).await.unwrap();
        client.write_all(b"hello\n").await.unwrap();
        let mut buffer = [0u8; 16];
        let _ = tokio::time::timeout(Duration::from_millis(20), client.read(&mut buffer)).await;

        joiner.disconnect();
        assert!(!joiner.is_running());
        assert_eq!(joiner.current_joiner_port(), -1);
        assert!(joiner.local_addr().is_empty());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            TcpStream::connect(local_addr.clone()).await.is_err(),
            "disconnect 后本地监听未关闭: {local_addr}"
        );
    }
}
