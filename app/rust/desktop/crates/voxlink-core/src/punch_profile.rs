use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::sync::OnceLock;

/// sendParams 11 参数，字段序与 Go 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendParams {
    pub interval_ms: i32,
    pub socket_timeout_ms: i32,
    pub extra_wait_ms: i32,
    pub extra_wait_long_ms: i32,
    pub jitter_base_ms: i32,
    pub jitter_range_ms: i32,
    pub min_rounds: i32,
    pub min_pass: i32,
    pub sleep_short_ms: i32,
    pub sleep_long_ms: i32,
    pub sweep_window_size: i32,
}

/// 快速起步的短间隔。
pub const FAST_START_INTERVAL_MS: i32 = 50;
/// 多路快速起步窗口。
pub const FAST_START_WINDOW_MS: i64 = 2_000;

/// 单目标发包间隔：全程 50ms。
pub fn fast_start_spacing_ms(base_ms: i32) -> i32 {
    FAST_START_INTERVAL_MS.min(base_ms.max(1))
}

/// 单目标每个逻辑周期内的包数，保持周期墙钟不变。
pub fn fast_start_packets_per_cycle(base_ms: i32) -> i32 {
    (base_ms.max(1) / FAST_START_INTERVAL_MS).max(1)
}

/// 多路轮间隔：前 2 秒 50ms。
pub fn group_round_interval_ms(base_ms: i32, elapsed_ms: i64) -> i32 {
    if elapsed_ms < FAST_START_WINDOW_MS {
        FAST_START_INTERVAL_MS.min(base_ms.max(1))
    } else {
        base_ms
    }
}

pub const SEND_DEFAULT: SendParams = SendParams {
    interval_ms: 200,
    socket_timeout_ms: 500,
    extra_wait_ms: 1000,
    extra_wait_long_ms: 2000,
    jitter_base_ms: 600,
    jitter_range_ms: 200,
    min_rounds: 3,
    min_pass: 3,
    sleep_short_ms: 1,
    sleep_long_ms: 10,
    sweep_window_size: 800,
};

pub const SEND_DEFAULT_FAST: SendParams = SendParams {
    interval_ms: 200,
    socket_timeout_ms: 500,
    extra_wait_ms: 1000,
    extra_wait_long_ms: 2000,
    jitter_base_ms: 600,
    jitter_range_ms: 200,
    min_rounds: 1,
    min_pass: 2,
    sleep_short_ms: 1,
    sleep_long_ms: 5,
    sweep_window_size: 800,
};

pub const SEND_SPRINT: SendParams = SendParams {
    interval_ms: 100,
    socket_timeout_ms: 300,
    extra_wait_ms: 600,
    extra_wait_long_ms: 1200,
    jitter_base_ms: 400,
    jitter_range_ms: 150,
    min_rounds: 1,
    min_pass: 1,
    sleep_short_ms: 1,
    sleep_long_ms: 3,
    sweep_window_size: 400,
};

pub const SEND_WIDE: SendParams = SendParams {
    interval_ms: 150,
    socket_timeout_ms: 500,
    extra_wait_ms: 1000,
    extra_wait_long_ms: 2000,
    jitter_base_ms: 500,
    jitter_range_ms: 200,
    min_rounds: 1,
    min_pass: 2,
    sleep_short_ms: 1,
    sleep_long_ms: 5,
    sweep_window_size: 800,
};

pub const SEND_WEAK: SendParams = SendParams {
    interval_ms: 250,
    socket_timeout_ms: 800,
    extra_wait_ms: 1500,
    extra_wait_long_ms: 3000,
    jitter_base_ms: 500,
    jitter_range_ms: 250,
    min_rounds: 3,
    min_pass: 3,
    sleep_short_ms: 2,
    sleep_long_ms: 8,
    sweep_window_size: 600,
};

