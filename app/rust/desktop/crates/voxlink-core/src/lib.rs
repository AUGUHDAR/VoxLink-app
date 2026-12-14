// 逐模块迁移期：Go 的导出能力先全量保留，接线完成后再收窄
#![allow(dead_code)]
// 逐字迁移 Go 的签名/结构，不为凑 lint 改形状
#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
#![allow(clippy::field_reassign_with_default)]
#![allow(clippy::manual_clamp)]
#![allow(clippy::needless_return)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::module_inception)]
#![allow(clippy::if_same_then_else)]
#![allow(clippy::match_like_matches_macro)]
#![allow(clippy::neg_cmp_op_on_partial_ord)]

pub mod address_blacklist;
pub mod api;
pub mod contract;
pub mod engine;
pub mod events;
pub mod fed;
pub mod fed_state;
pub mod feedback;
pub mod host_stun_array;
pub mod language;
pub mod lobby;
pub mod logfile;
pub mod logupload;
pub mod modsync;
pub mod net;
pub mod overlay;
pub mod platform;
pub mod protocol;
pub mod punch;
pub mod punch_driver;
pub mod punch_profile;
pub mod relay;
pub mod service;
pub mod session;
pub mod settings;
pub mod ticket;
pub mod transport;
pub mod ui_server;
pub mod update;

pub const APP_VERSION: &str = "1.0.3";
pub const CLIENT_PROTOCOL_VERSION: u32 = 7;
pub const DEFAULT_SERVER_URL: &str = "https://link.voxdev.top";

pub use contract::{CoreError, Envelope, ErrorCode};
pub use punch::{NatClass, PunchStrategy, ScenarioTier};

/// 回环用例全局串行锁：所有起真实 socket 的用例共用，避免互抢端口。
/// 同步用例用 [`loopback_test_mutex`]，异步用例用 [`loopback_test_lock`]，
/// 两者抢的是同一把 `std::sync::Mutex`（异步版在自己的线程上阻塞获取）。
#[cfg(test)]
fn loopback_lock_cell() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// 同步用例入口。
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
pub(crate) fn loopback_test_mutex() -> std::sync::MutexGuard<'static, ()> {
    loopback_lock_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 异步用例入口（阻塞等待同一把锁，用例本身串行跑，不会自我死锁）。
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
pub(crate) async fn loopback_test_lock() -> std::sync::MutexGuard<'static, ()> {
    loopback_test_mutex()
}
