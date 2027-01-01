//! turn_flow / turn_bg 行为用例（全部本机回环，不访问公网）：
//! alloc 成功/失败、refresh、channel bind、超时、epoch 失效丢弃。

// 回环用例按模块设计跨 await 持有串行锁，避免真实 socket 用例互相抢端口。
#![allow(clippy::await_holding_lock)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::net::UdpSocket;

use super::*;
use crate::protocol::std_turn::{std_turn_refresh_quiet, StdTurnSession};
use crate::protocol::turn::{
    parse_message, MessageBuilder, ATTR_LIFETIME, ATTR_NONCE, ATTR_REALM, ATTR_USERNAME,
    ATTR_XOR_RELAYED_ADDRESS, DEFAULT_LIFETIME, MT_ALLOCATE_ERROR, MT_ALLOCATE_REQUEST,
    MT_ALLOCATE_SUCCESS, MT_CHANNEL_BIND_REQUEST, MT_CHANNEL_BIND_SUCCESS,
    MT_CREATE_PERMISSION_REQUEST, MT_CREATE_PERMISSION_SUCCESS, MT_REFRESH_REQUEST,
};
use crate::protocol::turn_client::{
    TurnAllocation, TurnNodeInfo, TurnSession, TURN_ROLE_HOST, TURN_TYPE_BIND,
    TURN_TYPE_BIND_RESULT, TURN_TYPE_KEEPALIVE, TURN_TYPE_UNBIND,
};

// ---- 测试主机 ----

#[derive(Default)]
struct Recorded {
    logs: Vec<String>,
    signals: Vec<(String, String, Value)>,
    states: Vec<(String, String, String, String)>,
    failures: Vec<(String, String)>,
    bridges: usize,
    catch_ups: usize,
}

struct TestBridge;

impl BridgeHandle for TestBridge {
    fn stop(&self) {}
}

struct TestHost {
    api: Arc<ApiClient>,
    base_url: String,
    host_port: i32,
    client_id: String,
    session_token: String,
    room_code: String,
    is_host: AtomicBool,
    session_present: AtomicBool,
    signal_unhealthy: AtomicBool,
    direct_won: AtomicBool,
    direct_confirmed: AtomicBool,
    my_mapped: Mutex<Option<SocketAddr>>,
    peer_mapped: Mutex<Option<SocketAddr>>,
    punch: Mutex<Option<PunchFn>>,
    rec: Mutex<Recorded>,
}

impl TestHost {
    fn new(base_url: String) -> Arc<Self> {
        Arc::new(Self {
            api: Arc::new(ApiClient::new()),
            base_url,
            host_port: 25565,
            client_id: "cid-1".to_owned(),
            session_token: "session-token".to_owned(),
            room_code: "AB12CD".to_owned(),
            is_host: AtomicBool::new(false),
            session_present: AtomicBool::new(true),
            signal_unhealthy: AtomicBool::new(false),
            direct_won: AtomicBool::new(false),
            direct_confirmed: AtomicBool::new(false),
            my_mapped: Mutex::new(None),
            peer_mapped: Mutex::new(None),
            punch: Mutex::new(None),
            rec: Mutex::new(Recorded::default()),
        })
    }

    fn set_host(&self, value: bool) {
        self.is_host.store(value, SeqCst);
    }

    fn set_session_present(&self, value: bool) {
        self.session_present.store(value, SeqCst);
    }

    fn set_signal_unhealthy(&self, value: bool) {
        self.signal_unhealthy.store(value, SeqCst);
    }

    fn set_direct_won(&self, value: bool) {
        self.direct_won.store(value, SeqCst);
    }

    fn set_direct_confirmed(&self, value: bool) {
        self.direct_confirmed.store(value, SeqCst);
    }

    fn set_my_mapped(&self, value: Option<SocketAddr>) {
        *self.my_mapped.lock().unwrap() = value;
    }

    fn set_peer_mapped(&self, value: Option<SocketAddr>) {
        *self.peer_mapped.lock().unwrap() = value;
    }

    fn set_punch(&self, value: PunchFn) {
        *self.punch.lock().unwrap() = Some(value);
    }

    fn logs(&self) -> Vec<String> {
        self.rec.lock().unwrap().logs.clone()
    }

    fn signals(&self) -> Vec<(String, String, Value)> {
        self.rec.lock().unwrap().signals.clone()
    }

    fn signal(&self, kind: &str) -> Option<Value> {
        self.signals()
            .into_iter()
            .find(|(name, _, _)| name == kind)
            .map(|(_, _, data)| data)
    }

    fn signal_count(&self, kind: &str) -> usize {
        self.signals()
            .iter()
            .filter(|(name, _, _)| name == kind)
            .count()
    }

    fn failures(&self) -> Vec<(String, String)> {
        self.rec.lock().unwrap().failures.clone()
    }

    fn bridge_count(&self) -> usize {
        self.rec.lock().unwrap().bridges
    }

    fn catch_ups(&self) -> usize {
        self.rec.lock().unwrap().catch_ups
    }

    fn states(&self) -> Vec<(String, String, String, String)> {
        self.rec.lock().unwrap().states.clone()
    }

    fn log_contains(&self, needle: &str) -> bool {
        self.logs().iter().any(|line| line.contains(needle))
    }
}

impl TurnHost for TestHost {
    fn net_log(&self, _level: &str, msg: &str) {
        self.rec.lock().unwrap().logs.push(msg.to_owned());
    }

    fn notify_state(&self, phase: &str, status: &str, address: &str, reason: &str) {
        self.rec.lock().unwrap().states.push((
            phase.to_owned(),
            status.to_owned(),
            address.to_owned(),
            reason.to_owned(),
        ));
    }

    fn send_signal(&self, kind: &str, to: &str, data: Value) -> bool {
        self.rec
            .lock()
            .unwrap()
            .signals
            .push((kind.to_owned(), to.to_owned(), data));
        true
    }

    fn api(&self) -> Option<Arc<ApiClient>> {
        Some(self.api.clone())
    }

    fn base_url(&self) -> String {
        self.base_url.clone()
    }

    fn is_host(&self) -> bool {
        self.is_host.load(SeqCst)
    }

    fn session_present(&self) -> bool {
        self.session_present.load(SeqCst)
    }

    fn host_port(&self) -> i32 {
        self.host_port
    }

    fn client_id(&self) -> String {
        self.client_id.clone()
    }

    fn room_code(&self) -> String {
        self.room_code.clone()
    }

    fn session_token(&self) -> String {
        self.session_token.clone()
    }

    fn signal_unhealthy(&self) -> bool {
        self.signal_unhealthy.load(SeqCst)
    }

    fn request_signal_catch_up(&self) {
        self.rec.lock().unwrap().catch_ups += 1;
    }