/// 对称 NAT 分级配方，EasyTier 量化值。
pub const PUNCH_RECIPE: SymParams = SymParams {
    easy_sym_bomb_sockets: 25,
    easy_sym_bomb_window: 20,
    easy_sym_round_interval_ms: 100,
    easy_sym_bomb_duration_ms: 5000,
    hard_sym_spray_port_min: 600,
    hard_sym_spray_port_max: 800,
    hard_sym_packets_per_port: 3,
    hard_sym_port_interval_ms: 1,
    hard_sym_decay_numerator: 2,
    hard_sym_decay_floor: 180,
    max_pps: 3000,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymParams {
    pub easy_sym_bomb_sockets: i32,
    pub easy_sym_bomb_window: i32,
    pub easy_sym_round_interval_ms: i32,
    pub easy_sym_bomb_duration_ms: i32,
    pub hard_sym_spray_port_min: i32,
    pub hard_sym_spray_port_max: i32,
    pub hard_sym_packets_per_port: i32,
    pub hard_sym_port_interval_ms: i32,
    pub hard_sym_decay_numerator: i32,
    pub hard_sym_decay_floor: i32,
    pub max_pps: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PunchProfile {
    pub name: &'static str,
    pub punch_timeout_ms: i32,
    pub firewall_detect_cycles: i32,
    pub port_prediction_max_range: i32,
    pub progressive_ranges: &'static [i32],
    pub cycles_per_range: i32,
    pub easy_sym_dual_socket_count: i32,
    pub easy_sym_dual_port_range: i32,
    pub default_port_range: i32,
    pub wide_port_range: i32,
    pub max_port_range: i32,
    pub min_port_range: i32,
    pub easy_sym_port_range: i32,
    pub host_multi_socket_count: i32,
    pub host_multi_min_socket_count: i32,
    pub host_multi_base_socket_count: i32,
    pub hard_sym_socket_count: i32,
    pub birthday_socket_count: i32,
    pub joiner_sym_socket_count: i32,
    pub relay_socket_count: i32,
    pub joiner_multi_port_range: i32,
    pub easy_sym_mutual_socket_count: i32,
    pub easy_sym_mutual_retry_socket_count: i32,
    pub cone_backup_port_range: i32,
    pub socket_stun_count: i32,
    pub socket_create_interval_ms: i32,
    pub host_round_timeout_ms: i32,
    pub reverse_window_sec: i32,
    pub connection_timeout_sec: i32,
    pub symmetric_connection_timeout_sec: i32,
    pub punch_max_attempts: i32,
    pub punch_retry_delay_ms: i32,
    pub max_cycles: i32,
    pub max_sym_cycles: i32,
    pub fallback_cycles: i32,
    pub send: SendParams,
    pub sym: SymParams,
}

impl PunchProfile {
    pub const fn new(
        name: &'static str,
        values: [i32; 33],
        ranges: &'static [i32],
        send: SendParams,
    ) -> Self {
        Self {
            name,
            punch_timeout_ms: values[0],
            firewall_detect_cycles: values[1],
            port_prediction_max_range: values[2],
            progressive_ranges: ranges,
            cycles_per_range: values[3],
            easy_sym_dual_socket_count: values[4],
            easy_sym_dual_port_range: values[5],
            default_port_range: values[6],
            wide_port_range: values[7],
            max_port_range: values[8],
            min_port_range: values[9],
            easy_sym_port_range: values[10],
            host_multi_socket_count: values[11],
            host_multi_min_socket_count: values[12],
            host_multi_base_socket_count: values[13],
            hard_sym_socket_count: values[14],
            birthday_socket_count: values[15],
            joiner_sym_socket_count: values[16],
            relay_socket_count: values[17],
            joiner_multi_port_range: values[18],
            easy_sym_mutual_socket_count: values[19],
            easy_sym_mutual_retry_socket_count: values[20],
            cone_backup_port_range: values[21],
            socket_stun_count: values[22],
            socket_create_interval_ms: values[23],
            host_round_timeout_ms: values[24],
            reverse_window_sec: values[25],
            connection_timeout_sec: values[26],
            symmetric_connection_timeout_sec: values[27],
            punch_max_attempts: values[28],
            punch_retry_delay_ms: values[29],
            max_cycles: values[30],
            max_sym_cycles: values[31],
            fallback_cycles: values[32],
            send,
            sym: PUNCH_RECIPE,
        }
    }
}

pub const PUNCH_DEFAULT: PunchProfile = PunchProfile::new(
    "DEFAULT",
    [
        12000, 30, 100, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 8000, 40, 45, 75, 3, 800, 8, 6, 3,
    ],
    &[10, 25, 50, 75, 100],
    SEND_DEFAULT,
);

pub const PUNCH_AGGRESSIVE: PunchProfile = PunchProfile::new(
    "AGGRESSIVE",
    [
        20000, 50, 100, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 10000, 45, 50, 85, 4, 600, 10, 8, 3,
    ],
    &[10, 25, 50, 75, 100],
    SEND_DEFAULT_FAST,
);

pub const PUNCH_HARD_SYM: PunchProfile = PunchProfile::new(
    "HARDSYM",
    [
        30000, 60, 500, 2, 25, 20, 30, 50, 500, 3, 20, 84, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 12000, 55, 60, 100, 5, 500, 12, 10, 3,
    ],
    &[20, 50, 100, 200, 500],
    SEND_WIDE,
);

pub const PUNCH_EASY_SYM_DUAL: PunchProfile = PunchProfile::new(
    "EASY_SYM_DUAL",
    [
        12000, 30, 50, 2, 25, 50, 20, 50, 50, 3, 20, 25, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 8000, 40, 45, 75, 3, 800, 8, 6, 3,
    ],
    &[5, 10, 20, 30, 50],
    SEND_DEFAULT,
);

pub const PUNCH_V100: PunchProfile = PunchProfile::new(
    "V100",
    [
        8000, 38, 100, 2, 25, 20, 30, 50, 100, 3, 20, 84, 20, 3, 84, 84, 50, 5, 30, 25, 50, 10, 2,
        10, 8000, 35, 40, 70, 4, 600, 10, 8, 3,
    ],
    &[10, 25, 50, 75, 100],
    SEND_DEFAULT,
);

pub const PUNCH_FAST_LANE: PunchProfile = PunchProfile::new(
    "FAST_LANE",
    [
        6000, 15, 20, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 6000, 30, 35, 60, 3, 800, 8, 6, 3,
    ],
    &[5, 10, 20],
    SEND_SPRINT,
);

pub const PUNCH_RELIABLE_CONE: PunchProfile = PunchProfile::new(
    "RELIABLE_CONE",
    [
        15000, 40, 40, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 10000, 40, 50, 80, 4, 700, 10, 8, 3,
    ],
    &[5, 10, 20, 40],
    SEND_WEAK,
);

pub const PUNCH_WIDE_SWEEP: PunchProfile = PunchProfile::new(
    "WIDE_SWEEP",
    [
        35000, 70, 800, 1, 25, 20, 30, 50, 800, 3, 20, 84, 5, 3, 84, 32, 50, 5, 30, 25, 50, 10, 2,
        10, 12000, 60, 65, 110, 5, 500, 12, 10, 3,
    ],
    &[100, 200, 400, 800],
    SEND_WIDE,
);

static PROFILE_CURRENT: OnceLock<Mutex<&'static PunchProfile>> = OnceLock::new();
static PROFILE_REASON: OnceLock<Mutex<&'static str>> = OnceLock::new();

pub fn punch_profile_switch(target: &'static PunchProfile, reason: &'static str) {
    *PROFILE_CURRENT
        .get_or_init(|| Mutex::new(&PUNCH_DEFAULT))
        .lock()
        .unwrap() = target;
    *PROFILE_REASON
        .get_or_init(|| Mutex::new("initial"))
        .lock()
        .unwrap() = reason;
}

pub fn punch_profile_now() -> &'static PunchProfile {
    *PROFILE_CURRENT
        .get_or_init(|| Mutex::new(&PUNCH_DEFAULT))
        .lock()
        .unwrap()
}

pub fn punch_profile_reason() -> &'static str {
    PROFILE_REASON
        .get_or_init(|| Mutex::new("initial"))
        .lock()
        .unwrap()
        .clone()
}

