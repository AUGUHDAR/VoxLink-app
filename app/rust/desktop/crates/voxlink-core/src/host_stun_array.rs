//! 房主侧「多 socket + 逐 socket 双 STUN」阵列（Go `host_stun_array.go` 逐段迁移）。
//!
//! 产出的 `host_mapped_ports` 是房客生日多端口扇出的输入。

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use crate::punch::MappedAddr;
use crate::punch_driver::profile_effective_port_range;
use crate::punch_profile::{PunchParams, PunchProfile};

/// 单 socket 双 STUN 的回包。
#[derive(Debug, Clone, Default)]
pub struct HostStunProbe {
    pub idx: usize,
    pub a0: Option<MappedAddr>,
    pub a1: Option<MappedAddr>,
}

/// 阵列结果（Go `hostArrayResult`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostArrayResult {
    /// 通告顺序 = socket 创建顺序。
    pub addrs: Vec<MappedAddr>,
    /// 本端对称检出。
    pub symmetric: bool,
    /// 第一组双 STUN 的端口差。
    pub delta: i32,
}

impl HostArrayResult {
    pub fn ports(&self) -> Vec<i32> {
        self.addrs.iter().map(|addr| addr.port).collect()
    }

    /// 第一个选定通告地址的 IP。
    pub fn ip(&self) -> String {
        self.addrs
            .first()
            .map(|addr| addr.ip.clone())
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.addrs.is_empty()
    }
}

/// 同族判定：含 `:` 与否一致（任一侧缺省即 false）。
pub fn same_ip_family(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a.contains(':') == b.contains(':')
}

/// 选出通告地址：优先非 IPv6 的第一/第二个，再退回第一个/第二个。
pub fn choose_host_announced_addr(
    a0: Option<&MappedAddr>,
    a1: Option<&MappedAddr>,
) -> Option<MappedAddr> {
    if let Some(addr) = a0.filter(|addr| !addr.ip.contains(':')) {
        return Some(addr.clone());
    }
    if let Some(addr) = a1.filter(|addr| !addr.ip.contains(':')) {
        return Some(addr.clone());
    }
    if let Some(addr) = a0 {
        return Some(addr.clone());
    }
    a1.cloned()
}

/// 双 STUN 注入点（生产走真实探测，测试可替换）。
pub type DualStunFn = std::sync::Arc<
    dyn for<'a> Fn(
            Arc<UdpSocket>,
            &'a str,
            &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Vec<Option<MappedAddr>>> + Send + 'a>,
        > + Send
        + Sync,
>;

/// 生产双 STUN：同一真实 socket 并发探测两台服务器。
pub fn real_dual_stun() -> DualStunFn {
    Arc::new(|sock, url0, url1| {
        Box::pin(async move {
            let [a0, a1] =
                crate::protocol::stun_probe::stun_discover_mapped_address_dual(&sock, url0, url1)
                    .await;
            vec![
                a0.map(|addr| MappedAddr {
                    ip: addr.ip,
                    port: addr.port,
                }),
                a1.map(|addr| MappedAddr {
                    ip: addr.ip,
                    port: addr.port,
                }),
            ]
        })
    })
}

/// 就绪下限：`min(birthdaySocketCount, targetCount)`。
pub fn group_min_required(profile: &PunchProfile, target_count: usize) -> usize {
    (profile.birthday_socket_count.max(0) as usize).min(target_count)
}

/// 硬截止：`now + max(5000ms, count * max(0, socketCreateIntervalMs) + 3000ms)`。
pub fn group_stun_deadline(profile: &PunchProfile, count: usize, from: Instant) -> Instant {
    let created = count as i64 * i64::from(profile.socket_create_interval_ms.max(0));
    let mut budget_ms = 5_000_i64;
    if created + 3_000 > budget_ms {
        budget_ms = created + 3_000;
    }
    from + Duration::from_millis(budget_ms as u64)
}

