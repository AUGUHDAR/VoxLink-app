//! 玩家中继：房内候选、全局大厅池、候选池注册与自动中继编排。
//!
//! 单元划分对齐 Go 侧四份源文件：
//! - `relay.rs`：中继基础类型与传输面（原文件，接口不变）
//! - `candidates.rs`：房内候选派发机器（relay_candidates.go）
//! - `global.rs`：跨房全局大厅候选（relay_global.go）
//! - `pool.rs`：候选池注册与续约（relay_pool.go）
//! - `auto.rs`：智能自动中继编排（auto_relay.go）

#[path = "relay.rs"]
mod relay_core;

pub mod auto;
pub mod candidates;
pub mod global;
pub mod golden;
pub mod pool;
pub mod precollect;
pub mod prewarm;
pub mod trickle;
pub mod trigger_v2;

pub use relay_core::*;

pub use auto::{
    classify_early, run_arm_waiter, run_director_loop, run_verify_loop, AutoRelayDirector,
    AutoRelayEvidence, AutoRelayHost, BgProbeAction, BgProbeState, DirectorInput, EarlyInput,
    EarlyTier, FailoverAction, FirePath, RelayTier, TickAction, VerifyOutcome, VerifyProbe,
    VerifyWatchdog, AUTO_RELAY_ARM_WAIT, AUTO_RELAY_EARLY_COVERAGE_FALLBACK_MS,
    AUTO_RELAY_EARLY_COVERAGE_MIN_PKTS, AUTO_RELAY_EARLY_COVERAGE_MS,
    AUTO_RELAY_EARLY_IMMEDIATE_MS, AUTO_RELAY_INITIAL_ROUND, AUTO_RELAY_MIN_PUNCH_MS,
    AUTO_RELAY_TICK, AUTO_RELAY_TIER_A_MS, AUTO_RELAY_TIER_B_MS, AUTO_RELAY_TIER_B_PREDICTION_OFF,
    AUTO_RELAY_TIER_C_MS, CARRIER_FROM_PLAYER, CARRIER_FROM_TURN, KEY_AUTO_RELAY_FAILED,
    KEY_AUTO_TURN_FAILED, KEY_MAX_CYCLES_EXCEEDED, RELAY_BG_PROBE_BUDGET, RELAY_BG_PROBE_TICK,
    RELAY_BG_PROBE_WINDOW, RELAY_VERIFY_WINDOW_MS, TURN_UNHEALTHY_COOLDOWN,
};
pub use candidates::{
    CandidateLoad, CandidateMachine, CandidateSnapshot, CandidateTimings, DispatchBatch,
    DispatchOutcome, DispatchSink, HostPeer, RelayTarget, MANUAL_RELAY_TOTAL_DEADLINE,
    MAX_RELAY_CANDIDATES, RELAY_BATCH_INDEX_KEY, RELAY_BATCH_SIZE_KEY, RELAY_BATCH_TIMEOUT,
    RELAY_CANDIDATE_CAPABILITY, RELAY_DISCONNECT_FAILOVER_DELAY, RELAY_FAILED_TIMEOUT_KEY,
    RELAY_FAILURE_WINDOW, RELAY_NO_CANDIDATES_KEY, RELAY_RTO_MISSING,
};
pub use global::{
    cross_room_request, dispatch_steps, parse_global_candidates, select_global_candidates,
    CrossRoomReject, CrossRoomRequest, DispatchStep, GlobalCandidate, GlobalRelayDispatcher,
    RelayLegHandle, GLOBAL_RELAY_BATCH_N, GLOBAL_RELAY_BATCH_TIMEOUT, RELAY_CANDIDATES_ROUTE,
    XMUX_LEG_PREFIX, XRELAY_HOST_LEG_TIMEOUT, XRELAY_LEG_PREFIX, XRELAY_PEER_LEG_TIMEOUT,
};
pub use pool::{
    nat_type_from_samples, pool_nat_type_from_samples, relay_peer_id, ApiRegistrar, MappedSource,
    PoolRegistration, RegistrationInput, RegistrationRequest, RegistrationTransport, RelayPool,
    RELAY_PEER_HOST_PREFIX, RELAY_PEER_TTL, RELAY_PROBE_SERVERS, RELAY_PROBE_TIMEOUT,
    RELAY_PROBE_TRIES, RELAY_REGISTER_ROUTE, RELAY_RENEW_INTERVAL, RELAY_UNREGISTER_ROUTE,
};

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// 可注入时钟：用例拨表，生产走系统时钟。
pub trait RelayClock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
}

/// 系统时钟。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl RelayClock for SystemClock {
    fn now_ms(&self) -> i64 {
        system_now_ms()
    }
}

/// 当前毫秒时间戳（与 Go 的 UnixMilli 同义）。
pub fn system_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

/// 中毒锁照常取用，避免单点 panic 拖死整条链路。
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
