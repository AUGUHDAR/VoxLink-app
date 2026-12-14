//! 会话信令校验、游标与分发。

use super::model::Role;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;

pub const CONN_SIGNAL_TYPES: [&str; 29] = [
    "join_request",
    "holepunch_offer",
    "holepunch_mapped",
    "punch_info",
    "peer_port",
    "disconnect",
    "relay_request",
    "relay_notify",
    "relay_accept",
    "relay_declined",
    "relay_setup",
    "relay_ready",
    "turn_alloc",
    "turn_ready",
    "turn_nack",
    "ice_restart",
    "tcp_punch_info",
    "tcp_punch_go",
    "tcp_simopen_request",
    "cancel_connection",
    "turn_bg_punch",
    "turn_stby",
    "connected",
    "reverse_punch_info",
    // 反向/生日打洞（Java ConnectionManager:3491 发送、RoomManager:1971 接收）
    "reverse_holepunch_offer",
    // 房间生命周期（Go roommanager:997 / :324 下发；不认识就只能等心跳兜底，
    // 关房拆线慢一个心跳周期且拿不到 reason/message）
    "host_closing",
    "room_evicted",
    // P2P 补模懒上传（Java TurnModsClient:264 发起、房主回执）
    "mods_fetch_request",
    "mods_fetch_done",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalMessage {
    #[serde(rename = "type")]
    pub signal_type: String,
    pub from: String,
    pub data: Value,
    pub timestamp: i64,
}

impl SignalMessage {
    fn normalized(mut self) -> Self {
        if self.data.is_null() {
            self.data = Value::Object(serde_json::Map::new());
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalKind {
    Conn,
    Topology,
    NameModeration,
    ModSync,
}

impl SignalKind {
    pub fn of(signal_type: &str) -> Option<Self> {
        if CONN_SIGNAL_TYPES.contains(&signal_type) {
            return Some(Self::Conn);
        }
        match signal_type {
            "topology_optimization_done" | "topology_change" => Some(Self::Topology),
            "room_name_approved" | "room_name_rejected" | "room_name_unavailable" => {
                Some(Self::NameModeration)
            }
            "mods_request" => Some(Self::ModSync),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct SignalCursor {
    since: AtomicI64,
}

impl SignalCursor {
    pub const fn new(since: i64) -> Self {
        Self {
            since: AtomicI64::new(since),
        }
    }

    pub fn get(&self) -> i64 {
        self.since.load(Ordering::Acquire)
    }

    pub fn advance(&self, since: i64) {
        self.since.fetch_max(since, Ordering::AcqRel);
    }

    pub fn accept(&self, payload: &Value) -> Option<(i64, Vec<SignalMessage>)> {
        // 仅数组批次可推进游标。
        let Some(raw_list) = payload.get("s").and_then(Value::as_array) else {
            return None;
        };
        let previous = self.since.load(Ordering::Acquire);
        let mut next = previous;
        let mut messages = Vec::with_capacity(raw_list.len());
        // **逐条**解析：一条畸形信号（缺 timestamp、字段类型不对）不该让整批丢失。
        // 之前是整批 from_value(...).ok()?，只要有一条坏就返回 None，
        // 玩家会表现为"信号全断、打洞一直失败"，而且日志里看不出原因。
        for raw in raw_list {
            let message: SignalMessage = match serde_json::from_value(raw.clone()) {
                Ok(message) => message,
                Err(_) => continue,
            };
            next = next.max(message.timestamp);
            if message.timestamp > previous {
                messages.push(message.normalized());
            }
        }
        // 批次级 ts 同样容错读取
        if let Some(ts) = payload.get("ts").and_then(Value::as_i64) {
            next = next.max(ts);
        }
        self.since.fetch_max(next, Ordering::AcqRel);
        Some((next, messages))
    }
}

pub type SignalHandler = Arc<dyn Fn(&SignalMessage) + Send + Sync>;
pub type ModSyncHandler = Arc<dyn Fn(SignalMessage) -> BoxFuture<'static, ()> + Send + Sync>;
/// 在册房客判据取外部来源
pub type PeerSource = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct SignalHandlers {
    pub event: Option<SignalHandler>,
    pub conn: Option<SignalHandler>,
    pub topology: Option<SignalHandler>,
    pub name_moderation: Option<SignalHandler>,
    pub modsync: Option<ModSyncHandler>,
}

impl std::fmt::Debug for SignalDispatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignalDispatcher")
            .field("since", &self.since())
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

pub struct SignalDispatcher {
    cursor: SignalCursor,
    handlers: RwLock<SignalHandlers>,
    role: Role,
    peers: RwLock<HashSet<String>>,
    peer_source: RwLock<Option<PeerSource>>,
}

impl SignalDispatcher {
    pub fn new(role: Role, since: i64) -> Self {
        Self {
            cursor: SignalCursor::new(since),
            handlers: RwLock::new(SignalHandlers::default()),
            role,
            peers: RwLock::new(HashSet::new()),
            peer_source: RwLock::new(None),
        }
    }

    pub fn since(&self) -> i64 {
        self.cursor.get()
    }

    pub fn set_handlers(&self, handlers: SignalHandlers) {
        *self.handlers.write().unwrap() = handlers;
    }

    /// 在册判据取外部来源
    pub fn set_peer_source(&self, source: PeerSource) {
        *self.peer_source.write().unwrap() = Some(source);
    }

    pub fn register_peer(&self, peer: impl Into<String>) {
        self.peers.write().unwrap().insert(peer.into());
    }

    pub fn unregister_peer(&self, peer: &str) {
        self.peers.write().unwrap().remove(peer);
    }

    fn known_peer(&self, peer: &str) -> bool {
        if let Some(source) = self.peer_source.read().unwrap().as_ref() {
            return source(peer);
        }
        self.peers.read().unwrap().contains(peer)
    }

    pub fn dispatch(&self, payload: &Value) -> usize {
        let Some((_, messages)) = self.cursor.accept(payload) else {
            return 0;
        };
        self.dispatch_all(messages)
    }

    /// 分发已解码的单条信令（供 HTTP 轮询与 WS 推送共用）。
    pub fn dispatch_message(&self, message: SignalMessage) -> bool {
        self.dispatch_all(vec![message]) > 0
    }

    /// 仅推进游标，不重复分发。
    pub fn advance_to(&self, since: i64) {
        self.cursor.advance(since);
    }

    fn dispatch_all(&self, messages: Vec<SignalMessage>) -> usize {
        let handlers = self.handlers.read().unwrap().clone();
        let mut accepted = 0;
        for message in messages {
            let Some(kind) = SignalKind::of(&message.signal_type) else {
                continue;
            };
            if !self.source_allowed(&message.signal_type, &message.from) {
                continue;
            }
            accepted += 1;
            if let Some(event) = &handlers.event {
                event(&message);
            }
            match kind {
                SignalKind::Conn => {
                    if let Some(conn) = &handlers.conn {
                        conn(&message);
                    }
                }
                SignalKind::Topology => {
                    if let Some(topology) = &handlers.topology {
                        topology(&message);
                    }
                }
                SignalKind::NameModeration => {
                    if let Some(name_moderation) = &handlers.name_moderation {
                        name_moderation(&message);
                    }
                }
                SignalKind::ModSync => {
                    if let Some(modsync) = &handlers.modsync {
                        let future = modsync(message);
                        Self::spawn_modsync(future);
                    }
                }
            }
        }
        accepted
    }

    fn source_allowed(&self, signal_type: &str, from: &str) -> bool {
        // host/server 权威来源全放行
        if from == "host" || from == "server" {
            return true;
        }
        if self.role == Role::Guest {
            return false;
        }
        message_from_allowed_for_host(signal_type, from, |peer| self.known_peer(peer))
    }

    fn spawn_modsync(future: BoxFuture<'static, ()>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(future);
            }
            Err(_) => {
                thread::spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(future);
                    }
                });
            }
        }
    }
}

/// 房主侧来源门：其余必须是在册房客
fn message_from_allowed_for_host(
    signal_type: &str,
    from: &str,
    known_peer: impl Fn(&str) -> bool,
) -> bool {
    signal_type == "join_request" || known_peer(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;
    use std::sync::Mutex;
    use std::time::Duration;

    fn message(signal_type: &str, from: &str, timestamp: i64) -> Value {
        json!({
            "id": "private-id",
            "to": "private-target",
            "type": signal_type,
            "from": from,
            "data": null,
            "timestamp": timestamp
        })
    }

    fn batch(signals: Vec<Value>, ts: i64) -> Value {
        json!({"s": signals, "ts": ts})
    }

    #[test]
    fn malformed_signal_does_not_drop_whole_batch() {
        // 一条缺 timestamp 的坏信号夹在两条好信号中间：
        // 好信号必须照常收到，游标也要推进到正常值。
        let cursor = SignalCursor::new(0);
        let payload = batch(
            vec![
                message("holepunch_offer", "a", 100),
                json!({"type": "broken"}), // 缺 from/timestamp：整形失败
                message("holepunch_mapped", "a", 200),
            ],
            200,
        );
        let (next, messages) = cursor.accept(&payload).expect("batch must be accepted");
        assert_eq!(next, 200);
        assert_eq!(messages.len(), 2, "两条正常信号都要保留");
        assert_eq!(messages[0].signal_type, "holepunch_offer");
        assert_eq!(messages[1].signal_type, "holepunch_mapped");
    }

    fn recording_handlers() -> (SignalHandlers, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let handlers = SignalHandlers {
            event: Some({
                let log = log.clone();
                Arc::new(move |message: &SignalMessage| {
                    log.lock()
                        .unwrap()
                        .push(format!("event:{}", message.signal_type));
                })
            }),
            conn: Some({
                let log = log.clone();
                Arc::new(move |_| log.lock().unwrap().push("conn".into()))
            }),
            topology: Some({
                let log = log.clone();
                Arc::new(move |_| log.lock().unwrap().push("topology".into()))
            }),
            name_moderation: Some({
                let log = log.clone();
                Arc::new(move |_| log.lock().unwrap().push("name_moderation".into()))
            }),
            modsync: None,
        };
        (handlers, log)
    }

    #[test]
    fn cursor_requires_signal_array() {
        let cursor = SignalCursor::new(10);
        for payload in [
            json!({}),
            json!({"ts": 100}),
            json!({"s": null, "ts": 100}),
            json!({"s": {}, "ts": 100}),
            json!({"s": "bad", "ts": 100}),
        ] {
            assert!(cursor.accept(&payload).is_none());
            assert_eq!(cursor.get(), 10);
        }
    }

    #[test]
    fn cursor_is_monotonic_and_uses_batch_timestamp() {
        let cursor = SignalCursor::new(10);
        let (next, messages) = cursor
            .accept(&batch(vec![message("peer_port", "host", 20)], 30))
            .unwrap();
        assert_eq!(next, 30);
        assert_eq!(messages.len(), 1);
        assert_eq!(cursor.get(), 30);
        cursor
            .accept(&batch(vec![message("peer_port", "host", 15)], 25))
            .unwrap();
        assert_eq!(cursor.get(), 30);
        let (_, messages) = cursor.accept(&batch(vec![], 40)).unwrap();
        assert!(messages.is_empty());
        assert_eq!(cursor.get(), 40);
    }

    #[test]
    fn duplicate_since_does_not_dispatch_twice() {
        let dispatcher = SignalDispatcher::new(Role::Guest, 5);
        let (handlers, log) = recording_handlers();
        dispatcher.set_handlers(handlers);
        let payload = batch(vec![message("holepunch_offer", "host", 10)], 10);
        assert_eq!(dispatcher.dispatch(&payload), 1);
        assert_eq!(dispatcher.dispatch(&payload), 0);
        assert_eq!(dispatcher.since(), 10);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &["event:holepunch_offer", "conn"]
        );
    }

    #[test]
    fn source_gate_rejects_guest_and_unregistered_host_peers() {
        let dispatcher = SignalDispatcher::new(Role::Guest, 0);
        let (handlers, log) = recording_handlers();
        dispatcher.set_handlers(handlers);
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("turn_alloc", "peer", 1)], 1)),
            0
        );
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("holepunch_offer", "host", 2)], 2)),
            1
        );

        let host = SignalDispatcher::new(Role::Host, 0);
        host.set_handlers(recording_handlers().0);
        assert_eq!(
            host.dispatch(&batch(vec![message("punch_info", "stranger", 1)], 1)),
            0
        );
        host.register_peer("peer");
        assert_eq!(
            host.dispatch(&batch(vec![message("punch_info", "peer", 2)], 2)),
            1
        );
        assert_eq!(
            host.dispatch(&batch(vec![message("punch_info", "host", 3)], 3)),
            1
        );
        assert_eq!(
            host.dispatch(&batch(vec![message("join_request", "new-peer", 4)], 4)),
            1
        );
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[test]
    fn server_and_host_sources_pass_for_both_roles() {
        // 服务端注入的信令（房名审核等）房主房客都要认
        for role in [Role::Host, Role::Guest] {
            let dispatcher = SignalDispatcher::new(role, 0);
            dispatcher.set_handlers(recording_handlers().0);
            for (index, signal_type) in [
                "room_name_rejected",
                "room_name_approved",
                "mods_request",
                "host_closing",
                "topology_change",
            ]
            .iter()
            .enumerate()
            {
                let stamp = index as i64 + 1;
                assert_eq!(
                    dispatcher.dispatch(&batch(
                        vec![message(signal_type, "server", stamp)],
                        stamp
                    )),
                    1,
                    "{role:?} 必须收 server 的 {signal_type}"
                );
            }
            // 房客之间不得互发
            assert_eq!(
                dispatcher.dispatch(&batch(
                    vec![message("room_name_rejected", "peer-x", 90)],
                    90
                )),
                0
            );
        }
    }

    #[test]
    fn peer_source_gates_host_conn_signals() {
        let known = Arc::new(std::sync::Mutex::new(
            std::collections::HashSet::from(["peer-a".to_owned()]),
        ));
        let dispatcher = SignalDispatcher::new(Role::Host, 0);
        let source = known.clone();
        dispatcher.set_peer_source(Arc::new(move |peer| {
            source.lock().unwrap().contains(peer)
        }));
        dispatcher.set_handlers(recording_handlers().0);
        assert_eq!(
            dispatcher.dispatch(&batch(
                vec![message("punch_info", "stranger", 1)],
                1
            )),
            0,
            "陌生来源必须拦"
        );
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("punch_info", "peer-a", 2)], 2)),
            1,
            "在册房客必须放行"
        );
        known.lock().unwrap().remove("peer-a");
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("turn_alloc", "peer-a", 3)], 3)),
            0,
            "退房后不得再放行"
        );
    }

    #[test]
    fn connection_whitelist_matches_requested_types() {
        assert_eq!(CONN_SIGNAL_TYPES.len(), 29);
        for signal_type in CONN_SIGNAL_TYPES {
            assert_eq!(SignalKind::of(signal_type), Some(SignalKind::Conn));
        }
        assert_eq!(SignalKind::of("connected"), Some(SignalKind::Conn));
        assert_eq!(SignalKind::of("reverse_punch_info"), Some(SignalKind::Conn));
        assert_eq!(SignalKind::of("unknown"), None);
        assert_eq!(
            SignalKind::of("topology_change"),
            Some(SignalKind::Topology)
        );
        assert_eq!(
            SignalKind::of("room_name_approved"),
            Some(SignalKind::NameModeration)
        );
        assert_eq!(SignalKind::of("mods_request"), Some(SignalKind::ModSync));
    }

    #[test]
    fn unknown_types_are_dropped_but_still_advance_cursor() {
        let dispatcher = SignalDispatcher::new(Role::Guest, 0);
        let (handlers, log) = recording_handlers();
        dispatcher.set_handlers(handlers);
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("unknown", "host", 9)], 9)),
            0
        );
        assert!(log.lock().unwrap().is_empty());
        assert_eq!(dispatcher.since(), 9);
    }

    #[test]
    fn null_data_and_wire_fields_are_normalized() {
        let dispatcher = SignalDispatcher::new(Role::Guest, 0);
        let (tx, rx) = mpsc::channel();
        dispatcher.set_handlers(SignalHandlers {
            event: Some(Arc::new(move |message| tx.send(message.clone()).unwrap())),
            ..Default::default()
        });
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("disconnect", "host", 1)], 1)),
            1
        );
        let received = rx.recv().unwrap();
        assert_eq!(received.data, json!({}));
        assert_eq!(
            serde_json::to_value(received).unwrap(),
            json!({
                "type": "disconnect", "from": "host", "data": {}, "timestamp": 1
            })
        );
    }

    #[test]
    fn all_five_handlers_follow_reference_order() {
        let dispatcher = SignalDispatcher::new(Role::Host, 0);
        let (handlers, log) = recording_handlers();
        dispatcher.set_handlers(handlers);
        let payload = batch(
            vec![
                message("join_request", "new-peer", 1),
                message("topology_change", "server", 2),
                message("room_name_approved", "host", 3),
            ],
            3,
        );
        assert_eq!(dispatcher.dispatch(&payload), 3);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            &[
                "event:join_request",
                "conn",
                "event:topology_change",
                "topology",
                "event:room_name_approved",
                "name_moderation"
            ]
        );
    }

    #[tokio::test]
    async fn modsync_runs_asynchronously() {
        let dispatcher = SignalDispatcher::new(Role::Host, 0);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (finished_tx, mut finished_rx) = tokio::sync::oneshot::channel();
        let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
        let started_tx = Arc::new(tokio::sync::Mutex::new(Some(started_tx)));
        let finished_tx = Arc::new(tokio::sync::Mutex::new(Some(finished_tx)));
        dispatcher.set_handlers(SignalHandlers {
            modsync: Some(Arc::new(move |message| {
                let started_tx = started_tx.clone();
                let release_rx = release_rx.clone();
                let finished_tx = finished_tx.clone();
                Box::pin(async move {
                    assert_eq!(message.signal_type, "mods_request");
                    started_tx.lock().await.take().unwrap().send(()).unwrap();
                    release_rx.lock().await.take().unwrap().await.unwrap();
                    finished_tx.lock().await.take().unwrap().send(()).unwrap();
                })
            })),
            ..Default::default()
        });
        assert_eq!(
            dispatcher.dispatch(&batch(vec![message("mods_request", "server", 1)], 1)),
            1
        );
        tokio::time::timeout(Duration::from_secs(1), started_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut finished_rx)
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), finished_rx)
            .await
            .unwrap()
            .unwrap();
    }
}
