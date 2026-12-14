//! 房主映射端口预收集：开房即开始采样并保活。
//! 对应 Java `HostPortPrecollect`。
//!
//! 目的：房客到达时本端映射已温热，省掉一次完整 STUN（1~3 秒）。
//! 内存占用极小：3 个 UDP socket + 每 10 秒一次采样。

use std::sync::Mutex;
use std::time::Duration;

/// 预收集 socket 数，与前台多 socket 起始规模一致。
pub const PRECOLLECT_SOCKETS: usize = 3;
/// 保活间隔：远小于常见 NAT 映射老化（30~120 秒）。
pub const KEEPALIVE: Duration = Duration::from_secs(10);

/// 预收集结果有效期：超过就当作没预热（NAT 映射可能已漂移）。
pub const PRECOLLECT_TTL_MS: i64 = 120_000;

/// 预热得到的主映射与多端口（房客到达时优先取用，省一次 STUN）。
static PRECOLLECTED: Mutex<Option<PrecollectedMapped>> = Mutex::new(None);

/// 预收集结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrecollectedMapped {
    pub ip: String,
    pub port: i32,
    /// 各 socket 的映射端口（去重、保序）。
    pub ports: Vec<i32>,
    /// 采样时刻（毫秒），过旧则作废。
    pub sampled_at_ms: i64,
}

/// 取一份仍然新鲜的预收集结果（房客到达时调用）。
pub fn take_fresh(now_ms: i64) -> Option<PrecollectedMapped> {
    let mut slot = match PRECOLLECTED.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match slot.as_ref() {
        Some(mapped) if now_ms - mapped.sampled_at_ms <= PRECOLLECT_TTL_MS => slot.take(),
        _ => {
            *slot = None;
            None
        }
    }
}

fn store(mapped: PrecollectedMapped) {
    let mut slot = match PRECOLLECTED.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *slot = Some(mapped);
}

/// 清空预热（退房/建房失败时）。
pub fn clear() {
    let mut slot = match PRECOLLECTED.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *slot = None;
}

/// 一次预收集循环。
///
/// 对每个 socket 做真实 STUN 采样，把结果存进全局槽位供房客到达时取用，
/// 然后按 [`KEEPALIVE`] 周期重采样以维持 NAT 绑定。
/// （只碰 `local_addr()` 不真正发包是没用的：多数 NAT 老化后会丢映射，
/// 预热也就白做了。）
pub async fn run(host_port: u16, generation: u64) {
    let stun_urls: Vec<String> = crate::protocol::stun_probe::stun_all_urls();
    if stun_urls.is_empty() {
        return;
    }
    let mut sockets = Vec::new();
    for index in 0..PRECOLLECT_SOCKETS {
        let port = if index == 0 { host_port } else { 0 };
        match tokio::net::UdpSocket::bind(("0.0.0.0", port)).await {
            Ok(socket) => {
                let _ = socket.set_broadcast(true);
                sockets.push(std::sync::Arc::new(socket));
            }
            Err(_) => {
                if let Ok(socket) = tokio::net::UdpSocket::bind(("0.0.0.0", 0u16)).await {
                    sockets.push(std::sync::Arc::new(socket));
                }
            }
        }
    }
    if sockets.is_empty() {
        return;
    }
    loop {
        // generation 由上层按会话递增；变化即说明旧会话已结束（由调用方 cancel 任务）。
        let _ = generation;
        let mut primary: Option<(String, i32)> = None;
        let mut ports: Vec<i32> = Vec::new();
        for socket in &sockets {
            let Some(mapped) =
                crate::protocol::stun_probe::stun_discover_mapped_address(socket, &stun_urls).await
            else {
                continue;
            };
            if primary.is_none() {
                primary = Some((mapped.ip.clone(), mapped.port));
            }
            if mapped.port > 0 && !ports.contains(&mapped.port) {
                ports.push(mapped.port);
            }
        }
        if let Some((ip, port)) = primary {
            store(PrecollectedMapped {
                ip,
                port,
                ports,
                sampled_at_ms: crate::relay::system_now_ms(),
            });
        }
        tokio::time::sleep(KEEPALIVE).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precollect_scale_matches_foreground() {
        assert_eq!(PRECOLLECT_SOCKETS, 3);
    }

    #[test]
    fn keepalive_is_short_enough() {
        assert!(KEEPALIVE <= Duration::from_secs(30));
    }
}
