//! 地址黑名单（Go `address_blacklist.go` / 模组 `AddressBlacklist.java` 逐值迁移）。
//!
//! 语义（禁止改动）：
//!   - UDP 打洞失败：600s 窗口内累计 3 次 → 拉黑 1 小时
//!   - 同轮去重：4s 内对同一目标的重复回调只计 1 次
//!   - 直连失败：直接拉黑 5 分钟并清零 UDP 计数
//!   - 到期即删（读取时惰性删除）
//!
//! **只观测、不拦截**：模组里唯一调用点是 `observeBlacklistedTarget`，
//! 命中只打一条限频 warn，打洞照常发。任何代码路径都不得因命中黑名单而跳过打洞。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock, PoisonError};

/// UDP 拉黑时长 1 小时。
pub const UDP_BLACKLIST_MS: i64 = 3_600_000;
/// 直连拉黑时长 5 分钟。
pub const DIRECT_BLACKLIST_MS: i64 = 300_000;
/// UDP 失败次数阈值。
pub const UDP_FAIL_THRESHOLD: i64 = 3;
/// 失败计数窗口 10 分钟。
pub const FAIL_WINDOW_MS: i64 = 600_000;
/// 同轮去重窗口 4s。
pub const SAME_ROUND_DEDUPE_MS: i64 = 4_000;
/// 告警限频窗口 30s。
pub const BLACKLIST_WARN_INTERVAL_MS: i64 = 30_000;

/// 单目标 UDP 失败状态：`[次数, 窗口起点, 最近计入时刻]`。
type UdpState = [i64; 3];

#[derive(Default)]
struct Inner {
    /// 目标 → 过期时刻。
    expire_at: HashMap<String, i64>,
    /// 目标 → UDP 失败窗口状态。
    udp_state: HashMap<String, UdpState>,
    /// 目标 → 最近告警时刻。
    warn_at: HashMap<String, i64>,
}

/// 进程级单例（模组是静态单例）。
pub struct AddressBlacklist {
    inner: Mutex<Inner>,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl std::fmt::Debug for AddressBlacklist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddressBlacklist").finish_non_exhaustive()
    }
}

impl AddressBlacklist {
    fn with_clock(clock: Box<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            clock,
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 目标是否在黑名单（读取时惰性删除过期项）。
    ///
    /// 调用方只能拿它打日志，不得据此跳过打洞。
    pub fn is_blacklisted(&self, addr: &SocketAddr) -> bool {
        let key = blacklist_key(addr);
        let now = self.now();
        let mut inner = self.lock();
        let Some(&exp) = inner.expire_at.get(&key) else {
            return false;
        };
        if now >= exp {
            // 仍是同一过期值才删（Java remove(key, value)）
            if inner.expire_at.get(&key) == Some(&exp) {
                inner.expire_at.remove(&key);
            }
            return false;
        }
        true
    }

    /// 记一次 UDP 打洞失败（仅在 NO_RESPONSE / FIREWALL_DETECTED / PREDICTION_OFF 时调用）。
    pub fn record_udp_failure(&self, addr: &SocketAddr) {
        let key = blacklist_key(addr);
        let now = self.now();
        let mut inner = self.lock();
        let (mut state, fresh) = match inner.udp_state.get(&key) {
            Some(&state) if now - state[1] <= FAIL_WINDOW_MS => (state, false),
            _ => ([0, now, 0], true),
        };
        // 同轮去重：短时间重复回调只计一次（首轮必计，否则基准时钟为 0 时会漏计）
        if !fresh && now - state[2] < SAME_ROUND_DEDUPE_MS {
            inner.udp_state.insert(key, state);
            return;
        }
        state[0] += 1;
        state[2] = now;
        if state[0] >= UDP_FAIL_THRESHOLD {
            inner.expire_at.insert(key.clone(), now + UDP_BLACKLIST_MS);
            inner.udp_state.remove(&key);
            return;
        }
        inner.udp_state.insert(key, state);
    }

    /// 记一次直连失败：直接拉黑 5 分钟并清零 UDP 计数。
    pub fn record_direct_failure(&self, addr: &SocketAddr) {
        let key = blacklist_key(addr);
        let now = self.now();
        let mut inner = self.lock();
        inner
            .expire_at
            .insert(key.clone(), now + DIRECT_BLACKLIST_MS);
        inner.udp_state.remove(&key);
    }

    /// 是否应就此目标打一条告警（30s 限频）。命中返回 true 并推进时间戳。
    fn should_warn(&self, addr: &SocketAddr) -> bool {
        let key = blacklist_key(addr);
        let now = self.now();
        let mut inner = self.lock();
        match inner.warn_at.get(&key) {
            Some(&last) if now - last < BLACKLIST_WARN_INTERVAL_MS => false,
            _ => {
                inner.warn_at.insert(key, now);
                true
            }
        }
    }
}

/// 目标标识：`ip:port`（Java 用 InetSocketAddress.equals，IP 字面量等价）。
fn blacklist_key(addr: &SocketAddr) -> String {
    format!("{}:{}", addr.ip(), addr.port())
}

type LogFn = Box<dyn Fn(&str, &str) + Send + Sync>;

static BLACKLIST: OnceLock<AddressBlacklist> = OnceLock::new();
static WARN_LOG: OnceLock<Mutex<Option<LogFn>>> = OnceLock::new();

fn warn_log_slot() -> &'static Mutex<Option<LogFn>> {
    WARN_LOG.get_or_init(|| Mutex::new(None))
}

/// 全局单例（首次访问时以系统时钟建）。
pub fn address_blacklist() -> &'static AddressBlacklist {
    BLACKLIST.get_or_init(|| AddressBlacklist::with_clock(Box::new(crate::relay::system_now_ms)))
}