    fn p2p_peer_connected(&self) -> bool {
        self.direct_won.load(SeqCst)
    }

    fn p2p_peer_confirmed(&self, _from: &str) -> bool {
        self.direct_confirmed.load(SeqCst)
    }

    fn start_host_lazy_bridge(&self, _transport: Arc<RudpConn>, _host_port: i32) {}

    fn start_guest_bridge(
        &self,
        _transport: Arc<RudpConn>,
        _down: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<GuestBridge, String> {
        self.rec.lock().unwrap().bridges += 1;
        Ok(GuestBridge {
            address: "127.0.0.1:51234".to_owned(),
            handle: Arc::new(TestBridge),
        })
    }

    fn relay_fail_or_auto(&self, key: &str, text: &str) {
        self.rec
            .lock()
            .unwrap()
            .failures
            .push((key.to_owned(), text.to_owned()));
    }

    fn auto_relay_failover_or_end(&self, key: &str, text: &str) {
        self.rec
            .lock()
            .unwrap()
            .failures
            .push((key.to_owned(), text.to_owned()));
    }

    fn my_mapped(&self) -> Option<SocketAddr> {
        *self.my_mapped.lock().unwrap()
    }

    fn peer_mapped(&self) -> Option<SocketAddr> {
        *self.peer_mapped.lock().unwrap()
    }

    fn punch(&self) -> Option<PunchFn> {
        self.punch.lock().unwrap().clone()
    }
}

// ---- 假 HTTP 信令 ----

struct FakeApiConfig {
    allow_list: bool,
    allow_allocate: bool,
    std_turn_port: i32,
    relay_host: String,
    relay_port: i32,
    requests: Option<Arc<Mutex<Vec<(String, Value)>>>>,
}

async fn spawn_fake_api(config: FakeApiConfig) -> String {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use axum::response::Response;

    let allow_list = config.allow_list;
    let allow_allocate = config.allow_allocate;
    let std_turn_port = config.std_turn_port;
    let relay_host = config.relay_host;
    let relay_port = config.relay_port;
    let requests = config.requests;

    let handler = move |request: Request<Body>| async move {
        let route = request
            .uri()
            .query()
            .unwrap_or_default()
            .split('&')
            .find_map(|pair| pair.strip_prefix("route="))
            .unwrap_or_default()
            .replace("%2F", "/")
            .to_owned();
        let bytes = to_bytes(request.into_body(), 64 * 1024)
            .await
            .unwrap_or_default();
        if let Some(requests) = requests.as_ref() {
            let payload = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            requests.lock().unwrap().push((route.clone(), payload));
        }
        let body = match route.as_str() {
            "/relay/list" if allow_list => json!({
                "success": true,
                "data": { "nodes": [{
                    "id": "node-1",
                    "name": "node-1",
                    "host": "127.0.0.1",
                    "port": if std_turn_port > 0 { std_turn_port } else { relay_port },
                    "stdTurnPort": std_turn_port,
                    "sessions": 0,
                    "maxSessions": 10
                }]}
            }),
            "/relay/allocate" if allow_allocate => json!({
                "success": true,
                "data": {
                    "sessionId": "00112233445566778899aabbccddeeff",
                    "host": relay_host,
                    "port": relay_port,
                    "hostTicket": "host-ticket",
                    "guestTicket": "guest-ticket",
                    "expire": 600
                }
            }),
            "/relay/release" => json!({ "success": true, "data": {} }),
            "/relay/stdturn/cred" if allow_allocate => json!({
                "success": true,
                "data": {
                    "host": "127.0.0.1",
                    "port": if std_turn_port > 0 { std_turn_port } else { relay_port },
                    "username": "1789000000:alice",
                    "password": "s3cr3t",
                    "expire": 600
                }
            }),
            _ => json!({
                "success": false,
                "error": "NODE_OFFLINE",
                "message": "标准 TURN 节点未启用"
            }),
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().route("/", axum::routing::any(handler));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

// ---- 假 TURN v1 节点 ----

#[derive(Default)]
struct NodeRecord {
    binds: usize,
    keepalives: usize,
    unbinds: usize,
}

struct FakeTurnNode {
    addr: SocketAddr,
    rec: Arc<Mutex<NodeRecord>>,
}

async fn spawn_fake_turn_node(bind_code: u8) -> FakeTurnNode {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = socket.local_addr().unwrap();
    let rec = Arc::new(Mutex::new(NodeRecord::default()));
    let recorder = rec.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                return;
            };
            if n < 4 || buf[0] != 0x56 || buf[1] != 0x4C {
                continue;
            }
            match buf[3] {
                TURN_TYPE_BIND => {
                    recorder.lock().unwrap().binds += 1;
                    let mut reply = vec![0u8; 22];
                    crate::protocol::turn_client::turn_pack_header(
                        &mut reply,
                        TURN_TYPE_BIND_RESULT,
                    );
                    reply[4..20].copy_from_slice(&buf[4..20]);
                    reply[20] = buf[20];
                    reply[21] = bind_code;
                    let _ = socket.send_to(&reply, from).await;
                }
                TURN_TYPE_KEEPALIVE => recorder.lock().unwrap().keepalives += 1,
                TURN_TYPE_UNBIND => recorder.lock().unwrap().unbinds += 1,
                _ => {}
            }
        }
    });
    FakeTurnNode { addr, rec }
}

// ---- 假标准 TURN 节点 ----

#[derive(Default)]
struct StdNodeRecord {
    challenge: usize,
    allocate: usize,
    permissions: usize,
    channel_binds: usize,
    refreshes: usize,
    last_refresh_lifetime: Option<u32>,
}

