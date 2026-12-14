//! 房主侧互通隧道，逐函数迁移自 fed_tunnel.go。
//!
//! 裸 TCP 换行文本：HELLO 注册、PING 心跳、CONNECT 开 DATA。
//! 房主隧道须在会话起来前武装。

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{fed_join_host_port, FED_LAN_IP_FALLBACK, FED_LOCAL_HOST};
use crate::fed_state::{fed_hello_code, RoomMap, FED_KEY_HOST, FED_KEY_TOKEN, FED_KEY_TUNNEL_PORT};

/// 控制连接握手上限。
pub const FED_CONTROL_DIAL_TIMEOUT: Duration = Duration::from_secs(8);
/// 控制读阻塞上限，也是心跳粒度。
pub const FED_CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 心跳判定阈值。
pub const FED_PING_INTERVAL_MS: i64 = 8000;
/// 连续失败上限。
pub const FED_MAX_FAILURES: u32 = 8;
/// 退避步长。
pub const FED_BACKOFF_STEP_MS: i64 = 3000;
/// 退避上限。
pub const FED_BACKOFF_CAP_MS: i64 = 15000;
/// 退避提示秒数上限。
pub const FED_BACKOFF_CAP_SEC: u32 = 15;
/// DATA 连接握手上限。
pub const FED_DATA_DIAL_TIMEOUT: Duration = Duration::from_secs(8);
/// 连接本机 MC 上限。
pub const FED_LOCAL_DIAL_TIMEOUT: Duration = Duration::from_secs(5);
/// publicPort 初值。
pub const FED_INITIAL_PUBLIC_PORT: i32 = -1;
/// 单次 socket 读块。
pub const FED_LINE_READ_CHUNK: usize = 4096;
/// 管道拷贝粒度。
pub const FED_PIPE_COPY_BUF_SIZE: usize = 32 * 1024;

/// 判死文案。
pub const FED_MSG_GIVE_UP: &str = "无法连接中继节点，互通隧道已停止";
/// 停止文案。
pub const FED_MSG_STOPPED: &str = "互通隧道已停止";
/// 日志名，同 Java/Go 的 fedLoggerName。
pub const FED_LOGGER_NAME: &str = "VoxLink-FedTunnel";

/// 隧道状态回调。
pub type FedTunnelListener = Arc<dyn Fn(&str, bool) + Send + Sync>;
/// 房主存活谓词。
pub type FedHostAlive = Arc<dyn Fn() -> bool + Send + Sync>;
/// 玩家数谓词。
pub type FedPlayerCount = Arc<dyn Fn() -> i32 + Send + Sync>;

/// 隧道构造参数。
#[derive(Clone)]
pub struct FedTunnelConfig {
    pub host: String,
    pub tunnel_port: u16,
    pub code: String,
    pub token: String,
    pub local_port: u16,
    pub host_alive: Option<FedHostAlive>,
    pub player_count: Option<FedPlayerCount>,
    pub listener: Option<FedTunnelListener>,
}

impl FedTunnelConfig {
    /// 从房间快照取凭据；HELLO 码取 fedCode 否则本房码。
    pub fn from_room(room: &RoomMap, local_port: u16) -> Self {
        Self {
            host: room_str(room, FED_KEY_HOST),
            tunnel_port: room_port(room, FED_KEY_TUNNEL_PORT),
            code: fed_hello_code(room),
            token: room_str(room, FED_KEY_TOKEN),
            local_port,
            host_alive: None,
            player_count: None,
            listener: None,
        }
    }
}

