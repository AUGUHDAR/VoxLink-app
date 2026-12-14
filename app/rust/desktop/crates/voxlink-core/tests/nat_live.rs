//! 真实网络下的 NAT 判定诊断：逐步打印 RFC 5780 每一步的结果。
//!
//! 手动跑：`cargo test -p voxlink-core --test nat_live -- --ignored --nocapture`

use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use voxlink_core::protocol::stun;
use voxlink_core::protocol::stun_probe::{stun_parse_url, stun_resolve_host};

async fn exchange(
    sock: &Arc<UdpSocket>,
    target: std::net::SocketAddr,
    request: &[u8],
    timeout_ms: u64,
) -> Option<(Vec<u8>, std::net::SocketAddr)> {
    sock.send_to(request, target).await.ok()?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let mut buf = vec![0_u8; 1500];
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        let received = tokio::time::timeout(remain, sock.recv_from(&mut buf))
            .await
            .ok()?;
        let (n, from) = received.ok()?;
        if n >= stun::STUN_HEADER_LEN && buf[4..20] == request[4..20] {
            return Some((buf[..n].to_vec(), from));
        }
    }
}

#[tokio::test]
#[ignore = "需要外网与公网 STUN"]
async fn diagnose_rfc5780_steps() {
    let urls = vec![
        "stun:stun.miwifi.com:3478".to_string(),
        "stun:stun.freeswitch.org:3478".to_string(),
        "stun:stun.nextcloud.com:3478".to_string(),
        "stun:stun.chat.bilibili.com:3478".to_string(),
        "stun:stun.l.google.com:19302".to_string(),
    ];

    for url in &urls {
        println!("\n=== {url} ===");
        let Some(parsed) = stun_parse_url(url) else {
            println!("  URL 解析失败");
            continue;
        };
        let Ok(raddr) = stun_resolve_host(&parsed.host, parsed.port).await else {
            println!("  地址解析失败");
            continue;
        };
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
            println!("  socket 创建失败");
            continue;
        };
        let sock = Arc::new(sock);

        let req = stun::build_request();
        let Some((raw, from)) = exchange(&sock, raddr, &req, 1500).await else {
            println!("  [1] 普通 Binding 无响应");
            continue;
        };
        println!("  [1] Binding 响应 {} 字节，来自 {from}", raw.len());

        let binding = match stun::parse_binding(&raw, &req) {
            Ok(b) => b,
            Err(e) => {
                println!("  [1] 解析失败: {e:?}");
                continue;
            }
        };
        println!("      mapped = {:?}", binding.mapped);
        println!("      other  = {:?}", binding.other);
        let Some(mapped) = binding.mapped.clone() else {
            println!("  [1] 没有 mapped 地址");
            continue;
        };
        let Some(other) = binding.other.clone() else {
            println!("  [1] 无 OTHER-ADDRESS → 跳过");
            continue;
        };

        let Ok(other_addr) = stun_resolve_host(&other.ip, other.port).await else {
            println!("  [1] OTHER-ADDRESS 无法解析");
            continue;
        };

        let change_both = stun::build_change_request(true, true);
        match exchange(&sock, raddr, &change_both, 1500).await {
            Some((_, src)) => println!("  [2] 换IP+换端口 → 响应来自 {src} (目标 {raddr})"),
            None => println!("  [2] 换IP+换端口 → 无响应"),
        }

        let change_port = stun::build_change_request(false, true);
        match exchange(&sock, raddr, &change_port, 1500).await {
            Some((_, src)) => println!("  [3] 换端口 → 响应来自 {src}"),
            None => println!("  [3] 换端口 → 无响应"),
        }

        let alt_req = stun::build_request();
        match exchange(&sock, other_addr, &alt_req, 1500).await {
            Some((raw2, _)) => {
                if let Ok(alt) = stun::parse_binding(&raw2, &alt_req) {
                    println!(
                        "  [4] 向 OTHER 重采样 mapped = {:?}（原 {:?}）",
                        alt.mapped, mapped
                    );
                } else {
                    println!("  [4] 重采样响应解析失败");
                }
            }
            None => println!("  [4] 向 OTHER 重采样无响应"),
        }
    }
}