pub const TUNER_MAX_PORT_RANGE: i32 = 500;
pub const TUNER_MAX_TIMEOUT_MS: i32 = 30000;
pub const TUNER_MIN_SEND_INTERVAL_MS: i32 = 50;
pub const TUNER_LATE_CYCLE_TIMEOUT_MS: i32 = 5000;
pub const TUNER_ACK_RETRIES_ON_TIMEOUT: i32 = 3;
pub const TUNER_PREDICTION_DELTA_THRESHOLD: i32 = 100;
pub const TUNER_PORT_RANGE_MULTIPLIER: i32 = 2;
pub const TUNER_TIMEOUT_INCREMENT_MS: i32 = 4000;
pub const TUNER_SEND_INTERVAL_DIVISOR: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PunchFailureReason {
    NoResponse,
    ResponseNoAck,
    AckTimeout,
    PartialSuccess,
    PredictionOff,
    FirewallDetected,
}

impl PunchFailureReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoResponse => "NO_RESPONSE",
            Self::ResponseNoAck => "RESPONSE_NO_ACK",
            Self::AckTimeout => "ACK_TIMEOUT",
            Self::PartialSuccess => "PARTIAL_SUCCESS",
            Self::PredictionOff => "PREDICTION_OFF",
            Self::FirewallDetected => "FIREWALL_DETECTED",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PunchResult {
    pub success: bool,
    pub sockets_tried: i32,
    pub recv_punch: i32,
    pub recv_ack: i32,
    pub prediction_delta: i32,
    pub elapsed_ms: i64,
    pub firewall_detected: bool,
    pub port_prediction_active: bool,
}

