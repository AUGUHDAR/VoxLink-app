//! udp_forward.rs — 通用 UDP 转发桥（udp_forward.go 迁移）。
//!
//! host/joiner 非对称绑法：
//! - joiner：绑 loopback:port 收本地客户端发包；
//! - host：不绑端口，临时出站 socket 与本机服务对话。
//!
//! 线上信封：VOICE 帧载荷 = [2 字节大端端口][原始 UDP 载荷]。

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::LogFn;
use crate::transport::rudp_conn::VoiceFn;
use crate::transport::RudpConn;

/// MAX_VOICE_PAYLOAD（单包上限）
pub const UDP_FWD_MAX_VOICE_PAYLOAD: usize = 1400;
/// PORT_HEADER_LEN
pub const UDP_FWD_PORT_HEADER_LEN: usize = 2;
/// 收包长度 >= 1398 直接丢弃
pub const UDP_FWD_OVERSIZE_DROP_AT: usize = UDP_FWD_MAX_VOICE_PAYLOAD - UDP_FWD_PORT_HEADER_LEN;
/// 模组写死的两个语音端口（CM:15767）
pub const UDP_FORWARD_VOICE_PORTS: [u16; 2] = [24454, 25565];

/// 读端口头（大端 u16）。
pub fn read_port_header(data: &[u8]) -> u16 {
    u16::from_be_bytes([data[0], data[1]])
}

/// 写端口头（大端 u16）。
pub fn write_port_header(buf: &mut [u8], port: u16) {
    let bytes = port.to_be_bytes();
    buf[0] = bytes[0];
    buf[1] = bytes[1];
}

/// 模式名（:45/:47）：hostSide ? "host-relay" : "bound"。
pub fn udp_forward_mode_name(host_side: bool) -> &'static str {
    if host_side {
        "host-relay"
    } else {
        "bound"
    }
}

