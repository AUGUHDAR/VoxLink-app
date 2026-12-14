//! 连接引擎（Go conn_engine.go / conn_wave.go / tcp_punch.go 的迁移）。
//!
//! 角色分工与 Go 一致：房客自动开始 P2P；房主只做应答与桥接，不发 conn:state。
//! HappyLink 房（房客侧）只走 fed 隧道，本引擎不启动任何打洞/中继。

pub mod engine;
pub mod peer;
pub mod signals;

#[cfg(test)]
mod engine_tests;

pub use engine::{
    ConnStatus, Engine, EngineIo, EngineKnobs, EngineSnapshot, Phase, SessionBinding,
};
pub use peer::{
    GuestPunchState, GuestState, HostPeer, PunchTemplate, TcpPunchLink, ICE_RESTART_COOLDOWN_MS,
    ICE_RESTART_MAX_ATTEMPTS, PREDICTION_OFF_CAP, ZERO_RECV_FINAL_ROUND_LIMIT,
};

use serde_json::Value;

/// 等 holepunch_mapped 最长。
pub const OFFER_WAIT_MAPPED_MAX_MS: u64 = 5_000;
/// 齐射同步时钟差上限。
pub const PUNCH_SYNC_MAX_WAIT_MS: i64 = 5_000;
/// 两次打洞周期之间的退避。
pub const PUNCH_CYCLE_INTERVAL_MS: u64 = 1_000;
/// host 打洞等待窗口。
pub const HOST_PUNCH_LIFETIME_MS: u64 = 600_000;
/// 直连探测次数。
pub const DIRECT_ATTEMPTS: usize = 3;
/// 直连拨号超时。
pub const DIRECT_DIAL_TIMEOUT_MS: u64 = 3_000;
/// 直连重试间隔。
pub const DIRECT_RETRY_INTERVAL_MS: u64 = 2_000;
/// host 等 punch_info 的清理窗口。
pub const PUNCH_INFO_TIMEOUT_MS: u64 = 15_000;
/// relay_request 无响应判失败。
pub const RELAY_REQUEST_TIMEOUT_MS: u64 = 20_000;
/// 对中继者打洞超时。
pub const RELAY_PUNCH_TIMEOUT_MS: u64 = 15_000;
/// 中继节点对 target 打洞超时。
pub const RELAY_SETUP_TIMEOUT_MS: u64 = 15_000;
/// TCP 打洞邀约看门狗。
pub const TCP_PUNCH_WATCHDOG_MS: u64 = 35_000;
/// host 桥拨本地 MC 的窗口。
pub const BRIDGE_DIAL_WINDOW_MS: u64 = 10_000;
/// host 桥拨本地 MC 的单次超时。
pub const BRIDGE_DIAL_TIMEOUT_MS: u64 = 2_000;

/// 一次 STUN 采样序列（同 socket 逐服务器）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StunSamples {
    pub addrs: Vec<crate::protocol::stun::StunMappedAddr>,
}

impl StunSamples {
    pub fn first(&self) -> Option<&crate::protocol::stun::StunMappedAddr> {
        self.addrs.first()
    }

    pub fn is_empty(&self) -> bool {
        self.addrs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.addrs.len()
    }
}

/// 远端是否旧版客户端（fed_state.go 同口径：protocolVersion==0 或 caps 空）。
pub fn peer_caps_legacy(caps: &[String], protocol_version: i32) -> bool {
    protocol_version == 0 || caps.is_empty()
}

/// 房间快照是否 HappyLink 房。
pub fn binding_is_happy_link(room: Option<&Value>) -> bool {
    match room {
        Some(Value::Object(map)) => crate::fed_state::room_is_happy_link(map),
        _ => false,
    }
}
