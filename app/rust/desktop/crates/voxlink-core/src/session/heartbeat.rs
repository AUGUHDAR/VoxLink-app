//! 会话心跳协议与重试循环。

use crate::api::APIError;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const CURRENT_HEARTBEAT_INTERVAL_SECONDS: u32 = 5;
pub const MAX_HEARTBEAT_BACKOFF: Duration = Duration::from_secs(30);

/// 取消信号沿用会话传输的 watch 通道。
pub type HeartbeatCancelSignal = watch::Receiver<bool>;
pub type HeartbeatTransportFuture<T> =
    Pin<Box<dyn Future<Output = Result<T, HeartbeatError>> + Send>>;
pub type HeartbeatEventCallback = Box<dyn Fn(HeartbeatEvent) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeartbeatTopology {
    pub nat_type: String,
    pub peer_latency: BTreeMap<String, i64>,
    pub overlay_port: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HeartbeatRequest {
    pub code: String,
    pub token: String,
    pub is_host: bool,
    pub seq: i64,
    pub mc_player_count: u32,
    pub topology: HeartbeatTopology,
}

impl HeartbeatRequest {
    pub fn new(
        code: impl Into<String>,
        token: impl Into<String>,
        is_host: bool,
        seq: i64,
        mc_player_count: u32,
        topology: HeartbeatTopology,
    ) -> Self {
        Self {
            code: code.into(),
            token: token.into(),
            is_host,
            seq,
            mc_player_count,
            topology,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut body = serde_json::Map::new();
        body.insert("code".into(), Value::String(self.code.clone()));
        body.insert("token".into(), Value::String(self.token.clone()));
        body.insert("isHost".into(), Value::Bool(self.is_host));
        body.insert("seq".into(), Value::from(self.seq));
        body.insert(
            "currentInterval".into(),
            Value::from(CURRENT_HEARTBEAT_INTERVAL_SECONDS),
        );
        body.insert("mcPlayerCount".into(), Value::from(self.mc_player_count));
        body.insert(
            "natType".into(),
            Value::String(self.topology.nat_type.clone()),
        );
        body.insert("load".into(), serde_json::json!(0.1));
        body.insert(
            "peerLatency".into(),
            serde_json::to_value(&self.topology.peer_latency)
                .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
        );
        body.insert(
            "overlayPort".into(),
            Value::from(self.topology.overlay_port),
        );
        Value::Object(body)
    }
}

impl Serialize for HeartbeatRequest {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.to_value().serialize(serializer)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HeartbeatResponse {
    pub heartbeat_interval: Option<i64>,
    pub current_players: Option<u32>,
    pub name: Option<String>,
    pub name_moderation_status: Option<String>,
    pub name_moderation_reason: Option<String>,
    pub name_approved: Option<bool>,
}

impl HeartbeatResponse {
    /// 缺失、null 或未知字段保留默认值。
    pub fn parse(value: Value) -> Result<Self, HeartbeatError> {
        if value.is_null() {
            return Ok(Self::default());
        }
        Ok(serde_json::from_value(value)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HeartbeatError {
    #[error("心跳已取消")]
    Cancelled,
    #[error(transparent)]
    Api(#[from] APIError),
    #[error("心跳响应格式无效")]
    Parse(String),
    #[error("心跳传输失败: {0}")]
    Transport(String),
}

impl HeartbeatError {
    pub fn fatal_message(&self) -> Option<&str> {
        let Self::Api(error) = self else {
            return None;
        };
        let fatal = error.status == 410
            || matches!(
                error.code.as_str(),
                "ROOM_NOT_FOUND"
                    | "ROOM_EXPIRED"
                    | "ROOM_CLOSED"
                    | "ROOM_EVICTED"
                    | "INVALID_TOKEN"
            );
        if !fatal {
            return None;
        }
        Some(if error.message.is_empty() {
            "房间已失效"
        } else {
            &error.message
        })
    }

    pub fn is_fatal(&self) -> bool {
        self.fatal_message().is_some()
    }
}

impl From<serde_json::Error> for HeartbeatError {
    fn from(error: serde_json::Error) -> Self {
        Self::Parse(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatStopReason {
    Cancelled,
    Fatal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatSnapshot {
    pub seq: i64,
    pub interval: Duration,
    pub consecutive_failures: u32,
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub response: Option<HeartbeatResponse>,
}

impl Default for HeartbeatSnapshot {
    fn default() -> Self {
        Self {
            seq: 0,
            interval: DEFAULT_HEARTBEAT_INTERVAL,
            consecutive_failures: 0,
            attempts: 0,
            successes: 0,
            failures: 0,
            response: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatEvent {
    Sent {
        seq: i64,
    },
    Updated {
        seq: i64,
        response: Box<HeartbeatResponse>,
        snapshot: HeartbeatSnapshot,
    },
    Failure {
        seq: i64,
        failures: u32,
        backoff: Duration,
        error: HeartbeatError,
        snapshot: HeartbeatSnapshot,
    },
    Recovered {
        failures: u32,
        snapshot: HeartbeatSnapshot,
    },
    Fatal {
        seq: i64,
        message: String,
        snapshot: HeartbeatSnapshot,
    },
    Stopped {
        reason: HeartbeatStopReason,
        snapshot: HeartbeatSnapshot,
    },
}

#[derive(Debug, Clone, Copy)]
struct HeartbeatTiming {
    request_timeout: Duration,
    max_backoff: Duration,
}

impl Default for HeartbeatTiming {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            max_backoff: MAX_HEARTBEAT_BACKOFF,
        }
    }
}

pub trait HeartbeatTransport: Send + Sync {
    fn send(
        &self,
        request: HeartbeatRequest,
        cancelled: HeartbeatCancelSignal,
    ) -> HeartbeatTransportFuture<Value>;
}

#[derive(Clone)]
enum HeartbeatSender {
    Transport(Arc<dyn HeartbeatTransport>),
    Closure(
        Arc<
            dyn Fn(HeartbeatRequest, HeartbeatCancelSignal) -> HeartbeatTransportFuture<Value>
                + Send
                + Sync,
        >,
    ),
}

impl HeartbeatSender {
    async fn send(
        &self,
        request: HeartbeatRequest,
        cancelled: HeartbeatCancelSignal,
    ) -> Result<Value, HeartbeatError> {
        match self {
            Self::Transport(transport) => transport.send(request, cancelled).await,
            Self::Closure(send) => send(request, cancelled).await,
        }
    }
}

pub fn heartbeat_backoff(interval: Duration, failures: u32, max_backoff: Duration) -> Duration {
    interval
        .saturating_mul(2_u32.saturating_pow(failures.min(31)))
        .min(max_backoff)
}

struct RuntimeControl {
    token: CancellationToken,
    cancel_tx: watch::Sender<bool>,
    cancel_rx: watch::Receiver<bool>,
}

impl RuntimeControl {
    fn new() -> Self {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        Self {
            token: CancellationToken::new(),
            cancel_tx,
            cancel_rx,
        }
    }

    async fn cancelled(&self) {
        let mut receiver = self.cancel_rx.clone();
        loop {
            if *receiver.borrow_and_update() {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    fn cancel(&self) {
        self.token.cancel();
        let _ = self.cancel_tx.send(true);
    }
}

pub struct HeartbeatRun {
    pub events: mpsc::UnboundedReceiver<HeartbeatEvent>,
    snapshot: Arc<RwLock<HeartbeatSnapshot>>,
    cancellation: CancellationToken,
    control: Arc<RuntimeControl>,
}

impl HeartbeatRun {
    pub fn snapshot(&self) -> HeartbeatSnapshot {
        self.snapshot.read().unwrap().clone()
    }

    pub fn token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
        self.control.cancel();
    }
}

#[derive(Debug, Clone)]
pub struct HeartbeatConfig {
    pub code: String,
    pub token: String,
    pub is_host: bool,
    pub topology: HeartbeatTopology,
    pub mc_player_count: u32,
}

#[derive(Clone)]
pub enum HeartbeatCancellation {
    Child(CancellationToken),
    Watch(HeartbeatCancelSignal),
}

impl From<CancellationToken> for HeartbeatCancellation {
    fn from(token: CancellationToken) -> Self {
        Self::Child(token)
    }
}

impl From<HeartbeatCancelSignal> for HeartbeatCancellation {
    fn from(signal: HeartbeatCancelSignal) -> Self {
        Self::Watch(signal)
    }
}

impl HeartbeatCancellation {
    fn is_cancelled(&self) -> bool {
        match self {
            Self::Child(token) => token.is_cancelled(),
            Self::Watch(signal) => *signal.borrow(),
        }
    }

    async fn cancelled(&self) {
        match self {
            Self::Child(token) => token.cancelled().await,
            Self::Watch(signal) => {
                let mut signal = signal.clone();
                while !*signal.borrow_and_update() {
                    if signal.changed().await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn spawn_task(future: Pin<Box<dyn Future<Output = ()> + Send>>) {
    tokio::spawn(future);
}

/// 启动心跳任务并返回事件接收器与最终快照。
pub fn run_heartbeat<C>(
    transport: Arc<dyn HeartbeatTransport>,
    config: HeartbeatConfig,
    parent: C,
    on_event: Option<HeartbeatEventCallback>,
) -> HeartbeatRun
where
    C: Into<HeartbeatCancellation>,
{
    run_heartbeat_inner(
        HeartbeatSender::Transport(transport),
        config,
        parent.into(),
        on_event,
        HeartbeatTiming::default(),
        spawn_task,
    )
}

/// 使用闭包传输启动心跳任务。
pub fn run_heartbeat_with<C, F>(
    send: F,
    config: HeartbeatConfig,
    parent: C,
    on_event: Option<HeartbeatEventCallback>,
) -> HeartbeatRun
where
    F: Fn(HeartbeatRequest, HeartbeatCancelSignal) -> HeartbeatTransportFuture<Value>
        + Send
        + Sync
        + 'static,
    C: Into<HeartbeatCancellation>,
{
    run_heartbeat_inner(
        HeartbeatSender::Closure(Arc::new(send)),
        config,
        parent.into(),
        on_event,
        HeartbeatTiming::default(),
        spawn_task,
    )
}

fn run_heartbeat_inner<F>(
    sender: HeartbeatSender,
    config: HeartbeatConfig,
    parent: HeartbeatCancellation,
    on_event: Option<HeartbeatEventCallback>,
    timing: HeartbeatTiming,
    spawn: F,
) -> HeartbeatRun
where
    F: FnOnce(Pin<Box<dyn Future<Output = ()> + Send>>) + Send + 'static,
{
    let control = Arc::new(RuntimeControl::new());
    let token = control.token.child_token();
    let cancellation = token.clone();
    let snapshot = Arc::new(RwLock::new(HeartbeatSnapshot::default()));
    let (event_tx, events) = mpsc::unbounded_channel();
    spawn(Box::pin(heartbeat_loop(
        sender,
        config,
        parent,
        token,
        Arc::clone(&control),
        Arc::clone(&snapshot),
        event_tx,
        on_event,
        timing,
    )));
    HeartbeatRun {
        events,
        snapshot,
        cancellation,
        control,
    }
}

fn save_snapshot(shared: &RwLock<HeartbeatSnapshot>, snapshot: &HeartbeatSnapshot) {
    *shared.write().unwrap() = snapshot.clone();
}

async fn wait_cancel_or_sleep(
    duration: Duration,
    token: &CancellationToken,
    control: &RuntimeControl,
    parent: &HeartbeatCancellation,
) {
    tokio::select! {
        biased;
        _ = token.cancelled() => {},
        _ = control.cancelled() => {},
        _ = parent.cancelled() => {},
        _ = sleep(duration) => {},
    }
}

async fn heartbeat_send(
    sender: &HeartbeatSender,
    request: HeartbeatRequest,
    token: &CancellationToken,
    control: &RuntimeControl,
    parent: &HeartbeatCancellation,
    request_timeout: Duration,
) -> Result<Value, HeartbeatError> {
    let send = sender.send(request, control.cancel_rx.clone());
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(HeartbeatError::Cancelled),
        _ = control.cancelled() => Err(HeartbeatError::Cancelled),
        _ = parent.cancelled() => Err(HeartbeatError::Cancelled),
        result = &mut send => result,
        _ = sleep(request_timeout) => {
            Err(HeartbeatError::Transport("心跳请求超时".into()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn heartbeat_loop(
    sender: HeartbeatSender,
    config: HeartbeatConfig,
    parent: HeartbeatCancellation,
    token: CancellationToken,
    control: Arc<RuntimeControl>,
    shared_snapshot: Arc<RwLock<HeartbeatSnapshot>>,
    events: mpsc::UnboundedSender<HeartbeatEvent>,
    on_event: Option<HeartbeatEventCallback>,
    timing: HeartbeatTiming,
) {
    let mut snapshot = HeartbeatSnapshot::default();
    let mut stop_reason = HeartbeatStopReason::Cancelled;
    let emit = |event: HeartbeatEvent| {
        if let Some(callback) = &on_event {
            callback(event.clone());
        }
        let _ = events.send(event);
    };

    loop {
        if token.is_cancelled() || *control.cancel_rx.borrow() || parent.is_cancelled() {
            break;
        }
        snapshot.seq = snapshot.seq.saturating_add(1);
        snapshot.attempts = snapshot.attempts.saturating_add(1);
        let seq = snapshot.seq;
        let request = HeartbeatRequest::new(
            config.code.clone(),
            config.token.clone(),
            config.is_host,
            seq,
            config.mc_player_count,
            config.topology.clone(),
        );
        emit(HeartbeatEvent::Sent { seq });
        save_snapshot(&shared_snapshot, &snapshot);

        match heartbeat_send(
            &sender,
            request,
            &token,
            &control,
            &parent,
            timing.request_timeout,
        )
        .await
        {
            Err(HeartbeatError::Cancelled) => break,
            Err(error) => {
                snapshot.failures = snapshot.failures.saturating_add(1);
                if let Some(message) = error.fatal_message() {
                    stop_reason = HeartbeatStopReason::Fatal;
                    emit(HeartbeatEvent::Fatal {
                        seq,
                        message: message.to_owned(),
                        snapshot: snapshot.clone(),
                    });
                    break;
                }
                snapshot.consecutive_failures = snapshot.consecutive_failures.saturating_add(1);
                let backoff = heartbeat_backoff(
                    snapshot.interval,
                    snapshot.consecutive_failures,
                    timing.max_backoff,
                );
                emit(HeartbeatEvent::Failure {
                    seq,
                    failures: snapshot.consecutive_failures,
                    backoff,
                    error,
                    snapshot: snapshot.clone(),
                });
                save_snapshot(&shared_snapshot, &snapshot);
                wait_cancel_or_sleep(backoff, &token, &control, &parent).await;
            }
            Ok(value) => {
                let response = match HeartbeatResponse::parse(value) {
                    Ok(response) => response,
                    Err(error) => {
                        snapshot.failures = snapshot.failures.saturating_add(1);
                        snapshot.consecutive_failures =
                            snapshot.consecutive_failures.saturating_add(1);
                        let backoff = heartbeat_backoff(
                            snapshot.interval,
                            snapshot.consecutive_failures,
                            timing.max_backoff,
                        );
                        emit(HeartbeatEvent::Failure {
                            seq,
                            failures: snapshot.consecutive_failures,
                            backoff,
                            error,
                            snapshot: snapshot.clone(),
                        });
                        save_snapshot(&shared_snapshot, &snapshot);
                        wait_cancel_or_sleep(backoff, &token, &control, &parent).await;
                        continue;
                    }
                };
                let recovered = snapshot.consecutive_failures > 0;
                let recovered_failures = snapshot.consecutive_failures;
                snapshot.consecutive_failures = 0;
                snapshot.successes = snapshot.successes.saturating_add(1);
                snapshot.response = Some(response.clone());
                if let Some(interval) = response.heartbeat_interval.filter(|interval| *interval > 0)
                {
                    snapshot.interval = Duration::from_secs(interval as u64);
                }
                emit(HeartbeatEvent::Updated {
                    seq,
                    response: Box::new(response),
                    snapshot: snapshot.clone(),
                });
                if recovered {
                    emit(HeartbeatEvent::Recovered {
                        failures: recovered_failures,
                        snapshot: snapshot.clone(),
                    });
                }
                save_snapshot(&shared_snapshot, &snapshot);
                wait_cancel_or_sleep(snapshot.interval, &token, &control, &parent).await;
            }
        }
    }

    save_snapshot(&shared_snapshot, &snapshot);
    control.cancel();
    emit(HeartbeatEvent::Stopped {
        reason: stop_reason,
        snapshot,
    });
}

#[cfg(test)]
// 断言块内的锁跨 await 持有不构成死锁
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::time::{advance, timeout};

    fn config() -> HeartbeatConfig {
        HeartbeatConfig {
            code: "ABC234".into(),
            token: "secret".into(),
            is_host: true,
            topology: HeartbeatTopology {
                nat_type: "Full Cone".into(),
                peer_latency: BTreeMap::from([("peer-1".into(), 42)]),
                overlay_port: 43123,
            },
            mc_player_count: 0,
        }
    }

    fn success(interval: i64) -> Result<Value, HeartbeatError> {
        Ok(json!({
            "heartbeatInterval": interval,
            "currentPlayers": 3,
            "name": "房间",
            "nameModerationStatus": "approved",
            "nameModerationReason": "",
            "nameApproved": true,
            "unexpected": "ignored"
        }))
    }

    #[test]
    fn request_serializes_exact_keys_and_fixed_interval() {
        let request = HeartbeatRequest::new(
            "ABC234",
            "secret",
            true,
            7,
            0,
            HeartbeatTopology {
                nat_type: "Full Cone".into(),
                peer_latency: BTreeMap::from([("peer-1".into(), 42)]),
                overlay_port: 43123,
            },
        );
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(
            value,
            json!({
                "code": "ABC234",
                "token": "secret",
                "isHost": true,
                "seq": 7,
                "currentInterval": 5,
                "mcPlayerCount": 0,
                "natType": "Full Cone",
                "load": 0.1,
                "peerLatency": {"peer-1": 42},
                "overlayPort": 43123
            })
        );
        assert_eq!(value.as_object().unwrap().len(), 10);
    }

    #[test]
    fn response_defaults_missing_and_null_fields() {
        for value in [json!(null), json!({})] {
            assert_eq!(
                HeartbeatResponse::parse(value).unwrap(),
                HeartbeatResponse::default()
            );
        }
        assert_eq!(
            HeartbeatResponse::parse(json!({
                "heartbeatInterval": null,
                "currentPlayers": null,
                "nameModerationStatus": null,
                "unexpected": true
            }))
            .unwrap(),
            HeartbeatResponse::default()
        );

        let response = HeartbeatResponse::parse(json!({
            "heartbeatInterval": 9,
            "currentPlayers": 4,
            "name": "测试",
            "nameModerationStatus": "rejected",
            "nameModerationReason": "名称不合规",
            "nameApproved": false
        }))
        .unwrap();
        assert_eq!(response.heartbeat_interval, Some(9));
        assert_eq!(response.current_players, Some(4));
        assert_eq!(response.name.as_deref(), Some("测试"));
        assert_eq!(response.name_moderation_status.as_deref(), Some("rejected"));
        assert_eq!(
            response.name_moderation_reason.as_deref(),
            Some("名称不合规")
        );
        assert_eq!(response.name_approved, Some(false));
    }

    struct ScriptedTransport {
        requests: Mutex<Vec<HeartbeatRequest>>,
        calls: AtomicUsize,
        script: Box<dyn Fn(usize, HeartbeatRequest) -> Result<Value, HeartbeatError> + Send + Sync>,
    }

    impl ScriptedTransport {
        fn new(
            script: impl Fn(usize, HeartbeatRequest) -> Result<Value, HeartbeatError>
                + Send
                + Sync
                + 'static,
        ) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                script: Box::new(script),
            }
        }
    }

    impl HeartbeatTransport for ScriptedTransport {
        fn send(
            &self,
            request: HeartbeatRequest,
            _cancelled: HeartbeatCancelSignal,
        ) -> HeartbeatTransportFuture<Value> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request.clone());
            let result = (self.script)(call, request);
            Box::pin(async move { result })
        }
    }

    async fn next_event(run: &mut HeartbeatRun) -> HeartbeatEvent {
        run.events.recv().await.unwrap()
    }

    async fn wait_for(run: &mut HeartbeatRun, predicate: impl Fn(&HeartbeatEvent) -> bool) {
        loop {
            let event = next_event(run).await;
            if predicate(&event) {
                return;
            }
        }
    }

    async fn stop(run: &HeartbeatRun) {
        run.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn success_updates_interval_and_keeps_sequence_and_protocol() {
        let transport = Arc::new(ScriptedTransport::new(|call, _| {
            success(if call == 0 { 8 } else { 5 })
        }));
        let observed = Arc::clone(&transport);
        let mut run = run_heartbeat(transport, config(), CancellationToken::new(), None);
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Updated { seq: 1, .. })
        })
        .await;
        assert_eq!(run.snapshot().interval, Duration::from_secs(8));
        assert_eq!(run.snapshot().seq, 1);
        advance(Duration::from_secs(7)).await;
        assert!(timeout(Duration::from_secs(1), run.events.recv())
            .await
            .is_err());
        advance(Duration::from_secs(1)).await;
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Updated { seq: 2, .. })
        })
        .await;
        let requests = observed.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].seq, 1);
        assert_eq!(requests[1].seq, 2);
        assert!(requests
            .iter()
            .all(|request| { request.to_value()["currentInterval"] == json!(5) }));
        drop(requests);
        stop(&run).await;
        assert!(matches!(
            next_event(&mut run).await,
            HeartbeatEvent::Stopped {
                reason: HeartbeatStopReason::Cancelled,
                ..
            }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn fatal_errors_report_once_and_stop() {
        let cases = [
            APIError::new("ROOM_NOT_FOUND", "房间不存在").with_status(404),
            APIError::new("ROOM_EXPIRED", ""),
            APIError::new("ROOM_CLOSED", ""),
            APIError::new("ROOM_EVICTED", ""),
            APIError::new("INVALID_TOKEN", ""),
            APIError::new("GONE", "").with_status(410),
        ];
        for error in cases {
            let expected_message = if error.message.is_empty() {
                "房间已失效".to_owned()
            } else {
                error.message.clone()
            };
            let transport = Arc::new(ScriptedTransport::new(move |_, _| {
                Err(HeartbeatError::Api(error.clone()))
            }));
            let observed = Arc::clone(&transport);
            let fatal_count = Arc::new(AtomicUsize::new(0));
            let callback_count = Arc::clone(&fatal_count);
            let fatal_message_cell = Arc::new(Mutex::new(None));
            let callback_message = Arc::clone(&fatal_message_cell);
            let mut run = run_heartbeat(
                transport,
                config(),
                CancellationToken::new(),
                Some(Box::new(move |event| {
                    if let HeartbeatEvent::Fatal { message, .. } = &event {
                        *callback_message.lock().unwrap() = Some(message.clone());
                    }
                    if matches!(event, HeartbeatEvent::Fatal { .. }) {
                        callback_count.fetch_add(1, Ordering::SeqCst);
                    }
                })),
            );
            wait_for(&mut run, |event| {
                matches!(event, HeartbeatEvent::Stopped { .. })
            })
            .await;
            assert_eq!(fatal_count.load(Ordering::SeqCst), 1);
            assert_eq!(observed.calls.load(Ordering::SeqCst), 1);
            assert_eq!(run.snapshot().failures, 1);
            assert_eq!(run.snapshot().interval, Duration::from_secs(5));
            assert_eq!(
                fatal_message_cell.lock().unwrap().as_deref(),
                Some(expected_message.as_str())
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_back_off_then_recover() {
        let transport = Arc::new(ScriptedTransport::new(|call, _| match call {
            0 => Err(HeartbeatError::Transport("network".into())),
            1 => Err(HeartbeatError::Api(
                APIError::new("HTTP_503", "unavailable").with_status(503),
            )),
            _ => success(9),
        }));
        let observed = Arc::clone(&transport);
        let mut run = run_heartbeat(transport, config(), CancellationToken::new(), None);
        wait_for(&mut run, |event| {
            matches!(
                event,
                HeartbeatEvent::Failure {
                    seq: 1,
                    failures: 1,
                    backoff,
                    ..
                } if *backoff == Duration::from_secs(10)
            )
        })
        .await;
        advance(Duration::from_secs(9)).await;
        assert!(timeout(Duration::from_secs(1), run.events.recv())
            .await
            .is_err());
        advance(Duration::from_secs(1)).await;
        wait_for(&mut run, |event| {
            matches!(
                event,
                HeartbeatEvent::Failure {
                    seq: 2,
                    failures: 2,
                    backoff,
                    ..
                } if *backoff == Duration::from_secs(20)
            )
        })
        .await;
        advance(Duration::from_secs(19)).await;
        assert!(timeout(Duration::from_secs(1), run.events.recv())
            .await
            .is_err());
        advance(Duration::from_secs(1)).await;
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Updated { seq: 3, .. })
        })
        .await;
        let snapshot = run.snapshot();
        assert_eq!(snapshot.successes, 1);
        assert_eq!(snapshot.failures, 2);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(snapshot.interval, Duration::from_secs(9));
        let requests = observed.requests.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.seq)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert!(requests
            .iter()
            .all(|request| { request.to_value()["currentInterval"] == json!(5) }));
        drop(requests);
        stop(&run).await;
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Stopped { .. })
        })
        .await;
    }

    #[test]
    fn backoff_is_capped_at_thirty_seconds() {
        let interval = Duration::from_secs(5);
        assert_eq!(
            heartbeat_backoff(interval, 1, MAX_HEARTBEAT_BACKOFF),
            Duration::from_secs(10)
        );
        assert_eq!(
            heartbeat_backoff(interval, 2, MAX_HEARTBEAT_BACKOFF),
            Duration::from_secs(20)
        );
        assert_eq!(
            heartbeat_backoff(interval, 3, MAX_HEARTBEAT_BACKOFF),
            Duration::from_secs(30)
        );
        assert_eq!(
            heartbeat_backoff(interval, 100, MAX_HEARTBEAT_BACKOFF),
            MAX_HEARTBEAT_BACKOFF
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_interrupts_sleep_immediately() {
        let transport = Arc::new(ScriptedTransport::new(|_, _| success(30)));
        let observed = Arc::clone(&transport);
        let mut run = run_heartbeat(transport, config(), CancellationToken::new(), None);
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Updated { .. })
        })
        .await;
        stop(&run).await;
        assert!(matches!(
            timeout(Duration::from_secs(1), next_event(&mut run))
                .await
                .unwrap(),
            HeartbeatEvent::Stopped {
                reason: HeartbeatStopReason::Cancelled,
                ..
            }
        ));
        advance(Duration::from_secs(60)).await;
        assert_eq!(observed.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn parent_cancellation_interrupts_in_flight_closure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let parent = CancellationToken::new();
        let mut run = run_heartbeat_with(
            move |_request, _cancelled| {
                observed.fetch_add(1, Ordering::SeqCst);
                Box::pin(pending())
            },
            config(),
            parent.clone(),
            None,
        );
        wait_for(&mut run, |event| {
            matches!(event, HeartbeatEvent::Sent { seq: 1 })
        })
        .await;
        parent.cancel();
        assert!(matches!(
            timeout(Duration::from_secs(1), next_event(&mut run))
                .await
                .unwrap(),
            HeartbeatEvent::Stopped {
                reason: HeartbeatStopReason::Cancelled,
                ..
            }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(run.snapshot().failures, 0);
    }
}