async fn spawn_std_turn_node(chan_ok: bool) -> (SocketAddr, Arc<Mutex<StdNodeRecord>>) {
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = socket.local_addr().unwrap();
    let rec = Arc::new(Mutex::new(StdNodeRecord::default()));
    let recorder = rec.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                return;
            };
            let Some(message) = parse_message(&buf[..n]) else {
                continue;
            };
            match message.message_type {
                MT_ALLOCATE_REQUEST => {
                    if message.attr(ATTR_USERNAME).is_none() {
                        recorder.lock().unwrap().challenge += 1;
                        let mut reply = MessageBuilder::with_transaction_id(
                            MT_ALLOCATE_ERROR,
                            message.transaction_id,
                        );
                        reply.put(0x0009, &[0, 0, 4, 1, b'4', b'0', b'1']);
                        reply.put_str(ATTR_REALM, "voxlink");
                        reply.put_str(ATTR_NONCE, "nonce-1");
                        let _ = socket.send_to(&reply.build(None), from).await;
                        continue;
                    }
                    recorder.lock().unwrap().allocate += 1;
                    let mut reply = MessageBuilder::with_transaction_id(
                        MT_ALLOCATE_SUCCESS,
                        message.transaction_id,
                    );
                    reply.put_xor_address(
                        ATTR_XOR_RELAYED_ADDRESS,
                        "198.51.100.7:40000".parse().unwrap(),
                    );
                    reply.put_u32(ATTR_LIFETIME, DEFAULT_LIFETIME);
                    let _ = socket.send_to(&reply.build(None), from).await;
                }
                MT_CREATE_PERMISSION_REQUEST => {
                    recorder.lock().unwrap().permissions += 1;
                    let reply = MessageBuilder::with_transaction_id(
                        MT_CREATE_PERMISSION_SUCCESS,
                        message.transaction_id,
                    );
                    let _ = socket.send_to(&reply.build(None), from).await;
                }
                MT_CHANNEL_BIND_REQUEST => {
                    recorder.lock().unwrap().channel_binds += 1;
                    let reply = MessageBuilder::with_transaction_id(
                        if chan_ok {
                            MT_CHANNEL_BIND_SUCCESS
                        } else {
                            crate::protocol::turn::MT_CHANNEL_BIND_ERROR
                        },
                        message.transaction_id,
                    );
                    let _ = socket.send_to(&reply.build(None), from).await;
                }
                MT_REFRESH_REQUEST => {
                    let mut record = recorder.lock().unwrap();
                    record.refreshes += 1;
                    record.last_refresh_lifetime = message
                        .attr(ATTR_LIFETIME)
                        .map(|value| u32::from_be_bytes([value[0], value[1], value[2], value[3]]));
                }
                _ => {}
            }
        }
    });
    (addr, rec)
}

// ---- 用例脚手架 ----

fn fast_knobs() -> TurnKnobs {
    let mut knobs = TurnKnobs::default();
    // 用例只改速度不改语义
    knobs.probe_nodes = false;
    knobs.bind_rounds = 1;
    knobs.ready_resend_delay = Duration::from_millis(60);
    knobs.ready_timeout = Duration::from_millis(80);
    knobs.ready_first_check = Duration::from_millis(40);
    knobs.ready_degraded_extend = Duration::from_millis(40);
    knobs.total_budget = Duration::from_secs(30);
    knobs.bg_monitor_period = Duration::from_millis(20);
    knobs.switch_watch_period = Duration::from_millis(10);
    knobs
}

fn orchestrator_with(host: Arc<TestHost>) -> TurnOrchestrator {
    let knobs = fast_knobs();
    TurnOrchestrator::with_knobs(host, Arc::new(knobs))
}

async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cond(), "条件未按时满足");
}

async fn install_session(orchestrator: &TurnOrchestrator, role: u8) {
    let alloc = TurnAllocation {
        session_id_hex: "00112233445566778899aabbccddeeff".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: 9,
        host_ticket: "host-ticket".to_owned(),
        guest_ticket: "guest-ticket".to_owned(),
        expire_sec: 600,
    };
    let session = TurnSession::new(&alloc, role, "host-ticket").await;
    orchestrator.lock().session = Some(session);
}

// ---- 常量与口径 ----

#[test]
fn constants_match_go_values() {
    assert_eq!(TURN_READY_FIRST_CHECK, Duration::from_secs(10));
    assert_eq!(TURN_READY_BASE_WAIT, Duration::from_secs(30));
    assert_eq!(TURN_READY_DEGRADED_EXTEND, Duration::from_secs(20));
    assert_eq!(TURN_READY_MAX_ROUND, 3);
    assert_eq!(TURN_READY_TIMEOUT, Duration::from_secs(20));
    assert_eq!(TURN_TOTAL_BUDGET, Duration::from_secs(35));
    assert_eq!(TURN_READY_RESEND_DELAY, Duration::from_secs(4));
    assert_eq!(STD_TURN_KEEPALIVE_EVERY, Duration::from_secs(240));
    assert_eq!(STD_TURN_OP_TIMEOUT_MS, 8000);
    assert_eq!(STD_TURN_CHANNEL, 0x4000);
    assert_eq!(PHASE_TURN, "turn");
    assert_eq!(KEY_AUTO_TURN_FAILED, "voxlink.turn.failed");
}

#[test]
fn host_capability_rules_match_negotiator() {
    assert!(host_is_legacy(None));
    assert!(!host_supports_std_turn(None));

    let legacy = json!({"hostProtocolVersion": 0, "hostCapabilities": ["stdTurnV1"]});
    assert!(host_is_legacy(Some(&legacy)));
    assert!(!host_supports_std_turn(Some(&legacy)));

    let empty = json!({"hostProtocolVersion": 3, "hostCapabilities": []});
    assert!(host_is_legacy(Some(&empty)));
    assert!(!host_supports_std_turn(Some(&empty)));

    let modern =
        json!({"hostProtocolVersion": 7, "hostCapabilities": ["punchAuthV1", "stdTurnV1"]});
    assert!(!host_is_legacy(Some(&modern)));
    assert!(host_supports_std_turn(Some(&modern)));
    assert!(host_supports_cap(Some(&modern), "punchAuthV1"));
    assert!(!host_supports_cap(Some(&modern), "relayMuxV1"));

    assert!(peer_data_is_legacy(None));
    assert!(peer_data_is_legacy(Some(
        &json!({"clientProtocolVersion": 0, "clientCapabilities": ["stdTurnV1"]})
    )));
    assert!(peer_data_is_legacy(Some(
        &json!({"clientProtocolVersion": 7, "clientCapabilities": []})
    )));
    let peer = json!({"clientProtocolVersion": 7, "clientCapabilities": ["stdTurnV1"]});
    assert!(!peer_data_is_legacy(Some(&peer)));
    assert!(peer_caps_contain(&peer, "stdTurnV1"));
    assert!(peer_caps_legacy(&[], 7));
    assert!(peer_caps_legacy(&["a".to_owned()], 0));
    assert!(!peer_caps_legacy(&["a".to_owned()], 7));
}

#[test]
fn signal_field_helpers_match_go() {
    let data = json!({"s": "text", "i": 7, "l": 99, "b": true, "f": 1.9});
    assert_eq!(turn_sig_str(&data, "s"), "text");
    assert_eq!(turn_sig_str(&data, "missing"), "");
    assert_eq!(turn_sig_int(&data, "i"), 7);
    assert_eq!(turn_sig_int(&data, "f"), 1);
    assert_eq!(turn_sig_int(&data, "missing"), 0);
    assert_eq!(turn_sig_int64(&data, "l"), 99);
    assert!(turn_sig_bool(&data, "b"));
    assert!(!turn_sig_bool(&data, "missing"));
}