impl PunchResult {
    pub const fn with_port_prediction(mut self) -> Self {
        self.port_prediction_active = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PunchParams {
    pub port_range: i32,
    pub timeout_ms: i32,
    pub send_interval: i32,
    pub ack_retries: i32,
    pub skip_direct_punch: bool,
    pub reuse_successful_sockets: bool,
    pub successful_port_range: [i32; 2],
    pub send_min_rounds: i32,
    pub send_min_pass: i32,
    pub hard_sym_spray: bool,
    pub spray_port_count_min: i32,
    pub spray_port_count_max: i32,
    pub spray_packets_per_port: i32,
    pub spray_port_interval_ms: i32,
    pub spray_decay_numerator: i32,
    pub spray_decay_floor: i32,
    pub easy_sym_bomb: bool,
    pub bomb_window: i32,
    pub bomb_round_interval_ms: i32,
    pub bomb_duration_ms: i32,
}

pub fn fast_start_interval(base_ms: i32, elapsed_ms: i64) -> i32 {
    group_round_interval_ms(base_ms, elapsed_ms)
}

pub fn punch_params_from_profile(profile: &PunchProfile) -> PunchParams {
    let mut params = PunchParams {
        port_range: profile.port_prediction_max_range,
        timeout_ms: profile.punch_timeout_ms,
        send_interval: profile.send.interval_ms,
        ack_retries: 1,
        skip_direct_punch: false,
        reuse_successful_sockets: false,
        successful_port_range: [0, 0],
        send_min_rounds: 0,
        send_min_pass: 0,
        hard_sym_spray: false,
        spray_port_count_min: profile.sym.hard_sym_spray_port_min,
        spray_port_count_max: profile.sym.hard_sym_spray_port_max,
        spray_packets_per_port: profile.sym.hard_sym_packets_per_port,
        spray_port_interval_ms: profile.sym.hard_sym_port_interval_ms,
        spray_decay_numerator: profile.sym.hard_sym_decay_numerator,
        spray_decay_floor: profile.sym.hard_sym_decay_floor,
        easy_sym_bomb: false,
        bomb_window: profile.sym.easy_sym_bomb_window,
        bomb_round_interval_ms: profile.sym.easy_sym_round_interval_ms,
        bomb_duration_ms: profile.sym.easy_sym_bomb_duration_ms,
    };
    if profile.name == "HARDSYM" {
        params.hard_sym_spray = true;
    }
    if profile.name == "EASY_SYM_DUAL" {
        params.easy_sym_bomb = true;
    }
    params
}

pub fn classify_punch_failure(result: Option<&PunchResult>) -> PunchFailureReason {
    let Some(result) = result else {
        return PunchFailureReason::NoResponse;
    };
    if result.port_prediction_active
        && result.recv_punch == 0
        && result.recv_ack == 0
        && !result.firewall_detected
    {
        return PunchFailureReason::PredictionOff;
    }
    if result.prediction_delta > TUNER_PREDICTION_DELTA_THRESHOLD {
        return PunchFailureReason::PredictionOff;
    }
    if result.recv_punch == 0 && result.recv_ack == 0 {
        if result.firewall_detected {
            return PunchFailureReason::FirewallDetected;
        }
        return PunchFailureReason::NoResponse;
    }
    if result.recv_punch > 0 && result.recv_ack == 0 {
        return PunchFailureReason::ResponseNoAck;
    }
    if result.recv_ack > 0 && !result.success {
        return PunchFailureReason::AckTimeout;
    }
    if result.recv_punch > 0 && result.recv_punch < result.sockets_tried {
        return PunchFailureReason::PartialSuccess;
    }
    PunchFailureReason::NoResponse
}

pub fn tuner_next_params(
    profile: &PunchProfile,
    cycle: i32,
    max_cycles: i32,
    last_failure: Option<PunchFailureReason>,
    last_result: Option<&PunchResult>,
) -> PunchParams {
    let mut params = punch_params_from_profile(profile);
    let Some(failure) = last_failure else {
        return apply_late_cycle_limit(params, cycle, max_cycles);
    };
    match failure {
        PunchFailureReason::NoResponse => {
            params.port_range =
                (params.port_range * TUNER_PORT_RANGE_MULTIPLIER).min(TUNER_MAX_PORT_RANGE);
            params.timeout_ms =
                (params.timeout_ms + TUNER_TIMEOUT_INCREMENT_MS).min(TUNER_MAX_TIMEOUT_MS);
            params.send_min_rounds = 3;
            params.send_min_pass = 3;
        }
        PunchFailureReason::PredictionOff => {
            params = punch_params_from_profile(&PUNCH_HARD_SYM);
            params.port_range =
                (params.port_range * TUNER_PORT_RANGE_MULTIPLIER).min(TUNER_MAX_PORT_RANGE);
            params.send_min_rounds = 3;
            params.send_min_pass = 3;
        }
        PunchFailureReason::ResponseNoAck => {
            params.send_interval = (params.send_interval / TUNER_SEND_INTERVAL_DIVISOR)
                .max(TUNER_MIN_SEND_INTERVAL_MS);
            params.send_min_pass = 3;
        }
        PunchFailureReason::FirewallDetected => params.skip_direct_punch = true,
        PunchFailureReason::PartialSuccess => {
            if let Some(result) = last_result {
                if result.prediction_delta > 0 {
                    params.reuse_successful_sockets = true;
                    params.successful_port_range =
                        [result.prediction_delta - 5, result.prediction_delta + 5];
                }
            }
        }
        PunchFailureReason::AckTimeout => {
            params.ack_retries = TUNER_ACK_RETRIES_ON_TIMEOUT;
            params.send_min_pass = 3;
        }
    }
    if let Some(result) = last_result {
        if result.elapsed_ms > 0 {
            if result.elapsed_ms > 10000 {
                params.timeout_ms = (params.timeout_ms * 3 / 2).min(TUNER_MAX_TIMEOUT_MS);
            } else if result.elapsed_ms < 3000 && failure == PunchFailureReason::NoResponse {
                params.port_range =
                    (params.port_range * TUNER_PORT_RANGE_MULTIPLIER).min(TUNER_MAX_PORT_RANGE);
            }
        }
    }
    apply_late_cycle_limit(params, cycle, max_cycles)
}

pub fn apply_late_cycle_limit(mut params: PunchParams, cycle: i32, max_cycles: i32) -> PunchParams {
    if cycle >= max_cycles - 2 && params.timeout_ms > TUNER_LATE_CYCLE_TIMEOUT_MS {
        params.timeout_ms = TUNER_LATE_CYCLE_TIMEOUT_MS.max(params.timeout_ms * 3 / 4);
    }
    params
}

/// 每周期有效轮数（punch_groups.go:25 effectiveMaxCycles / CM:6214-6232）。
/// `probe` 为 (是否对称, 可达 STUN 台数)；None 即 Java 的 stunProbeResult == null。
pub fn effective_max_cycles(profile: &PunchProfile, probe: Option<(bool, usize)>) -> i32 {
    match probe {
        Some((symmetric, reachable)) => {
            if symmetric {
                // 源码字面 reachable*2/2，照抄不改写
                let doubled = (reachable * 2) / 2;
                2.max((doubled as i32).min(profile.max_sym_cycles))
            } else {
                1.max((reachable as i32).min(profile.max_cycles))
            }
        }
        None => profile.fallback_cycles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_profile(profile: &PunchProfile, values: [i32; 33], ranges: &[i32], send: SendParams) {
        assert_eq!(profile.punch_timeout_ms, values[0]);
        assert_eq!(profile.firewall_detect_cycles, values[1]);
        assert_eq!(profile.port_prediction_max_range, values[2]);
        assert_eq!(profile.cycles_per_range, values[3]);
        assert_eq!(profile.easy_sym_dual_socket_count, values[4]);
        assert_eq!(profile.easy_sym_dual_port_range, values[5]);
        assert_eq!(profile.default_port_range, values[6]);
        assert_eq!(profile.wide_port_range, values[7]);
        assert_eq!(profile.max_port_range, values[8]);
        assert_eq!(profile.min_port_range, values[9]);
        assert_eq!(profile.easy_sym_port_range, values[10]);
        assert_eq!(profile.host_multi_socket_count, values[11]);
        assert_eq!(profile.host_multi_min_socket_count, values[12]);
        assert_eq!(profile.host_multi_base_socket_count, values[13]);
        assert_eq!(profile.hard_sym_socket_count, values[14]);
        assert_eq!(profile.birthday_socket_count, values[15]);
        assert_eq!(profile.joiner_sym_socket_count, values[16]);
        assert_eq!(profile.relay_socket_count, values[17]);
        assert_eq!(profile.joiner_multi_port_range, values[18]);
        assert_eq!(profile.easy_sym_mutual_socket_count, values[19]);
        assert_eq!(profile.easy_sym_mutual_retry_socket_count, values[20]);
        assert_eq!(profile.cone_backup_port_range, values[21]);
        assert_eq!(profile.socket_stun_count, values[22]);
        assert_eq!(profile.socket_create_interval_ms, values[23]);
        assert_eq!(profile.host_round_timeout_ms, values[24]);
        assert_eq!(profile.reverse_window_sec, values[25]);
        assert_eq!(profile.connection_timeout_sec, values[26]);
        assert_eq!(profile.symmetric_connection_timeout_sec, values[27]);
        assert_eq!(profile.punch_max_attempts, values[28]);
        assert_eq!(profile.punch_retry_delay_ms, values[29]);
        assert_eq!(profile.max_cycles, values[30]);
        assert_eq!(profile.max_sym_cycles, values[31]);
        assert_eq!(profile.fallback_cycles, values[32]);
        assert_eq!(profile.progressive_ranges, ranges);
        assert_eq!(profile.send, send);
        assert_eq!(profile.sym, PUNCH_RECIPE);
    }

    #[test]
    fn all_eight_profiles_match_go_values() {
        assert_profile(
            &PUNCH_DEFAULT,
            [
                12000, 30, 100, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 8000, 40, 45, 75, 3, 800, 8, 6, 3,
            ],
            &[10, 25, 50, 75, 100],
            SEND_DEFAULT,
        );
        assert_profile(
            &PUNCH_AGGRESSIVE,
            [
                20000, 50, 100, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 10000, 45, 50, 85, 4, 600, 10, 8, 3,
            ],
            &[10, 25, 50, 75, 100],
            SEND_DEFAULT_FAST,
        );
        assert_profile(
            &PUNCH_HARD_SYM,
            [
                30000, 60, 500, 2, 25, 20, 30, 50, 500, 3, 20, 84, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 12000, 55, 60, 100, 5, 500, 12, 10, 3,
            ],
            &[20, 50, 100, 200, 500],
            SEND_WIDE,
        );
        assert_profile(
            &PUNCH_EASY_SYM_DUAL,
            [
                12000, 30, 50, 2, 25, 50, 20, 50, 50, 3, 20, 25, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 8000, 40, 45, 75, 3, 800, 8, 6, 3,
            ],
            &[5, 10, 20, 30, 50],
            SEND_DEFAULT,
        );
        assert_profile(
            &PUNCH_V100,
            [
                8000, 38, 100, 2, 25, 20, 30, 50, 100, 3, 20, 84, 20, 3, 84, 84, 50, 5, 30, 25, 50,
                10, 2, 10, 8000, 35, 40, 70, 4, 600, 10, 8, 3,
            ],
            &[10, 25, 50, 75, 100],
            SEND_DEFAULT,
        );
        assert_profile(
            &PUNCH_FAST_LANE,
            [
                6000, 15, 20, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 6000, 30, 35, 60, 3, 800, 8, 6, 3,
            ],
            &[5, 10, 20],
            SEND_SPRINT,
        );
        assert_profile(
            &PUNCH_RELIABLE_CONE,
            [
                15000, 40, 40, 1, 25, 20, 30, 50, 100, 3, 20, 20, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 10000, 40, 50, 80, 4, 700, 10, 8, 3,
            ],
            &[5, 10, 20, 40],
            SEND_WEAK,
        );
        assert_profile(
            &PUNCH_WIDE_SWEEP,
            [
                35000, 70, 800, 1, 25, 20, 30, 50, 800, 3, 20, 84, 5, 3, 84, 32, 50, 5, 30, 25, 50,
                10, 2, 10, 12000, 60, 65, 110, 5, 500, 12, 10, 3,
            ],
            &[100, 200, 400, 800],
            SEND_WIDE,
        );
    }

    #[test]
    fn socket_create_interval_stays_fast() {
        for profile in [
            &PUNCH_DEFAULT,
            &PUNCH_AGGRESSIVE,
            &PUNCH_HARD_SYM,
            &PUNCH_EASY_SYM_DUAL,
            &PUNCH_V100,
            &PUNCH_FAST_LANE,
            &PUNCH_RELIABLE_CONE,
            &PUNCH_WIDE_SWEEP,
        ] {
            assert_eq!(profile.socket_create_interval_ms, 10, "{}", profile.name);
        }
    }

    #[test]
    fn params_enable_strategies_for_hard_profiles() {
        assert!(punch_params_from_profile(&PUNCH_HARD_SYM).hard_sym_spray);
        assert!(punch_params_from_profile(&PUNCH_EASY_SYM_DUAL).easy_sym_bomb);
        let normal = punch_params_from_profile(&PUNCH_DEFAULT);
        assert!(!normal.hard_sym_spray);
        assert!(!normal.easy_sym_bomb);
        assert_eq!(normal.ack_retries, 1);
    }

    #[test]
    fn failure_classifier_follows_go_order() {
        assert_eq!(classify_punch_failure(None), PunchFailureReason::NoResponse);
        let prediction_off = PunchResult {
            port_prediction_active: true,
            ..Default::default()
        };
        assert_eq!(
            classify_punch_failure(Some(&prediction_off)),
            PunchFailureReason::PredictionOff
        );
        assert_eq!(
            classify_punch_failure(Some(&PunchResult {
                prediction_delta: 101,
                ..Default::default()
            })),
            PunchFailureReason::PredictionOff
        );
        assert_eq!(
            classify_punch_failure(Some(&PunchResult {
                firewall_detected: true,
                ..Default::default()
            })),
            PunchFailureReason::FirewallDetected
        );
        assert_eq!(
            classify_punch_failure(Some(&PunchResult {
                recv_punch: 2,
                recv_ack: 0,
                sockets_tried: 4,
                ..Default::default()
            })),
            PunchFailureReason::ResponseNoAck
        );
        assert_eq!(
            classify_punch_failure(Some(&PunchResult {
                recv_punch: 2,
                recv_ack: 1,
                ..Default::default()
            })),
            PunchFailureReason::AckTimeout
        );
        assert_eq!(
            classify_punch_failure(Some(&PunchResult {
                recv_punch: 2,
                recv_ack: 2,
                sockets_tried: 4,
                success: true,
                ..Default::default()
            })),
            PunchFailureReason::PartialSuccess
        );
    }

    #[test]
    fn tuner_applies_each_failure_branch() {
        let params = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::NoResponse),
            None,
        );
        assert_eq!(params.port_range, 200);
        assert_eq!(params.timeout_ms, 16000);
        assert_eq!(params.send_min_rounds, 3);
        assert_eq!(params.send_min_pass, 3);

        let hard = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::PredictionOff),
            None,
        );
        assert_eq!(hard.port_range, 500); // Go capped at 500
        assert!(hard.hard_sym_spray);

