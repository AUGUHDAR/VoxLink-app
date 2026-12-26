//! 房客侧与房主侧的对端状态（Go hostPeer / connEngine guest 字段组）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use crate::punch::NatClass;
use crate::punch_driver::Puncher;
use crate::punch_profile::{PunchParams, PunchProfile};
use crate::transport::RudpConn;

/// 打洞终局：整会话零收包才允许判定。
pub const ZERO_RECV_FINAL_ROUND_LIMIT: i32 = 20;
/// PREDICTION_OFF 累计频次封顶。
pub const PREDICTION_OFF_CAP: i32 = 50;
/// ICE 重启冷却。
pub const ICE_RESTART_COOLDOWN_MS: i64 = 5_000;
/// ICE 重启次数上限。
pub const ICE_RESTART_MAX_ATTEMPTS: i32 = 3;

/// 映射地址（引擎内统一形态）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    pub ip: String,
    pub port: i32,
}

impl Mapped {
    pub fn new(ip: impl Into<String>, port: i32) -> Self {
        Self {
            ip: ip.into(),
            port,
        }
    }

    pub fn valid(&self) -> bool {
        !self.ip.is_empty() && self.port > 0
    }

    /// 转 socket 地址（非法返回 None）。
    pub fn socket_addr(&self) -> Option<std::net::SocketAddr> {
        use std::net::{IpAddr, SocketAddr};
        if !self.valid() {
            return None;
        }
        let ip: IpAddr = self.ip.parse().ok()?;
        Some(SocketAddr::new(ip, self.port as u16))
    }

    pub fn from_stun(addr: &crate::protocol::stun::StunMappedAddr) -> Self {
        Self {
            ip: addr.ip.clone(),
            port: addr.port,
        }
    }

    pub fn to_punch_mapped(&self) -> crate::punch::MappedAddr {
        crate::punch::MappedAddr {
            ip: self.ip.clone(),
            port: self.port,
        }
    }
}

/// 一轮打洞的模板快照（CM:3422-3424 给 extra puncher 用）。
#[derive(Clone)]
pub struct PunchTemplate {
    pub gen: u64,
    pub profile: &'static PunchProfile,
    pub params: PunchParams,
    pub auth_key: Option<Vec<u8>>,
}

/// 一路生日端口 puncher（CM:3412-3432 的 joiner_extra_i）。
pub struct ExtraPuncher {
    pub key: String,
    pub puncher: Puncher,
    pub sock: Arc<UdpSocket>,
    pub port: i32,
    closed: AtomicBool,
}

impl ExtraPuncher {
    pub fn new(key: String, puncher: Puncher, sock: Arc<UdpSocket>, port: i32) -> Self {
        Self {
            key,
            puncher,
            sock,
            port,
            closed: AtomicBool::new(false),
        }
    }

    /// 幂等收尾：cancel 只关未赢 socket，本路 socket 由这里统一关。
    pub fn close(&self) {
        if self.closed.swap(true, SeqCst) {
            return;
        }
        self.puncher.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(SeqCst)
    }
}

/// 房客侧的 p2p 隧道与桥。
#[derive(Default)]
pub struct GuestPunchState {
    pub puncher: Option<Puncher>,
    pub rudp: Option<Arc<RudpConn>>,
    pub bridge: Option<Arc<crate::net::bridge::TcpBridge>>,
    pub punch_sock: Option<Arc<UdpSocket>>,
    pub p2p_done: bool,
    /// TCP 打洞成功后的本地代理监听。
    pub tcp_listener: Option<Arc<tokio::net::TcpListener>>,
    /// TCP 打洞得到的远端连接，被所有 MC 接入共享。
    pub tcp_conn: Option<Arc<tokio::net::TcpStream>>,
    /// 直连 TCP 本地监听的停止信号：退房/拆桥时置位，让 accept 任务连同监听一起退出。
    pub tcp_bridge_stop: Option<tokio::sync::oneshot::Sender<()>>,
}