/// 房主侧互通隧道。
pub struct FedTunnelClient {
    config: FedTunnelConfig,
    running: AtomicBool,
    quit: CancellationToken,
    public_port: AtomicI32,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl FedTunnelClient {
    /// 建隧道：running 为真、publicPort 为 -1。
    pub fn new(config: FedTunnelConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            running: AtomicBool::new(true),
            quit: CancellationToken::new(),
            public_port: AtomicI32::new(FED_INITIAL_PUBLIC_PORT),
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// 起控制循环，本身不阻塞。
    pub fn start(self: &Arc<Self>) {
        let client = Arc::clone(self);
        let handle = tokio::spawn(async move { client.run_loop().await });
        self.track(handle);
    }

    /// 停止：置位、打断读、打断退避。
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
        self.quit.cancel();
    }

    /// 是否仍在运行。
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// 中继公开端口。
    pub fn public_port(&self) -> i32 {
        self.public_port.load(Ordering::Relaxed)
    }

    /// 等全部任务退出，stop 之后调用。
    pub async fn wait(&self) {
        loop {
            let pending = {
                let mut tasks = self.tasks.lock().unwrap();
                std::mem::take(&mut *tasks)
            };
            if pending.is_empty() {
                break;
            }
            for handle in pending {
                let _ = handle.await;
            }
        }
    }

    fn track(&self, handle: JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    fn alive(&self) -> bool {
        match &self.config.host_alive {
            Some(predicate) => predicate(),
            None => true,
        }
    }

    fn players(&self) -> i32 {
        match &self.config.player_count {
            Some(predicate) => predicate(),
            None => 0,
        }
    }

    /// 控制循环：失败计数与退避。
    async fn run_loop(self: Arc<Self>) {
        let mut failures: u32 = 0;
        while self.running.load(Ordering::Relaxed) {
            if !self.alive() {
                break;
            }
            let (connected, error) = self.control_session().await;
            if connected {
                failures = 0;
            }
            if let Some(error) = error {
                tracing::debug!(
                    target: FED_LOGGER_NAME,
                    "[fed-tunnel] control connection ended: {error}"
                );
            }
            if !self.running.load(Ordering::Relaxed) {
                break;
            }
            failures += 1;
            if failures > FED_MAX_FAILURES {
                self.notify(FED_MSG_GIVE_UP, true);
                break;
            }
            let message = fed_retry_message(fed_backoff_seconds(failures));
            self.notify(&message, false);
            if !self.sleep_quietly(fed_backoff_ms(failures)).await {
                break;
            }
        }
        self.running.store(false, Ordering::Relaxed);
        self.notify(FED_MSG_STOPPED, false);
    }

    /// 一次控制连接，跑到断开为止。
    async fn control_session(self: &Arc<Self>) -> (bool, Option<std::io::Error>) {
        let target = fed_join_host_port(&self.config.host, self.config.tunnel_port);
        let stream = match tokio::time::timeout(
            FED_CONTROL_DIAL_TIMEOUT,
            TcpStream::connect(target),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => return (false, Some(error)),
            Err(_) => return (false, Some(fed_timeout("控制连接超时"))),
        };
        let _ = stream.set_nodelay(true);
        let (reader, mut writer) = stream.into_split();

        let hello = fed_hello_line(
            &self.config.code,
            &self.config.token,
            &fed_lan_ip(),
            self.config.local_port,
        );
        if let Err(error) = writer.write_all(hello.as_bytes()).await {
            return (true, Some(error));
        }

        let mut lines = FedLineReader::new(reader);
        let mut last_ping = tokio::time::Instant::now();
        loop {
            if !self.running.load(Ordering::Relaxed) {
                return (true, None);
            }
            if !self.alive() {
                return (true, None);
            }
            let next = tokio::select! {
                _ = self.quit.cancelled() => return (true, None),
                line = lines.next() => line,
            };
            match next {
                Err(error) => return (true, Some(error)),
                Ok(Some(line)) => match self.handle_control_line(&line) {
                    Err(error) => return (true, Some(error)),
                    Ok(true) => return (true, None),
                    Ok(false) => {}
                },
                Ok(None) => {}
            }
            let interval = Duration::from_millis(FED_PING_INTERVAL_MS as u64);
            if last_ping.elapsed() > interval {
                let ping = fed_ping_line(self.players());
                if let Err(error) = writer.write_all(ping.as_bytes()).await {
                    return (true, Some(error));
                }
                last_ping = tokio::time::Instant::now();
            }
        }
    }

    /// 处理一行指令，true 表示永久停止。
    fn handle_control_line(self: &Arc<Self>, raw: &str) -> std::io::Result<bool> {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("OK") {
            let _ = rest;
            if let Some(port) = line
                .split_whitespace()
                .nth(1)
                .and_then(|value| value.parse::<i32>().ok())
            {
                self.public_port.store(port, Ordering::Relaxed);
            }
            let message = fed_online_message(&self.config.host, self.public_port());
            self.notify(&message, false);
            return Ok(false);
        }
        if line.starts_with("CONNECT") {
            if let Some(id) = line.split_whitespace().nth(1) {
                let id = id.to_owned();
                let client = Arc::clone(self);
                let handle = tokio::spawn(async move { client.open_data(&id).await });
                self.track(handle);
            }
            return Ok(false);
        }
        if line.starts_with("ERR") {
            let message = fed_rejected_message(line);
            self.notify(&message, true);
            self.running.store(false, Ordering::Relaxed);
            return Ok(true);
        }
        Ok(false)
    }

    /// 开一条 DATA 连接并桥到本机 MC，失败静默。
    async fn open_data(self: Arc<Self>, id: &str) {
        let target = fed_join_host_port(&self.config.host, self.config.tunnel_port);
        let up = match tokio::time::timeout(FED_DATA_DIAL_TIMEOUT, TcpStream::connect(target)).await
        {
            Ok(Ok(stream)) => stream,
            _ => return,
        };
        let _ = up.set_nodelay(true);
        let data = fed_data_line(id, &self.config.token);
        let (up_read, mut up_write) = up.into_split();
        if up_write.write_all(data.as_bytes()).await.is_err() {
            return;
        }

        let local_target = fed_join_host_port(FED_LOCAL_HOST, self.config.local_port);
        let local =
            match tokio::time::timeout(FED_LOCAL_DIAL_TIMEOUT, TcpStream::connect(local_target))
                .await
            {
                Ok(Ok(stream)) => stream,
                _ => return,
            };
        let _ = local.set_nodelay(true);
        let (local_read, local_write) = local.into_split();
        self.pipe(up_read, up_write, local_read, local_write).await;
    }

    /// 双向裸搬运，任一方向结束即关两端。
    async fn pipe(
        &self,
        up_read: OwnedReadHalf,
        up_write: OwnedWriteHalf,
        local_read: OwnedReadHalf,
        local_write: OwnedWriteHalf,
    ) {
        let quit = self.quit.clone();
        let forward = tokio::spawn(copy_direction(up_read, local_write, quit.clone()));
        copy_direction(local_read, up_write, quit).await;
        forward.abort();
    }

    /// 可被 stop 打断的退避睡眠。
    async fn sleep_quietly(&self, millis: i64) -> bool {
        let duration = Duration::from_millis(millis.max(0) as u64);
        tokio::select! {
            _ = self.quit.cancelled() => false,
            _ = tokio::time::sleep(duration) => true,
        }
    }

    /// 先记日志，再回调并吞掉异常。
    fn notify(&self, message: &str, fatal: bool) {
        let suffix = if fatal { " (fatal)" } else { "" };
        if fatal {
            tracing::warn!(target: FED_LOGGER_NAME, "[fed-tunnel] {message}{suffix}");
        } else {
            tracing::info!(target: FED_LOGGER_NAME, "[fed-tunnel] {message}{suffix}");
        }
        if let Some(listener) = &self.config.listener {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(message, fatal);
            }));
        }
    }
}

