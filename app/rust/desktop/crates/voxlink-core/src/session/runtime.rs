//! 会话运行时：心跳循环、信令循环与 WS 安全网。

use crate::api::APIError;
use crate::events::EventBus;
use crate::session::model::SessionId;
use crate::session::signaling::{SignalDispatcher, SignalMessage};
use crate::session::transport::{PollResult, SignalingTransport, TransportOptions};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const MAX_HEARTBEAT_FAILURES: u32 = 5;
pub const MAX_POLL_FAILURES: u32 = 10;
pub const HEARTBEAT_MAX_BACKOFF: Duration = Duration::from_secs(30);
pub const HTTP_POLL_INTERVAL: Duration = Duration::from_secs(1);
pub const HTTP_POLL_MAX_BACKOFF: Duration = Duration::from_secs(10);
pub const WS_SAFETY_NET_EVERY: Duration = Duration::from_secs(30);
pub const SIGNAL_LOOKBACK_MS: i64 = 30_000;

/// 心跳连续失败达到该次数进入"信令降级保活"（模组 RoomManager 的 8 次阈值）。
///
/// 注意与 `MAX_HEARTBEAT_FAILURES` 的区别：后者只是日志节流粒度（5 次打一条），
/// 从来不代表"要放弃房间"。降级态的含义是：房间与 P2P 数据面照常保留，
/// 只是心跳放慢到探活节奏，避免弱网/限流期间把还在跑的会话判死。
pub const SIGNALING_DEGRADED_THRESHOLD: u32 = 8;

/// 降级后的心跳/探活间隔（模组 rescheduleHeartbeat(30L)）。
pub const SIGNALING_DEGRADED_INTERVAL: Duration = Duration::from_secs(30);

const FATAL_AUTH_CODES: [&str; 5] = [
    "ROOM_EXPIRED",
    "ROOM_CLOSED",
    "ROOM_EVICTED",
    "INVALID_TOKEN",
    "ROOM_NOT_FOUND",
];

/// 服务端判定房间失效才算致命。
pub fn is_fatal_auth_error(code: &str) -> bool {
    FATAL_AUTH_CODES.contains(&code)
}

pub fn is_fatal_api_error(error: &APIError) -> bool {
    error.status == 410 || is_fatal_auth_error(&error.code)
}

/// 服务器**有应答**但属临时错误（模组 SERVER_403 / SERVER_404 分支）。
///
/// 这类错误证明信令链路本身是通的（请求到达了服务器、拿到了响应），
/// 因此既不计入心跳失败次数，还要作为"已恢复"信号把降级态退出去；
/// 否则限流/CDN 抖动期间进了降级，软错误分支永远不会把它带出来，
/// 就变成信号黑洞直到玩家重进房间。
pub fn is_soft_server_error(error: &APIError) -> bool {
    error.status == 403
        || error.status == 404
        || error.code == "SERVER_403"
        || error.code == "SERVER_404"
}

/// 心跳失败退避：5s 起翻倍，封顶 30s。
pub fn heartbeat_backoff(interval: Duration, failures: u32) -> Duration {
    let mut wait = interval;
    for _ in 0..failures.min(8) {
        if wait >= HEARTBEAT_MAX_BACKOFF {
            break;
        }
        wait *= 2;
    }
    wait.min(HEARTBEAT_MAX_BACKOFF)
}

/// HTTP 轮询失败退避：1s 起翻倍，封顶 10s。
pub fn poll_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(3);
    (HTTP_POLL_INTERVAL * (1 << shift)).min(HTTP_POLL_MAX_BACKOFF)
}

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub code: String,
    pub token: String,
    pub is_host: bool,
    pub base_url: String,
    pub since: i64,
    /// 房主当前 MC 在线人数。服务端只在 `mcPlayerCount > 0` 时才用它回写
    /// `currentPlayers`（Go roommanager:1198），所以房主必须上报真实值，
    /// 否则大厅里应用端房主的房间人数恒为 1。
    /// 用共享原子值：上层（UI/FFI）在玩家进出时更新，心跳每拍读最新值。
    pub mc_player_count: Arc<AtomicU32>,
    /// 本机负载（0.0~1.0）。同样的原因：写死 0.1 会让服务端拓扑打分失真。
    pub load: Arc<AtomicLoad>,
}

