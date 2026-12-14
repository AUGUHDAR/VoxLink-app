use serde::{Deserialize, Serialize};
use std::fmt;

pub const PREDICTOR_MIN_PORT: i32 = 1024;
pub const PREDICTOR_MAX_PORT: i32 = 65535;

pub fn java_round(value: f64) -> i32 {
    (value + 0.5).floor() as i32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredictResult {
    pub predicted_port: i32,
    pub range_half: i32,
    pub strategy: &'static str,
}

pub fn predictor_confidence_range(sample_count: usize) -> i32 {
    match sample_count {
        10.. => 32,
        5..=9 => 64,
        3..=4 => 100,
        _ => 200,
    }
}

pub fn linear_regression_predict(ports: &[i32]) -> i32 {
    if ports.is_empty() {
        return -1;
    }
    if ports.len() == 1 {
        return ports[0];
    }
    let n = ports.len() as f64;
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    let mut sum_xy = 0.0;
    let mut sum_xx = 0.0;
    for (index, port) in ports.iter().enumerate() {
        let x = index as f64;
        let y = *port as f64;
        sum_x += x;
        sum_y += y;
        sum_xy += x * y;
        sum_xx += x * x;
    }
    let denominator = n * sum_xx - sum_x * sum_x;
    if denominator.abs() < 1e-9 {
        return java_round(sum_y / n);
    }
    let slope = (n * sum_xy - sum_x * sum_y) / denominator;
    let intercept = (sum_y - slope * sum_x) / n;
    java_round(slope * n + intercept)
}

pub fn delta_predict(ports: &[i32]) -> i32 {
    if ports.len() < 2 {
        return -1;
    }
    let mut deltas: Vec<i32> = ports.windows(2).map(|pair| pair[1] - pair[0]).collect();
    deltas.sort_unstable();
    let trim = deltas.len() / 4;
    let trimmed = &deltas[trim..deltas.len() - trim];
    let trimmed = if trimmed.is_empty() { &deltas } else { trimmed };
    let mut ema = trimmed[0] as f64;
    for delta in &trimmed[1..] {
        ema += 0.4 * (*delta as f64 - ema);
    }
    ports[ports.len() - 1] + java_round(ema)
}

pub fn predict(ports: &[i32]) -> PredictResult {
    if ports.is_empty() {
        return PredictResult {
            predicted_port: -1,
            range_half: 200,
            strategy: "no_samples",
        };
    }
    if ports.len() == 1 {
        return PredictResult {
            predicted_port: ports[0],
            range_half: 200,
            strategy: "single_sample",
        };
    }
    let linear = linear_regression_predict(ports);
    let delta = delta_predict(ports);
    let mut final_port = if linear > 0 && delta > 0 {
        java_round(linear as f64 * 0.6 + delta as f64 * 0.4)
    } else if linear > 0 {
        linear
    } else {
        delta
    };
    final_port = final_port.clamp(PREDICTOR_MIN_PORT, PREDICTOR_MAX_PORT);
    PredictResult {
        predicted_port: final_port,
        range_half: predictor_confidence_range(ports.len()),
        strategy: "combined",
    }
}

pub fn generate_target_ports(predicted_port: i32, range: i32) -> Vec<i32> {
    let low = PREDICTOR_MIN_PORT.max(predicted_port - range);
    let high = PREDICTOR_MAX_PORT.min(predicted_port + range);
    let mut targets = Vec::with_capacity(range as usize * 2 + 1);
    targets.push(predicted_port);
    for offset in 1..=range {
        let up = predicted_port + offset;
        let down = predicted_port - offset;
        if up <= high {
            targets.push(up);
        }
        if down >= low {
            targets.push(down);
        }
    }
    targets
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum NatClass {
    Unknown,
    Cone,
    EasySym,
    HardSym,
}

impl NatClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Cone => "CONE",
            Self::EasySym => "EASY_SYM",
            Self::HardSym => "HARD_SYM",
        }
    }

    pub const fn is_symmetric(self) -> bool {
        matches!(self, Self::EasySym | Self::HardSym)
    }
}

