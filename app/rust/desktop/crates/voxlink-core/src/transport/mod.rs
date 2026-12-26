//! transport — 可靠 UDP 传输运行时（Go `rudp.go` / `udp_path.go` 的逐函数 Rust 迁移）。

pub mod rudp_conn;
pub mod udp_path;

pub use rudp_conn::{
    peer_caps_list_contains, reason_is_dead, set_transport_activity_hook,
    set_transport_link_dead_hook, setup_relay_mux, ChannelDataPathCodec, DoneSignal, PathCodec,
    RudpConn, RudpError, RudpSubstream, VoiceFn, RELAY_MUX_CAPABILITY, RESIDENT_BRIDGE_CAPABILITY,
};
pub use udp_path::{RudpPathSet, UdpPath};