// ---- alloc 成功 / BIND / turn_alloc ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn use_turn_relay_passes_bound_session_identity() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let node = spawn_fake_turn_node(0).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: Some(requests.clone()),
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.use_turn_relay().expect("应启动 TURN");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline
        && !requests
            .lock()
            .unwrap()
            .iter()
            .any(|(route, _)| route == "/relay/allocate")
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let allocate = requests
        .lock()
        .unwrap()
        .iter()
        .find(|(route, _)| route == "/relay/allocate")
        .map(|(_, body)| body.clone())
        .expect("必须申请 TURN");
    assert_eq!(allocate["roomCode"], "AB12CD");
    assert_eq!(allocate["clientId"], "cid-1");
    assert_eq!(allocate["token"], "session-token");
    orchestrator.teardown_turn(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_guest_flow_allocates_binds_and_sends_turn_alloc() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let node = spawn_fake_turn_node(0).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());

    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            Some(json!({
                "hostProtocolVersion": 7,
                "hostCapabilities": ["punchAuthV1"]
            })),
        )
        .await;

    let alloc = host.signal("turn_alloc").expect("必须发 turn_alloc");
    assert_eq!(alloc["sessionId"], "00112233445566778899aabbccddeeff");
    assert_eq!(alloc["host"], node.addr.ip().to_string());
    assert_eq!(alloc["port"], i32::from(node.addr.port()));
    assert_eq!(alloc["ticket"], "host-ticket");
    assert_eq!(alloc["expire"], 600);
    assert_eq!(alloc["clientId"], "cid-1");
    assert_eq!(alloc["punchAuth"], true);
    assert!(node.rec.lock().unwrap().binds >= 1, "必须发出 BIND");
    assert!(orchestrator.turn_active(), "会话应已登记");
    assert!(orchestrator.turn_still_in_flight());
    assert!(orchestrator.lock().transport.is_some());
    assert_eq!(orchestrator.lock().peer_id, "host");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_teardown_releases_allocation() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let node = spawn_fake_turn_node(0).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: Some(requests.clone()),
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());
    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;
    assert!(orchestrator.turn_active());
    orchestrator.teardown_turn(false);
    wait_until(Duration::from_secs(3), || {
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|(route, _)| route == "/relay/release")
    })
    .await;
    let release = requests
        .lock()
        .unwrap()
        .iter()
        .find(|(route, _)| route == "/relay/release")
        .map(|(_, body)| body.clone())
        .expect("拆除必须释放会话");
    assert_eq!(release["sessionId"], "00112233445566778899aabbccddeeff");
    assert_eq!(release["token"], "session-token");
    assert_eq!(release["clientId"], "cid-1");
    assert!(node.rec.lock().unwrap().unbinds >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_teardown_sends_lifetime_zero() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 800;
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));
    orchestrator
        .std_turn_guest_flow(
            node_info(node_addr),
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
        )
        .await;
    orchestrator.guest_on_std_turn_ready(&json!({
        "stdTurn": true,
        "relayHost": "127.0.0.1",
        "relayPort": i32::from(node_addr.port()),
        "clientId": "host-cid",
    }));
    wait_until(Duration::from_secs(5), || host.bridge_count() == 1).await;
    assert!(orchestrator.lock().std_session.is_some());
    orchestrator.teardown_turn(false);
    wait_until(Duration::from_secs(3), || {
        record.lock().unwrap().last_refresh_lifetime == Some(0)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_guest_flow_tolerates_role_conflict() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    // code=4（ROLE_CONFLICT）必须被容忍为成功
    let node = spawn_fake_turn_node(4).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());

    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;

    assert!(host.signal("turn_alloc").is_some());
    assert!(host.log_contains("ROLE_CONFLICT 容忍"));
    assert!(orchestrator.turn_active());
}

// ---- alloc 失败 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_guest_flow_fails_when_node_list_empty() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: false,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());

    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;

    assert!(host.signal("turn_alloc").is_none());
    assert!(host.log_contains("TURN 节点列表获取失败"));
    let failures = host.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, KEY_AUTO_TURN_FAILED);
    assert!(!orchestrator.turn_active());
    assert!(!orchestrator.turn_still_in_flight());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_guest_flow_fails_when_allocate_rejected() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: false,
        std_turn_port: 0,
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());

    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;

    assert!(host.log_contains("TURN allocate 失败"));
    assert!(host.signal("turn_alloc").is_none());
    assert_eq!(host.failures().len(), 1);
    assert!(!orchestrator.turn_active());
}

// ---- BIND 超时 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bind_timeout_tears_down_without_alloc_signal() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    // 节点不响应 BIND：4.6s 单轮超时 → TCP 兜底失败 → 拆除
    let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let silent_addr = silent.local_addr().unwrap();
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: silent_addr.ip().to_string(),
        relay_port: i32::from(silent_addr.port()),
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());

    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;

    assert!(
        host.signal("turn_alloc").is_none(),
        "bind 失败不得发 turn_alloc"
    );
    assert!(host.log_contains("TURN bind 失败"));
    assert!(!orchestrator.turn_active());
    assert!(!orchestrator.turn_still_in_flight());
    assert_eq!(host.failures().len(), 1);
    drop(silent);
}

// ---- epoch 屏障 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epoch_barrier_discards_late_write_back() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host);

    orchestrator.lock().in_flight = true;
    let epoch = orchestrator.turn_epoch_now();
    assert!(orchestrator.turn_write_back_allowed(epoch, true));

    // 拆一次：纪元 +1，旧链写回必须被拒
    orchestrator.teardown_turn(false);
    assert_ne!(orchestrator.turn_epoch_now(), epoch);
    assert!(!orchestrator.turn_write_back_allowed(epoch, true));
    assert!(!orchestrator.turn_write_back_allowed(epoch, false));

    // 新纪元放行
    orchestrator.lock().in_flight = true;
    let fresh = orchestrator.turn_epoch_now();
    assert!(orchestrator.turn_write_back_allowed(fresh, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn epoch_barrier_requires_in_flight_when_requested() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host);
    orchestrator.lock().in_flight = false;
    let epoch = orchestrator.turn_epoch_now();
    assert!(orchestrator.turn_write_back_allowed(epoch, false));
    assert!(!orchestrator.turn_write_back_allowed(epoch, true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_back_rejected_without_session() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_session_present(false);
    let wrapper = NoSessionHost { inner };
    let orchestrator = TurnOrchestrator::with_knobs(Arc::new(wrapper), Arc::new(fast_knobs()));
    orchestrator.lock().in_flight = true;
    let epoch = orchestrator.turn_epoch_now();
    assert!(!orchestrator.turn_write_back_allowed(epoch, true));
    assert!(!orchestrator.turn_write_back_allowed(epoch, false));
}

// ---- guest turn_ready 应用 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guest_applies_turn_ready_once_and_bridges() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let node = spawn_fake_turn_node(0).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let orchestrator = orchestrator_with(host.clone());
    orchestrator
        .turn_guest_flow(
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
            None,
        )
        .await;
    assert!(orchestrator.turn_still_in_flight());

    orchestrator.guest_on_turn_ready(&json!({}));
    assert!(!orchestrator.turn_still_in_flight(), "应用就绪后清在途");
    assert!(orchestrator.p2p_guest_done());
    assert_eq!(host.bridge_count(), 1);
    assert!(host.states().iter().any(|(phase, status, address, _)| {
        phase == PHASE_TURN && status == STATUS_SUCCESS && address == "127.0.0.1:51234"
    }));
    assert!(orchestrator.lock().bridge.is_some());
    assert!(orchestrator.bg_monitor_armed(), "桥建好须挂后台监视器");

    // 重复 turn_ready 不得二次建桥
    orchestrator.guest_on_turn_ready(&json!({}));
    assert_eq!(host.bridge_count(), 1);
}

// ---- 标准 TURN ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_guest_flow_allocates_and_signals() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 600;
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));

    orchestrator
        .std_turn_guest_flow(
            node_info(node_addr),
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
        )
        .await;

    let alloc = host.signal("turn_alloc").expect("必须发标准 turn_alloc");
    assert_eq!(alloc["stdTurn"], true);
    assert_eq!(alloc["relayHost"], "198.51.100.7");
    assert_eq!(alloc["relayPort"], 40000);
    assert_eq!(alloc["nodeId"], "node-1");
    assert_eq!(alloc["clientId"], "cid-1");
    assert!(record.lock().unwrap().challenge >= 1, "必须先探 401");
    assert_eq!(record.lock().unwrap().allocate, 1);
    assert!(orchestrator.turn_active());
}

