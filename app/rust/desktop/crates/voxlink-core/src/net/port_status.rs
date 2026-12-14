//! port_status.rs — 服务端端口可达性探测与状态登记（port_status.go 迁移）。
//!
//! 请求：POST /stun/check（SignalingClient.java:397-403）；
//! 调用点：建房成功后 ipv4/ipv6 各一次异步探测。

use std::sync::atomic::{AtomicI32, AtomicU8, Ordering::SeqCst};

use serde::Deserialize;
use serde_json::json;

use crate::api::ApiClient;

/// 端口状态枚举（RoomInfo.java:678-682）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortStatus {
    Unknown = 0,
    Reachable = 1,
    Unreachable = 2,
    NoAddress = 3,
}

impl PortStatus {
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Reachable,
            2 => Self::Unreachable,
            3 => Self::NoAddress,
            _ => Self::Unknown,
        }
    }

    pub fn as_i32(self) -> i32 {
        self as i32
    }

    /// 线上键名（"unknown"/"reachable"/…）。
    pub fn key(self) -> &'static str {
        match self {
            Self::Reachable => "reachable",
            Self::Unreachable => "unreachable",
            Self::NoAddress => "no_address",
            Self::Unknown => "unknown",
        }
    }

    /// CM:3943：UNREACHABLE 或 UNKNOWN 都算端口打不通。
    pub fn unreachable_or_unknown(self) -> bool {
        matches!(self, Self::Unreachable | Self::Unknown)
    }
}

/// 进程级状态（Go 包级原子变量）：信令分发与打洞协程都要读。
static IPV4_STATUS: AtomicU8 = AtomicU8::new(0);
static IPV6_STATUS: AtomicU8 = AtomicU8::new(0);
/// 是否已有房主探测在跑（避免并发覆盖；Go 用 goroutine 各自写）。
static PROBE_INFLIGHT: AtomicI32 = AtomicI32::new(0);

pub fn ipv4_port_status() -> PortStatus {
    PortStatus::from_i32(IPV4_STATUS.load(SeqCst) as i32)
}

pub fn ipv6_port_status() -> PortStatus {
    PortStatus::from_i32(IPV6_STATUS.load(SeqCst) as i32)
}

pub fn set_ipv4_port_status(status: PortStatus) {
    IPV4_STATUS.store(status as u8, SeqCst);
}

pub fn set_ipv6_port_status(status: PortStatus) {
    IPV6_STATUS.store(status as u8, SeqCst);
}

/// 在途探测数（诊断用）。
pub fn probe_inflight() -> i32 {
    PROBE_INFLIGHT.load(SeqCst)
}

/// 退房清状态：不清会让下一间房沿用上间的结论。
pub fn reset_port_status_on_leave() {
    IPV4_STATUS.store(PortStatus::Unknown as u8, SeqCst);
    IPV6_STATUS.store(PortStatus::Unknown as u8, SeqCst);
}

/// 服务端回参：只关心 reachable 是否存在且为 true。
#[derive(Debug, Deserialize)]
struct CheckReply {
    reachable: Option<bool>,
}

/// 让服务端从公网侧拨一下 ip:port（SignalingClient.java:397-403）。
/// 请求失败与 reachable=false 一律判不可达。
pub async fn check_port_reachable(api: &ApiClient, base_url: &str, ip: &str, port: i32) -> bool {
    if ip.is_empty() || port <= 0 {
        return false;
    }
    let body = json!({"ip": ip, "port": port, "action": "check_port"});
    let reply: CheckReply = match api.post(base_url, "/stun/check", &body).await {
        Ok(reply) => reply,
        Err(_) => return false,
    };
    reply.reachable.unwrap_or(false) // :488-490 缺字段按不可达
}

/// 一路探测的结果落位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub ip: Option<PortStatus>,
    pub ipv6: Option<PortStatus>,
}