/// 单向拷贝直到 EOF、出错或停止。
async fn copy_direction(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, quit: CancellationToken) {
    let mut buffer = vec![0u8; FED_PIPE_COPY_BUF_SIZE];
    loop {
        let read = tokio::select! {
            _ = quit.cancelled() => break,
            result = from.read(&mut buffer) => result,
        };
        match read {
            Ok(0) => break,
            Ok(n) => {
                let write = tokio::select! {
                    _ = quit.cancelled() => break,
                    result = to.write_all(&buffer[..n]) => result,
                };
                if write.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// 控制连接的逐行读取，读超时只作心跳点。
struct FedLineReader {
    reader: OwnedReadHalf,
    partial: Vec<u8>,
    lines: VecDeque<String>,
}

impl FedLineReader {
    fn new(reader: OwnedReadHalf) -> Self {
        Self {
            reader,
            partial: Vec::new(),
            lines: VecDeque::new(),
        }
    }

    async fn next(&mut self) -> std::io::Result<Option<String>> {
        if let Some(line) = self.lines.pop_front() {
            return Ok(Some(line));
        }
        let mut chunk = [0u8; FED_LINE_READ_CHUNK];
        let read = match tokio::time::timeout(
            FED_CONTROL_READ_TIMEOUT,
            self.reader.read(&mut chunk),
        )
        .await
        {
            Err(_) => return Ok(None),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(n)) => n,
        };
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "控制连接已断开",
            ));
        }
        self.partial.extend_from_slice(&chunk[..read]);
        while let Some(index) = self.partial.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=index).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            self.lines.push_back(text);
        }
        Ok(self.lines.pop_front())
    }
}

