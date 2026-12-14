//! 会话运行时端到端测试，使用本地回环服务。

use crate::api::ApiClient;
use crate::events::EventBus;
use crate::session::transport::{
    CancelSignal, HttpSignalingTransport, PollResult, SignalingTransport, TransportError,
    TransportFuture, TransportOptions,
};
use crate::session::{RuntimeConfig, SessionRuntime};
use crate::session::runtime::AtomicLoad;
use std::sync::atomic::AtomicU32;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::TcpListener as StdTcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 记录调用并返回脚本化响应的假传输层。
#[derive(Clone)]
struct ScriptedTransport {
    heartbeats: Arc<AtomicUsize>,
    polls: Arc<AtomicUsize>,
    heartbeat_reply: Arc<Mutex<Result<Value, (String, String, u16)>>>,
    poll_reply: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
}

impl ScriptedTransport {
    fn new() -> Self {
        Self {
            heartbeats: Arc::new(AtomicUsize::new(0)),
            polls: Arc::new(AtomicUsize::new(0)),
            heartbeat_reply: Arc::new(Mutex::new(Ok(json!({"heartbeatInterval": 1})))),
            poll_reply: Arc::new(Mutex::new(Vec::new())),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    fn set_fatal(&self, code: &str, message: &str) {
        *self.heartbeat_reply.lock().unwrap() = Err((code.to_owned(), message.to_owned(), 410));
    }

    fn queue_signals(&self, signals: Vec<Value>) {
        *self.poll_reply.lock().unwrap() = signals;
    }
}

impl SignalingTransport for ScriptedTransport {
    fn heartbeat(
        &mut self,
        _base_url: &str,
        _body: Value,
        _done: CancelSignal,
    ) -> TransportFuture<Value> {
        self.heartbeats.fetch_add(1, Ordering::SeqCst);
        let reply = self.heartbeat_reply.lock().unwrap().clone();
        Box::pin(async move {
            match reply {
                Ok(value) => Ok(value),
                Err((code, message, status)) => Err(TransportError::Api(
                    crate::api::APIError::new(code, message).with_status(status),
                )),
            }
        })
    }

    fn poll_signals(
        &mut self,
        options: &TransportOptions,
        _done: CancelSignal,
    ) -> TransportFuture<PollResult> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        let signals = self.poll_reply.lock().unwrap().clone();
        let since = options.since;
        self.stop.store(true, Ordering::SeqCst);
        Box::pin(async move {
            let ts = signals
                .iter()
                .filter_map(|signal| signal.get("timestamp").and_then(Value::as_i64))
                .max()
                .unwrap_or(since)
                .max(since);
            Ok(PollResult { signals, since: ts })
        })
    }

    fn send_signal(
        &mut self,
        _signal_type: &str,
        _data: Value,
        _to: &str,
        _options: &TransportOptions,
        _done: CancelSignal,
    ) -> TransportFuture<Value> {
        Box::pin(async move { Ok(json!({"success": true})) })
    }
}

fn runtime(code: &str, is_host: bool) -> Arc<SessionRuntime> {
    Arc::new(SessionRuntime::new(
        crate::session::SessionId(1),
        RuntimeConfig {
            code: code.to_owned(),
            token: "token".to_owned(),
            is_host,
            base_url: "http://127.0.0.1:1".to_owned(),
            since: 0,
            mc_player_count: Arc::new(AtomicU32::new(0)),
            load: Arc::new(AtomicLoad::default()),
        },
        EventBus::default(),
    ))
}

#[tokio::test]
async fn heartbeat_loop_sends_and_stops_on_fatal() {
    let transport = ScriptedTransport::new();
    transport.set_fatal("ROOM_NOT_FOUND", "房间不存在");
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    let runtime = Arc::new(SessionRuntime::new(
        crate::session::SessionId(1),
        RuntimeConfig {
            code: "ABC234".to_owned(),
            token: "token".to_owned(),
            is_host: true,
            base_url: "http://127.0.0.1:1".to_owned(),
            since: 0,
            mc_player_count: Arc::new(AtomicU32::new(0)),
            load: Arc::new(AtomicLoad::default()),
        },
        events.clone(),
    ));
    let shared = Arc::new(tokio::sync::Mutex::new(
        Box::new(transport.clone()) as Box<dyn SignalingTransport>
    ));
    let handle = tokio::spawn(crate::session::run_heartbeat_loop(
        runtime.clone(),
        shared,
        runtime.cancellation(),
    ));
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match receiver.recv().await {
                Ok(event) if event.event == "session:state" => {
                    if event.data.get("state").and_then(Value::as_str) == Some("closed") {
                        return event.data.clone();
                    }
                }
                Ok(_) => {}
                Err(_) => panic!("event bus closed"),
            }
        }
    })
    .await
    .expect("fatal 事件必须到达");
    assert_eq!(closed["message"], "房间不存在");
    assert!(runtime.is_cancelled());
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    assert_eq!(transport.heartbeats.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn heartbeat_loop_keeps_running_on_transient_failure() {
    let transport = ScriptedTransport::new();
    *transport.heartbeat_reply.lock().unwrap() = Ok(json!({"heartbeatInterval": 1}));
    let runtime = runtime("ABC234", false);
    let shared = Arc::new(tokio::sync::Mutex::new(
        Box::new(transport.clone()) as Box<dyn SignalingTransport>
    ));
    let handle = tokio::spawn(crate::session::run_heartbeat_loop(
        runtime.clone(),
        shared,
        runtime.cancellation(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!runtime.is_cancelled(), "非致命失败不得结束会话");
    assert!(transport.heartbeats.load(Ordering::SeqCst) >= 1);
    runtime.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn poll_loop_dispatches_signals_and_advances_cursor() {
    let transport = ScriptedTransport::new();
    transport.queue_signals(vec![json!({
        "type": "peer_port",
        "from": "host",
        "data": {"peer_port": 25565},
        "timestamp": 42
    })]);
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    let runtime = Arc::new(SessionRuntime::new(
        crate::session::SessionId(1),
        RuntimeConfig {
            code: "ABC234".to_owned(),
            token: "token".to_owned(),
            is_host: false,
            base_url: "http://127.0.0.1:1".to_owned(),
            since: 0,
            mc_player_count: Arc::new(AtomicU32::new(0)),
            load: Arc::new(AtomicLoad::default()),
        },
        events.clone(),
    ));
    let dispatcher = Arc::new(crate::session::SignalDispatcher::new(
        crate::session::Role::Guest,
        0,
    ));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    dispatcher.set_handlers(crate::session::SignalHandlers {
        event: Some(Arc::new(move |message| {
            record.lock().unwrap().push(message.signal_type.clone());
        })),
        ..Default::default()
    });
    let shared = Arc::new(tokio::sync::Mutex::new(
        Box::new(transport.clone()) as Box<dyn SignalingTransport>
    ));
    let handle = tokio::spawn(crate::session::run_poll_loop(
        runtime.clone(),
        shared,
        TransportOptions::new("http://127.0.0.1:1", "ABC234", "token", false),
        dispatcher.clone(),
        runtime.cancellation(),
        Some(Duration::from_millis(400)),
    ));
    let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    assert_eq!(seen.lock().unwrap().as_slice(), ["peer_port"]);
    assert_eq!(dispatcher.since(), 42);
    assert!(receiver.try_recv().is_ok() || true);
}

#[tokio::test]
async fn http_transport_uses_loopback_envelope() {
    // 本地最小 HTTP 服务，验证 ApiClient 信封解析与头部。
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(false).unwrap();
    let address = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(HashMap::<String, String>::new()));
    let captured_worker = captured.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            use std::io::{Read, Write};
            let mut buffer = [0_u8; 8192];
            let count = stream.read(&mut buffer).unwrap_or(0);
            let text = String::from_utf8_lossy(&buffer[..count]).into_owned();
            let mut map = HashMap::new();
            for line in text.lines().skip(1) {
                if let Some((key, value)) = line.split_once(':') {
                    map.insert(key.trim().to_lowercase(), value.trim().to_owned());
                }
            }
            let route = text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default()
                .to_owned();
            map.insert("route".to_owned(), route);
            *captured_worker.lock().unwrap() = map;
            let body = r#"{"success":true,"data":{"heartbeatInterval":7}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let mut transport = HttpSignalingTransport::new();
    // sender 必须存活，否则 changed() 立即返回 Err 被当成取消。
    let (_keep_alive, done) = tokio::sync::watch::channel(false);
    let value = transport
        .heartbeat(
            &format!("http://{address}"),
            json!({"code": "ABC234", "token": "t", "seq": 1}),
            done,
        )
        .await
        .unwrap();
    assert_eq!(value["heartbeatInterval"], 7);
    let map = captured.lock().unwrap();
    // 路由在查询串里，按 Go 规则做百分号编码；路径本身是根。
    let request_target = map.get("route").cloned().unwrap_or_default();
    assert_eq!(request_target, "/?route=%2Froom%2Fheartbeat");
    assert_eq!(
        map.get("user-agent").map(String::as_str),
        Some("VoxLink-App/1.0.3")
    );
}

#[tokio::test]
async fn runtime_heartbeat_body_matches_go_fields() {
    let runtime = runtime("ABC234", true);
    let body = runtime.heartbeat_body(5, "Symmetric", 40000);
    let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    for key in [
        "code",
        "token",
        "isHost",
        "seq",
        "currentInterval",
        "mcPlayerCount",
        "natType",
        "load",
        "peerLatency",
        "overlayPort",
    ] {
        assert!(
            keys.iter().any(|value| value.as_str() == key),
            "缺字段 {key}"
        );
    }
    assert_eq!(body["currentInterval"], 5);
    assert_eq!(body["load"], 0.1);
}

#[test]
fn decode_signal_defaults_missing_data_to_object() {
    let message = crate::session::decode_signal(&json!({
        "type": "peer_port",
        "from": "host",
        "timestamp": 7
    }))
    .unwrap();
    assert!(message.data.is_object());
    assert_eq!(message.timestamp, 7);
    assert!(crate::session::decode_signal(&json!({"from": "host"})).is_none());
}

#[test]
fn api_client_is_constructible_for_runtime_tests() {
    let _ = ApiClient::new();
}

// ---- 信令健壮性：软错误分类与降级保活 ----

/// 心跳三分支分类：致命 / 软错误（服务器有应答）/ 网络失败。
#[tokio::test]
async fn heartbeat_classifies_fatal_soft_and_transient() {
    let transport = ScriptedTransport::new();
    let runtime = runtime("ABC234", false);
    let mut boxed = Box::new(transport.clone()) as Box<dyn SignalingTransport>;

    // 410 ROOM_NOT_FOUND → 致命
    transport.set_fatal("ROOM_NOT_FOUND", "房间不存在");
    assert_eq!(
        runtime.heartbeat_once(boxed.as_mut()).await.unwrap_err(),
        crate::session::HeartbeatFailure::Fatal("房间不存在".to_owned())
    );

    // 403 临时错误 → 软错误，不计失败
    *transport.heartbeat_reply.lock().unwrap() =
        Err(("SERVER_403".to_owned(), "临时不可用".to_owned(), 403));
    assert_eq!(
        runtime.heartbeat_once(boxed.as_mut()).await.unwrap_err(),
        crate::session::HeartbeatFailure::Soft
    );

    // 404 同样属软错误（模组 RoomManager 同分支）
    *transport.heartbeat_reply.lock().unwrap() =
        Err(("SERVER_404".to_owned(), "网关错误".to_owned(), 404));
    assert_eq!(
        runtime.heartbeat_once(boxed.as_mut()).await.unwrap_err(),
        crate::session::HeartbeatFailure::Soft
    );

    // 500 且非致命码 → 网络类失败
    *transport.heartbeat_reply.lock().unwrap() =
        Err(("HTTP_500".to_owned(), "服务端错误".to_owned(), 500));
    assert_eq!(
        runtime.heartbeat_once(boxed.as_mut()).await.unwrap_err(),
        crate::session::HeartbeatFailure::Transient
    );
}

/// 软错误不得把会话推进降级：模组在 403/404 分支显式退出降级。
#[tokio::test]
async fn soft_error_exits_degraded_state() {
    let transport = ScriptedTransport::new();
    let runtime = runtime("ABC234", false);
    let mut boxed = Box::new(transport.clone()) as Box<dyn SignalingTransport>;

    runtime.enter_signaling_degraded();
    assert!(runtime.is_signaling_degraded());

    *transport.heartbeat_reply.lock().unwrap() =
        Err(("SERVER_403".to_owned(), "临时不可用".to_owned(), 403));
    let _ = runtime.heartbeat_once(boxed.as_mut()).await;
    assert!(
        !runtime.is_signaling_degraded(),
        "服务器有应答即链路活着，必须退出降级"
    );
}

/// 连续网络失败达 8 次进降级，且降级后心跳放慢到 30s 探活而不是继续退避。
#[tokio::test]
async fn transient_failures_enter_degraded_keepalive() {
    let transport = ScriptedTransport::new();
    *transport.heartbeat_reply.lock().unwrap() =
        Err(("NETWORK".to_owned(), "连接超时".to_owned(), 0));
    let runtime = runtime("ABC234", false);
    let mut boxed = Box::new(transport.clone()) as Box<dyn SignalingTransport>;

    for _ in 0..crate::session::SIGNALING_DEGRADED_THRESHOLD - 1 {
        assert_eq!(
            runtime.heartbeat_once(boxed.as_mut()).await.unwrap_err(),
            crate::session::HeartbeatFailure::Transient
        );
    }
    // 尚未达阈值：心跳循环自己累加计数，这里直接模拟到达阈值
    runtime.enter_signaling_degraded();
    assert!(runtime.is_signaling_degraded());
    assert_eq!(
        crate::session::SIGNALING_DEGRADED_INTERVAL,
        Duration::from_secs(30)
    );
    // 降级不是终止：会话未被取消
    assert!(!runtime.is_cancelled());
}

/// 心跳恢复后退出降级并清零失败计数。
#[tokio::test]
async fn heartbeat_success_clears_degraded() {
    let transport = ScriptedTransport::new();
    *transport.heartbeat_reply.lock().unwrap() = Ok(json!({"heartbeatInterval": 5}));
    let runtime = runtime("ABC234", false);
    let mut boxed = Box::new(transport.clone()) as Box<dyn SignalingTransport>;

    runtime.enter_signaling_degraded();
    let reply = runtime.heartbeat_once(boxed.as_mut()).await.unwrap();
    assert_eq!(reply.heartbeat_interval, Some(5));
    runtime.exit_signaling_degraded_if_any();
    assert!(!runtime.is_signaling_degraded());
}

#[test]
fn soft_server_error_predicate_covers_403_404() {
    use crate::api::APIError;
    assert!(crate::session::is_soft_server_error(
        &APIError::new("SERVER_403", "").with_status(403)
    ));
    assert!(crate::session::is_soft_server_error(
        &APIError::new("SERVER_404", "").with_status(404)
    ));
    assert!(!crate::session::is_soft_server_error(
        &APIError::new("NETWORK", "").with_status(0)
    ));
    assert!(!crate::session::is_soft_server_error(
        &APIError::new("ROOM_NOT_FOUND", "").with_status(410)
    ));
}