fn node_info(addr: SocketAddr) -> TurnNodeInfo {
    TurnNodeInfo {
        id: "node-1".to_owned(),
        name: "node-1".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: i32::from(addr.port()),
        std_turn_port: i32::from(addr.port()),
        sessions: 0,
        max_sessions: 10,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_guest_ready_runs_channel_bind_then_bridges() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 800;
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));

    orchestrator
        .std_turn_guest_flow(
            node_info(node_addr),
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
        )
        .await;

    orchestrator.guest_on_std_turn_ready(&json!({
        "stdTurn": true,
        "relayHost": "127.0.0.1",
        "relayPort": i32::from(node_addr.port()),
        "clientId": "host-cid",
    }));

    wait_until(Duration::from_secs(5), || host.bridge_count() == 1).await;
    assert_eq!(record.lock().unwrap().permissions, 1, "必须先建权限");
    assert_eq!(record.lock().unwrap().channel_binds, 1, "然后绑通道");
    assert!(orchestrator.p2p_guest_done());
    assert!(orchestrator.lock().std_session.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_channel_bind_failure_tears_down() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(false).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 500;
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));

    orchestrator
        .std_turn_guest_flow(
            node_info(node_addr),
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
        )
        .await;
    orchestrator.guest_on_std_turn_ready(&json!({
        "stdTurn": true,
        "relayHost": "127.0.0.1",
        "relayPort": i32::from(node_addr.port()),
    }));

    wait_until(Duration::from_secs(5), || {
        !orchestrator.turn_active() && !host.failures().is_empty()
    })
    .await;
    assert!(host.log_contains("ChannelBind 失败"));
    assert_eq!(host.bridge_count(), 0);
    assert_eq!(record.lock().unwrap().channel_binds, 1);
    assert!(!orchestrator.p2p_guest_done());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_ready_with_bad_relay_address_tears_down() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, _record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let host = TestHost::new(base);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 500;
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));

    orchestrator
        .std_turn_guest_flow(
            node_info(node_addr),
            "AB12CD".to_owned(),
            "tok".to_owned(),
            "cid-1".to_owned(),
        )
        .await;
    // relayHost 不是 IP 字面量：必须拒绝而不是崩
    orchestrator.guest_on_std_turn_ready(&json!({
        "stdTurn": true,
        "relayHost": "evil.example.com",
        "relayPort": 40000,
    }));
    wait_until(Duration::from_secs(3), || !host.failures().is_empty()).await;
    assert!(host.log_contains("对端 relay 地址不可解析"));
    assert!(!orchestrator.turn_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_refresh_quiet_sends_lifetime() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let session = crate::protocol::std_turn::std_turn_allocate(
        "127.0.0.1",
        i32::from(node_addr.port()),
        "1789000000:alice",
        "s3cr3t",
        800,
    )
    .await
    .expect("假节点必须给出 relay");

    std_turn_refresh_quiet(&session, DEFAULT_LIFETIME);
    wait_until(Duration::from_secs(2), || {
        record.lock().unwrap().refreshes >= 1
    })
    .await;
    assert_eq!(
        record.lock().unwrap().last_refresh_lifetime,
        Some(DEFAULT_LIFETIME)
    );

    // Refresh(0) 拆除语义
    std_turn_refresh_quiet(&session, 0);
    wait_until(Duration::from_secs(2), || {
        record.lock().unwrap().refreshes >= 2
    })
    .await;
    assert_eq!(record.lock().unwrap().last_refresh_lifetime, Some(0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_turn_channel_bind_then_quiet_refresh() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let session: Arc<StdTurnSession> = crate::protocol::std_turn::std_turn_allocate(
        "127.0.0.1",
        i32::from(node_addr.port()),
        "1789000000:alice",
        "s3cr3t",
        800,
    )
    .await
    .expect("假节点必须给出 relay");

    let bound = crate::protocol::std_turn::std_turn_channel_bind(
        &session,
        "198.51.100.7:40000".parse().unwrap(),
        STD_TURN_CHANNEL,
        800,
    )
    .await;
    assert!(bound, "假节点必须接受 ChannelBind");
    assert_eq!(session.channel(), STD_TURN_CHANNEL);
    assert_eq!(
        session.peer_addr(),
        Some("198.51.100.7:40000".parse().unwrap())
    );

    // 保活 ChannelBind 重发：节点侧再看到一次
    let before = record.lock().unwrap().channel_binds;
    crate::protocol::std_turn::std_turn_channel_bind_quiet(&session);
    wait_until(Duration::from_secs(2), || {
        record.lock().unwrap().channel_binds > before
    })
    .await;
}

// ---- host 侧 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_on_turn_alloc_binds_and_resends_turn_ready() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let node = spawn_fake_turn_node(0).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: 0,
        relay_host: node.addr.ip().to_string(),
        relay_port: i32::from(node.addr.port()),
        requests: None,
    })
    .await;
    let inner = TestHost::new(base);
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());

    orchestrator.host_on_turn_alloc(
        "guest-1",
        &json!({
            "sessionId": "00112233445566778899aabbccddeeff",
            "host": node.addr.ip().to_string(),
            "port": i32::from(node.addr.port()),
            "ticket": "host-ticket",
            "expire": 600,
            "clientId": "guest-1",
            "punchAuth": true,
        }),
    );

    wait_until(Duration::from_secs(6), || {
        inner.signal_count("turn_ready") >= 2
    })
    .await;
    let first = inner.signal("turn_ready").expect("必须回 turn_ready");
    assert_eq!(first["clientId"], "cid-1");
    assert!(inner.log_contains("turn_ready 已补发（投递保险）"));
    assert!(orchestrator.turn_active());
    assert!(orchestrator.bg_monitor_armed());
    assert!(node.rec.lock().unwrap().binds >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_rejects_malformed_turn_alloc_with_nack() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());

    orchestrator.host_on_turn_alloc(
        "guest-1",
        &json!({"sessionId": "short", "host": "127.0.0.1", "port": 3478, "ticket": "t"}),
    );
    let nack = inner.signal("turn_nack").expect("必须回 nack");
    assert_eq!(nack["reason"], "bad_alloc");
    assert!(!orchestrator.turn_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_ignores_turn_alloc_when_direct_won() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    inner.set_direct_won(true);
    inner.set_direct_confirmed(true);
    let orchestrator = orchestrator_with(inner.clone());

    orchestrator.host_on_turn_alloc(
        "guest-1",
        &json!({
            "sessionId": "00112233445566778899aabbccddeeff",
            "host": "127.0.0.1",
            "port": 3478,
            "ticket": "t",
        }),
    );
    let nack = inner.signal("turn_nack").expect("必须回 nack");
    assert_eq!(nack["reason"], "direct_won");
    assert!(!orchestrator.turn_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_accepts_turn_alloc_when_direct_unconfirmed() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    // 打洞判胜但未收到对端任何帧（假直连）：不得以 direct_won 拒 TURN
    inner.set_direct_won(true);
    let orchestrator = orchestrator_with(inner.clone());

    orchestrator.host_on_turn_alloc(
        "guest-1",
        &json!({"sessionId": "short", "host": "127.0.0.1", "port": 3478, "ticket": "t"}),
    );
    let nack = inner.signal("turn_nack").expect("必须回 nack");
    assert_eq!(nack["reason"], "bad_alloc", "未证实不得按 direct_won 拦");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_std_alloc_rejects_unparseable_relay() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, _record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let inner = TestHost::new(base);
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());

    orchestrator.host_on_std_turn_alloc(
        "guest-1",
        &json!({
            "stdTurn": true,
            "nodeId": "node-1",
            "nodeHost": "127.0.0.1",
            "stdTurnPort": i32::from(node_addr.port()),
            "relayHost": "evil.example.com",
            "relayPort": 40000,
            "clientId": "guest-1",
        }),
    );

    wait_until(Duration::from_secs(5), || !inner.signals().is_empty()).await;
    let nack = inner.signal("turn_nack").expect("必须回 nack");
    assert_eq!(nack["reason"], "std_bind_failed");
    assert!(inner.log_contains("对端 relay 地址不可解析"));
    assert!(!orchestrator.turn_active());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_std_alloc_full_flow_binds_and_signals() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let (node_addr, record) = spawn_std_turn_node(true).await;
    let base = spawn_fake_api(FakeApiConfig {
        allow_list: true,
        allow_allocate: true,
        std_turn_port: i32::from(node_addr.port()),
        relay_host: "127.0.0.1".to_owned(),
        relay_port: 1,
        requests: None,
    })
    .await;
    let inner = TestHost::new(base);
    inner.set_host(true);
    let mut knobs = fast_knobs();
    knobs.std_op_timeout_ms = 800;
    let orchestrator = TurnOrchestrator::with_knobs(inner.clone(), Arc::new(knobs));

    orchestrator.host_on_std_turn_alloc(
        "guest-1",
        &json!({
            "stdTurn": true,
            "nodeId": "node-1",
            "nodeHost": "127.0.0.1",
            "stdTurnPort": i32::from(node_addr.port()),
            "relayHost": "127.0.0.1",
            "relayPort": i32::from(node_addr.port()),
            "clientId": "guest-1",
            "punchAuth": true,
        }),
    );

    wait_until(Duration::from_secs(6), || {
        inner.signal_count("turn_ready") >= 2
    })
    .await;
    let ready = inner.signal("turn_ready").unwrap();
    assert_eq!(ready["stdTurn"], true);
    assert_eq!(ready["relayHost"], "198.51.100.7");
    assert_eq!(ready["relayPort"], 40000);
    assert_eq!(record.lock().unwrap().channel_binds, 1);
    assert!(orchestrator.turn_active());
    assert!(inner.log_contains("标准 TURN host 通路已建立"));
    assert!(inner.log_contains("stdTurn turn_ready 已补发"));
}

