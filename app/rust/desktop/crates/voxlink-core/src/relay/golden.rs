//! 黄金打洞计划：连上中继后继续用前台同一套打洞系统。
//! 0~3 分钟强打；3~6 分钟玩家中继阶段；6 分钟后全停。
//! 对应 Java `GoldenPunchPlan`。

/// 阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoldenPhase {
    Strong,
    PlayerRelay,
    Stop,
}

/// 黄金强打结束点（3 分钟）。
pub const GOLDEN_STRONG_UNTIL_MS: i64 = 180_000;
/// 总窗口结束点（6 分钟）。
pub const GOLDEN_STOP_AT_MS: i64 = 360_000;
/// 玩家中继阶段的探测节流。
pub const GOLDEN_PLAYER_RELAY_PROBE_MS: i64 = 30_000;

/// 按已过时长判定阶段。
pub fn phase(elapsed_ms: i64) -> GoldenPhase {
    if elapsed_ms < 0 {
        return GoldenPhase::Strong;
    }
    if elapsed_ms < GOLDEN_STRONG_UNTIL_MS {
        return GoldenPhase::Strong;
    }
    if elapsed_ms < GOLDEN_STOP_AT_MS {
        return GoldenPhase::PlayerRelay;
    }
    GoldenPhase::Stop
}

/// 是否已到总窗口终点。
pub fn stopped(elapsed_ms: i64) -> bool {
    phase(elapsed_ms) == GoldenPhase::Stop
}

/// 只有玩家中继阶段才主动找玩家中继。
pub fn want_player_relay(elapsed_ms: i64) -> bool {
    phase(elapsed_ms) == GoldenPhase::PlayerRelay
}

/// 两阶段均保持前台节奏，不做任何削弱。
pub fn keeps_foreground_pace(_elapsed_ms: i64) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_windows() {
        assert_eq!(phase(0), GoldenPhase::Strong);
        assert_eq!(phase(179_000), GoldenPhase::Strong);
        assert_eq!(phase(181_000), GoldenPhase::PlayerRelay);
        assert_eq!(phase(359_000), GoldenPhase::PlayerRelay);
        assert_eq!(phase(360_000), GoldenPhase::Stop);
        assert_eq!(phase(900_000), GoldenPhase::Stop);
    }

    #[test]
    fn window_is_six_minutes_total() {
        assert_eq!(GOLDEN_STRONG_UNTIL_MS, 180_000);
        assert_eq!(GOLDEN_STOP_AT_MS, 360_000);
    }

    #[test]
    fn player_relay_only_in_middle_phase() {
        assert!(!want_player_relay(10_000));
        assert!(want_player_relay(300_000));
        assert!(!want_player_relay(400_000));
    }

    #[test]
    fn no_weakening_in_any_phase() {
        assert!(keeps_foreground_pace(10_000));
        assert!(keeps_foreground_pace(300_000));
    }

    #[test]
    fn stopped_at_boundary() {
        assert!(!stopped(359_999));
        assert!(stopped(360_000));
    }
}