impl fmt::Display for NatClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedAddr {
    pub ip: String,
    pub port: i32,
}

pub fn nat_class_from_delta(samples: &[MappedAddr]) -> NatClass {
    if samples.len() < 2 {
        return NatClass::Unknown;
    }
    let first = &samples[0];
    let last = &samples[samples.len() - 1];
    if first.ip == last.ip && first.port == last.port {
        return NatClass::Cone;
    }
    if first.ip != last.ip {
        return NatClass::HardSym;
    }
    let threshold = if first.port > 0 && last.port > 0 {
        100
    } else {
        200
    };
    let difference = (last.port - first.port).abs();
    if difference > 0 && difference < threshold {
        NatClass::EasySym
    } else {
        NatClass::HardSym
    }
}

pub fn nat_class_from_room_type(value: &str) -> NatClass {
    match value {
        "full_cone" | "restricted_cone" | "port_restricted_cone" | "cone" | "open" | "moderate" => {
            NatClass::Cone
        }
        "symmetric_easy_inc" | "symmetric_easy_dec" | "symmetric_easy" => NatClass::EasySym,
        "symmetric" | "symmetric_hard" | "symmetric_hard_inc" | "symmetric_hard_dec" | "strict" => {
            NatClass::HardSym
        }
        "" | "unknown" => NatClass::Unknown,
        _ => {
            let lower = value.to_ascii_lowercase();
            if lower.contains("sym") && !lower.contains("cone") {
                NatClass::HardSym
            } else {
                NatClass::Unknown
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ScenarioTier {
    Unset,
    HardDualSym,
    HardOneSym,
    Normal,
}

impl ScenarioTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardDualSym => "HARD_DUAL_SYM",
            Self::HardOneSym => "HARD_ONE_SYM",
            Self::Normal => "NORMAL",
            Self::Unset => "",
        }
    }

    pub const fn is_hard(self) -> bool {
        matches!(self, Self::HardDualSym | Self::HardOneSym)
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Unset => "normal",
            Self::HardDualSym => "hard_dual_sym",
            Self::HardOneSym => "hard_one_sym",
            Self::Normal => "normal",
        }
    }
}