// ---- turn_nack / 看门狗 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn guest_nack_tears_down_early() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.guest_on_turn_nack(&json!({"reason": "bind_failed"}));
    assert!(host.log_contains("TURN 被房主拒绝（bind_failed）"));
    assert!(!orchestrator.turn_still_in_flight());
    assert!(!orchestrator.turn_active());
    assert_eq!(host.failures().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_first_round_catches_up_then_declares_dead() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().peer_id = "host".to_owned();

    // 首拍：只补拉信令，不判死
    orchestrator.turn_ready_watchdog(false, 0);
    assert_eq!(host.catch_ups(), 1);
    assert!(orchestrator.turn_still_in_flight(), "首拍不得判死");
    assert!(host.log_contains("20s 未收到 turn_ready"));

    // 第 1 轮：基线 30s 判死（用例缩短为数十毫秒）
    orchestrator.turn_ready_watchdog(false, 1);
    assert!(!orchestrator.turn_still_in_flight());
    assert!(host.log_contains("仍未就绪"));
    assert_eq!(host.failures().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_extends_while_signaling_unhealthy_up_to_max_round() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_signal_unhealthy(true);
    let orchestrator = orchestrator_with(inner.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().peer_id = "host".to_owned();

    orchestrator.turn_ready_watchdog(false, 1);
    assert!(orchestrator.turn_still_in_flight(), "信令不健康须展期");
    assert!(inner.log_contains("信令不健康"));
    orchestrator.turn_ready_watchdog(false, 2);
    assert!(orchestrator.turn_still_in_flight());
    orchestrator.turn_ready_watchdog(false, 3);
    assert!(!orchestrator.turn_still_in_flight(), "到顶后判死");
    assert_eq!(inner.failures().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_skips_when_direct_already_done() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().peer_id = "host".to_owned();
    orchestrator.mark_p2p_done(true);
    orchestrator.turn_ready_watchdog(false, 1);
    assert!(orchestrator.turn_still_in_flight(), "直连已赢不得拆 TURN");
    assert!(host.failures().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_skips_when_peer_is_not_host() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().peer_id = "someone-else".to_owned();
    orchestrator.turn_ready_watchdog(false, 1);
    assert!(orchestrator.turn_still_in_flight());
    assert_eq!(host.catch_ups(), 0);
}

// ---- 后台升直连 / 热备 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_monitor_arms_once_and_gives_up_at_deadline() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let clock = Arc::new(Mutex::new(0i64));
    let clock_ref = clock.clone();
    let mut knobs = fast_knobs();
    knobs.bg_window = Duration::from_millis(120);
    knobs.bg_monitor_period = Duration::from_millis(20);
    knobs.now_ms = Arc::new(move || *clock_ref.lock().unwrap());
    let orchestrator = TurnOrchestrator::with_knobs(host.clone(), Arc::new(knobs));

    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let transport = RudpConn::new(socket, Some("127.0.0.1:9".parse().unwrap()));
    orchestrator.lock().transport = Some(transport);

    orchestrator.start_turn_bg_monitor();
    let deadline = orchestrator.bg_deadline_ms();
    assert_eq!(deadline, 120, "窗口 = now + bg_window");
    orchestrator.start_turn_bg_monitor();
    assert_eq!(orchestrator.bg_deadline_ms(), deadline, "重复装配必须被挡");
    assert!(orchestrator.bg_monitor_armed());

    assert!(!orchestrator.bg_p2p_given_up());
    *clock.lock().unwrap() = deadline + 1;
    // 标志先置位、日志后写，两者不可原子观察
    wait_until(Duration::from_secs(3), || {
        orchestrator.bg_p2p_given_up() && host.log_contains("bg_window_exhausted")
    })
    .await;
    assert!(host.log_contains("bg_window_exhausted"));
    assert!(!orchestrator.bg_monitor_armed());

    // 放弃之后不得再装配
    orchestrator.start_turn_bg_monitor();
    assert!(!orchestrator.bg_monitor_armed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_tick_tears_down_when_transport_lost() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().bg_deadline_ms = i64::MAX;
    // TURN 传输不在 → 一拍即拆
    orchestrator.turn_bg_tick();
    assert!(host.log_contains("transport_lost_in_bg_monitor"));
    assert!(!orchestrator.turn_still_in_flight());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_punch_guard_skips_host_and_missing_peer() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());
    orchestrator.attempt_bg_direct_punch();
    assert_eq!(orchestrator.bg_attempts(), 0, "房主不得自发后台打洞");

    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    // 对端映射未知 → 跳过本拍
    orchestrator.attempt_bg_direct_punch();
    assert_eq!(orchestrator.bg_attempts(), 0);
    assert!(host.signals().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_punch_guest_sends_mapped_address_and_starts_puncher() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let punch_calls = Arc::new(Mutex::new(0usize));
    let counter = punch_calls.clone();
    let inner = TestHost::new(String::new());
    inner.set_my_mapped(Some("203.0.113.7:41240".parse().unwrap()));
    inner.set_peer_mapped(Some("198.51.100.9:40000".parse().unwrap()));
    inner.set_punch(Arc::new(move |_addr, _budget| {
        *counter.lock().unwrap() += 1;
        Box::pin(async { None })
    }));
    let orchestrator = orchestrator_with(inner.clone());
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    orchestrator.lock().transport =
        Some(RudpConn::new(socket, Some("127.0.0.1:9".parse().unwrap())));

    orchestrator.attempt_bg_direct_punch();
    let punch = inner
        .signal("turn_bg_punch")
        .expect("房客必须报自己的映射地址");
    assert_eq!(punch["ip"], "203.0.113.7");
    assert_eq!(punch["port"], 41240);
    assert_eq!(orchestrator.bg_attempts(), 1);
    wait_until(Duration::from_secs(3), || *punch_calls.lock().unwrap() >= 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn handle_turn_bg_punch_requires_armed_monitor_and_host() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    inner.set_punch(Arc::new(|_addr, _budget| Box::pin(async { None })));
    let orchestrator = orchestrator_with(inner.clone());

    // 监视器未装配 → 挡掉
    orchestrator.handle_turn_bg_punch(&json!({"ip": "203.0.113.7", "port": 41240}));
    assert_eq!(orchestrator.bg_attempts(), 0);

    // 装配后放行
    orchestrator.start_turn_bg_monitor();
    orchestrator.handle_turn_bg_punch(&json!({"ip": "203.0.113.7", "port": 41240}));
    assert_eq!(orchestrator.bg_attempts(), 1);

    // 非法地址挡掉
    orchestrator.handle_turn_bg_punch(&json!({"ip": "evil.example.com", "port": 41240}));
    assert_eq!(orchestrator.bg_attempts(), 1);

    // 非法端口挡掉
    orchestrator.handle_turn_bg_punch(&json!({"ip": "203.0.113.7", "port": 0}));
    assert_eq!(orchestrator.bg_attempts(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_player_relay_requests_only_on_guest_with_client_id() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.attempt_bg_player_relay();
    let request = host.signal("relay_request").expect("必须发 relay_request");
    assert_eq!(request["clientId"], "cid-1");
    assert_eq!(request["standby"], true);
    assert!(host.log_contains("hotstandby_requested"));

    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());
    orchestrator.attempt_bg_player_relay();
    assert!(inner.signals().is_empty(), "房主不得请求玩家中继");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_tick_never_requests_unwired_standby() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.lock().bg_deadline_ms = i64::MAX;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    orchestrator.lock().transport =
        Some(RudpConn::new(socket, Some("127.0.0.1:9".parse().unwrap())));
    orchestrator.start_turn_bg_monitor();
    // 手动三拍 + 监视器自己跑若干拍（含奇数拍）
    for _ in 0..3 {
        orchestrator.turn_bg_tick();
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        host.signal_count("relay_request"),
        0,
        "本端不建热备，请求只会白派候选者"
    );
    orchestrator.teardown_turn(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hotstandby_establish_requires_live_turn() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let punch_calls = Arc::new(Mutex::new(0usize));
    let counter = punch_calls.clone();
    let inner = TestHost::new(String::new());
    inner.set_punch(Arc::new(move |_addr, _budget| {
        *counter.lock().unwrap() += 1;
        Box::pin(async {
            Some(PunchOutcome {
                socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                peer: "198.51.100.9:40000".parse().unwrap(),
            })
        })
    }));
    let orchestrator = orchestrator_with(inner.clone());

    // TURN 不在用 → 打洞成功也不挂热备
    orchestrator.establish_hotstandby("198.51.100.9:40000".parse().unwrap());
    wait_until(Duration::from_secs(3), || *punch_calls.lock().unwrap() >= 1).await;
    assert!(orchestrator.hotstandby_transport().is_none());

    // TURN 在用 → 挂上并回 turn_stby
    install_session(&orchestrator, TURN_ROLE_HOST).await;
    orchestrator.establish_hotstandby("198.51.100.9:40000".parse().unwrap());
    wait_until(Duration::from_secs(3), || {
        orchestrator.hotstandby_transport().is_some()
    })
    .await;
    let stby = inner.signal("turn_stby").expect("必须发 turn_stby");
    assert_eq!(stby["clientId"], "cid-1");
    assert_eq!(orchestrator.standby_attempts(), 2);
    assert!(inner.log_contains("hotstandby_established"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hotstandby_establish_is_single_shot() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_punch(Arc::new(|_addr, _budget| {
        Box::pin(async {
            Some(PunchOutcome {
                socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                peer: "198.51.100.9:40000".parse().unwrap(),
            })
        })
    }));
    let orchestrator = orchestrator_with(inner.clone());
    install_session(&orchestrator, TURN_ROLE_HOST).await;

    orchestrator.establish_hotstandby("198.51.100.9:40000".parse().unwrap());
    wait_until(Duration::from_secs(3), || {
        orchestrator.hotstandby_transport().is_some()
    })
    .await;
    let first = orchestrator.hotstandby_transport().unwrap();

    // 第二次必须被 hotstandby.is_some() 挡掉（不替换现有热备）
    orchestrator.establish_hotstandby("198.51.100.9:40000".parse().unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = orchestrator.hotstandby_transport().unwrap();
    assert!(Arc::ptr_eq(&first, &second), "既有热备不得被替换");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn promote_hotstandby_only_on_guest_with_live_standby() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    assert!(!orchestrator.promote_hotstandby_on_turn_death());

    let standby = RudpConn::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        Some("127.0.0.1:9".parse().unwrap()),
    );
    orchestrator.install_hotstandby(standby);
    assert!(orchestrator.promote_hotstandby_on_turn_death());
    assert!(host.log_contains("hotstandby_promoted"));
    assert!(
        orchestrator.hotstandby_transport().is_none(),
        "转正后清引用"
    );

    // 房主侧不得转正
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner);
    let standby = RudpConn::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        Some("127.0.0.1:9".parse().unwrap()),
    );
    orchestrator.install_hotstandby(standby);
    assert!(!orchestrator.promote_hotstandby_on_turn_death());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_promotes_standby_and_suppresses_failure() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    let standby = RudpConn::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        Some("127.0.0.1:9".parse().unwrap()),
    );
    orchestrator.install_hotstandby(standby);
    orchestrator.lock().in_flight = true;

    orchestrator.teardown_turn(true);
    // 热备已转正 → 不得再上报失败
    assert!(host.failures().is_empty(), "转正后不得走失败上报");
    assert!(orchestrator.hotstandby_transport().is_none());
    assert!(!orchestrator.turn_still_in_flight());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_without_standby_reports_failure_on_guest() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.teardown_turn(true);
    let failures = host.failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, KEY_AUTO_TURN_FAILED);
    assert_eq!(failures[0].1, "TURN 中继建立失败");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_on_host_never_reports_failure() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());
    orchestrator.lock().in_flight = true;
    orchestrator.teardown_turn(true);
    assert!(inner.failures().is_empty(), "房主侧不弹失败");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn teardown_bumps_epoch_and_clears_every_slot() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    install_session(&orchestrator, TURN_ROLE_HOST).await;
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    orchestrator.lock().transport =
        Some(RudpConn::new(socket, Some("127.0.0.1:9".parse().unwrap())));
    orchestrator.lock().in_flight = true;
    orchestrator.lock().ready_applied = true;
    orchestrator.lock().peer_id = "host".to_owned();
    let before = orchestrator.turn_epoch_now();

    orchestrator.teardown_turn(false);
    assert_eq!(orchestrator.turn_epoch_now(), before + 1);
    let core = orchestrator.lock();
    assert!(core.session.is_none());
    assert!(core.std_session.is_none());
    assert!(core.transport.is_none());
    assert!(core.bridge.is_none());
    assert!(!core.in_flight);
    assert!(!core.ready_applied);
    assert!(core.peer_id.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_bg_flags_clears_state_and_closes_standby() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    let standby = RudpConn::new(
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
        Some("127.0.0.1:9".parse().unwrap()),
    );
    orchestrator.install_hotstandby(standby.clone());
    {
        let mut core = orchestrator.lock();
        core.bg_punch_won = true;
        core.p2p_given_up = true;
        core.switched_to_p2p = true;
        core.bg_ticks = 9;
        core.switch_streak = 5;
        core.bg_deadline_ms = 12345;
    }
    orchestrator.reset_turn_bg_flags();
    assert!(orchestrator.hotstandby_transport().is_none());
    {
        let core = orchestrator.lock();
        assert!(!core.bg_punch_won);
        assert!(!core.p2p_given_up);
        assert!(!core.switched_to_p2p);
        assert_eq!(core.bg_ticks, 0);
        assert_eq!(core.switch_streak, 0);
        assert_eq!(core.bg_deadline_ms, 0);
    }
    assert!(standby.is_connected() || standby.close().is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn use_turn_relay_requires_guest_role() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let inner = TestHost::new(String::new());
    inner.set_host(true);
    let orchestrator = orchestrator_with(inner.clone());
    assert_eq!(
        orchestrator.use_turn_relay(),
        Err("仅房客可使用 TURN 中继".to_owned())
    );

    // 直连已赢 → 静默跳过
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host.clone());
    orchestrator.mark_p2p_done(true);
    assert!(orchestrator.use_turn_relay().is_ok());
    assert!(host.log_contains("直连已建立，跳过 TURN 请求"));
    assert!(!orchestrator.turn_still_in_flight());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn use_turn_relay_is_idempotent_while_in_flight() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let host = TestHost::new(String::new());
    let orchestrator = orchestrator_with(host);
    orchestrator.lock().in_flight = true;
    assert!(orchestrator.use_turn_relay().is_ok());
    assert!(orchestrator.turn_still_in_flight());
}

// ---- 无会话的 host 包装 ----

struct NoSessionHost {
    inner: Arc<TestHost>,
}

impl TurnHost for NoSessionHost {
    fn net_log(&self, level: &str, msg: &str) {
        self.inner.net_log(level, msg)
    }
    fn notify_state(&self, phase: &str, status: &str, address: &str, reason: &str) {
        self.inner.notify_state(phase, status, address, reason)
    }
    fn send_signal(&self, kind: &str, to: &str, data: Value) -> bool {
        self.inner.send_signal(kind, to, data)
    }
    fn api(&self) -> Option<Arc<ApiClient>> {
        self.inner.api()
    }
    fn base_url(&self) -> String {
        self.inner.base_url()
    }
    fn is_host(&self) -> bool {
        self.inner.is_host()
    }
    fn session_present(&self) -> bool {
        false
    }
    fn client_id(&self) -> String {
        self.inner.client_id()
    }
    fn room_code(&self) -> String {
        self.inner.room_code()
    }
}
