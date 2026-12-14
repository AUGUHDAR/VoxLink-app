use super::websocket::WsRequest;
use super::{
    websocket_url, HttpSignalingTransport, PollResult, SignalingTransport, TransportError,
    TransportOptions, WebSocketSignalingTransport, WS_BACKOFF_STEPS, WS_MAX_FRAME_BYTES,
};
use crate::api::{ApiClient, HTTP_USER_AGENT};
use axum::extract::ws::Message;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

fn running() -> (watch::Sender<bool>, watch::Receiver<bool>) {
    watch::channel(false)
}

fn stopped() -> watch::Receiver<bool> {
    let (_, receiver) = watch::channel(true);
    receiver
}

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}")
}

#[derive(Clone, Default)]
struct Calls {
    http: Arc<AtomicUsize>,
    ws: Arc<AtomicUsize>,
    connected: Arc<AtomicUsize>,
}

#[tokio::test]
async fn frame_id_is_optional_and_requests_start_at_one() {
    let missing: super::WsFrame = serde_json::from_value(json!({"success": true})).unwrap();
    assert_eq!(missing.id, None);
    let first = WsRequest::new("/room/heartbeat", json!({"seq": 1}));
    let second = WsRequest::new("/signal/poll", json!({"since": 0}));
    // 全进程发号器可被并行测试推进，只断言严格递增。
    assert!(first.id >= 1);
    assert_eq!(second.id, first.id + 1);
    assert_eq!(first.method, "POST");
    assert_eq!(second.route, "/signal/poll");
    assert_eq!(
        WS_BACKOFF_STEPS,
        [
            Duration::from_secs(10),
            Duration::from_secs(30),
            Duration::from_secs(60)
        ]
    );
    assert_eq!(WS_MAX_FRAME_BYTES, 1 << 20);
    for (input, expected) in [
        ("http://localhost:1234/base/", "ws://localhost:1234/ws"),
        ("https://localhost/base", "wss://localhost/ws"),
    ] {
        assert_eq!(websocket_url(input).unwrap(), expected);
    }
}

#[tokio::test]
async fn http_preserves_envelope_headers_and_payload() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/", post(heartbeat))
        .with_state(calls.clone());
    let base = serve(app).await;
    let mut transport = HttpSignalingTransport::new();
    let body = json!({"code": "AB12CD", "token": "token", "seq": 3});
    let response = transport.heartbeat(&base, body, running().1).await.unwrap();
    assert_eq!(response, json!({"heartbeatInterval": 5}));
    assert_eq!(calls.http.load(Ordering::SeqCst), 1);
}

async fn heartbeat(
    State(calls): State<Calls>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    calls.http.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        query.get("route").map(String::as_str),
        Some("/room/heartbeat")
    );
    assert_eq!(headers.get("user-agent").unwrap(), HTTP_USER_AGENT);
    assert_eq!(
        headers.get("x-voxlink-version").unwrap(),
        crate::APP_VERSION
    );
    assert_eq!(body["code"], "AB12CD");
    assert_eq!(body["token"], "token");
    assert_eq!(body["seq"], 3);
    Json(json!({"success": true, "data": {"heartbeatInterval": 5}}))
}

#[derive(Deserialize)]
struct PollQuery {
    route: String,
}

#[tokio::test]
async fn websocket_normal_response_and_missing_id_frame() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/ws", get(ws_normal))
        .with_state(calls.clone());
    let base = serve(app).await;
    let mut transport = WebSocketSignalingTransport::new(&base, ApiClient::new());
    let options = TransportOptions::new(&base, "AB12CD", "token", true);
    let result: PollResult = transport.poll_signals(&options, running().1).await.unwrap();
    assert_eq!(result.signals.len(), 1);
    assert_eq!(result.since, 42);
    assert_eq!(calls.ws.load(Ordering::SeqCst), 1);
    assert_eq!(calls.http.load(Ordering::SeqCst), 0);
    transport.shutdown().await;
}

async fn ws_normal(
    State(calls): State<Calls>,
    headers: HeaderMap,
    socket: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    assert_eq!(headers.get("user-agent").unwrap(), HTTP_USER_AGENT);
    assert_eq!(
        headers.get("x-voxlink-version").unwrap(),
        crate::APP_VERSION
    );
    calls.connected.fetch_add(1, Ordering::SeqCst);
    socket.on_upgrade(move |mut socket| async move {
        let request: WsRequest = serde_json::from_slice(&socket.recv().await.unwrap().unwrap().into_data()).unwrap();
        calls.ws.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.route, "/signal/poll");
        assert_eq!(request.method, "POST");
        assert_eq!(request.body["since"], 0);
        socket
            .send(Message::Text(json!({"success": true, "data": {"ts": 999}}).to_string().into()))
            .await
            .unwrap();
        socket
            .send(Message::Text(json!({"id": request.id, "success": true, "data": {"s": [{"id": "sig-1", "timestamp": 42}], "ts": 42}}).to_string().into()))
            .await
            .unwrap();
        let _ = socket.recv().await;
    })
}