/// 用整数万分比承载 0.0~1.0 的负载值，避免为 AtomicF64 引入额外依赖。
#[derive(Debug, Default)]
pub struct AtomicLoad(pub AtomicU32);

impl AtomicLoad {
    pub fn set(&self, value: f32) {
        let clamped = value.clamp(0.0, 1.0);
        self.0.store(
            (f64::from(clamped) * 10_000.0).round() as u32,
            Ordering::SeqCst,
        );
    }

    /// 取值时保留两位小数，避免 f32 往返误差（0.1 不该变成 0.10000000149）。
    pub fn get(&self) -> f64 {
        f64::from(self.0.load(Ordering::SeqCst)) / 10_000.0
    }
}

#[derive(Debug, Clone, Default)]
pub struct HeartbeatReply {
    pub heartbeat_interval: Option<i64>,
    pub current_players: Option<u32>,
    pub name: Option<String>,
    pub name_moderation_status: Option<String>,
    pub name_moderation_reason: Option<String>,
    pub name_approved: Option<bool>,
    /// 服务端下发的拓扑优化指令（Go roommanager:1254 注入）。
    /// 之前该字段整个被丢掉，导致 app 端拓扑中继优化基本不生效。
    pub topology: Option<Value>,
}

impl HeartbeatReply {
    pub fn parse(value: &Value) -> Self {
        if value.is_null() {
            return Self::default();
        }
        Self {
            heartbeat_interval: value.get("heartbeatInterval").and_then(Value::as_i64),
            current_players: value
                .get("currentPlayers")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok()),
            name: value.get("name").and_then(Value::as_str).map(str::to_owned),
            name_moderation_status: value
                .get("nameModerationStatus")
                .and_then(Value::as_str)
                .map(str::to_owned),
            name_moderation_reason: value
                .get("nameModerationReason")
                .and_then(Value::as_str)
                .map(str::to_owned),
            name_approved: value.get("nameApproved").and_then(Value::as_bool),
            topology: value.get("topology").cloned().filter(|v| !v.is_null()),
        }
    }
}

/// 心跳失败的三种后果，决定调用方是结束会话、忽略还是退避。
///
/// 旧实现用 `Option<String>` 只能区分"致命/非致命"，把"服务器有应答但临时错误"
/// 也混进了非致命里，于是它会累加失败次数——弱网期一次 CDN 抖动就能把
/// 还在正常跑的会话推进降级。模组 RoomManager 对此有显式三分支，这里同构。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatFailure {
    /// 服务端明确判定房间失效：结束会话。
    Fatal(String),
    /// 服务器有应答但属临时错误（403/404）：不计失败，且视为链路存活。
    Soft,
    /// 网络层失败（超时/连接断/解析失败）：计失败并退避。
    Transient,
}

impl HeartbeatFailure {
    /// 兼容旧调用面的投影：仅 Fatal 需要结束会话。
    pub fn fatal_message(&self) -> Option<&str> {
        match self {
            Self::Fatal(message) => Some(message),
            _ => None,
        }
    }
}

