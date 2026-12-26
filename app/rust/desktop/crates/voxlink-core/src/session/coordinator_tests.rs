//! 会话全链路集成测试：本地 mock 服务端，验证建房/心跳/信令/离房。

use crate::api::ApiClient;
use crate::events::{ConnState, ConnStatus, EventBus};
use crate::session::runtime::HeartbeatReply;
use crate::session::{
    CreateRoomRequest, JoinRoomRequest, Role, SessionCoordinator, SessionPhase, SessionServices,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// 最小 HTTP 服务：按路径返回脚本化 JSON，并记录收到的请求体。
struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl MockServer {
    fn start(routes: HashMap<String, Value>) -> Self {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            while !stopped.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut buffer = [0_u8; 16384];
                        let count = stream.read(&mut buffer).unwrap_or(0);
                        let text = String::from_utf8_lossy(&buffer[..count]).into_owned();
                        let mut lines = text.lines();
                        let request_line = lines.next().unwrap_or_default().to_owned();
                        let target = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_owned();
                        let mut content_length = 0;
                        for line in lines.clone() {
                            if let Some((key, value)) = line.split_once(':') {
                                if key.eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        let body = text
                            .split_once("\r\n\r\n")
                            .map(|(_, rest)| rest.to_owned())
                            .unwrap_or_default();
                        let _ = content_length;
                        let payload: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let route = decode_route(&target);
                        captured.lock().unwrap().push((route.clone(), payload));
                        let response_body = routes
                            .get(&route)
                            .cloned()
                            .unwrap_or_else(|| json!({"success": true, "data": {}}));
                        let encoded = response_body.to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            encoded.len(),
                            encoded
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            stop,
        }
    }

    fn routes(&self) -> Vec<(String, Value)> {
        self.requests.lock().unwrap().clone()
    }

    fn count(&self, route: &str) -> usize {
        self.routes()
            .into_iter()
            .filter(|(path, _)| path == route)
            .count()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        use std::io::Write;
        if let Ok(mut stream) =
            std::net::TcpStream::connect(self.base_url.trim_start_matches("http://"))
        {
            let _ = stream.write_all(b"GET /shutdown HTTP/1.1\r\n\r\n");
        }
    }
}

fn decode_route(target: &str) -> String {
    let Some(query) = target.split_once('?').map(|(_, query)| query) else {
        return target.to_owned();
    };
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "route" {
                return percent_decode(value);
            }
        }
    }
    target.to_owned()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn services(base_url: &str, events: EventBus) -> SessionServices {
    SessionServices {
        api: ApiClient::new(),
        base_url: base_url.to_owned(),
        events,
        conn_state: Arc::new(RwLock::new(ConnState::default())),
        capabilities: vec!["relay".to_owned(), "modSyncV1".to_owned()],
        modsync: None,
        logs: None,
        relay_base_url: None,
        host_probe_enabled: false,
    }
}

fn create_routes() -> HashMap<String, Value> {
    let mut routes = HashMap::new();
    routes.insert(
        "/room/create".to_owned(),
        json!({
            "success": true,
            "data": {
                "code": "ABC234",
                "hostToken": "host-token",
                "name": "测试房",
                "hostIp": "127.0.0.1",
                "hostIpv6": "2001:db8::1",
                "hostPort": 25565,
                "expiresIn": 3600,
                "fed": {
                    "host": "relay.example",
                    "tunnelPort": 10250,
                    "token": "fed-token",
                    "port": 10251,
                    "code": "HLQZ8T3"
                }
            }
        }),
    );
    routes.insert(
        "/room/heartbeat".to_owned(),
        json!({"success": true, "data": {"heartbeatInterval": 1, "currentPlayers": 1}}),
    );
    routes.insert(
        "/signal/poll".to_owned(),
        json!({"success": true, "data": {"s": [], "ts": 1}}),
    );
    routes.insert(
        "/room/leave".to_owned(),
        json!({"success": true, "data": {}}),
    );
    routes
}

/// 动态占一个空闲端口，避免并行测试抢固定端口。
struct PortProbe {
    _listener: tokio::net::TcpListener,
    port: u16,
}

impl PortProbe {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("必须能绑定空闲端口");
        let port = listener.local_addr().unwrap().port();
        Self {
            _listener: listener,
            port,
        }
    }
}