        let fast = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::ResponseNoAck),
            None,
        );
        assert_eq!(fast.send_interval, 100);
        assert_eq!(fast.send_min_pass, 3);

        let firewall = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::FirewallDetected),
            None,
        );
        assert!(firewall.skip_direct_punch);

        let partial = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::PartialSuccess),
            Some(&PunchResult {
                prediction_delta: 20,
                ..Default::default()
            }),
        );
        assert!(partial.reuse_successful_sockets);
        assert_eq!(partial.successful_port_range, [15, 25]);

        let ack = tuner_next_params(
            &PUNCH_DEFAULT,
            0,
            8,
            Some(PunchFailureReason::AckTimeout),
            None,
        );
        assert_eq!(ack.ack_retries, 3);
    }

    #[test]
    fn late_cycle_limits_timeout() {
        let mut params = punch_params_from_profile(&PUNCH_HARD_SYM);
        params.timeout_ms = 30000;
        let limited = apply_late_cycle_limit(params, 5, 5);
        assert_eq!(limited.timeout_ms, 22500); // Go keeps larger 3/4 value
    }

    #[test]
    fn fast_start_interval_only_covers_first_second() {
        assert_eq!(FAST_START_INTERVAL_MS, 50);
        assert_eq!(FAST_START_WINDOW_MS, 2_000);
        assert_eq!(fast_start_interval(200, 0), 50);
        assert_eq!(fast_start_interval(200, 1_999), 50);
        assert_eq!(fast_start_interval(200, 2_000), 200);
        assert_eq!(fast_start_interval(30, 10), 30);
        assert_eq!(fast_start_spacing_ms(200), 50);
        assert_eq!(fast_start_spacing_ms(30), 30);
        assert_eq!(fast_start_packets_per_cycle(200), 4);
        assert_eq!(fast_start_packets_per_cycle(100), 2);
        assert_eq!(fast_start_packets_per_cycle(40), 1);
    }

    #[test]
    fn profile_switch_keeps_reason() {
        punch_profile_switch(&PUNCH_AGGRESSIVE, "low_reachable");
        assert_eq!(punch_profile_now().name, "AGGRESSIVE");
        assert_eq!(punch_profile_reason(), "low_reachable");
    }
}