pub fn scenario_classify(
    local_symmetric: bool,
    remote_symmetric: bool,
    low_reachable: bool,
    port_drift: bool,
    recurring_prediction_off: bool,
) -> ScenarioTier {
    if local_symmetric && remote_symmetric {
        ScenarioTier::HardDualSym
    } else if low_reachable
        || port_drift
        || recurring_prediction_off
        || local_symmetric
        || remote_symmetric
    {
        ScenarioTier::HardOneSym
    } else {
        ScenarioTier::Normal
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PunchStrategy {
    DirectOnly,
    DirectWithReverseParallel,
    ReverseFirst,
    RelayFallbackFast,
    ReverseOnly,
    ParallelFromStart,
    ReverseThenForward,
}

/// 档位推荐矩阵（punch_strategy.go:98 recommendProfile）。
pub fn recommend_profile(
    local: NatClass,
    remote: NatClass,
) -> &'static crate::punch_profile::PunchProfile {
    use crate::punch_profile::{
        PUNCH_AGGRESSIVE, PUNCH_DEFAULT, PUNCH_EASY_SYM_DUAL, PUNCH_FAST_LANE, PUNCH_HARD_SYM,
        PUNCH_V100,
    };
    use NatClass::*;
    if local == Unknown || remote == Unknown {
        return &PUNCH_AGGRESSIVE;
    }
    if local == HardSym && remote == HardSym {
        return &PUNCH_HARD_SYM;
    }
    if (local == EasySym && remote == HardSym) || (local == HardSym && remote == EasySym) {
        return &PUNCH_HARD_SYM;
    }
    if local == EasySym && remote == EasySym {
        return &PUNCH_EASY_SYM_DUAL;
    }
    if local == Cone && remote == Cone {
        return &PUNCH_FAST_LANE;
    }
    if (local == Cone && remote == EasySym) || (local == EasySym && remote == Cone) {
        return &PUNCH_V100;
    }
    if (local == Cone && remote == HardSym) || (local == HardSym && remote == Cone) {
        return &PUNCH_AGGRESSIVE;
    }
    &PUNCH_DEFAULT
}

pub fn select_strategy(
    local_nat: NatClass,
    remote_nat: NatClass,
    cycle: i32,
    is_legacy_peer: bool,
) -> PunchStrategy {
    use NatClass::*;
    use PunchStrategy::*;
    if is_legacy_peer {
        return DirectOnly;
    }
    if local_nat == Unknown || remote_nat == Unknown {
        let known = if local_nat != Unknown {
            local_nat
        } else {
            remote_nat
        };
        return if known.is_symmetric() {
            ReverseFirst
        } else {
            DirectWithReverseParallel
        };
    }
    match (local_nat, remote_nat) {
        (Cone, EasySym) | (EasySym, Cone) => ReverseFirst,
        (Cone, HardSym) | (HardSym, Cone) => {
            if cycle == 0 {
                ReverseOnly
            } else {
                ReverseThenForward
            }
        }
        (EasySym, HardSym) | (HardSym, EasySym) => ReverseFirst,
        (HardSym, HardSym) | (EasySym, EasySym) => DirectWithReverseParallel,
        (Cone, Cone) => DirectOnly,
        _ => DirectWithReverseParallel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_round_handles_negative_values() {
        assert_eq!(java_round(-2.6), -3);
        assert_eq!(java_round(-2.4), -2);
        assert_eq!(java_round(2.5), 3);
    }

    #[test]
    fn predictor_matches_reference_cases() {
        assert_eq!(predict(&[]).predicted_port, -1);
        assert_eq!(predict(&[40000]).strategy, "single_sample");
        assert_eq!(predictor_confidence_range(2), 200);
        assert_eq!(predictor_confidence_range(3), 100);
        assert_eq!(predictor_confidence_range(5), 64);
        assert_eq!(predictor_confidence_range(10), 32);
        assert_eq!(generate_target_ports(1024, 2), vec![1024, 1025, 1026]);
    }

    #[test]
    fn nat_never_uses_strict_substring() {
        assert_eq!(
            nat_class_from_room_type("port_restricted_cone"),
            NatClass::Cone
        );
        assert_eq!(nat_class_from_room_type("restricted_cone"), NatClass::Cone);
        assert_eq!(
            nat_class_from_room_type("symmetric_easy"),
            NatClass::EasySym
        );
        assert_eq!(
            nat_class_from_room_type("symmetric_hard"),
            NatClass::HardSym
        );
        assert_eq!(nat_class_from_room_type("unrecognized"), NatClass::Unknown);
    }

    #[test]
    fn nat_delta_checks_ip_before_port() {
        let samples = [
            MappedAddr {
                ip: "1.1.1.1".into(),
                port: 40000,
            },
            MappedAddr {
                ip: "2.2.2.2".into(),
                port: 40001,
            },
        ];
        assert_eq!(nat_class_from_delta(&samples), NatClass::HardSym);
    }

    #[test]
    fn scenario_and_strategy_match_mod_semantics() {
        assert_eq!(
            scenario_classify(true, true, false, false, false),
            ScenarioTier::HardDualSym
        );
        assert_eq!(
            scenario_classify(false, false, true, false, false),
            ScenarioTier::HardOneSym
        );
        assert_eq!(
            select_strategy(NatClass::Cone, NatClass::HardSym, 0, false),
            PunchStrategy::ReverseOnly
        );
        assert_eq!(
            select_strategy(NatClass::Cone, NatClass::HardSym, 1, false),
            PunchStrategy::ReverseThenForward
        );
        assert_eq!(
            select_strategy(NatClass::HardSym, NatClass::Cone, 1, true),
            PunchStrategy::DirectOnly
        );
    }
}