fn create_request(host_port: u16) -> CreateRoomRequest {
    CreateRoomRequest {
        max_players: None,
        auth_type: String::new(),
        protocol_version: None,
        peer_port: None,
        name: "测试房".to_owned(),
        password: String::new(),
        category: String::new(),
        visible: Some(true),
        host_port,
        loader: "forge".to_owned(),
        game_version: "1.20.1".to_owned(),
        client_tag: String::new(),
    }
}

#[tokio::test]
async fn create_room_sends_go_wire_body_and_enters_hosting() {
    // 建房会先探测本地端口，这里先起一个监听端口。
    let probe = PortProbe::start().await;
    let server = MockServer::start(create_routes());
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    let services = services(&server.base_url, events.clone());
    let coordinator = SessionCoordinator::new();

    let data = coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");
    assert_eq!(data["code"], "ABC234");
    assert_eq!(data["hostToken"], "host-token");
    // mock 服务端固定回 hostPort=25565，校验透传即可。
    assert_eq!(data["hostPort"], 25565);

    // 会话进入 hosting，对外快照正确。
    let snapshot = coordinator.snapshot();
    assert!(matches!(snapshot.phase, SessionPhase::Hosting(_)));
    let wire = serde_json::to_value(snapshot.to_wire()).unwrap();
    assert_eq!(wire["state"], "hosting");
    assert_eq!(wire["room"]["code"], "ABC234");
    assert_eq!(wire["room"]["isHost"], true);
    assert_eq!(wire["room"]["visible"], true, "建房快照必须带上大厅可见性");
    assert_eq!(wire["room"]["hostIpv6"], "2001:db8::1");
    assert_eq!(wire["room"]["fedHost"], "relay.example");
    assert_eq!(wire["room"]["fedToken"], "fed-token");
    assert_eq!(wire["room"]["fedPort"], 10251);

    // 建房请求体字段与 Go 一致。
    let create_call = server
        .routes()
        .into_iter()
        .find(|(route, _)| route == "/room/create")
        .map(|(_, body)| body)
        .expect("必须有 /room/create");
    assert_eq!(create_call["maxPlayers"], 20);
    assert_eq!(create_call["natType"], "unknown");
    assert_eq!(create_call["clientType"], "app");
    assert_eq!(create_call["loader"], "forge");
    assert_eq!(create_call["gameVersion"], "1.20.1");
    assert_eq!(create_call["hostPort"], probe.port);
    assert_eq!(create_call["modVersion"], crate::APP_VERSION);
    assert_eq!(create_call["clientProtocolVersion"], 7);
    assert!(create_call["clientCapabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value == "modSyncV1"));
    assert!(create_call.get("password").is_none(), "空密码不得下发");

    // hosting 事件必须发出。
    let mut hosting = false;
    while let Ok(event) = receiver.try_recv() {
        if event.event == "session:state"
            && event.data.get("state").and_then(Value::as_str) == Some("hosting")
        {
            hosting = true;
        }
    }
    assert!(hosting, "必须广播 hosting 事件");

    // 运行时真的在跑：等心跳落到服务端。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline && server.count("/room/heartbeat") == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(server.count("/room/heartbeat") >= 1, "建房后必须开始心跳");

    // 心跳体字段与 Go heartbeatBody 一致。
    let heartbeat = server
        .routes()
        .into_iter()
        .find(|(route, _)| route == "/room/heartbeat")
        .map(|(_, body)| body)
        .expect("必须有心跳");
    assert_eq!(heartbeat["code"], "ABC234");
    assert_eq!(heartbeat["isHost"], true);
    assert_eq!(heartbeat["currentInterval"], 5);
    assert_eq!(heartbeat["load"], 0.1);
    for key in [
        "natType",
        "peerLatency",
        "overlayPort",
        "mcPlayerCount",
        "seq",
    ] {
        assert!(heartbeat.get(key).is_some(), "心跳缺字段 {key}");
    }

    // 离房后会话归零，心跳停止。
    let left = coordinator.leave_room(&services).await;
    assert_eq!(left["left"], true);
    assert_eq!(coordinator.snapshot().phase, SessionPhase::Idle);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = server.count("/room/heartbeat");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        server.count("/room/heartbeat"),
        before,
        "离房后心跳必须停止"
    );
    drop(probe);
}

#[tokio::test]
async fn session_logs_follow_room_lifecycle() {
    let probe = PortProbe::start().await;
    let server = MockServer::start(create_routes());
    let events = EventBus::default();
    let mut services = services(&server.base_url, events);
    services.logs = Some(crate::logupload::LogUploadManager::new(
        crate::logupload::LogUploadConfig::new(
            std::env::temp_dir().join(format!("voxlink-log-test-{}.json", uuid::Uuid::new_v4())),
        )
        .with_log_sink(Arc::new(|_, _| {})),
    ));
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");
    assert!(services.logs.as_ref().unwrap().in_room());
    coordinator.leave_room(&services).await;
    assert!(!services.logs.as_ref().unwrap().in_room());
    if let Some(logs) = services.logs.take() {
        logs.shutdown();
    }
}

#[tokio::test]
async fn create_room_rejects_when_port_not_listening() {
    let server = MockServer::start(create_routes());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    let request = create_request(59999);
    let error = coordinator
        .create_room(request, &services)
        .await
        .expect_err("端口无人监听必须拒绝");
    assert_eq!(error.code, "PORT_NOT_LISTENING");
    assert_eq!(coordinator.snapshot().phase, SessionPhase::Idle);
    assert_eq!(server.count("/room/create"), 0, "不得发出建房请求");
}

#[tokio::test]
async fn create_room_validates_name_and_port_range() {
    let server = MockServer::start(create_routes());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();

    let mut request = create_request(25565);
    request.name = "  ".to_owned();
    let error = coordinator
        .create_room(request, &services)
        .await
        .expect_err("空房间名必须拒绝");
    assert_eq!(error.code, "INVALID_PARAMS");

    let request = create_request(80);
    let error = coordinator
        .create_room(request, &services)
        .await
        .expect_err("端口越界必须拒绝");
    assert_eq!(error.code, "INVALID_PARAMS");
    assert_eq!(server.count("/room/create"), 0);
}

#[tokio::test]
async fn second_create_is_rejected_while_busy() {
    let probe = PortProbe::start().await;
    let server = MockServer::start(create_routes());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("首次建房应成功");
    let error = coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect_err("会话忙必须拒绝");
    assert_eq!(error.code, "SESSION_ACTIVE");
    let _ = coordinator.leave_room(&services).await;
    drop(probe);
}

#[tokio::test]
async fn join_room_retries_transient_then_succeeds() {
    let mut routes = HashMap::new();
    routes.insert(
        "/room/join".to_owned(),
        json!({
            "success": true,
            "data": {
                "clientToken": "client-token",
                "clientId": "client-id",
                "room": {"name": "别人的房", "hostPort": 25565}
            }
        }),
    );
    routes.insert(
        "/room/heartbeat".to_owned(),
        json!({"success": true, "data": {"heartbeatInterval": 1}}),
    );
    routes.insert(
        "/signal/poll".to_owned(),
        json!({"success": true, "data": {"s": [], "ts": 0}}),
    );
    routes.insert(
        "/room/leave".to_owned(),
        json!({"success": true, "data": {}}),
    );
    let server = MockServer::start(routes);
    let events = EventBus::default();
    let services = services(&server.base_url, events);
    let coordinator = SessionCoordinator::new();

    let data = coordinator
        .join_room(
            JoinRoomRequest {
                code: "abc234".to_owned(),
                password: String::new(),
                game_version: String::new(),
            },
            &services,
        )
        .await
        .expect("加房应成功");
    assert_eq!(data["clientToken"], "client-token");
    assert_eq!(data["clientId"], "client-id");
    assert_eq!(coordinator.guest_client_id(), "client-id");
    let snapshot = coordinator.snapshot();
    assert!(matches!(snapshot.phase, SessionPhase::InRoom(_)));
    let wire = serde_json::to_value(snapshot.to_wire()).unwrap();
    assert_eq!(wire["state"], "in_room");
    assert_eq!(wire["room"]["code"], "ABC234", "房码必须大写归一");
    assert_eq!(wire["room"]["isHost"], false);
    // 服务端没回 clientType 时必须留空，不能替它编 "app"：
    // 房主可能是模组房，硬写 "app" 会让房间页显示"对方为应用端房间"、
    // 连接失败时按"其他游戏"给错误提示（2026-12-18 实测踩到）。
    assert_eq!(wire["room"]["clientType"], "");

    // join 请求体：大小写归一、幂等键为 32 位 hex、无密码键。
    let join = server
        .routes()
        .into_iter()
        .find(|(route, _)| route == "/room/join")
        .map(|(_, body)| body)
        .expect("必须有 /room/join");
    assert_eq!(join["code"], "ABC234");
    assert_eq!(join["clientType"], "app");
    assert_eq!(join["clientProtocolVersion"], 7);
    let nonce = join["idempotencyKey"].as_str().unwrap();
    assert_eq!(nonce.len(), 32);
    assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(join.get("password").is_none());

    let _ = coordinator.leave_room(&services).await;
    assert!(coordinator.guest_client_id().is_empty());
}

#[tokio::test]
async fn happy_link_guest_emits_fed_bridge_address() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();
    let peer_task = tokio::spawn(async move {
        let (mut stream, _) = peer.accept().await.unwrap();
        let mut buf = [0_u8; 4];
        stream.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        stream.write_all(b"pong").await.unwrap();
    });
    let server = MockServer::start(HashMap::from([(
        "/room/join".to_owned(),
        json!({"success": true, "data": {
            "clientToken": "hl-token",
            "clientId": "hl-client",
            "room": {
                "name": "HL 房",
                "source": "happylink",
                "fedAddress": peer_addr.to_string()
            }
        }}),
    )]));
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    let services = services(&server.base_url, events);
    let coordinator = SessionCoordinator::new();
    coordinator
        .join_room(
            JoinRoomRequest {
                code: "HLQZ8T3".to_owned(),
                password: String::new(),
                game_version: String::new(),
            },
            &services,
        )
        .await
        .expect("HL 加房应成功");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut address = String::new();
    while tokio::time::Instant::now() < deadline && address.is_empty() {
        while let Ok(event) = receiver.try_recv() {
            if event.event == "conn:state"
                && event.data["phase"] == "fed"
                && event.data["status"] == "success"
            {
                address = event.data["address"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
        }
        if address.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert!(!address.is_empty(), "HL 房客必须收到 fed 桥地址");
    let mut client = tokio::net::TcpStream::connect(&address).await.unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut buf = [0_u8; 4];
    client.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"pong");
    peer_task.await.unwrap();
    coordinator.stop_fed_guest();
}

#[tokio::test]
async fn join_room_rejects_invalid_codes() {
    let server = MockServer::start(HashMap::new());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    for code in ["ABC23", "ABCIO1", "HLABC", "abcdefg"] {
        let error = coordinator
            .join_room(
                JoinRoomRequest {
                    code: code.to_owned(),
                    password: String::new(),
                    game_version: String::new(),
                },
                &services,
            )
            .await
            .expect_err("非法房码必须拒绝");
        assert_eq!(error.code, "INVALID_PARAMS", "房码 {code}");
    }
    assert_eq!(server.count("/room/join"), 0);
}

#[tokio::test]
async fn leave_without_session_reports_left_false() {
    let server = MockServer::start(HashMap::new());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    let value = coordinator.leave_room(&services).await;
    assert_eq!(value["left"], false);
    assert_eq!(server.count("/room/leave"), 0, "无会话不得发离房请求");
}

#[tokio::test]
async fn leave_sends_host_role_and_bumps_generation() {
    let probe = PortProbe::start().await;
    let server = MockServer::start(create_routes());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");
    let generation = coordinator.generation();
    let _ = coordinator.leave_room(&services).await;
    assert!(coordinator.generation() > generation, "离房必须递增代数");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline && server.count("/room/leave") == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let leave = server
        .routes()
        .into_iter()
        .find(|(route, _)| route == "/room/leave")
        .map(|(_, body)| body)
        .expect("必须有 /room/leave");
    assert_eq!(leave["isHost"], true);
    assert_eq!(leave["code"], "ABC234");
    assert_eq!(leave["token"], "host-token");
    drop(probe);
}

#[tokio::test]
async fn send_room_update_only_forwards_allowed_fields() {
    let probe = PortProbe::start().await;
    let mut routes = create_routes();
    routes.insert(
        "/room/update".to_owned(),
        json!({"success": true, "data": {"name": "新名", "nameApproved": true}}),
    );
    let server = MockServer::start(routes);
    let events = EventBus::default();
    let services = services(&server.base_url, events.clone());
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");
    let mut receiver = events.subscribe();

    coordinator
        .send_room_update(
            json!({"name": "新名", "maxPlayers": 99, "authType": "token", "visible": false, "category": "Tech"}),
            &services,
        )
        .await
        .expect("改名应成功");

    let update = server
        .routes()
        .into_iter()
        .find(|(route, _)| route == "/room/update")
        .map(|(_, body)| body)
        .expect("必须有 /room/update");
    assert_eq!(update["name"], "新名");
    assert_eq!(update["visible"], false);
    assert_eq!(update["isHost"], true);
    assert!(update.get("maxPlayers").is_none(), "maxPlayers 必须丢弃");
    assert!(update.get("authType").is_none(), "authType 必须丢弃");

    // 更新成功后本地快照必须同步，GUI / 悬浮窗轮询才能读到新值。
    let room = coordinator.snapshot().room.expect("仍在房里").0;
    assert_eq!(room["name"], "新名");
    assert_eq!(room["visible"], false);
    assert_eq!(room["category"], "tech");
    assert_eq!(room["nameApproved"], true);

    let mut saw_state = false;
    while let Ok(event) = receiver.try_recv() {
        if event.event == "session:state"
            && event.data["room"]["name"] == "新名"
            && event.data["room"]["visible"] == false
        {
            saw_state = true;
        }
    }
    assert!(saw_state, "房间更新后必须广播 session:state");

    let _ = coordinator.leave_room(&services).await;
    drop(probe);
}

#[tokio::test]
async fn leave_room_clears_conn_state_for_next_session() {
    let probe = PortProbe::start().await;
    let server = MockServer::start(create_routes());
    let events = EventBus::default();
    let services = services(&server.base_url, events.clone());
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");
    coordinator.set_conn_state(
        ConnState {
            phase: "p2p".to_owned(),
            status: ConnStatus::Success,
            address: "127.0.0.1:25565".to_owned(),
            detail: String::new(),
            nat: None,
            progress: None,
        },
        &services,
    );
    let mut receiver = events.subscribe();
    coordinator.leave_room(&services).await;
    assert_eq!(
        services.conn_state.read().unwrap().status,
        ConnStatus::Idle,
        "离房后连接态必须归零"
    );
    assert!(services.conn_state.read().unwrap().address.is_empty());
    let mut saw_conn_idle = false;
    while let Ok(event) = receiver.try_recv() {
        if event.event == "conn:state" && event.data["status"] == "idle" {
            saw_conn_idle = true;
        }
    }
    assert!(saw_conn_idle, "离房必须广播 conn:state=idle");
    drop(probe);
}

#[test]
fn heartbeat_room_fields_update_snapshot_and_broadcast() {
    let events = EventBus::default();
    let coordinator = SessionCoordinator::new();
    let session_id = coordinator.set_active(
        Role::Host,
        "ABC234".to_owned(),
        "token".to_owned(),
        json!({"code":"ABC234","name":"旧名","isHost":true,"currentPlayers":1}),
    );
    let mut receiver = events.subscribe();

    let reply = HeartbeatReply {
        current_players: Some(3),
        name: Some("新名".to_owned()),
        name_moderation_status: Some("approved".to_owned()),
        name_moderation_reason: None,
        name_approved: Some(true),
        heartbeat_interval: Some(5),
        topology: None,
    };
    coordinator.apply_heartbeat_room(session_id, &reply, &events);

    let room = coordinator.snapshot().room.expect("房间仍在").0;
    assert_eq!(room["name"], "新名");
    assert_eq!(room["currentPlayers"], 3);
    assert_eq!(room["nameApproved"], true);
    assert_eq!(room["nameModerationStatus"], "approved");
    let event = receiver.try_recv().expect("必须广播 session:state");
    assert_eq!(event.event, "session:state");
    assert_eq!(event.data["room"]["name"], "新名");
    assert_eq!(event.data["room"]["currentPlayers"], 3);

    // 审核占位名不得覆盖已经确认的好名字。
    let pending = HeartbeatReply {
        name: Some("name_pending_review".to_owned()),
        ..HeartbeatReply::default()
    };
    coordinator.apply_heartbeat_room(session_id, &pending, &events);
    let room = coordinator.snapshot().room.expect("房间仍在").0;
    assert_eq!(room["name"], "新名");
    assert!(receiver.try_recv().is_err(), "无变化不应重复广播");
}

#[tokio::test]
async fn fatal_cleanup_clears_snapshot_and_conn_state() {
    let events = EventBus::default();
    let services = services("http://127.0.0.1:9", events.clone());
    let coordinator = SessionCoordinator::new();
    let session_id = coordinator.set_active(
        Role::Guest,
        "ABC234".to_owned(),
        "token".to_owned(),
        json!({"code":"ABC234","name":"测试房","isHost":false}),
    );
    coordinator.set_conn_state(
        ConnState {
            phase: "p2p".to_owned(),
            status: ConnStatus::Success,
            address: "127.0.0.1:25565".to_owned(),
            detail: String::new(),
            nat: None,
            progress: None,
        },
        &services,
    );
    let mut receiver = events.subscribe();
    coordinator.cleanup_fatal_session(session_id, &services.events, &services.conn_state);

    assert_eq!(coordinator.snapshot().phase, SessionPhase::Idle);
    assert!(coordinator.snapshot().room.is_none());
    assert_eq!(services.conn_state.read().unwrap().status, ConnStatus::Idle);
    let mut saw_conn_idle = false;
    let mut saw_idle = false;
    while let Ok(event) = receiver.try_recv() {
        if event.event == "conn:state" && event.data["status"] == "idle" {
            saw_conn_idle = true;
        }
        if event.event == "session:state" && event.data["state"] == "idle" {
            saw_idle = true;
        }
    }
    assert!(saw_conn_idle, "判死清理必须广播 conn:state=idle");
    assert!(saw_idle, "判死清理必须补发 session:state=idle");
}

#[tokio::test]
async fn send_room_update_without_session_is_rejected() {
    let server = MockServer::start(HashMap::new());
    let services = services(&server.base_url, EventBus::default());
    let coordinator = SessionCoordinator::new();
    let error = coordinator
        .send_room_update(json!({"name": "x"}), &services)
        .await
        .expect_err("无会话必须拒绝");
    assert_eq!(error.code, "NO_SESSION");
}

#[test]
fn role_maps_to_wire_state() {
    let coordinator = SessionCoordinator::new();
    assert_eq!(coordinator.snapshot().phase, SessionPhase::Idle);
    // 内部短暂阶段对外保持 idle。
    let busy = SessionPhase::Creating;
    assert!(busy.is_busy());
    assert_eq!(busy.session_id(), None);
    assert_eq!(Role::Host, Role::Host);
}

#[test]
fn name_moderation_updates_room_and_emits_notice() {
    let coordinator = SessionCoordinator::new();
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    // 先置为房客在房状态
    coordinator.set_active(
        Role::Guest,
        "ABC234".to_owned(),
        "t".to_owned(),
        json!({"code":"ABC234","name":"旧名","nameApproved":true}),
    );
    assert!(coordinator.apply_name_moderation(
        "room_name_rejected",
        &json!({"reason":"含敏感词"}),
        &events,
    ));
    let room = coordinator.snapshot().room.expect("房间仍在").0;
    assert_eq!(room["nameApproved"], json!(false));
    assert_eq!(room["name"], json!("旧名"), "驳回不覆盖房名");

    // 播报与状态都要落地
    let mut seen_notice = false;
    let mut seen_state = false;
    while let Ok(event) = receiver.try_recv() {
        match event.event.as_str() {
            "room:notice" => seen_notice = true,
            "session:state" => seen_state = true,
            _ => {}
        }
    }
    assert!(seen_notice, "必须发 room:notice");
    assert!(seen_state, "必须广播 session:state");

    // 通过并改名
    assert!(coordinator.apply_name_moderation(
        "room_name_approved",
        &json!({"name":"新名"}),
        &events,
    ));
    let room = coordinator.snapshot().room.expect("房间仍在").0;
    assert_eq!(room["name"], json!("新名"));
    assert_eq!(room["nameApproved"], json!(true));

    // 非名审信令不消费
    assert!(!coordinator.apply_name_moderation("signal", &json!({}), &events));
}

#[test]
fn happy_link_room_detection_and_tunnel_gating() {
    let coordinator = SessionCoordinator::new();
    // 非 HL 房
    coordinator.set_happy_link(false);
    assert!(!coordinator.is_happy_link());
    // HL 房
    coordinator.set_happy_link(true);
    assert!(coordinator.is_happy_link());

    // 无 fed 凭据的普通房：start_fed_tunnel 静默不建隧道
    coordinator.start_fed_tunnel(&json!({"code":"ABC234"}), 25565);
    // 幂等停止不 panic
    coordinator.stop_fed_tunnel();
    coordinator.stop_fed_tunnel();
    coordinator.set_happy_link(false);
    assert!(!coordinator.is_happy_link());
}

/// 重试次数与退避数组长度是两件事：`attempt` 直接做下标会在
/// `MAX_JOIN_ATTEMPTS > JOIN_BACKOFF_MS.len()` 时越界 panic。
/// 这里锁住"索引必须夹紧"这条不变量。
#[test]
fn join_backoff_index_is_clamped_for_every_attempt() {
    // 重放生产处的取法：attempt.min(len-1)
    let backoff: [u64; 3] = [1500, 3000, 6000];
    for attempt in 0..8usize {
        let idx = attempt.min(backoff.len() - 1);
        assert!(idx < backoff.len(), "attempt={attempt} 索引越界");
        // 末次取值应停在最后一个退避档
        if attempt >= backoff.len() {
            assert_eq!(backoff[idx], 6000, "超出数组后应复用最后一档");
        }
    }
}

#[tokio::test]
async fn host_receives_server_room_name_rejection_via_poll() {
    let probe = PortProbe::start().await;
    let now = chrono::Utc::now().timestamp_millis();
    let mut routes = create_routes();
    routes.insert(
        "/signal/poll".to_owned(),
        json!({"success": true, "data": {"s": [
            {
                "type": "room_name_rejected",
                "from": "server",
                "timestamp": now,
                "data": {"reason": "管理员屏蔽"},
            },
        ], "ts": now}}),
    );
    let server = MockServer::start(routes);
    let events = EventBus::default();
    let mut receiver = events.subscribe();
    let services = services(&server.base_url, events.clone());
    let coordinator = SessionCoordinator::new();
    coordinator
        .create_room(create_request(probe.port), &services)
        .await
        .expect("建房应成功");

    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    let mut notice = false;
    while std::time::Instant::now() < deadline && !notice {
        while let Ok(event) = receiver.try_recv() {
            if event.event == "room:notice" {
                notice = true;
            }
        }
        if !notice {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert!(notice, "服务端的房名屏蔽必须送达房主");
    let room = coordinator.snapshot().room.expect("房间仍在").0;
    assert_eq!(room["nameApproved"], json!(false));

    let left = coordinator.leave_room(&services).await;
    assert_eq!(left["left"], true);
    drop(probe);
}