#[tokio::test]
async fn empty_push_without_signals_does_not_advance_since() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/ws", get(ws_empty_push))
        .with_state(calls.clone());
    let base = serve(app).await;
    let mut transport = WebSocketSignalingTransport::new(&base, ApiClient::new());
    let options = TransportOptions::new(&base, "AB12CD", "token", false);
    let result = transport.poll_signals(&options, running().1).await.unwrap();
    assert!(result.signals.is_empty());
    assert_eq!(result.since, 0);
    transport.shutdown().await;
}

async fn ws_empty_push(
    State(calls): State<Calls>,
    socket: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    calls.connected.fetch_add(1, Ordering::SeqCst);
    socket.on_upgrade(move |mut socket| async move {
        let request: WsRequest =
            serde_json::from_slice(&socket.recv().await.unwrap().unwrap().into_data()).unwrap();
        socket
            .send(Message::Text(
                json!({"id": 0, "push": "lobby", "success": true, "data": {"ts": 9999}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        socket
            .send(Message::Text(
                json!({"id": request.id, "success": true, "data": {"s": [], "ts": 0}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let _ = socket.recv().await;
    })
}

#[tokio::test]
async fn websocket_failure_falls_back_to_http() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/", post(http_poll))
        .with_state(calls.clone());
    let base = serve(app).await;
    let mut transport = WebSocketSignalingTransport::new(&base, ApiClient::new());
    let options = TransportOptions::new(&base, "AB12CD", "token", false);
    let result = transport.poll_signals(&options, running().1).await.unwrap();
    assert_eq!(result.signals.len(), 1);
    assert_eq!(result.since, 7);
    assert_eq!(calls.http.load(Ordering::SeqCst), 1);
    assert_eq!(transport.retry_delay(), Duration::from_secs(10));
    transport.shutdown().await;
}

async fn http_poll(
    State(calls): State<Calls>,
    Query(PollQuery { route }): Query<PollQuery>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    calls.http.fetch_add(1, Ordering::SeqCst);
    assert_eq!(route, "/signal/poll");
    assert_eq!(
        body,
        json!({"code": "AB12CD", "token": "token", "isHost": false, "since": 0})
    );
    Json(json!({"success": true, "data": {"s": [{"id": "http-signal", "timestamp": 7}], "ts": 7}}))
}

#[tokio::test]
async fn shutdown_interrupts_pending_websocket_request() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/ws", get(ws_silent))
        .with_state(calls.clone());
    let base = serve(app).await;
    let transport = WebSocketSignalingTransport::new(&base, ApiClient::new());
    let options = TransportOptions::new(&base, "AB12CD", "token", true);
    let (sender, receiver) = watch::channel(false);
    let task_transport = transport.clone();
    let task = tokio::spawn(async move {
        let mut task_transport = task_transport;
        task_transport.poll_signals(&options, receiver).await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.connected.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sender.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, Err(TransportError::Cancelled));
    transport.shutdown().await;
}

async fn ws_silent(
    State(calls): State<Calls>,
    socket: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    calls.connected.fetch_add(1, Ordering::SeqCst);
    socket.on_upgrade(|mut socket| async move {
        let _ = socket.recv().await;
        std::future::pending::<()>().await;
        let _ = socket;
    })
}

#[tokio::test]
async fn already_stopped_transport_returns_cancelled() {
    let mut transport = HttpSignalingTransport::new();
    let result = transport
        .heartbeat("http://127.0.0.1:1", json!({}), stopped())
        .await;
    assert_eq!(result, Err(TransportError::Cancelled));
}

#[tokio::test]
async fn oversized_websocket_frame_is_rejected_without_http() {
    let calls = Calls::default();
    let app = Router::new()
        .route("/ws", get(ws_oversized))
        .with_state(calls.clone());
    let base = serve(app).await;
    let mut transport = WebSocketSignalingTransport::new(&base, ApiClient::new());
    let options = TransportOptions::new(&base, "AB12CD", "token", true);
    let result = transport.poll_signals(&options, running().1).await;
    assert_eq!(result.unwrap_err(), TransportError::Unavailable);
    assert_eq!(calls.http.load(Ordering::SeqCst), 0);
    transport.shutdown().await;
}

async fn ws_oversized(
    State(calls): State<Calls>,
    socket: axum::extract::ws::WebSocketUpgrade,
) -> impl IntoResponse {
    calls.connected.fetch_add(1, Ordering::SeqCst);
    socket.on_upgrade(move |mut socket| async move {
        let request: WsRequest =
            serde_json::from_slice(&socket.recv().await.unwrap().unwrap().into_data()).unwrap();
        let _ = socket
            .send(Message::Text("x".repeat(WS_MAX_FRAME_BYTES + 1).into()))
            .await;
        let _ = socket
            .send(Message::Text(
                json!({"id": request.id, "success": true, "data": {}})
                    .to_string()
                    .into(),
            ))
            .await;
        let _ = socket.recv().await;
    })
}

#[allow(dead_code)]
fn _status_is_available() -> StatusCode {
    StatusCode::OK
}