fn fed_timeout(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, message.to_owned())
}

fn room_str(room: &RoomMap, key: &str) -> String {
    room.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn room_port(room: &RoomMap, key: &str) -> u16 {
    room.get(key)
        .and_then(Value::as_f64)
        .map(|value| value as i64)
        .filter(|value| (1..=u16::MAX as i64).contains(value))
        .map(|value| value as u16)
        .unwrap_or(0)
}

/// HELLO 行，字段顺序与分隔符不可动。
pub fn fed_hello_line(code: &str, token: &str, lan_ip: &str, local_port: u16) -> String {
    format!("HELLO {} {} {} {}\n", code, token, lan_ip, local_port)
}

/// DATA 行。
pub fn fed_data_line(id: &str, token: &str) -> String {
    format!("DATA {} {}\n", id, token)
}

/// PING 行。
pub fn fed_ping_line(players: i32) -> String {
    format!("PING {}\n", players)
}

/// 上线文案。
pub fn fed_online_message(host: &str, public_port: i32) -> String {
    format!("互通房间已上线：{} 端口 {}", host, public_port)
}

/// 拒绝文案。
pub fn fed_rejected_message(line: &str) -> String {
    format!("中继节点拒绝隧道连接：{}", line)
}

/// 重试文案。
pub fn fed_retry_message(seconds: u32) -> String {
    format!("隧道连接中断，{} 秒后重试", seconds)
}

/// 退避毫秒：min(15000, 3000×failures)。
pub fn fed_backoff_ms(failures: u32) -> i64 {
    (FED_BACKOFF_STEP_MS * i64::from(failures)).min(FED_BACKOFF_CAP_MS)
}

/// 退避提示秒数：min(15, 3×failures)。
pub fn fed_backoff_seconds(failures: u32) -> u32 {
    (3 * failures).min(FED_BACKOFF_CAP_SEC)
}

/// 局域网 IP：站点本地 IPv4，拿不到为 "0"。
pub fn fed_lan_ip() -> String {
    for target in ["192.168.1.1:9", "10.0.0.1:9", "172.16.0.1:9"] {
        let Ok(socket) = std::net::UdpSocket::bind(("0.0.0.0", 0)) else {
            continue;
        };
        // UDP connect 只选路由，不发包
        if socket.connect(target).is_err() {
            continue;
        }
        let Ok(addr) = socket.local_addr() else {
            continue;
        };
        if is_fed_site_local(addr.ip()) {
            return addr.ip().to_string();
        }
    }
    FED_LAN_IP_FALLBACK.to_owned()
}

/// 站点本地判定：10/8、172.16/12、192.168/16。
pub fn is_fed_site_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 10
                || (octets[0] == 172 && (16..=31).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 168)
        }
        IpAddr::V6(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    fn listener_channel() -> (
        FedTunnelListener,
        mpsc::UnboundedReceiver<(String, bool, f64)>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let sink: FedTunnelListener = Arc::new(move |message: &str, fatal: bool| {
            let _ = sender.send((message.to_owned(), fatal, 0.0));
        });
        (sink, receiver)
    }

    async fn wait_message(
        receiver: &mut mpsc::UnboundedReceiver<(String, bool, f64)>,
        predicate: impl Fn(&str, bool) -> bool,
        label: &str,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "等待 {label} 超时");
            let received = tokio::time::timeout(remaining, receiver.recv())
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| panic!("通道已关，未等到 {label}"));
            if predicate(&received.0, received.1) {
                return;
            }
        }
    }

    #[test]
    fn constants_match_go() {
        assert_eq!(FED_CONTROL_DIAL_TIMEOUT, Duration::from_secs(8));
        assert_eq!(FED_CONTROL_READ_TIMEOUT, Duration::from_secs(15));
        assert_eq!(FED_PING_INTERVAL_MS, 8000);
        assert_eq!(FED_MAX_FAILURES, 8);
        assert_eq!(FED_BACKOFF_STEP_MS, 3000);
        assert_eq!(FED_BACKOFF_CAP_MS, 15000);
        assert_eq!(FED_BACKOFF_CAP_SEC, 15);
        assert_eq!(FED_DATA_DIAL_TIMEOUT, Duration::from_secs(8));
        assert_eq!(FED_LOCAL_DIAL_TIMEOUT, Duration::from_secs(5));
        assert_eq!(FED_LOCAL_HOST, "127.0.0.1");
        assert_eq!(FED_LAN_IP_FALLBACK, "0");
        assert_eq!(FED_INITIAL_PUBLIC_PORT, -1);
        assert_eq!(FED_LINE_READ_CHUNK, 4096);
        assert_eq!(FED_PIPE_COPY_BUF_SIZE, 32 * 1024);
        assert_eq!(FED_LOGGER_NAME, "VoxLink-FedTunnel");
        assert_eq!(FED_LOCAL_HOST, super::super::FED_LOCAL_HOST);
    }

    #[test]
    fn backoff_schedule_matches_java() {
        for (failures, millis, seconds) in [
            (1, 3000, 3),
            (2, 6000, 6),
            (3, 9000, 9),
            (4, 12000, 12),
            (5, 15000, 15),
            (6, 15000, 15),
            (7, 15000, 15),
            (8, 15000, 15),
            (9, 15000, 15),
        ] {
            assert_eq!(fed_backoff_ms(failures), millis, "failures={failures}");
            assert_eq!(
                fed_backoff_seconds(failures),
                seconds,
                "failures={failures}"
            );
        }
    }

    #[test]
    fn wire_lines_are_byte_exact() {
        assert_eq!(
            fed_hello_line("HLQZ8T3", "3f9c8a1b", "192.168.1.7", 25565),
            "HELLO HLQZ8T3 3f9c8a1b 192.168.1.7 25565\n"
        );
        assert_eq!(
            fed_data_line("a1b2c3d41", "3f9c8a1b"),
            "DATA a1b2c3d41 3f9c8a1b\n"
        );
        assert_eq!(fed_ping_line(3), "PING 3\n");
        assert_eq!(
            fed_hello_line("C", "T", FED_LAN_IP_FALLBACK, 25565),
            "HELLO C T 0 25565\n"
        );
    }

    #[test]
    fn hello_code_prefers_fed_code_then_room_code() {
        let with_fed = RoomMap::from_iter([
            (FED_KEY_HOST.to_owned(), json!("hl.example")),
            (FED_KEY_TUNNEL_PORT.to_owned(), json!(9000)),
            (FED_KEY_TOKEN.to_owned(), json!("tok")),
            ("fedCode".to_owned(), json!("HLQZ8T3")),
            ("code".to_owned(), json!("K7M2QP")),
        ]);
        let config = FedTunnelConfig::from_room(&with_fed, 25565);
        assert_eq!(config.code, "HLQZ8T3");
        assert_eq!(
            fed_hello_line(&config.code, &config.token, "10.0.0.2", config.local_port),
            "HELLO HLQZ8T3 tok 10.0.0.2 25565\n"
        );
        assert_eq!(config.host, "hl.example");
        assert_eq!(config.tunnel_port, 9000);

        let tenant = RoomMap::from_iter([
            (FED_KEY_HOST.to_owned(), json!("47.117.189.43")),
            (FED_KEY_TUNNEL_PORT.to_owned(), json!(9000.9)),
            (FED_KEY_TOKEN.to_owned(), json!("tok")),
            ("fedCode".to_owned(), json!("")),
            ("code".to_owned(), json!("K7M2QP")),
        ]);
        let config = FedTunnelConfig::from_room(&tenant, 25565);
        assert_eq!(config.code, "K7M2QP");
        assert_eq!(config.tunnel_port, 9000);
        assert_eq!(
            fed_hello_line(&config.code, &config.token, "0", config.local_port),
            "HELLO K7M2QP tok 0 25565\n"
        );
    }

    #[test]
    fn lan_ip_is_site_local_or_fallback() {
        let value = fed_lan_ip();
        if value == FED_LAN_IP_FALLBACK {
            return;
        }
        let ip: IpAddr = value.parse().expect("局域网 IP 可解析");
        assert!(is_fed_site_local(ip), "fed_lan_ip = {value}");
    }

    #[test]
    fn site_local_ranges_match_java() {
        for ip in [
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.7",
        ] {
            assert!(is_fed_site_local(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "172.15.0.1",
            "172.32.0.1",
            "192.169.1.1",
            "8.8.8.8",
            "127.0.0.1",
            "::1",
            "fe80::1",
        ] {
            assert!(!is_fed_site_local(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn tunnel_online_reports_public_port_and_stop_cleans_up() {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = server.local_addr().unwrap();
        let (hello_tx, mut hello_rx) = mpsc::unbounded_channel::<String>();
        let (closed_tx, mut closed_rx) = mpsc::unbounded_channel::<()>();
        let accepted = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            let (stream, _) = server.accept().await.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let hello = read_line_raw(&mut reader).await;
            hello_tx.send(hello).unwrap();
            write_half.write_all(b"OK 23471\n").await.unwrap();
            // 等到控制连接被关闭
            let mut buffer = [0u8; 256];
            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            closed_tx.send(()).unwrap();
        });

        let (listener, mut messages) = listener_channel();
        let client = FedTunnelClient::new(FedTunnelConfig {
            host: "127.0.0.1".to_owned(),
            tunnel_port: address.port(),
            code: "HLQZ8T3".to_owned(),
            token: "3f9c8a1b".to_owned(),
            local_port: 25565,
            host_alive: None,
            player_count: Some(Arc::new(|| 2)),
            listener: Some(listener),
        });
        client.start();
        assert!(client.is_running());
        assert_eq!(client.public_port(), FED_INITIAL_PUBLIC_PORT);

        let hello = tokio::time::timeout(Duration::from_secs(5), hello_rx.recv())
            .await
            .expect("等 HELLO 超时")
            .expect("HELLO 通道关闭");
        assert_eq!(
            hello,
            fed_hello_line("HLQZ8T3", "3f9c8a1b", &fed_lan_ip(), 25565)
        );

        wait_message(
            &mut messages,
            |message, fatal| message == fed_online_message("127.0.0.1", 23471) && !fatal,
            "上线通知",
        )
        .await;
        assert_eq!(client.public_port(), 23471);

        client.stop();
        wait_message(
            &mut messages,
            |message, fatal| message == FED_MSG_STOPPED && !fatal,
            "停止通知",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), closed_rx.recv())
            .await
            .expect("控制连接未关闭")
            .expect("关闭通道");
        tokio::time::timeout(Duration::from_secs(5), client.wait())
            .await
            .expect("任务未退出");
        assert!(!client.is_running());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    /// 读到换行符为止，保留结尾换行（同 Go ReadString）。
    async fn read_line_raw(reader: &mut BufReader<OwnedReadHalf>) -> String {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match reader.read(&mut byte).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    line.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&line).into_owned()
    }

    #[tokio::test]
    async fn tunnel_err_stops_without_reconnect() {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = server.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        tokio::spawn(async move {
            let (stream, _) = server.accept().await.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let _ = read_line_raw(&mut reader).await;
            write_half.write_all(b"ERR bad_token\n").await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let (listener, mut messages) = listener_channel();
        let client = FedTunnelClient::new(FedTunnelConfig {
            host: "127.0.0.1".to_owned(),
            tunnel_port: address.port(),
            code: "HLQZ8T3".to_owned(),
            token: "wrong".to_owned(),
            local_port: 25565,
            host_alive: None,
            player_count: None,
            listener: Some(listener),
        });
        client.start();
        wait_message(
            &mut messages,
            |message, fatal| message == fed_rejected_message("ERR bad_token") && fatal,
            "拒绝通知",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), client.wait())
            .await
            .expect("任务未退出");
        assert!(!client.is_running());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tunnel_data_connection_pipes_to_local_port() {
        let relay = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let relay_address = relay.local_addr().unwrap();
        let guest_id = "a1b2c3d41";

        let (data_line_tx, mut data_line_rx) = mpsc::unbounded_channel::<String>();
        let (relay_bytes_tx, mut relay_bytes_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (stream, _) = relay.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let _hello = read_line_raw(&mut reader).await;
            write_half.write_all(b"OK 23471\n").await.unwrap();
            write_half
                .write_all(format!("CONNECT {guest_id}\n").as_bytes())
                .await
                .unwrap();

            let (data, _) = relay.accept().await.unwrap();
            let (data_read, mut data_write) = data.into_split();
            let mut data_reader = BufReader::new(data_read);
            data_line_tx
                .send(read_line_raw(&mut data_reader).await)
                .unwrap();
            data_write
                .write_all(b"handshake-from-guest\n")
                .await
                .unwrap();
            let mut buffer = [0u8; 256];
            let n = data_reader.read(&mut buffer).await.unwrap_or(0);
            relay_bytes_tx.send(buffer[..n].to_vec()).unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let mc = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mc_port = mc.local_addr().unwrap().port();
        let (mc_tx, mut mc_rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let (stream, _) = mc.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let line = read_line_raw(&mut reader).await;
            mc_tx.send(line).unwrap();
            write_half.write_all(b"mc-says-ok\n").await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
        });

        let (listener, mut messages) = listener_channel();
        let client = FedTunnelClient::new(FedTunnelConfig {
            host: "127.0.0.1".to_owned(),
            tunnel_port: relay_address.port(),
            code: "HLQZ8T3".to_owned(),
            token: "3f9c8a1b".to_owned(),
            local_port: mc_port,
            host_alive: None,
            player_count: None,
            listener: Some(listener),
        });
        client.start();
        wait_message(
            &mut messages,
            |message, _| message == fed_online_message("127.0.0.1", 23471),
            "上线通知",
        )
        .await;

        let data_line = tokio::time::timeout(Duration::from_secs(5), data_line_rx.recv())
            .await
            .expect("DATA 连接超时")
            .expect("DATA 通道关闭");
        assert_eq!(data_line, fed_data_line(guest_id, "3f9c8a1b"));

        let mc_line = tokio::time::timeout(Duration::from_secs(5), mc_rx.recv())
            .await
            .expect("本机 MC 未收到字节超时")
            .expect("MC 通道关闭");
        assert_eq!(mc_line, "handshake-from-guest\n");

        let back = tokio::time::timeout(Duration::from_secs(5), relay_bytes_rx.recv())
            .await
            .expect("回程字节超时")
            .expect("回程通道关闭");
        assert_eq!(back, b"mc-says-ok\n");

        client.stop();
        tokio::time::timeout(Duration::from_secs(5), client.wait())
            .await
            .expect("任务未退出");
        assert!(!client.is_running());
    }

    #[tokio::test]
    async fn stop_interrupts_backoff_sleep() {
        // 没有监听者，连接立即失败，进入 3 秒退避
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (listener, mut messages) = listener_channel();
        let client = FedTunnelClient::new(FedTunnelConfig {
            host: "127.0.0.1".to_owned(),
            tunnel_port: port,
            code: "HLQZ8T3".to_owned(),
            token: "tok".to_owned(),
            local_port: 25565,
            host_alive: None,
            player_count: None,
            listener: Some(listener),
        });
        client.start();
        wait_message(
            &mut messages,
            |message, fatal| message == fed_retry_message(3) && !fatal,
            "重试通知",
        )
        .await;

        let started = tokio::time::Instant::now();
        client.stop();
        wait_message(
            &mut messages,
            |message, fatal| message == FED_MSG_STOPPED && !fatal,
            "停止通知",
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), client.wait())
            .await
            .expect("任务未退出");
        assert!(started.elapsed() < Duration::from_secs(2), "退避未被打断");
    }

    #[tokio::test]
    async fn host_alive_false_stops_tunnel() {
        let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = server.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = server.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let _hello = read_line_raw(&mut reader).await;
            let _ = write_half.write_all(b"OK 23471\n").await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        });

        let alive = Arc::new(AtomicBool::new(true));
        let predicate_alive = Arc::clone(&alive);
        let (listener, mut messages) = listener_channel();
        let client = FedTunnelClient::new(FedTunnelConfig {
            host: "127.0.0.1".to_owned(),
            tunnel_port: address.port(),
            code: "C".to_owned(),
            token: "T".to_owned(),
            local_port: 25565,
            host_alive: Some(Arc::new(move || predicate_alive.load(Ordering::SeqCst))),
            player_count: None,
            listener: Some(listener),
        });
        client.start();
        wait_message(
            &mut messages,
            |message, _| message == fed_online_message("127.0.0.1", 23471),
            "上线通知",
        )
        .await;

        alive.store(false, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), client.wait())
            .await
            .expect("存活谓词为假后隧道未停");
        assert!(!client.is_running());
    }
}