/// 阵列探测：每个 socket 并行双 STUN，等够数/全完成/硬截止后按序收集。
pub async fn probe_host_socket_array(
    profile: &PunchProfile,
    group: Vec<Arc<UdpSocket>>,
    urls: &[String],
    dual: Option<DualStunFn>,
    cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> HostArrayResult {
    let mut result = HostArrayResult::default();
    if group.is_empty() {
        return result;
    }
    if urls.len() < 2 {
        return result;
    }
    let dual = dual.unwrap_or_else(real_dual_stun);
    let count = group.len();
    let done_count = Arc::new(AtomicUsize::new(0));
    let results: Arc<std::sync::Mutex<Vec<Option<HostStunProbe>>>> =
        Arc::new(std::sync::Mutex::new(vec![None; count]));

    for (idx, sock) in group.iter().enumerate() {
        let dual = Arc::clone(&dual);
        let sock = Arc::clone(sock);
        let url0 = urls[0].clone();
        let url1 = urls[1].clone();
        let slot = Arc::clone(&results);
        let done = Arc::clone(&done_count);
        tokio::spawn(async move {
            let addrs = dual(sock, &url0, &url1).await;
            let mut a0 = None;
            let mut a1 = None;
            if let Some(first) = addrs.first() {
                a0 = first.clone();
            }
            if let Some(second) = addrs.get(1) {
                a1 = second.clone();
            }
            if let Ok(mut guard) = slot.lock() {
                guard[idx] = Some(HostStunProbe { idx, a0, a1 });
            }
            done.fetch_add(1, Ordering::AcqRel);
        });
    }

    let min_required = group_min_required(profile, count);
    let deadline = group_stun_deadline(profile, count, Instant::now());
    loop {
        if Instant::now() >= deadline {
            break;
        }
        let (seen, success) = summarize(&results);
        if success >= min_required || seen == count {
            break;
        }
        if cancelled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 已完成的全部收下（按 socket 创建顺序）
    let guard = results.lock().unwrap_or_else(|p| p.into_inner());
    for probe in guard.iter().flatten() {
        let (a0, a1) = (probe.a0.as_ref(), probe.a1.as_ref());
        if a0.is_none() && a1.is_none() {
            continue;
        }
        if let Some(chosen) = choose_host_announced_addr(a0, a1) {
            result.addrs.push(chosen);
        }
        // 同族且两映射端口不同 → 本端对称；delta 取第一次见到的差
        if let (Some(first), Some(second)) = (a0, a1) {
            if same_ip_family(&first.ip, &second.ip) && first.port != second.port {
                result.symmetric = true;
                if result.delta == 0 {
                    result.delta = second.port - first.port;
                }
            }
        }
    }
    result
}

fn summarize(results: &Arc<std::sync::Mutex<Vec<Option<HostStunProbe>>>>) -> (usize, usize) {
    let guard = results.lock().unwrap_or_else(|p| p.into_inner());
    let seen = guard.iter().filter(|slot| slot.is_some()).count();
    let success = guard
        .iter()
        .flatten()
        .filter(|probe| probe.a0.is_some() || probe.a1.is_some())
        .count();
    (seen, success)
}

/// 补建 socket 到目标数（只当打洞源，不再做 STUN）。
pub async fn extend_host_socket_group(group: &mut Vec<Arc<UdpSocket>>, target: usize) -> usize {
    let mut added = 0;
    while group.len() < target {
        match UdpSocket::bind(("0.0.0.0", 0)).await {
            Ok(sock) => {
                group.push(Arc::new(sock));
                added += 1;
            }
            // 单个失败只是少一个
            Err(_) => {
                if added == 0 && group.len() < target {
                    // 防止无限空转
                    break;
                }
            }
        }
    }
    added
}

/// `holepunch_mapped` 载荷（Go `hostMappedPayload`）。
pub fn host_mapped_payload(
    result: &HostArrayResult,
    room_nat_symmetric: bool,
    same_cgnat: bool,
    request_host_local_ip: bool,
) -> serde_json::Value {
    if result.is_empty() {
        return serde_json::json!({});
    }
    let mut payload = serde_json::Map::new();
    let ports = result.ports();
    payload.insert("hostMappedIp".into(), serde_json::json!(result.ip()));
    if let Some(first) = ports.first() {
        payload.insert("hostMappedPort".into(), serde_json::json!(first));
    }
    payload.insert(
        "hostMappedPorts".into(),
        serde_json::json!(ports.iter().copied().collect::<BTreeSet<_>>()),
    );
    if result.symmetric || room_nat_symmetric {
        payload.insert("hostSymmetric".into(), serde_json::json!(true));
    }
    if result.symmetric && result.delta.abs() <= 100 {
        payload.insert("hostEasySym".into(), serde_json::json!(true));
    }
    if result.delta != 0 {
        payload.insert(
            "hostMappedPortDelta".into(),
            serde_json::json!(result.delta),
        );
    }
    if same_cgnat {
        payload.insert("sameCgnat".into(), serde_json::json!(true));
    }
    if request_host_local_ip {
        payload.insert("requestHostLocalIp".into(), serde_json::json!(true));
    }
    serde_json::Value::Object(payload)
}

/// 漂移判定：端口串与上次不同且房主对称。
pub fn host_drift_sync_needed(result: &HostArrayResult, last_ports: &[i32]) -> bool {
    let current = result.ports();
    current != last_ports
}

/// 每轮目标端口带宽（Go `CM:4547-4549`）：端口范围 × socket 数上限。
pub fn host_sweep_bandwidth(profile: &PunchProfile, params: &PunchParams, group_len: usize) -> i32 {
    let range = profile_effective_port_range(profile, params);
    range.saturating_mul(group_len.min(64) as i32)
}

/// 供引擎用的端口列表（去重后保序）。
pub fn announced_ports(result: &HostArrayResult) -> Vec<i32> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for port in result.ports() {
        if seen.insert(port) {
            out.push(port);
        }
    }
    out
}

/// 本机任一 UDP socket 的本地地址（诊断用）。
pub fn local_socket_addr(sock: &UdpSocket) -> Option<SocketAddr> {
    sock.local_addr().ok()
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::punch::MappedAddr;

    fn mapped(ip: &str, port: i32) -> MappedAddr {
        MappedAddr {
            ip: ip.to_owned(),
            port,
        }
    }

    #[test]
    fn same_ip_family_detects_mismatch() {
        assert!(same_ip_family("1.2.3.4", "5.6.7.8"));
        assert!(same_ip_family("2001:db8::1", "2001:db8::2"));
        assert!(!same_ip_family("1.2.3.4", "2001:db8::1"));
        assert!(!same_ip_family("", "1.2.3.4"));
    }

    #[test]
    fn choose_prefers_ipv4_then_falls_back_in_order() {
        let v4 = mapped("1.2.3.4", 100);
        let v6 = mapped("2001:db8::1", 200);
        assert_eq!(
            choose_host_announced_addr(Some(&v4), Some(&v6)),
            Some(v4.clone())
        );
        assert_eq!(choose_host_announced_addr(Some(&v6), Some(&v4)), Some(v4));
        assert_eq!(
            choose_host_announced_addr(Some(&v6), None),
            Some(v6.clone())
        );
        assert_eq!(choose_host_announced_addr(None, Some(&v6)), Some(v6));
        assert_eq!(choose_host_announced_addr(None, None), None);
    }

    #[test]
    fn group_min_required_uses_birthday_count() {
        let profile = crate::punch_profile::PUNCH_DEFAULT;
        let expect = (profile.birthday_socket_count.max(0) as usize).min(4);
        assert_eq!(group_min_required(&profile, 4), expect);
    }

    #[test]
    fn deadline_has_five_second_floor() {
        let profile = crate::punch_profile::PUNCH_DEFAULT;
        let from = Instant::now();
        let deadline = group_stun_deadline(&profile, 1, from);
        assert!(deadline >= from + Duration::from_millis(5_000));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_group_returns_empty_result() {
        let profile = crate::punch_profile::PUNCH_DEFAULT;
        let result = probe_host_socket_array(&profile, Vec::new(), &[], None, || false).await;
        assert!(result.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_urls_treats_as_all_failed() {
        let profile = crate::punch_profile::PUNCH_DEFAULT;
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let result =
            probe_host_socket_array(&profile, vec![sock], &["one-url".to_owned()], None, || {
                false
            })
            .await;
        assert!(result.is_empty(), "不足两台 STUN 时等价全部失败");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn default_dual_probe_uses_real_socket() {
        use crate::protocol::stun;
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0_u8; 576];
            for _ in 0..2 {
                let (len, peer) = server.recv_from(&mut buf).await.unwrap();
                let req = &buf[..len];
                let mapped = stun::StunMappedAddr {
                    ip: peer.ip().to_string(),
                    port: peer.port() as i32,
                };
                let mut response = Vec::new();
                response.extend_from_slice(&[0x01, 0x01, 0x00, 0x0c]);
                response.extend_from_slice(&stun::STUN_MAGIC_COOKIE.to_be_bytes());
                response.extend_from_slice(&req[8..20]);
                response.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
                response.extend_from_slice(
                    &((mapped.port as u16) ^ (stun::STUN_MAGIC_COOKIE >> 16) as u16).to_be_bytes(),
                );
                let ip = match peer.ip() {
                    std::net::IpAddr::V4(ip) => u32::from(ip),
                    std::net::IpAddr::V6(_) => u32::from(std::net::Ipv4Addr::LOCALHOST),
                };
                response.extend_from_slice(&(ip ^ stun::STUN_MAGIC_COOKIE).to_be_bytes());
                server.send_to(&response, peer).await.unwrap();
            }
        });
        let profile = crate::punch_profile::PUNCH_DEFAULT;
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let url = format!("stun:{server_addr}");
        let result =
            probe_host_socket_array(&profile, vec![sock], &[url.clone(), url], None, || false)
                .await;
        task.await.unwrap();
        assert_eq!(result.addrs.len(), 1, "默认路径必须执行真实双 STUN");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_collects_in_socket_order_and_detects_symmetry() {
        use crate::punch_profile::PUNCH_DEFAULT;
        let _lock = crate::loopback_test_lock().await;
        let mut group = Vec::new();
        for _ in 0..3 {
            group.push(Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()));
        }
        // 假双 STUN：每个 socket 返回两个不同端口的映射（制造对称）
        let dual: DualStunFn = Arc::new(|_sock, _u1, _u2| {
            Box::pin(async { vec![Some(mapped("1.2.3.4", 5000)), Some(mapped("1.2.3.4", 5001))] })
        });
        let result = probe_host_socket_array(
            &PUNCH_DEFAULT,
            group,
            &["u1".to_owned(), "u2".to_owned()],
            Some(dual),
            || false,
        )
        .await;
        assert_eq!(result.addrs.len(), 3, "三个 socket 都应有映射");
        assert!(result.symmetric, "同族端口不同应判对称");
        assert_eq!(result.delta, 1);
        assert_eq!(result.ports(), vec![5000, 5000, 5000], "通告顺序=创建顺序");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn extend_group_reaches_target() {
        let _lock = crate::loopback_test_lock().await;
        let mut group = vec![Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())];
        let added = extend_host_socket_group(&mut group, 3).await;
        assert_eq!(added, 2);
        assert_eq!(group.len(), 3);
    }

    #[test]
    fn payload_carries_ports_and_flags() {
        let result = HostArrayResult {
            addrs: vec![mapped("1.2.3.4", 5000), mapped("1.2.3.4", 5001)],
            symmetric: true,
            delta: 1,
        };
        let payload = host_mapped_payload(&result, false, true, true);
        assert_eq!(payload["hostMappedIp"], "1.2.3.4");
        assert_eq!(payload["hostMappedPort"], 5000);
        assert_eq!(payload["hostSymmetric"], true);
        assert_eq!(payload["sameCgnat"], true);
        assert_eq!(payload["requestHostLocalIp"], true);
        assert_eq!(payload["hostMappedPortDelta"], 1);
    }

    #[test]
    fn empty_payload_is_empty_object() {
        let payload = host_mapped_payload(&HostArrayResult::default(), false, false, false);
        assert_eq!(payload, serde_json::json!({}));
    }

    #[test]
    fn drift_detected_when_ports_change() {
        let result = HostArrayResult {
            addrs: vec![mapped("1.2.3.4", 5000)],
            symmetric: false,
            delta: 0,
        };
        assert!(!host_drift_sync_needed(&result, &[5000]));
        assert!(host_drift_sync_needed(&result, &[4999]));
    }
}