/// 房客侧全部状态（Go connEngine guest 字段组）。
pub struct GuestState {
    /// 连接周期代数（幂等 CAS）。
    pub cycle: u64,
    /// 打洞周期进行中。
    pub active: bool,
    pub offer: Option<serde_json::Value>,
    /// ICE 重启用：最近一次 holepunch_offer。
    pub last_offer: Option<serde_json::Value>,
    pub mapped: Option<Mapped>,
    pub mapped_tx: Option<tokio::sync::mpsc::Sender<Mapped>>,
    pub mapped_delta: i32,
    pub host_port_range: i32,
    pub remote_nat: NatClass,
    pub local_nat: NatClass,
    pub my_mapped_ip: String,
    pub my_mapped_port: i32,
    pub host_local_ip: String,
    pub same_cgnat: bool,
    pub host_mapped_ports: Vec<i32>,
    pub last_host_mapped_ports: Vec<i32>,
    pub extra_punchers: std::collections::HashMap<String, Arc<ExtraPuncher>>,
    pub punch_template: Option<PunchTemplate>,
    /// 整个会话是否收到过对端任何 UDP 包。
    pub recv_ever: bool,
    pub prediction_off: i32,
    pub retry_round: i32,
    pub retry_cancelled: bool,
    /// 打洞计时基准（真正开打时置位）。
    pub punch_ui_start_ms: i64,
    /// host 映射到达时刻。
    pub host_map_arrived_ms: i64,
    /// 分批首批到达时刻。
    pub trickle_first_ms: i64,
    /// COVERAGE 起算时刻（0=未起算）。
    pub coverage_start_ms: i64,
    /// 兜底起算，无需再等 3000ms。
    pub coverage_immediate: bool,
    /// 分批收尾是否已到。
    pub trickle_final: bool,
    /// punch_info 发出时刻。
    pub punch_info_sent_ms: i64,
    /// 本端 STUN 全不可达。
    pub udp_blocked: bool,
    pub ice_restart_attempts: i32,
    pub last_ice_restart_ms: i64,
    pub relay_prefetched: bool,
    /// v2: 同公网 IP 且回环自探测确认打不通。
    pub same_ip_unreachable: bool,
    /// v2: 对端已确认在打洞。
    pub peer_confirmed_punching: bool,
    /// v2: 首轮完整扫描完成时刻（单调钟，0=未完成）。
    pub first_sweep_done_ms: i64,
    /// 同 IP 回环自探测是否已跑过（一辈子一次）。
    pub self_loopback_done: bool,
}

impl Default for GuestState {
    fn default() -> Self {
        Self {
            cycle: 0,
            active: false,
            offer: None,
            last_offer: None,
            mapped: None,
            mapped_tx: None,
            mapped_delta: 0,
            host_port_range: 0,
            remote_nat: NatClass::Unknown,
            local_nat: NatClass::Unknown,
            my_mapped_ip: String::new(),
            my_mapped_port: 0,
            host_local_ip: String::new(),
            same_cgnat: false,
            host_mapped_ports: Vec::new(),
            last_host_mapped_ports: Vec::new(),
            extra_punchers: std::collections::HashMap::new(),
            punch_template: None,
            recv_ever: false,
            prediction_off: 0,
            retry_round: 0,
            retry_cancelled: false,
            punch_ui_start_ms: 0,
            host_map_arrived_ms: 0,
            trickle_first_ms: 0,
            coverage_start_ms: 0,
            coverage_immediate: false,
            trickle_final: false,
            punch_info_sent_ms: 0,
            udp_blocked: false,
            ice_restart_attempts: 0,
            last_ice_restart_ms: 0,
            relay_prefetched: false,
            same_ip_unreachable: false,
            peer_confirmed_punching: false,
            first_sweep_done_ms: 0,
            self_loopback_done: false,
        }
    }
}

impl GuestState {
    /// 首轮完整扫描完成时刻（None=未完成）。
    pub fn first_sweep_done_ms(&self) -> Option<i64> {
        if self.first_sweep_done_ms > 0 {
            Some(self.first_sweep_done_ms)
        } else {
            None
        }
    }
}

impl GuestState {
    /// 选一帧新模板（档位/参数/密钥）。
    pub fn set_template(
        &mut self,
        gen: u64,
        profile: &'static PunchProfile,
        params: &PunchParams,
        key: Option<&[u8]>,
    ) {
        self.punch_template = Some(PunchTemplate {
            gen,
            profile,
            params: params.clone(),
            auth_key: key.map(<[u8]>::to_vec),
        });
    }

    /// 本端映射地址转 socket 地址。
    pub fn my_mapped_socket_addr(&self) -> Option<std::net::SocketAddr> {
        if self.my_mapped_ip.is_empty() || self.my_mapped_port <= 0 {
            return None;
        }
        let ip: std::net::IpAddr = self.my_mapped_ip.parse().ok()?;
        Some(std::net::SocketAddr::new(ip, self.my_mapped_port as u16))
    }

    /// 映射通道（惰性建，容量 4）。
    pub fn mapped_channel(&mut self) -> tokio::sync::mpsc::Sender<Mapped> {
        if let Some(sender) = &self.mapped_tx {
            return sender.clone();
        }
        let (sender, _receiver) = tokio::sync::mpsc::channel(4);
        self.mapped_tx = Some(sender.clone());
        sender
    }
}

/// 房主侧单个房客的连接上下文（Go hostPeer）。
pub struct HostPeer {
    pub id: String,
    /// join_request 携带的加入者能力表。
    pub caps: Vec<String>,
    /// join_request 携带的 clientProtocolVersion。
    pub proto_version: i32,
    pub nat_class: NatClass,
    /// punch_info 的 joinerSymmetric 原值。
    pub joiner_sym: bool,
    pub request_host_local_ip: bool,
    pub joiner_port_range: i32,
    pub puncher: Option<Puncher>,
    pub extra_punchers: Vec<Puncher>,
    /// 阵列通告的漂移重发只在打洞进行中继续发。
    pub punching: bool,
    pub rudp: Option<Arc<RudpConn>>,
    pub mapped: Option<Mapped>,
    pub host_mapped: Option<Mapped>,
    /// 本房主以多 socket 阵列探测到的全部映射端口（hostTrickle 首批下发用）。
    pub host_mapped_ports: Vec<i32>,
    pub host_delta: i32,
    pub same_cgnat: bool,
    /// 对端桥已就绪的 connected 确认；可能先于本端 punch 成功到达。
    pub peer_ready: bool,
    /// hostTrickle 已下发给该房客的端口（防重复、算增量）。
    pub trickle_sent_ports: Vec<i32>,
    /// hostTrickle 首批是否已发（对齐 Java `trickleBaseSent`）。
    pub trickle_base_sent: bool,
    /// hostTrickle 收尾批是否已发。
    pub trickle_final_sent: bool,
    /// 会话起点（用于握手超时）。
    pub born_at: Instant,
    /// TCP 打洞赢下的本地 MC 连接（桥死即出账）。
    pub tcp_pair: Option<u64>,
}