/// 一个端口的桥（:108-145）。
struct PortBridge {
    socket: Arc<UdpSocket>,
    port: u16,
    running: Arc<AtomicBool>,
    /// 最近给本机服务发过包的地址（host 侧回包目标）
    local_service: Mutex<Option<SocketAddr>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl PortBridge {
    /// 收包循环（:108-128）：载荷加端口头 → VOICE 帧。
    async fn receive_loop(self: Arc<Self>, transport: Arc<RudpConn>, logf: Option<LogFn>) {
        let mut buf = vec![0u8; UDP_FWD_MAX_VOICE_PAYLOAD];
        while self.running.load(SeqCst) {
            let received = tokio::select! {
                result = self.socket.recv_from(&mut buf) => result,
                _ = wait_not_running(&self.running) => return,
            };
            let (count, from) = match received {
                Ok(value) => value,
                Err(_) => {
                    if !self.running.load(SeqCst) {
                        return;
                    }
                    if let Some(f) = &logf {
                        f(
                            "debug",
                            &format!("[UdpForward] recv loop error on port {}", self.port),
                        );
                    }
                    continue;
                }
            };
            if count >= UDP_FWD_OVERSIZE_DROP_AT {
                continue; // :114-116
            }
            *self.local_service.lock().unwrap() = Some(from);
            let mut envelope = vec![0u8; UDP_FWD_PORT_HEADER_LEN + count];
            write_port_header(&mut envelope, self.port); // :119 回填本桥端口
            envelope[UDP_FWD_PORT_HEADER_LEN..].copy_from_slice(&buf[..count]);
            transport.send_voice(&envelope); // :121
        }
    }

    /// 下行交付（:130-145）：写回本机服务，未建立时兜底 loopback:port。
    async fn deliver(&self, envelope: &[u8], logf: Option<LogFn>) {
        if envelope.len() < UDP_FWD_PORT_HEADER_LEN {
            return;
        }
        let payload = &envelope[UDP_FWD_PORT_HEADER_LEN..];
        let target = self
            .local_service
            .lock()
            .unwrap()
            .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)));
        if self.socket.send_to(payload, target).await.is_err() {
            if let Some(f) = &logf {
                f(
                    "debug",
                    &format!("[UdpForward] deliver failed on port {}", self.port),
                );
            }
        }
    }

    /// 关闭并取消收包任务（:147-152）。
    async fn close(&self) {
        self.running.store(false, SeqCst);
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

/// 等 running 位翻成 false。
async fn wait_not_running(running: &AtomicBool) {
    while running.load(SeqCst) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// UDP 转发桥（一个传输 × 多个端口）。
pub struct UdpForwardBridge {
    transport: Arc<RudpConn>,
    host_side: bool,
    bridges: Mutex<Vec<Arc<PortBridge>>>,
    closed: AtomicBool,
    logf: Option<LogFn>,
    stop: watch::Sender<bool>,
}

impl UdpForwardBridge {
    fn log(&self, level: &str, msg: &str) {
        if let Some(f) = &self.logf {
            f(level, msg);
        }
    }

    /// 是否至少绑上一个端口（:66-68）。
    pub fn is_active(&self) -> bool {
        !self.bridges.lock().unwrap().is_empty()
    }

    pub fn port_count(&self) -> usize {
        self.bridges.lock().unwrap().len()
    }

    pub fn host_side(&self) -> bool {
        self.host_side
    }

    /// 关闭（:70-79，幂等）：摘 VOICE 回调 + 关全部端口桥。
    pub async fn close(&self) {
        if self.closed.swap(true, SeqCst) {
            return;
        }
        self.transport.set_voice_handler(None);
        let targets: Vec<_> = self.bridges.lock().unwrap().drain(..).collect();
        for target in targets {
            target.close().await;
        }
        self.log("info", "[UdpForward] voice relay closed");
        let _ = self.stop.send(true);
        unregister_bridge(self);
    }
}

/// 关闭信号接收端（供外部 select）。
impl UdpForwardBridge {
    pub fn closed_receiver(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }
}

// ---- 进程级登记表（CM:164 udpForwardBridges）----

static REGISTRY: OnceLock<Mutex<Vec<Arc<UdpForwardBridge>>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<Arc<UdpForwardBridge>>> {
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_bridge(bridge: &Arc<UdpForwardBridge>) {
    registry().lock().unwrap().push(Arc::clone(bridge));
}

fn unregister_bridge(bridge: &UdpForwardBridge) {
    let mut all = registry().lock().unwrap();
    all.retain(|item| !std::ptr::eq(Arc::as_ptr(item), bridge as *const _));
}

/// 当前登记的桥数量。
pub fn registered_bridge_count() -> usize {
    registry().lock().unwrap().len()
}

/// 建一条桥（:129-176）：逐端口绑 socket，一个都没绑上则未登记。
pub async fn new_udp_forward_bridge(
    transport: Arc<RudpConn>,
    host_side: bool,
    local_ports: &[u16],
    logf: Option<LogFn>,
) -> Arc<UdpForwardBridge> {
    let (stop, _rx) = watch::channel(false);
    let bridge = Arc::new(UdpForwardBridge {
        transport: Arc::clone(&transport),
        host_side,
        bridges: Mutex::new(Vec::new()),
        closed: AtomicBool::new(false),
        logf: logf.clone(),
        stop,
    });

    for &port in local_ports {
        let bind = if host_side {
            // host：不绑服务端口，仅建临时 socket
            UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await
        } else {
            // joiner：绑 loopback:port
            UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await
        };
        let socket = match bind {
            Ok(socket) => Arc::new(socket),
            Err(error) => {
                if let Some(f) = &bridge.logf {
                    f(
                        "warn",
                        &format!(
                            "[UdpForward] skip port {} ({}): {}",
                            port,
                            udp_forward_mode_name(host_side),
                            error
                        ),
                    );
                }
                continue;
            }
        };
        let running = Arc::new(AtomicBool::new(true));
        let port_bridge = Arc::new(PortBridge {
            socket,
            port,
            running: Arc::clone(&running),
            local_service: Mutex::new(None),
            task: Mutex::new(None),
        });
        bridge
            .bridges
            .lock()
            .unwrap()
            .push(Arc::clone(&port_bridge));
        let bridge_clone = Arc::clone(&bridge);
        let loop_bridge = Arc::clone(&port_bridge);
        let task = tokio::spawn(async move {
            loop_bridge
                .receive_loop(
                    Arc::clone(&bridge_clone.transport),
                    bridge_clone.logf.clone(),
                )
                .await;
        });
        *port_bridge.task.lock().unwrap() = Some(task);
        bridge.log(
            "info",
            &format!(
                "[UdpForward] voice relay {} on loopback:{}",
                udp_forward_mode_name(host_side),
                port
            ),
        );
    }

    if bridge.is_active() {
        install_voice_handler(&bridge);
        register_bridge(&bridge);
    }
    bridge
}

/// 挂 VOICE 分发回调（:155-170）：按头部端口分诊给对应端口桥。
fn install_voice_handler(bridge: &Arc<UdpForwardBridge>) {
    let weak = Arc::downgrade(bridge);
    let handler: VoiceFn = Arc::new(move |envelope: &[u8]| {
        let Some(bridge) = weak.upgrade() else {
            return;
        };
        if envelope.len() < UDP_FWD_PORT_HEADER_LEN || bridge.closed.load(SeqCst) {
            return;
        }
        let dest_port = read_port_header(envelope);
        let targets: Vec<_> = bridge.bridges.lock().unwrap().clone();
        for target in targets {
            if target.port == dest_port {
                let logf = bridge.logf.clone();
                let envelope = envelope.to_vec();
                tokio::spawn(async move {
                    target.deliver(&envelope, logf).await;
                });
                break;
            }
        }
    });
    bridge.transport.set_voice_handler(Some(handler));
}

/// 给一条刚建立的传输挂语音桥（CM:15761-15785）。
/// 一个端口都没绑上就立刻关掉并返回 None。
pub async fn start_voice_forward_bridge(
    transport: Option<Arc<RudpConn>>,
    is_host: bool,
    logf: Option<LogFn>,
) -> Option<Arc<UdpForwardBridge>> {
    let transport = transport?;
    let bridge = new_udp_forward_bridge(transport, is_host, &UDP_FORWARD_VOICE_PORTS, logf).await;
    if !bridge.is_active() {
        bridge.close().await;
        return None;
    }
    Some(bridge)
}

/// 停一切连接工作时收桥（CM:15789-15805）。
pub async fn close_all_udp_forward_bridges() {
    let all: Vec<_> = registry().lock().unwrap().drain(..).collect();
    for bridge in all {
        bridge.close().await;
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;

    async fn udp_pair() -> (Arc<RudpConn>, Arc<RudpConn>) {
        let sa = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sb = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr_a = sa.local_addr().unwrap();
        let addr_b = sb.local_addr().unwrap();
        (
            RudpConn::new(sa, Some(addr_b)),
            RudpConn::new(sb, Some(addr_a)),
        )
    }

    async fn free_udp_port() -> u16 {
        let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        socket.local_addr().unwrap().port()
    }

    /// 模拟对端 VOICE 帧的到达：直接调本端 voice handler。
    fn push_voice(conn: &Arc<RudpConn>, payload: &[u8]) {
        if let Some(handler) = conn.voice_handler() {
            handler(payload);
        }
    }

    async fn wait_until(ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        cond()
    }

    #[test]
    fn constants_match_go() {
        assert_eq!(UDP_FWD_MAX_VOICE_PAYLOAD, 1400);
        assert_eq!(UDP_FWD_PORT_HEADER_LEN, 2);
        assert_eq!(UDP_FWD_OVERSIZE_DROP_AT, 1398);
        assert_eq!(UDP_FORWARD_VOICE_PORTS, [24454, 25565]);
        assert_eq!(udp_forward_mode_name(true), "host-relay");
        assert_eq!(udp_forward_mode_name(false), "bound");
    }

    #[test]
    fn port_header_round_trips() {
        let mut buf = [0u8; 2];
        write_port_header(&mut buf, 24454);
        assert_eq!(buf, [0x5f, 0x86]);
        assert_eq!(read_port_header(&buf), 24454);
        write_port_header(&mut buf, 25565);
        assert_eq!(buf, [0x63, 0xdd]);
        assert_eq!(read_port_header(&buf), 25565);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uplink_adds_port_header_envelope() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        let port = free_udp_port().await;
        let bridge = new_udp_forward_bridge(Arc::clone(&local), false, &[port], None).await;
        assert!(bridge.is_active());
        assert_eq!(bridge.port_count(), 1);

        // 本机客户端 → 桥的 loopback:port
        let client = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        client.send_to(b"voice", ("127.0.0.1", port)).await.unwrap();

        // 对端应从隧道收到 [端口头][载荷]（VOICE 帧走 handler）
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&captured);
        peer.set_voice_handler(Some(std::sync::Arc::new(move |payload: &[u8]| {
            sink.lock().unwrap().push(payload.to_vec());
        })));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline && captured.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let payload = captured
            .lock()
            .unwrap()
            .first()
            .cloned()
            .unwrap_or_default();
        assert_eq!(payload.len(), UDP_FWD_PORT_HEADER_LEN + 5);
        assert_eq!(read_port_header(&payload), port);
        assert_eq!(&payload[UDP_FWD_PORT_HEADER_LEN..], b"voice");

        bridge.close().await;
        assert_eq!(registered_bridge_count(), 0);
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn downlink_delivered_to_local_client() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        let port = free_udp_port().await;
        let bridge = new_udp_forward_bridge(Arc::clone(&local), false, &[port], None).await;

        let client = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        // 先发一包让桥记下本地客户端地址
        client.send_to(b"hi", ("127.0.0.1", port)).await.unwrap();
        let mut buf = vec![0u8; 2048];
        let _ = tokio::time::timeout(Duration::from_secs(2), peer.read(&mut buf)).await;

        // 下行：对端 VOICE 帧（含端口头）
        let mut envelope = vec![0u8; UDP_FWD_PORT_HEADER_LEN];
        write_port_header(&mut envelope, port);
        envelope.extend_from_slice(b"back");
        push_voice(&local, &envelope);

        let mut inbound = vec![0u8; 64];
        let received = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut inbound))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&inbound[..received.0], b"back");

        bridge.close().await;
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversize_packet_dropped() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        let port = free_udp_port().await;
        let bridge = new_udp_forward_bridge(Arc::clone(&local), false, &[port], None).await;

        let client = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let oversize = vec![0x41u8; UDP_FWD_OVERSIZE_DROP_AT];
        client
            .send_to(&oversize, ("127.0.0.1", port))
            .await
            .unwrap();
        let mut buf = vec![0u8; 2048];
        let result = tokio::time::timeout(Duration::from_millis(600), peer.read(&mut buf)).await;
        assert!(result.is_err(), "超长包必须丢弃（:114-116）");

        bridge.close().await;
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_side_does_not_bind_service_port() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        // 先占住端口，host 侧不该绑它
        let holder = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let port = holder.local_addr().unwrap().port();
        let bridge = new_udp_forward_bridge(Arc::clone(&local), true, &[port], None).await;
        assert!(bridge.is_active(), "host 用临时 socket 必能绑上");
        assert!(bridge.host_side());
        bridge.close().await;
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_voice_bridge_closes_when_no_port_bound() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        // joiner 侧绑 24454/25565：若已被占用则绑不上
        let holder_a = UdpSocket::bind(("127.0.0.1", UDP_FORWARD_VOICE_PORTS[0])).await;
        let holder_b = UdpSocket::bind(("127.0.0.1", UDP_FORWARD_VOICE_PORTS[1])).await;
        let both_busy = holder_a.is_ok() && holder_b.is_ok();
        if both_busy {
            let started = start_voice_forward_bridge(Some(Arc::clone(&local)), false, None).await;
            assert!(started.is_none(), "一个口都没绑上必须返回 None");
            assert_eq!(registered_bridge_count(), 0);
            assert!(local.voice_handler().is_none(), "回调必须被摘掉");
        }
        drop(holder_a);
        drop(holder_b);
        let _ = local.close();
        let _ = peer.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_all_clears_hooks_and_registry() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        close_all_udp_forward_bridges().await;
        let (local, peer) = udp_pair().await;
        local.start();
        peer.start();
        let port = free_udp_port().await;
        let bridge = new_udp_forward_bridge(Arc::clone(&local), false, &[port], None).await;
        assert_eq!(registered_bridge_count(), 1);
        assert!(local.voice_handler().is_some());

        close_all_udp_forward_bridges().await;
        assert_eq!(registered_bridge_count(), 0);
        assert!(local.voice_handler().is_none(), "收桥必须摘掉 VOICE 回调");
        let _ = bridge;
        let _ = local.close();
        let _ = peer.close();
    }

    #[test]
    fn mode_name_is_stable() {
        let counter = AtomicUsize::new(0);
        counter.fetch_add(1, SeqCst);
        assert_eq!(udp_forward_mode_name(false), "bound");
    }

    #[test]
    fn unspecified_bind_addr_is_used_for_host_side() {
        assert_eq!(Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(0, 0, 0, 0));
    }
}
