//! net — 本地端口桥、语音转发、/info 服务、端口探测与 UPnP。
//!
//! 对应 Go 源：bridge.go / udp_forward.go / peer_server.go /
//! port_status.go / upnp.go。全部网络 IO 走 tokio。

pub mod bridge;
pub mod mc_status;
pub mod peer_server;
pub mod port_status;
pub mod udp_forward;
pub mod upnp;

use std::sync::Arc;

/// 网络日志出口（级别 + 文本）；不挂则静默。
pub type LogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