impl HostPeer {
    pub fn new(id: impl Into<String>, caps: Vec<String>, proto_version: i32) -> Self {
        Self {
            id: id.into(),
            caps,
            proto_version,
            nat_class: NatClass::Unknown,
            joiner_sym: false,
            request_host_local_ip: false,
            joiner_port_range: 0,
            puncher: None,
            extra_punchers: Vec::new(),
            punching: false,
            rudp: None,
            mapped: None,
            host_mapped: None,
            host_mapped_ports: Vec::new(),
            host_delta: 0,
            same_cgnat: false,
            peer_ready: false,
            trickle_sent_ports: Vec::new(),
            trickle_base_sent: false,
            trickle_final_sent: false,
            born_at: Instant::now(),
            tcp_pair: None,
        }
    }

    pub fn legacy(&self) -> bool {
        super::peer_caps_legacy(&self.caps, self.proto_version)
    }

    pub fn has_cap(&self, cap: &str) -> bool {
        self.caps.iter().any(|value| value == cap)
    }

    /// 连接是否已获胜（rudp 建好，或 TCP 打洞活桥仍在）。
    pub fn won(&self, tcp_pairs: usize) -> bool {
        self.rudp.is_some() || tcp_pairs > 0 || self.peer_ready
    }
}

/// TCP 打洞活桥账本条目。
pub struct TcpPunchLink {
    pub id: u64,
    pub remote: Arc<tokio::net::TcpStream>,
    pub local: Arc<tokio::net::TcpStream>,
}

static NEXT_TCP_LINK_ID: AtomicU64 = AtomicU64::new(1);

impl TcpPunchLink {
    pub fn next_id() -> u64 {
        NEXT_TCP_LINK_ID.fetch_add(1, SeqCst)
    }
}

/// 引擎内部计时器（CM:6701 sessionTimer 的等价物）。
pub struct SessionTimer {
    /// 触发时刻（None = 已撤）。
    pub deadline_ms: i64,
    pub generation: u64,
}

impl SessionTimer {
    pub fn new(deadline_ms: i64, generation: u64) -> Self {
        Self {
            deadline_ms,
            generation,
        }
    }

    pub fn active(&self) -> bool {
        self.deadline_ms > 0
    }
}

/// 等待上限（毫秒）→ Duration。
pub fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_validity_and_socket_conversion() {
        assert!(Mapped::new("1.2.3.4", 40000).valid());
        assert!(!Mapped::new("", 40000).valid());
        assert!(!Mapped::new("1.2.3.4", 0).valid());
        let addr = Mapped::new("127.0.0.1", 25565).socket_addr().unwrap();
        assert_eq!(addr.port(), 25565);
        assert!(Mapped::new("not-an-ip", 1).socket_addr().is_none());
    }

    #[test]
    fn host_peer_legacy_matches_caps_and_version() {
        assert!(HostPeer::new("a", Vec::new(), 7).legacy());
        assert!(HostPeer::new("a", vec!["relay".into()], 0).legacy());
        let modern = HostPeer::new("a", vec!["relayMuxV1".into()], 7);
        assert!(!modern.legacy());
        assert!(modern.has_cap("relayMuxV1"));
        assert!(!modern.has_cap("stdTurnV1"));
        assert!(!modern.won(0));
        assert!(modern.won(1));
    }

    #[test]
    fn guest_state_template_and_channel() {
        let mut state = GuestState::default();
        let params =
            crate::punch_profile::punch_params_from_profile(&crate::punch_profile::PUNCH_DEFAULT);
        state.set_template(3, &crate::punch_profile::PUNCH_DEFAULT, &params, None);
        let template = state.punch_template.clone().unwrap();
        assert_eq!(template.gen, 3);
        assert_eq!(template.profile.name, "DEFAULT");
        assert!(template.auth_key.is_none());
        let first = state.mapped_channel();
        let second = state.mapped_channel();
        assert_eq!(first.capacity(), second.capacity());
    }

    #[test]
    fn guest_defaults_match_go_zero_values() {
        let state = GuestState::default();
        assert_eq!(state.cycle, 0);
        assert_eq!(state.retry_round, 0);
        assert!(!state.active);
        assert!(!state.recv_ever);
        assert_eq!(state.remote_nat, NatClass::Unknown);
        assert!(state.my_mapped_socket_addr().is_none());
    }
}