/// 设置告警日志出口（等价 Go 的 `stunLogFn`）。
pub fn set_blacklist_log(log: impl Fn(&str, &str) + Send + Sync + 'static) {
    *warn_log_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(log));
}

fn warn_log(level: &str, msg: &str) {
    let slot = warn_log_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(log) = slot.as_ref() {
        log(level, msg);
    }
}

/// 观测黑名单目标（`observeBlacklistedTarget`）。
///
/// **只观测、不拦截**：命中只打一条限频 warn，调用方照常打洞。
pub fn observe_blacklisted_target(addr: &SocketAddr) {
    if addr.port() == 0 {
        return;
    }
    let blacklist = address_blacklist();
    if !blacklist.is_blacklisted(addr) {
        return;
    }
    if blacklist.should_warn(addr) {
        warn_log(
            "warn",
            &format!(
                "[Punch] target {} blacklisted (observation-only), punching anyway",
                blacklist_key(addr)
            ),
        );
    }
}

/// 仅测试用：重建单例（无法重置 `OnceLock`，故提供可注入时钟的实例）。
#[cfg(test)]
pub(crate) fn new_for_test(clock: impl Fn() -> i64 + Send + Sync + 'static) -> AddressBlacklist {
    AddressBlacklist::with_clock(Box::new(clock))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([1, 2, 3, 4], port))
    }

    fn clocked() -> (AddressBlacklist, Arc<AtomicI64>) {
        let now = Arc::new(AtomicI64::new(0));
        let handle = now.clone();
        (new_for_test(move || handle.load(Ordering::SeqCst)), now)
    }

    #[test]
    fn constants_match_go_values() {
        assert_eq!(UDP_BLACKLIST_MS, 3_600_000);
        assert_eq!(DIRECT_BLACKLIST_MS, 300_000);
        assert_eq!(UDP_FAIL_THRESHOLD, 3);
        assert_eq!(FAIL_WINDOW_MS, 600_000);
        assert_eq!(SAME_ROUND_DEDUPE_MS, 4_000);
        assert_eq!(BLACKLIST_WARN_INTERVAL_MS, 30_000);
    }

    #[test]
    fn three_udp_failures_blacklist_for_one_hour() {
        let (list, now) = clocked();
        let target = addr(1000);
        // 每次间隔必须 ≥ 去重窗口，否则会被同轮去重吃掉
        for round in 0..3i64 {
            now.store(round * (SAME_ROUND_DEDUPE_MS + 1), Ordering::SeqCst);
            list.record_udp_failure(&target);
        }
        now.store(20_000, Ordering::SeqCst);
        assert!(list.is_blacklisted(&target), "3 次失败后应拉黑");
        // 1 小时后解封
        now.store(20_000 + UDP_BLACKLIST_MS, Ordering::SeqCst);
        assert!(!list.is_blacklisted(&target));
    }

    #[test]
    fn same_round_dedupe_counts_once() {
        let (list, now) = clocked();
        let target = addr(2000);
        now.store(0, Ordering::SeqCst);
        list.record_udp_failure(&target);
        // 2s 内的重复回调不计
        now.store(2_000, Ordering::SeqCst);
        list.record_udp_failure(&target);
        now.store(SAME_ROUND_DEDUPE_MS + 1, Ordering::SeqCst);
        list.record_udp_failure(&target);
        now.store(SAME_ROUND_DEDUPE_MS + 5_000, Ordering::SeqCst);
        assert!(!list.is_blacklisted(&target), "去重后只有 2 次计数");
    }

    #[test]
    fn direct_failure_blacklists_five_minutes_and_clears_udp() {
        let (list, now) = clocked();
        let target = addr(3000);
        now.store(0, Ordering::SeqCst);
        list.record_udp_failure(&target);
        now.store(SAME_ROUND_DEDUPE_MS + 1, Ordering::SeqCst);
        list.record_direct_failure(&target);
        assert!(list.is_blacklisted(&target));
        // 5 分钟后解封
        now.store(
            SAME_ROUND_DEDUPE_MS + 1 + DIRECT_BLACKLIST_MS,
            Ordering::SeqCst,
        );
        assert!(!list.is_blacklisted(&target));
    }

    #[test]
    fn fail_window_resets_after_ten_minutes() {
        let (list, now) = clocked();
        let target = addr(4000);
        now.store(0, Ordering::SeqCst);
        list.record_udp_failure(&target);
        now.store(SAME_ROUND_DEDUPE_MS + 1, Ordering::SeqCst);
        list.record_udp_failure(&target);
        // 超过 10 分钟窗口，计数重新开始
        now.store(FAIL_WINDOW_MS + 10_000, Ordering::SeqCst);
        list.record_udp_failure(&target);
        assert!(!list.is_blacklisted(&target), "窗口过期后计数重置");
    }

    #[test]
    fn warn_is_rate_limited_per_target() {
        let (list, now) = clocked();
        let target = addr(5000);
        now.store(0, Ordering::SeqCst);
        assert!(list.should_warn(&target));
        now.store(1_000, Ordering::SeqCst);
        assert!(!list.should_warn(&target), "30s 内不重复告警");
        now.store(BLACKLIST_WARN_INTERVAL_MS + 1, Ordering::SeqCst);
        assert!(list.should_warn(&target));
    }

    #[test]
    fn blacklist_never_blocks_punching_is_observation_only() {
        let (list, now) = clocked();
        let target = addr(6000);
        for round in 0..3i64 {
            now.store(round * (SAME_ROUND_DEDUPE_MS + 1), Ordering::SeqCst);
            list.record_udp_failure(&target);
        }
        now.store(20_000, Ordering::SeqCst);
        // 黑名单只提供观测结论，没有任何"能否打洞"的返回值
        assert!(list.is_blacklisted(&target));
    }
}