/// 心跳与信令循环共享的会话运行体。
pub struct SessionRuntime {
    pub session_id: SessionId,
    pub config: RuntimeConfig,
    events: EventBus,
    cancel: watch::Sender<bool>,
    heartbeat_seq: AtomicU32,
    /// 信令降级保活中（模组 signalingDegraded）。
    degraded: AtomicBool,
    /// 会话被服务端判死时的清理钩子（由 coordinator 注入，清快照/连接态）。
    fatal_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl SessionRuntime {
    pub fn new(session_id: SessionId, config: RuntimeConfig, events: EventBus) -> Self {
        let (cancel, _) = watch::channel(false);
        Self {
            session_id,
            config,
            events,
            cancel,
            heartbeat_seq: AtomicU32::new(0),
            degraded: AtomicBool::new(false),
            fatal_hook: Mutex::new(None),
        }
    }

    /// 注册致命结束回调。实现方需自行切到独立任务，避免在心跳/轮询任务内自杀。
    pub fn set_fatal_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.fatal_hook.lock().unwrap() = Some(hook);
    }

    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }

    pub fn cancel(&self) {
        let _ = self.cancel.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    /// 当前是否处于信令降级保活。
    pub fn is_signaling_degraded(&self) -> bool {
        self.degraded.load(Ordering::SeqCst)
    }

    /// 进入降级保活：房间与 P2P 数据面不动，心跳放慢到探活节奏。
    pub fn enter_signaling_degraded(&self) {
        if self.degraded.swap(true, Ordering::SeqCst) {
            return;
        }
        self.net_log(
            "warn",
            "信令不可达：进入降级保活（保留房间与数据面，心跳改为 30s 探活）",
        );
        self.events.emit(
            "session:state",
            json!({"state":"degraded","message":"信令不可达，正在保活重连"}),
        );
    }

    /// 心跳成功（或服务器有应答的软错误）即退出降级。
    pub fn exit_signaling_degraded_if_any(&self) {
        if !self.degraded.swap(false, Ordering::SeqCst) {
            return;
        }
        self.net_log("info", "信令已恢复：退出降级保活，恢复正常心跳与轮询");
        self.events.emit(
            "session:state",
            json!({"state":"recovered","message":"信令已恢复"}),
        );
    }

    fn net_log(&self, level: &str, message: &str) {
        self.events
            .emit("net:log", json!({"level": level, "msg": message}));
    }

    /// 心跳请求体，字段与 Go heartbeatBody 一致。
    pub fn heartbeat_body(&self, seq: i64, nat_type: &str, overlay_port: u16) -> Value {
        // 房主才上报真实玩家数（房客上报无意义，服务端也只认 isHost）；
        // 负载取上层写入的最新值，缺省仍是 0.1（与历史行为兼容）。
        let mc_player_count = if self.config.is_host {
            self.config.mc_player_count.load(Ordering::SeqCst)
        } else {
            0
        };
        let load = {
            let value = self.config.load.get();
            if value > 0.0 {
                value
            } else {
                0.1
            }
        };
        json!({
            "code": self.config.code,
            "token": self.config.token,
            "isHost": self.config.is_host,
            "seq": seq,
            "currentInterval": 5,
            "mcPlayerCount": mc_player_count,
            "natType": nat_type,
            "load": load,
            "peerLatency": crate::overlay::topology::topology_peer_latency(),
            "overlayPort": overlay_port,
        })
    }

    /// 上层更新房主当前 MC 玩家数（玩家进出时调用）。
    pub fn set_mc_player_count(&self, count: u32) {
        self.config.mc_player_count.store(count, Ordering::SeqCst);
    }

    /// 上层更新本机负载（0.0~1.0）。
    pub fn set_load(&self, load: f32) {
        self.config.load.set(load);
    }

    fn next_heartbeat_seq(&self) -> i64 {
        self.heartbeat_seq.fetch_add(1, Ordering::SeqCst) as i64 + 1
    }

    pub async fn heartbeat_once_with_nat(
        &self,
        transport: &mut dyn SignalingTransport,
        nat_type: &str,
        overlay_port: u16,
    ) -> Result<HeartbeatReply, HeartbeatFailure> {
        let seq = self.next_heartbeat_seq();
        let body = self.heartbeat_body(seq, nat_type, overlay_port);
        match transport
            .heartbeat(&self.config.base_url, body, self.cancellation())
            .await
        {
            Ok(data) => Ok(HeartbeatReply::parse(&data)),
            Err(error) => {
                if let Some(api) = transport_api_error(&error) {
                    if is_fatal_api_error(api) {
                        let message = if api.message.is_empty() {
                            "房间已失效".to_owned()
                        } else {
                            api.message.clone()
                        };
                        return Err(HeartbeatFailure::Fatal(message));
                    }
                    if is_soft_server_error(api) {
                        // 服务器有应答 ⇒ 链路活着。既不计失败，也当恢复信号：
                        // 模组 RoomManager 在 SERVER_403/SERVER_404 分支里
                        // 显式 exitSignalingDegradedIfAny()，否则限流/CDN 抖动
                        // 期间进了降级就再也出不来。
                        self.exit_signaling_degraded_if_any();
                        self.net_log(
                            "warn",
                            &format!(
                                "服务器临时错误（{}），不计心跳失败",
                                if api.code.is_empty() {
                                    "SERVER_ERROR"
                                } else {
                                    &api.code
                                }
                            ),
                        );
                        return Err(HeartbeatFailure::Soft);
                    }
                }
                Err(HeartbeatFailure::Transient)
            }
        }
    }

    /// 单次心跳。返回需要致命结束时的消息。
    pub async fn heartbeat_once(
        &self,
        transport: &mut dyn SignalingTransport,
    ) -> Result<HeartbeatReply, HeartbeatFailure> {
        self.heartbeat_once_with_nat(transport, "", 0).await
    }

    /// 单次 HTTP 信令轮询；返回 (whether_done, whether_failed)。
    pub async fn poll_once(
        &self,
        transport: &mut dyn SignalingTransport,
        options: &TransportOptions,
        dispatcher: &SignalDispatcher,
    ) -> (bool, bool) {
        let mut options = options.clone();
        options.since = dispatcher.since();
        match transport.poll_signals(&options, self.cancellation()).await {
            Ok(PollResult { signals, since }) => {
                for signal in signals {
                    if let Some(message) = decode_signal(&signal) {
                        dispatcher.dispatch_message(message);
                    }
                }
                dispatcher.advance_to(since);
                (false, false)
            }
            Err(error) => {
                if let Some(api) = transport_api_error(&error) {
                    if is_fatal_api_error(api) {
                        let message = if api.message.is_empty() {
                            "房间已失效".to_owned()
                        } else {
                            api.message.clone()
                        };
                        self.fatal(&message);
                        return (true, false);
                    }
                }
                (false, true)
            }
        }
    }

    pub fn fatal(&self, message: &str) {
        self.events
            .emit("session:state", json!({"state":"closed","message":message}));
        self.cancel();
        let hook = self.fatal_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn net_warn(&self, message: &str) {
        self.net_log("warn", message);
    }

    pub fn net_info(&self, message: &str) {
        self.net_log("info", message);
    }
}

fn transport_api_error(error: &crate::session::transport::TransportError) -> Option<&APIError> {
    match error {
        crate::session::transport::TransportError::Api(api) => Some(api),
        _ => None,
    }
}

pub fn decode_signal(value: &Value) -> Option<SignalMessage> {
    let signal_type = value.get("type").and_then(Value::as_str)?;
    let from = value
        .get("from")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let timestamp = value
        .get("timestamp")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
    Some(SignalMessage {
        signal_type: signal_type.to_owned(),
        from: from.to_owned(),
        data,
        timestamp,
    })
}

/// 心跳循环：5s 起，失败退避到 30s，连续失败达阈值转 30s 降级探活，致命即返回。
pub async fn run_heartbeat_loop(
    runtime: Arc<SessionRuntime>,
    transport: Arc<tokio::sync::Mutex<Box<dyn SignalingTransport>>>,
    mut cancelled: watch::Receiver<bool>,
) {
    let mut interval = DEFAULT_HEARTBEAT_INTERVAL;
    let mut failures = 0_u32;
    loop {
        if *cancelled.borrow() {
            return;
        }
        let reply = {
            let mut guard = transport.lock().await;
            runtime.heartbeat_once(guard.as_mut()).await
        };
        let mut wait = interval;
        match reply {
            Ok(reply) => {
                if failures >= MAX_HEARTBEAT_FAILURES {
                    runtime.net_info(&format!("心跳已恢复（中断 {failures} 次）"));
                }
                failures = 0;
                runtime.exit_signaling_degraded_if_any();
                if let Some(seconds) = reply.heartbeat_interval.filter(|value| *value > 0) {
                    interval = Duration::from_secs(seconds as u64);
                }
            }
            Err(HeartbeatFailure::Fatal(message)) => {
                runtime.fatal(&message);
                return;
            }
            Err(HeartbeatFailure::Soft) => {
                // 服务器有应答：不算失败，也不退避。按原节奏继续即可。
                failures = 0;
            }
            Err(HeartbeatFailure::Transient) => {
                failures = failures.saturating_add(1);
                if failures == 1 || failures % MAX_HEARTBEAT_FAILURES == 0 {
                    runtime.net_warn(&format!("心跳失败({failures} 次)，继续重试"));
                }
                if failures >= SIGNALING_DEGRADED_THRESHOLD {
                    runtime.enter_signaling_degraded();
                }
                wait = if runtime.is_signaling_degraded() {
                    SIGNALING_DEGRADED_INTERVAL
                } else {
                    heartbeat_backoff(interval, failures)
                };
            }
        }
        tokio::select! {
            _ = cancelled.changed() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        if *cancelled.borrow() {
            return;
        }
    }
}

/// HTTP 轮询循环：最多运行 max_wait；返回是否会话结束。
pub async fn run_poll_loop(
    runtime: Arc<SessionRuntime>,
    transport: Arc<tokio::sync::Mutex<Box<dyn SignalingTransport>>>,
    options: TransportOptions,
    dispatcher: Arc<SignalDispatcher>,
    mut cancelled: watch::Receiver<bool>,
    max_wait: Option<Duration>,
) -> bool {
    let mut failures = 0_u32;
    let mut interval;
    let deadline = max_wait.map(|wait| tokio::time::Instant::now() + wait);
    loop {
        if *cancelled.borrow() {
            return true;
        }
        if let Some(deadline) = deadline {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
        }
        let (done, failed) = {
            let mut guard = transport.lock().await;
            runtime
                .poll_once(guard.as_mut(), &options, &dispatcher)
                .await
        };
        if done {
            return true;
        }
        if failed {
            failures = failures.saturating_add(1);
            if failures == 1 || failures % MAX_POLL_FAILURES == 0 {
                runtime.net_warn(&format!("信令轮询失败({failures} 次)，继续重试"));
            }
            interval = poll_backoff(failures);
        } else {
            if failures >= MAX_POLL_FAILURES {
                runtime.net_info(&format!("信令轮询已恢复（中断 {failures} 次）"));
            }
            failures = 0;
            interval = HTTP_POLL_INTERVAL;
        }
        let sleep = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                interval.min(remaining)
            }
            None => interval,
        };
        if sleep.is_zero() {
            continue;
        }
        tokio::select! {
            _ = cancelled.changed() => return true,
            _ = tokio::time::sleep(sleep) => {}
        }
    }
}