/// 建房成功后的两次可达性探测（RoomManager.java:467-524）。
/// 有地址先落 UNKNOWN 再异步等结果；没有地址直接 NO_ADDRESS。
pub async fn probe_created_room_ports(
    api: &ApiClient,
    base_url: &str,
    host_ip: &str,
    host_ipv6: &str,
    host_port: i32,
) -> ProbeOutcome {
    let ipv4_task = if host_ip.is_empty() {
        set_ipv4_port_status(PortStatus::NoAddress); // :500
        None
    } else {
        set_ipv4_port_status(PortStatus::Unknown); // :481
        let api = api.clone();
        let base = base_url.to_string();
        let ip = host_ip.to_string();
        Some(tokio::spawn(async move {
            let ok = check_port_reachable(&api, &base, &ip, host_port).await;
            let status = if ok {
                PortStatus::Reachable
            } else {
                PortStatus::Unreachable
            };
            set_ipv4_port_status(status);
            status
        }))
    };
    let ipv6_task = if host_ipv6.is_empty() {
        set_ipv6_port_status(PortStatus::NoAddress); // :523
        None
    } else {
        set_ipv6_port_status(PortStatus::Unknown); // :504
        let api = api.clone();
        let base = base_url.to_string();
        let ip = host_ipv6.to_string();
        Some(tokio::spawn(async move {
            let ok = check_port_reachable(&api, &base, &ip, host_port).await;
            let status = if ok {
                PortStatus::Reachable
            } else {
                PortStatus::Unreachable
            };
            set_ipv6_port_status(status);
            status
        }))
    };

    ProbeOutcome {
        ip: match ipv4_task {
            Some(task) => task.await.ok(),
            None => Some(PortStatus::NoAddress),
        },
        ipv6: match ipv6_task {
            Some(task) => task.await.ok(),
            None => Some(PortStatus::NoAddress),
        },
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// 极简 HTTP 桩：固定回一个信封 JSON。
    async fn mock_api(body: &'static str) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::clone(&captured);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut total = Vec::new();
                    let header_end = loop {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        total.extend_from_slice(&buf[..count]);
                        if let Some(pos) = find(&total, b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&total[..header_end - 4]).into_owned();
                    let mut lines = head.split("\r\n");
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let content_length = lines
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while total.len() - header_end < content_length {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            break;
                        }
                        total.extend_from_slice(&buf[..count]);
                    }
                    let body_text = String::from_utf8_lossy(&total[header_end..]).into_owned();
                    store.lock().unwrap().push((request_line, body_text));
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (format!("http://{address}"), captured)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[test]
    fn gate_semantics_match_cm_3943() {
        assert!(PortStatus::Unknown.unreachable_or_unknown());
        assert!(PortStatus::Unreachable.unreachable_or_unknown());
        assert!(!PortStatus::Reachable.unreachable_or_unknown());
        assert!(!PortStatus::NoAddress.unreachable_or_unknown());
    }

    #[test]
    fn keys_match_go() {
        assert_eq!(PortStatus::Unknown.key(), "unknown");
        assert_eq!(PortStatus::Reachable.key(), "reachable");
        assert_eq!(PortStatus::Unreachable.key(), "unreachable");
        assert_eq!(PortStatus::NoAddress.key(), "no_address");
        assert_eq!(PortStatus::Unknown.as_i32(), 0);
        assert_eq!(PortStatus::NoAddress.as_i32(), 3);
        assert_eq!(PortStatus::from_i32(9), PortStatus::Unknown);
    }

    #[tokio::test]
    async fn check_port_reachable_request_shape_and_verdict() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (base, captured) = mock_api(r#"{"success":true,"data":{"reachable":true}}"#).await;
        let api = ApiClient::new();
        assert!(check_port_reachable(&api, &base, "45.67.89.40", 25565).await);

        let rows = captured.lock().unwrap().clone();
        assert!(!rows.is_empty(), "请求没落到桩上");
        let (line, body) = &rows[0];
        assert!(line.starts_with("POST "), "必须是 POST: {line}");
        assert!(
            line.contains("route=%2Fstun%2Fcheck") || line.contains("route=/stun/check"),
            "必须打到 /stun/check: {line}"
        );
        let parsed: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["ip"], "45.67.89.40");
        assert_eq!(parsed["port"], 25565);
        assert_eq!(parsed["action"], "check_port");
    }

    #[tokio::test]
    async fn missing_reachable_field_is_unreachable() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (base, _captured) = mock_api(r#"{"success":true,"data":{}}"#).await;
        let api = ApiClient::new();
        assert!(!check_port_reachable(&api, &base, "1.1.1.1", 2).await);
    }

    #[tokio::test]
    async fn empty_input_skips_request() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let (base, captured) = mock_api(r#"{"success":true,"data":{"reachable":true}}"#).await;
        let api = ApiClient::new();
        assert!(!check_port_reachable(&api, &base, "", 2).await);
        assert!(!check_port_reachable(&api, &base, "1.1.1.1", 0).await);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(captured.lock().unwrap().is_empty(), "空地址/端口不该发请求");
    }

    #[tokio::test]
    async fn probe_transitions_states() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_port_status_on_leave();
        // ipv4 可达、ipv6 不可达
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut total = Vec::new();
                    let header_end = loop {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        total.extend_from_slice(&buf[..count]);
                        if let Some(pos) = find(&total, b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let content_length = String::from_utf8_lossy(&total[..header_end])
                        .split("\r\n")
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    while total.len() - header_end < content_length {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            break;
                        }
                        total.extend_from_slice(&buf[..count]);
                    }
                    let body = String::from_utf8_lossy(&total[header_end..]).into_owned();
                    // JSON 体恒含冒号，必须按 ip 字段区分两路
                    let reachable = !body.contains("2001:db8");
                    let payload =
                        format!(r#"{{"success":true,"data":{{"reachable":{reachable}}}}}"#);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let api = ApiClient::new();
        let base = format!("http://{address}");
        let outcome =
            probe_created_room_ports(&api, &base, "45.67.89.40", "2001:db8::1", 25565).await;
        assert_eq!(outcome.ip, Some(PortStatus::Reachable));
        assert_eq!(outcome.ipv6, Some(PortStatus::Unreachable));
        assert_eq!(ipv4_port_status(), PortStatus::Reachable);
        assert_eq!(ipv6_port_status(), PortStatus::Unreachable);

        // 无地址 → NO_ADDRESS，不发探测
        reset_port_status_on_leave();
        let outcome = probe_created_room_ports(&api, &base, "", "", 25565).await;
        assert_eq!(outcome.ip, Some(PortStatus::NoAddress));
        assert_eq!(outcome.ipv6, Some(PortStatus::NoAddress));
        assert_eq!(ipv4_port_status(), PortStatus::NoAddress);
        assert_eq!(ipv6_port_status(), PortStatus::NoAddress);

        reset_port_status_on_leave();
        assert_eq!(ipv4_port_status(), PortStatus::Unknown);
    }

    #[tokio::test]
    async fn api_failure_marks_unreachable() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_port_status_on_leave();
        // 指向不可达端口
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let api = ApiClient::new();
        let base = format!("http://127.0.0.1:{port}");
        assert!(!check_port_reachable(&api, &base, "1.2.3.4", 25565).await);
        reset_port_status_on_leave();
    }
}
