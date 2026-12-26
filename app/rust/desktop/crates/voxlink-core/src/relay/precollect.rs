//! 房主映射端口预收集：开房即开始采样并保活。
//! 对应 Java `HostPortPrecollect`，结果由首名房客复用。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UdpSocket;

/// 预收集 socket 数，与前台多 socket 起始规模一致。
pub const PRECOLLECT_SOCKETS: usize = 3;
/// 保活间隔：远小于常见 NAT 映射老化（30~120 秒）。
pub const KEEPALIVE: Duration = Duration::from_secs(10);
/// 预收集结果有效期：超过就当作没预热（NAT 映射可能已漂移）。
pub const PRECOLLECT_TTL_MS: i64 = 120_000;

static PRECOLLECTED: Mutex<Option<PrecollectedMapped>> = Mutex::new(None);
static ACTIVE_TOKEN: AtomicU64 = AtomicU64::new(0);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

struct ActiveSockets {
    token: u64,
    primary: Option<Arc<UdpSocket>>,
    extras: Vec<Arc<UdpSocket>>,
}

static ACTIVE_SOCKETS: Mutex<Option<ActiveSockets>> = Mutex::new(None);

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

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 取一份仍然新鲜的预收集结果。
pub fn take_fresh(now_ms: i64) -> Option<PrecollectedMapped> {
    let mut slot = lock(&PRECOLLECTED);
    match slot.as_ref() {
        Some(mapped) if now_ms - mapped.sampled_at_ms <= PRECOLLECT_TTL_MS => slot.take(),
        _ => {
            *slot = None;
            None
        }
    }
}

fn store(mapped: PrecollectedMapped) {
    *lock(&PRECOLLECTED) = Some(mapped);
}

/// 清空预热并停止旧会话保活循环。
pub fn clear() {
    ACTIVE_TOKEN.store(0, Ordering::SeqCst);
    *lock(&ACTIVE_SOCKETS) = None;
    *lock(&PRECOLLECTED) = None;
}

/// 为新会话签发代号并激活。
pub fn new_token() -> u64 {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::SeqCst) + 1;
    ACTIVE_TOKEN.store(token, Ordering::SeqCst);
    token
}

/// 首名房客取走预收集主 socket 与其新鲜映射，同时停止后台保活。
pub fn take_for_host(now_ms: i64) -> (Option<Arc<UdpSocket>>, Option<PrecollectedMapped>) {
    let socket = {
        let mut guard = lock(&ACTIVE_SOCKETS);
        match guard.as_mut() {
            Some(state) => state.primary.take(),
            None => None,
        }
    };
    if socket.is_some() {
        let mapped = take_fresh(now_ms);
        clear();
        (socket, mapped)
    } else {
        (None, None)
    }
}

/// 一次预收集循环，token 失效即退出。
pub async fn run(host_port: u16, token: u64) {
    if ACTIVE_TOKEN.load(Ordering::SeqCst) != token {
        return;
    }
    let stun_urls: Vec<String> = crate::protocol::stun_probe::stun_all_urls();
    if stun_urls.is_empty() {
        if ACTIVE_TOKEN.load(Ordering::SeqCst) == token {
            clear();
        }
        return;
    }
    let mut primary: Option<Arc<UdpSocket>> = None;
    let mut extras: Vec<Arc<UdpSocket>> = Vec::new();
    for index in 0..PRECOLLECT_SOCKETS {
        let port = if index == 0 { host_port } else { 0 };
        let socket = match UdpSocket::bind(("0.0.0.0", port)).await {
            Ok(socket) => socket,
            Err(_) => match UdpSocket::bind(("0.0.0.0", 0u16)).await {
                Ok(socket) => socket,
                Err(_) => continue,
            },
        };
        let _ = socket.set_broadcast(true);
        let socket = Arc::new(socket);
        if index == 0 {
            primary = Some(socket);
        } else {
            extras.push(socket);
        }
    }
    if primary.is_none() && extras.is_empty() {
        return;
    }
    if ACTIVE_TOKEN.load(Ordering::SeqCst) != token {
        return;
    }
    *lock(&ACTIVE_SOCKETS) = Some(ActiveSockets {
        token,
        primary: primary.clone(),
        extras: extras.clone(),
    });
    loop {
        if ACTIVE_TOKEN.load(Ordering::SeqCst) != token {
            break;
        }
        let snapshot: Vec<Arc<UdpSocket>> = {
            let guard = lock(&ACTIVE_SOCKETS);
            match guard.as_ref() {
                Some(state) if state.token == token => state
                    .primary
                    .iter()
                    .chain(state.extras.iter())
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            }
        };
        let mut mapped_primary: Option<(String, i32)> = None;
        let mut ports: Vec<i32> = Vec::new();
        for socket in &snapshot {
            let Some(mapped) =
                crate::protocol::stun_probe::stun_discover_mapped_address(socket, &stun_urls).await
            else {
                continue;
            };
            if mapped_primary.is_none() {
                mapped_primary = Some((mapped.ip.clone(), mapped.port));
            }
            if mapped.port > 0 && !ports.contains(&mapped.port) {
                ports.push(mapped.port);
            }
        }
        if ACTIVE_TOKEN.load(Ordering::SeqCst) != token {
            break;
        }
        if let Some((ip, port)) = mapped_primary {
            store(PrecollectedMapped {
                ip,
                port,
                ports,
                sampled_at_ms: crate::relay::system_now_ms(),
            });
        }
        let deadline = tokio::time::Instant::now() + KEEPALIVE;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let step = (deadline - now).min(Duration::from_secs(1));
            tokio::time::sleep(step).await;
            if ACTIVE_TOKEN.load(Ordering::SeqCst) != token {
                break;
            }
        }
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

    #[tokio::test]
    async fn take_for_host_returns_socket_and_stops_loop() {
        let socket = Arc::new(UdpSocket::bind(("127.0.0.1", 0)).await.unwrap());
        let token = new_token();
        *lock(&ACTIVE_SOCKETS) = Some(ActiveSockets {
            token,
            primary: Some(socket.clone()),
            extras: Vec::new(),
        });
        store(PrecollectedMapped {
            ip: "1.2.3.4".into(),
            port: 5000,
            ports: vec![5000],
            sampled_at_ms: 900,
        });
        let (taken, mapped) = take_for_host(1000);
        assert!(Arc::ptr_eq(&taken.unwrap(), &socket));
        assert_eq!(mapped.unwrap().port, 5000);
        assert_eq!(ACTIVE_TOKEN.load(Ordering::SeqCst), 0);
        assert!(take_for_host(1000).0.is_none());
        assert!(take_fresh(1000).is_none());
    }

    #[tokio::test]
    async fn clear_invalidates_old_token_and_mapping() {
        let token = new_token();
        assert_eq!(ACTIVE_TOKEN.load(Ordering::SeqCst), token);
        store(PrecollectedMapped {
            ip: "1.2.3.4".into(),
            port: 5000,
            ports: vec![5000],
            sampled_at_ms: 900,
        });
        clear();
        assert_eq!(ACTIVE_TOKEN.load(Ordering::SeqCst), 0);
        assert!(take_fresh(1000).is_none());
        let next = new_token();
        assert_ne!(next, token);
    }

    #[test]
    fn take_fresh_rejects_expired_mapping() {
        store(PrecollectedMapped {
            ip: "1.2.3.4".into(),
            port: 5000,
            ports: vec![5000],
            sampled_at_ms: 0,
        });
        assert!(take_fresh(PRECOLLECT_TTL_MS + 1).is_none());
    }
}
