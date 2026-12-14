//! fed 互通：房客直连桥与房主隧道。

pub mod connect;
pub mod tunnel;

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;

/// 收发与拷贝的缓冲长度。
pub const FED_BRIDGE_BUFFER_SIZE: usize = 32768;
/// 本地桥固定回环地址。
pub const FED_LOCAL_HOST: &str = "127.0.0.1";
/// 拿不到局域网 IP 的占位。
pub const FED_LAN_IP_FALLBACK: &str = "0";

/// 桥层日志出口（level, msg）。
pub type FedLog = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// 等价 net.JoinHostPort：含冒号的裸地址补方括号。
pub(crate) fn fed_join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 单次 TCP 拨号，成功后设 nodelay；端口越界立即报错（同 Go Atoi 后拨号失败）。
pub(crate) async fn fed_dial(
    host: &str,
    port: i32,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    let port = u16::try_from(port)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "端口越界"))?;
    let target = fed_join_host_port(&fed_strip_brackets(host), port);
    let stream = tokio::time::timeout(timeout, TcpStream::connect(target))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "连接超时"))??;
    fed_tune_socket(&stream);
    Ok(stream)
}

/// 只开 nodelay：tokio 无缓冲设置入口，32768 用于拷贝缓冲。
pub(crate) fn fed_tune_socket(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
}

/// 去掉 IPv6 字面量的方括号。
pub(crate) fn fed_strip_brackets(host: &str) -> String {
    if let Some(rest) = host.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return rest[..end].to_owned();
        }
    }
    host.to_owned()
}

pub use connect::{
    connect_fed, connect_fed_if_happy_link, fed_bridge_labels, split_fed_address, FedJoiner,
    FedNotify, FedRetryPolicy, FedStatus, FED_ACCEPT_POLL_TIMEOUT, FED_BRIDGE_READ_TIMEOUT,
    FED_JOINER_BACKLOG, FED_JOINER_CONNECT_TIMEOUT, FED_JOINER_INNER_ATTEMPTS,
    FED_JOINER_INNER_RETRY_STEP, FED_JOINER_OUTER_RETRIES, FED_JOINER_OUTER_RETRY_STEP, FED_PHASE,
    FED_SLEEP_POLL, FED_TEXT_FAILED, FED_TEXT_SETUP,
};
pub use tunnel::{
    fed_backoff_ms, fed_backoff_seconds, fed_data_line, fed_hello_line, fed_lan_ip,
    fed_online_message, fed_ping_line, fed_rejected_message, fed_retry_message, is_fed_site_local,
    FedHostAlive, FedPlayerCount, FedTunnelClient, FedTunnelConfig, FedTunnelListener,
    FED_BACKOFF_CAP_MS, FED_BACKOFF_CAP_SEC, FED_BACKOFF_STEP_MS, FED_CONTROL_DIAL_TIMEOUT,
    FED_CONTROL_READ_TIMEOUT, FED_DATA_DIAL_TIMEOUT, FED_INITIAL_PUBLIC_PORT, FED_LINE_READ_CHUNK,
    FED_LOCAL_DIAL_TIMEOUT, FED_LOGGER_NAME, FED_MAX_FAILURES, FED_MSG_GIVE_UP, FED_MSG_STOPPED,
    FED_PING_INTERVAL_MS, FED_PIPE_COPY_BUF_SIZE,
};