/// WS 健康时的安全网补拉：每 30s 一次 HTTP 兜底。
pub async fn run_safety_net(
    runtime: Arc<SessionRuntime>,
    transport: Arc<tokio::sync::Mutex<Box<dyn SignalingTransport>>>,
    options: TransportOptions,
    dispatcher: Arc<SignalDispatcher>,
    mut cancelled: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(WS_SAFETY_NET_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = cancelled.changed() => return,
            _ = ticker.tick() => {
                if *cancelled.borrow() {
                    return;
                }
                let (done, _) = {
                    let mut guard = transport.lock().await;
                    runtime.poll_once(guard.as_mut(), &options, &dispatcher).await
                };
                if done {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_only_for_server_declared_room_death() {
        assert!(is_fatal_auth_error("ROOM_NOT_FOUND"));
        assert!(is_fatal_auth_error("INVALID_TOKEN"));
        assert!(!is_fatal_auth_error("NETWORK"));
        assert!(!is_fatal_auth_error("RATE_LIMITED"));
        assert!(is_fatal_api_error(
            &APIError::new("GONE", "").with_status(410)
        ));
        assert!(!is_fatal_api_error(
            &APIError::new("HTTP_503", "").with_status(503)
        ));
    }

    #[test]
    fn fatal_runs_cleanup_hook_once() {
        use std::sync::atomic::AtomicUsize;
        let events = EventBus::default();
        let mut receiver = events.subscribe();
        let runtime = SessionRuntime::new(
            SessionId(1),
            RuntimeConfig {
                code: "ABC234".into(),
                token: "tok".into(),
                is_host: false,
                base_url: "http://127.0.0.1:1".into(),
                since: 0,
                mc_player_count: Arc::new(AtomicU32::new(0)),
                load: Arc::new(AtomicLoad::default()),
            },
            events.clone(),
        );
        let hits = Arc::new(AtomicUsize::new(0));
        let captured = hits.clone();
        runtime.set_fatal_hook(Arc::new(move || {
            captured.fetch_add(1, Ordering::SeqCst);
        }));
        // watch 通道要有接收端，cancel() 才能把值写成 true（真实流程里由任务持有）。
        let cancellation = runtime.cancellation();
        runtime.fatal("ROOM_NOT_FOUND");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "判死必须触发清理钩子");
        assert!(*cancellation.borrow(), "判死必须取消运行循环");
        let event = receiver.try_recv().expect("必须广播 closed");
        assert_eq!(event.event, "session:state");
        assert_eq!(event.data["state"], "closed");
    }

    #[test]
    fn heartbeat_backoff_doubles_and_caps_at_thirty() {
        let base = Duration::from_secs(5);
        assert_eq!(heartbeat_backoff(base, 0), Duration::from_secs(5));
        assert_eq!(heartbeat_backoff(base, 1), Duration::from_secs(10));
        assert_eq!(heartbeat_backoff(base, 2), Duration::from_secs(20));
        assert_eq!(heartbeat_backoff(base, 3), Duration::from_secs(30));
        assert_eq!(heartbeat_backoff(base, 9), Duration::from_secs(30));
    }

    #[test]
    fn poll_backoff_caps_at_ten_seconds() {
        assert_eq!(poll_backoff(1), Duration::from_secs(1));
        assert_eq!(poll_backoff(2), Duration::from_secs(2));
        assert_eq!(poll_backoff(3), Duration::from_secs(4));
        assert_eq!(poll_backoff(4), Duration::from_secs(8));
        assert_eq!(poll_backoff(5), Duration::from_secs(8));
        assert_eq!(poll_backoff(50), Duration::from_secs(8));
    }

    #[test]
    fn heartbeat_body_sends_exact_go_keys() {
        let runtime = SessionRuntime::new(
            SessionId(1),
            RuntimeConfig {
                code: "ABC234".into(),
                token: "tok".into(),
                is_host: true,
                base_url: "http://127.0.0.1:1".into(),
                since: 0,
                mc_player_count: Arc::new(AtomicU32::new(0)),
                load: Arc::new(AtomicLoad::default()),
            },
            EventBus::default(),
        );
        let body = runtime.heartbeat_body(3, "Full Cone", 43123);
        assert_eq!(body["currentInterval"], 5);
        assert_eq!(body["load"], 0.1);
        assert_eq!(body["natType"], "Full Cone");
        assert_eq!(body["overlayPort"], 43123);
        assert_eq!(body["seq"], 3);
        assert_eq!(body.as_object().unwrap().len(), 10);
    }
}
