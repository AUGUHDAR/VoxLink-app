//! 智能触发 v2 判据。对应 Java `RelayTriggerV2`。
//!
//! 三条路径，优先级从高到低：
//! 1. `SameIpUnreachable` 同公网 IP 且回环自探测失败 -> 立即切
//! 2. `DeadNatCombo` 双方对称 NAT -> 不等计时
//! 3. `Coverage` 四项同时成立：对端确认在打 / 从未收到对端包 / 首轮完整扫描完成 + 观察期
//!
//! 回环探测有歧义一律当"打得通"。

/// 触发原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerReason {
    SameIpUnreachable,
    DeadNatCombo,
    Coverage,
}

/// 首轮完整扫描结束后的观察期；所有者尚未确认，先作常量。
pub const COVERAGE_OBSERVE_MS: i64 = 5_000;
/// 会话内下限：任何路径都不得在打洞开始 1.5s 内触发。
pub const MIN_PUNCH_MS: i64 = 1_500;

/// 判据输入。
#[derive(Debug, Clone, Copy)]
pub struct TriggerInput {
    pub punch_ms: i64,
    /// 同公网 IP 且回环探测确认打不通；歧义时必须传 false。
    pub same_ip_unreachable: bool,
    pub dead_nat_combo: bool,
    /// 对端已确认在打洞。
    pub peer_confirmed_punching: bool,
    /// 本会话是否收到过对端任何 UDP 包。
    pub recv_ever: bool,
    /// 首轮完整扫描是否已打完。
    pub first_sweep_done: bool,
    /// 首轮扫描完成时刻（单调钟）；0=未知。
    pub first_sweep_done_ms: i64,
    pub now_ms: i64,
}

impl Default for TriggerInput {
    fn default() -> Self {
        Self {
            punch_ms: 0,
            same_ip_unreachable: false,
            dead_nat_combo: false,
            peer_confirmed_punching: false,
            recv_ever: false,
            first_sweep_done: false,
            first_sweep_done_ms: 0,
            now_ms: 0,
        }
    }
}

/// 返回触发原因；None 表示继续打洞。
pub fn decide(e: &TriggerInput) -> Option<TriggerReason> {
    if e.punch_ms < MIN_PUNCH_MS {
        return None;
    }
    if e.same_ip_unreachable {
        return Some(TriggerReason::SameIpUnreachable);
    }
    if e.dead_nat_combo {
        return Some(TriggerReason::DeadNatCombo);
    }
    if !e.peer_confirmed_punching || e.recv_ever || !e.first_sweep_done {
        return None;
    }
    if e.first_sweep_done_ms <= 0 {
        return None;
    }
    if e.now_ms - e.first_sweep_done_ms < COVERAGE_OBSERVE_MS {
        return None;
    }
    Some(TriggerReason::Coverage)
}

/// 触发原因的可读标签（日志用）。
pub fn reason_label(r: TriggerReason) -> &'static str {
    match r {
        TriggerReason::SameIpUnreachable => "SAME_IP_UNREACHABLE",
        TriggerReason::DeadNatCombo => "DEAD_NAT_COMBO",
        TriggerReason::Coverage => "COVERAGE",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> TriggerInput {
        TriggerInput::default()
    }

    #[test]
    fn same_ip_unreachable_fires_after_floor() {
        let e = TriggerInput {
            punch_ms: 2_000,
            same_ip_unreachable: true,
            ..base()
        };
        assert_eq!(decide(&e), Some(TriggerReason::SameIpUnreachable));
    }

    #[test]
    fn respects_session_floor() {
        let e = TriggerInput {
            punch_ms: 1_000,
            same_ip_unreachable: true,
            ..base()
        };
        assert_eq!(decide(&e), None);
    }

    #[test]
    fn loopback_ok_does_not_fire_early() {
        let e = TriggerInput {
            punch_ms: 3_000,
            ..base()
        };
        assert_eq!(decide(&e), None);
    }

    #[test]
    fn dead_nat_fires_without_timer() {
        let e = TriggerInput {
            punch_ms: 2_000,
            dead_nat_combo: true,
            ..base()
        };
        assert_eq!(decide(&e), Some(TriggerReason::DeadNatCombo));
    }

    #[test]
    fn coverage_needs_all_four() {
        let now = 200_000;
        let sweep = now - 6_000;
        // 缺对端确认
        let e1 = TriggerInput {
            punch_ms: 60_000,
            first_sweep_done: true,
            first_sweep_done_ms: sweep,
            now_ms: now,
            ..base()
        };
        assert_eq!(decide(&e1), None);
        // 缺"从未收到"
        let e2 = TriggerInput {
            punch_ms: 60_000,
            peer_confirmed_punching: true,
            recv_ever: true,
            first_sweep_done: true,
            first_sweep_done_ms: sweep,
            now_ms: now,
            ..base()
        };
        assert_eq!(decide(&e2), None);
        // 缺扫描完成
        let e3 = TriggerInput {
            punch_ms: 60_000,
            peer_confirmed_punching: true,
            now_ms: now,
            ..base()
        };
        assert_eq!(decide(&e3), None);
        // 四项齐全
        let e4 = TriggerInput {
            punch_ms: 60_000,
            peer_confirmed_punching: true,
            first_sweep_done: true,
            first_sweep_done_ms: sweep,
            now_ms: now,
            ..base()
        };
        assert_eq!(decide(&e4), Some(TriggerReason::Coverage));
    }

    #[test]
    fn observation_window_blocks_early_coverage() {
        let now = 200_000;
        let e = TriggerInput {
            punch_ms: 60_000,
            peer_confirmed_punching: true,
            first_sweep_done: true,
            first_sweep_done_ms: now - 1_000,
            now_ms: now,
            ..base()
        };
        assert_eq!(decide(&e), None);
    }

    #[test]
    fn observe_window_is_five_seconds() {
        assert_eq!(COVERAGE_OBSERVE_MS, 5_000);
    }
}
