use crate::api::{APIError, ApiClient};
use crate::events::{ConnState, EventBus};
use crate::overlay::ModerationState;
use crate::session::model::{
    JoinAttemptGeneration, Role, RoomSnapshot, SessionId, SessionPhase, SessionSnapshot,
};
use crate::session::runtime::{
    run_poll_loop, run_safety_net, RuntimeConfig, SessionRuntime, SIGNAL_LOOKBACK_MS,
};
use crate::session::signaling::{SignalDispatcher, SignalHandlers};
use crate::session::transport::{
    SignalingTransport, TransportOptions, WebSocketSignalingTransport,
};
use crate::settings::AppSettings;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(test)]
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::Notify;

const MAX_JOIN_ATTEMPTS: usize = 4;
const JOIN_BACKOFF_MS: [u64; 3] = [1500, 3000, 6000];
const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub struct SessionCoordinator {
    inner: Arc<CoordinatorInner>,
}

struct CoordinatorInner {
    snapshot: RwLock<SessionSnapshot>,
    generation: Mutex<JoinAttemptGeneration>,
    next_id: Mutex<u64>,
    nonce: Mutex<Option<String>>,
    code: Mutex<String>,
    token: Mutex<String>,
    role: Mutex<Option<Role>>,
    stop: Notify,
    runtime: Mutex<Option<Arc<SessionRuntime>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    // 房名审核去重状态（Go lastModerationStatus/lastModeratedName）
    moderation: Mutex<ModerationState>,
    // 房主侧 HappyLink 隧道（Go fedHostTunnels）
    fed_tunnel: Mutex<Option<Arc<crate::fed::tunnel::FedTunnelClient>>>,
    // 房客侧 HappyLink 桥（Go fedJoiner）
    fed_guest: Mutex<Option<Arc<crate::fed::connect::FedJoiner>>>,
    // 连接引擎（Go connEngine）
    engine: Mutex<Option<crate::engine::Engine>>,
    // 本会话是否 HappyLink 房（房客侧只走 fed 桥）
    happy_link: AtomicBool,
    // 服务端签发的房客身份
    guest_client_id: Mutex<String>,
    // 最近一局的服务端入口，供信令应答复用
    api: ApiClient,
    base_url: RwLock<String>,
    // 房主当前 MC 在线人数（心跳上报用；上层玩家进出时更新）
    mc_player_count: Arc<AtomicU32>,
    // 本机负载（心跳上报用）
    load: Arc<crate::session::runtime::AtomicLoad>,
}

impl std::fmt::Debug for CoordinatorInner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CoordinatorInner")
            .field("snapshot", &self.snapshot)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoomRequest {
    pub name: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub category: String,
    pub visible: Option<bool>,
    pub host_port: u16,
    #[serde(default)]
    pub loader: String,
    #[serde(default)]
    pub game_version: String,
    #[serde(default)]
    pub client_tag: String,
    /// 房间人数上限；未提供时沿用历史默认 20（服务端会 clamp 2..100）。
    #[serde(default)]
    pub max_players: Option<i32>,
    /// 认证类型（默认 OFFLINE，仅影响服务端展示与正版校验提示）。
    #[serde(default)]
    pub auth_type: String,
    /// MC 协议号（Via 加载时由插件侧提供；0 表示未知，不上报）。
    #[serde(default)]
    pub protocol_version: Option<i32>,
    /// 房主内置 PeerServer 端口（0=未启动，不上报）。
    #[serde(default)]
    pub peer_port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JoinRoomRequest {
    pub code: String,
    #[serde(default)]
    pub password: String,
    /// 加入者 MC 版本：服务端透传给房主做入房前版本预检（缺失则房主端不预检）。
    #[serde(default)]
    pub game_version: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoomWire {
    pub name: String,
    pub max_players: i32,
    pub host_port: u16,
    #[serde(rename = "natType")]
    pub nat_type: String,
    pub visible: bool,
    pub category: String,
    #[serde(rename = "gameVersion")]
    pub game_version: String,
    pub loader: String,
    #[serde(rename = "clientType")]
    pub client_type: String,
    #[serde(rename = "clientProtocolVersion")]
    pub client_protocol_version: u32,
    #[serde(rename = "clientCapabilities")]
    pub client_capabilities: Vec<String>,
    #[serde(rename = "modVersion")]
    pub mod_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_tag: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub password: String,
    /// 认证类型：Java 恒发（缺省 OFFLINE）。
    #[serde(rename = "authType")]
    pub auth_type: String,
    /// MC 协议号；None 不发（同 Java `if (protocolVersion > 0)`）。
    #[serde(rename = "protocolVersion", skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<i32>,
    /// 房主内置 PeerServer 端口；None 不发。
    #[serde(rename = "peerPort", skip_serializing_if = "Option::is_none")]
    pub peer_port: Option<u16>,
    /// 房主公网 IPv6；空串不发。
    #[serde(rename = "hostIpv6", skip_serializing_if = "String::is_empty")]
    pub host_ipv6: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreatedRoom {
    code: String,
    host_token: String,
    name: String,
    host_ip: String,
    host_port: u16,
    /// 服务端在无公网 IPv6 时显式返回 null（不是缺字段），
    /// 只用 `#[serde(default)]` 会解析失败 → 建房整体 INTERNAL。
    #[serde(default, deserialize_with = "empty_string_from_null")]
    host_ipv6: String,
    expires_in: i64,
    #[serde(default)]
    fed: Option<Value>,
}

/// null → 空串（服务端无 IPv6 时显式回 null）。
fn empty_string_from_null<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JoinedRoom {
    client_token: String,
    client_id: String,
    room: Option<Value>,
}

pub struct SessionServices {
    pub api: ApiClient,
    pub base_url: String,
    pub events: EventBus,
    pub conn_state: Arc<RwLock<ConnState>>,
    pub capabilities: Vec<String>,
    // 房主 mods_request 应答依赖；未注入则不注册该 handler
    pub modsync: Option<crate::modsync::ModSyncService>,
    pub logs: Option<crate::logupload::LogUploadManager>,
    pub host_probe_enabled: bool,
    /// 中继节点 HTTP 基地址：用于 P2P 补模直传（房主上传本地 jar）。
    /// 无可用节点时为 None，补模索要会直接回 ok=false。
    pub relay_base_url: Option<String>,
}

impl Default for SessionCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionCoordinator {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CoordinatorInner {
                snapshot: RwLock::new(SessionSnapshot::default()),
                generation: Mutex::new(JoinAttemptGeneration::default()),
                next_id: Mutex::new(1),
                nonce: Mutex::new(None),
                code: Mutex::new(String::new()),
                token: Mutex::new(String::new()),
                role: Mutex::new(None),
                stop: Notify::new(),
                runtime: Mutex::new(None),
                tasks: Mutex::new(Vec::new()),
                moderation: Mutex::new(ModerationState::default()),
                fed_tunnel: Mutex::new(None),
                fed_guest: Mutex::new(None),
                engine: Mutex::new(None),
                guest_client_id: Mutex::new(String::new()),
                happy_link: AtomicBool::new(false),
                api: ApiClient::new(),
                base_url: RwLock::new(String::new()),
                mc_player_count: Arc::new(AtomicU32::new(0)),
                load: Arc::new(crate::session::runtime::AtomicLoad::default()),
            }),
        }
    }

    /// 上报房主当前 MC 在线人数（心跳每拍读取）。
    pub fn set_mc_player_count(&self, count: u32) {
        self.inner
            .mc_player_count
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    /// 上报本机负载（0.0~1.0，心跳每拍读取）。
    pub fn set_load(&self, load: f32) {
        self.inner.load.set(load);
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        self.inner.snapshot.read().unwrap().clone()
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.lock().unwrap().current()
    }

    pub fn bump_generation(&self) -> u64 {
        self.inner.generation.lock().unwrap().begin()
    }

    fn try_begin(&self, phase: SessionPhase) -> Result<u64, APIError> {
        let mut snapshot = self.inner.snapshot.write().unwrap();
        if snapshot.busy() {
            return Err(APIError::new("SESSION_ACTIVE", "请先退出当前房间再操作"));
        }
        *snapshot = SessionSnapshot { phase, room: None };
        Ok(self.bump_generation())
    }

    fn release(&self) {
        *self.inner.snapshot.write().unwrap() = SessionSnapshot::default();
    }

    fn next_session_id(&self) -> SessionId {
        let mut next = self.inner.next_id.lock().unwrap();
        let id = SessionId(*next);
        *next = next.saturating_add(1).max(1);
        id
    }

    fn nonce(&self) -> String {
        let mut nonce = self.inner.nonce.lock().unwrap();
        if nonce.is_none() {
            *nonce = Some(hex::encode(rand::random::<[u8; 16]>()));
        }
        nonce.clone().unwrap_or_default()
    }

    pub(crate) fn set_active(
        &self,
        role: Role,
        code: String,
        token: String,
        room: Value,
    ) -> SessionId {
        let id = self.next_session_id();
        *self.inner.code.lock().unwrap() = code;
        *self.inner.token.lock().unwrap() = token;
        *self.inner.role.lock().unwrap() = Some(role);
        *self.inner.snapshot.write().unwrap() = SessionSnapshot {
            phase: match role {
                Role::Host => SessionPhase::Hosting(id),
                Role::Guest => SessionPhase::InRoom(id),
            },
            room: Some(RoomSnapshot(room)),
        };
        id
    }

    /// 建连接引擎并绑定本局（Go newConnEngine + bindSession）。
    fn build_engine(
        &self,
        role: Role,
        code: &str,
        token: &str,
        services: &SessionServices,
    ) -> crate::engine::Engine {
        let io = Arc::new(SessionEngineIo {
            events: services.events.clone(),
            api: services.api.clone(),
            base_url: services.base_url.clone(),
            conn_state: services.conn_state.clone(),
            coordinator: self.clone(),
            logs: services.logs.clone(),
            // 补模直传需要：本地 mods 目录 + 中继节点基地址
            modsync: services.modsync.clone(),
            relay_base: services.relay_base_url.clone(),
        });
        let engine = crate::engine::Engine::with_io(io);
        let is_host = role == Role::Host;
        let mut binding = if is_host {
            let host_port = self
                .snapshot()
                .room
                .as_ref()
                .and_then(|room| room.0.get("hostPort"))
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            crate::engine::SessionBinding::host(code, token, host_port)
        } else {
            crate::engine::SessionBinding::guest(code, token, self.guest_client_id())
        };
        binding = binding.with_room(self.snapshot().room.map(|room| room.0));
        engine.bind_session(binding);
        engine
    }

    /// 房客 clientId：只认服务端 join 回包。
    pub fn guest_client_id(&self) -> String {
        self.inner.guest_client_id.lock().unwrap().clone()
    }

    fn set_guest_client_id(&self, client_id: String) {
        *self.inner.guest_client_id.lock().unwrap() = client_id;
    }

    /// 停止当前会话数据面（退房时调）。
    /// 引擎被后台任务共享持有：必须 teardown 置 bound=false 并拆桥/停循环，
    /// 只丢引用会让旧引擎继续用失效 token 发信令、占着旧桥端口。
    fn stop_engine(&self) {
        if let Some(engine) = self.inner.engine.lock().unwrap().take() {
            engine.teardown();
        }
    }

    /// 会话激活后启动心跳、信令循环与安全网。
    fn start_runtime(
        &self,
        session_id: SessionId,
        role: Role,
        code: String,
        token: String,
        services: &SessionServices,
    ) {
        self.stop_runtime();
        let runtime = Arc::new(SessionRuntime::new(
            session_id,
            RuntimeConfig {
                code: code.clone(),
                token: token.clone(),
                is_host: role == Role::Host,
                base_url: services.base_url.clone(),
                since: 0,
                // 与 engine/coordinator 共享：连接引擎报玩家数，这里心跳读同一份。
                mc_player_count: self.inner.mc_player_count.clone(),
                load: self.inner.load.clone(),
            },
            services.events.clone(),
        ));
        {
            // 服务端判死（房间过期/被关闭）：在独立任务里清空会话与连接态，
            // 否则 GUI 收到 closed 已退出，轮询 GetSessionState 的悬浮窗却还停在房里。
            let weak_inner = Arc::downgrade(&self.inner);
            let fatal_events = services.events.clone();
            let fatal_conn = services.conn_state.clone();
            runtime.set_fatal_hook(Arc::new(move || {
                let Some(inner) = weak_inner.upgrade() else {
                    return;
                };
                let coordinator = SessionCoordinator { inner };
                let events = fatal_events.clone();
                let conn_state = fatal_conn.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        coordinator.cleanup_fatal_session(session_id, &events, &conn_state);
                    });
                }
            }));
        }
        let since = chrono::Utc::now().timestamp_millis() - SIGNAL_LOOKBACK_MS;
        let dispatcher = Arc::new(SignalDispatcher::new(role, since));
        *self.inner.base_url.write().unwrap() = services.base_url.clone();
        // 连接引擎：绑会话后接管数据面（Go bindSession）
        let engine = self.build_engine(role, &code, &token, services);
        wire_dispatcher_to_engine(&dispatcher, &engine);
        *self.inner.engine.lock().unwrap() = Some(engine.clone());
        dispatcher.set_handlers(signal_handlers(
            services.events.clone(),
            self.clone(),
            services.modsync.clone(),
            Some(engine.clone()),
        ));
        let options = TransportOptions::new(
            services.base_url.clone(),
            code.clone(),
            token.clone(),
            role == Role::Host,
        );
        let ws_transport: Box<dyn SignalingTransport> = Box::new(WebSocketSignalingTransport::new(
            services.base_url.clone(),
            services.api.clone(),
        ));
        let transport = Arc::new(tokio::sync::Mutex::new(ws_transport));
        let mut handles = Vec::with_capacity(3);
        let heartbeat_runtime = runtime.clone();
        let heartbeat_transport = transport.clone();
        let heartbeat_engine = engine.clone();
        let heartbeat_coordinator = self.clone();
        let heartbeat_events = services.events.clone();
        handles.push(tokio::spawn(async move {
            let mut interval = crate::session::runtime::DEFAULT_HEARTBEAT_INTERVAL;
            let mut failures = 0_u32;
            let mut heartbeat_cancel = heartbeat_runtime.cancellation();
            loop {
                if *heartbeat_cancel.borrow() {
                    return;
                }
                let reply = {
                    let mut guard = heartbeat_transport.lock().await;
                    heartbeat_runtime
                        .heartbeat_once_with_nat(
                            guard.as_mut(),
                            &heartbeat_engine.nat_type_key(),
                            crate::overlay::topology::topology_overlay_port(),
                        )
                        .await
                };
                let mut wait = interval;
                match reply {
                    Ok(reply) => {
                        failures = 0;
                        heartbeat_runtime.exit_signaling_degraded_if_any();
                        if let Some(seconds) = reply.heartbeat_interval.filter(|value| *value > 0) {
                            interval = std::time::Duration::from_secs(seconds as u64);
                        }
                        // 心跳回包是服务端房间真值（人数 / 房名审核结果 / 占位名），
                        // 之前只取 interval 与 topology，其余字段全丢 → 两端都等不到更新。
                        heartbeat_coordinator.apply_heartbeat_room(
                            session_id,
                            &reply,
                            &heartbeat_events,
                        );
                        // 服务端随心跳下发的拓扑指令：交给拓扑客户端执行
                        // （对齐 Java RoomManager → TopologyClient.handleTopologyInstruction）。
                        // 之前这个字段整个被丢弃，拓扑中继优化在 app 端几乎不生效。
                        if let Some(instruction) = reply.topology {
                            // 服务端下发的是 {nodeID: 指令} 映射；逐条交给拓扑客户端执行。
                            if let Some(map) = instruction.as_object() {
                                for value in map.values() {
                                    crate::overlay::topology_handle_instruction(value);
                                }
                            }
                        }
                    }
                    Err(crate::session::runtime::HeartbeatFailure::Fatal(message)) => {
                        heartbeat_runtime.fatal(&message);
                        return;
                    }
                    Err(crate::session::runtime::HeartbeatFailure::Soft) => {
                        // 服务器有应答（403/404 等临时错误）：不计失败、不退避。
                        // heartbeat_once_with_nat 内部已退出降级态并记日志。
                        failures = 0;
                    }
                    Err(crate::session::runtime::HeartbeatFailure::Transient) => {
                        failures = failures.saturating_add(1);
                        if failures >= crate::session::runtime::SIGNALING_DEGRADED_THRESHOLD {
                            // 降级保活：房间与 P2P 数据面不动，只把心跳放慢到 30s 探活。
                            // 这正是模组 enterSignalingDegraded 的语义——弱网/限流期间
                            // 宁可保活也不判死，恢复后自动回到正常节奏。
                            heartbeat_runtime.enter_signaling_degraded();
                            wait = crate::session::runtime::SIGNALING_DEGRADED_INTERVAL;
                        } else if failures >= crate::session::runtime::MAX_HEARTBEAT_FAILURES {
                            wait = crate::session::runtime::HEARTBEAT_MAX_BACKOFF;
                        }
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = heartbeat_cancel.changed() => {
                        if *heartbeat_cancel.borrow() { return; }
                    }
                }
            }
        }));
        let poll_runtime = runtime.clone();
        let poll_transport = transport.clone();
        let poll_options = options.clone();
        let poll_dispatcher = dispatcher.clone();
        handles.push(tokio::spawn(async move {
            let _ = run_poll_loop(
                poll_runtime.clone(),
                poll_transport,
                poll_options,
                poll_dispatcher,
                poll_runtime.cancellation(),
                None,
            )
            .await;
        }));
        let net_runtime = runtime.clone();
        let net_transport = transport.clone();
        let net_options = options.clone();
        let net_dispatcher = dispatcher.clone();
        handles.push(tokio::spawn(run_safety_net(
            net_runtime.clone(),
            net_transport,
            net_options,
            net_dispatcher,
            net_runtime.cancellation(),
        )));
        *self.inner.runtime.lock().unwrap() = Some(runtime.clone());
        *self.inner.tasks.lock().unwrap() = handles;
        if let Some(topology) = crate::overlay::topology::TopologyClient::get() {
            let topology = topology.clone();
            let topology_code = code.clone();
            let topology_token = token.clone();
            let topology_guest = self.guest_client_id();
            let is_host = role == Role::Host;
            tokio::spawn(async move {
                topology
                    .on_room_joined(&topology_code, &topology_token, is_host, &topology_guest, 0)
                    .await;
            });
        }
    }

    fn stop_runtime(&self) {
        if let Some(runtime) = self.inner.runtime.lock().unwrap().take() {
            runtime.cancel();
        }
        let handles = std::mem::take(&mut *self.inner.tasks.lock().unwrap());
        for handle in handles {
            handle.abort();
        }
    }

    pub fn current_auth(&self) -> (String, String, Role, SessionId) {
        let session_id = self.snapshot().phase.session_id().unwrap_or(SessionId(0));
        (
            self.inner.code.lock().unwrap().clone(),
            self.inner.token.lock().unwrap().clone(),
            self.inner.role.lock().unwrap().unwrap_or(Role::Guest),
            session_id,
        )
    }

    pub async fn cancellation(&self) {
        self.inner.stop.notified().await;
    }

    pub fn interrupt(&self) {
        self.inner.stop.notify_waiters();
    }

    async fn wait_or_interrupt(&self, duration: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(duration) => {}
            _ = self.inner.stop.notified() => {}
        }
    }

    pub async fn create_room(
        &self,
        request: CreateRoomRequest,
        services: &SessionServices,
    ) -> Result<Value, APIError> {
        validate_create(&request)?;
        let generation = self.try_begin(SessionPhase::Creating)?;
        let result = self.create_room_inner(request, generation, services).await;
        if result.is_err() || matches!(self.snapshot().phase, SessionPhase::Creating) {
            self.release();
        }
        result
    }

    async fn create_room_inner(
        &self,
        request: CreateRoomRequest,
        generation: u64,
        services: &SessionServices,
    ) -> Result<Value, APIError> {
        if !self.inner.generation.lock().unwrap().is_current(generation) {
            return Err(APIError::new("CANCELLED", "create chain superseded"));
        }
        if !probe_host_port(request.host_port).await {
            return Err(APIError::new(
                "PORT_NOT_LISTENING",
                format!(
                    "端口 {} 没有服务在监听，请先在 MC 开好局域网或启动服务端",
                    request.host_port
                ),
            ));
        }
        let settings = AppSettings::load(crate::settings::default_settings_path());
        let mut client_tag = settings.client_tag;
        if !request.client_tag.trim().is_empty() {
            let clean = crate::settings::sanitize_client_tag(&request.client_tag)
                .map_err(|error| APIError::new("INVALID_PARAMS", error.to_string()))?;
            if clean.is_empty() {
                return Err(APIError::new(
                    "INVALID_PARAMS",
                    "clientTag 没有可用字符（允许：字母/数字/下划线/连字符/中文/单个空格）",
                ));
            }
            client_tag = clean;
        }
        let loader = nonempty_or_unknown(&request.loader);
        let game_version = nonempty_or_unknown(&request.game_version);
        let request_host_port = request.host_port;
        // 公网 IPv6 由 /stun 提供（Java RoomManager 同样在 create 前拉一次）。
        // 取不到就不带该字段：服务端只在有值时落库，缺省等价于"未知"。
        let host_ipv6 = match services
            .api
            .get::<Value>(&services.base_url, "/stun", &Default::default())
            .await
        {
            Ok(data) => data
                .get("ipv6")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Err(_) => String::new(),
        };
        let max_players = request.max_players.unwrap_or(20).clamp(2, 100);
        let auth_type = if request.auth_type.trim().is_empty() {
            "OFFLINE".to_owned()
        } else {
            request.auth_type.trim().to_owned()
        };
        let body = CreateRoomWire {
            name: request.name.clone(),
            max_players,
            host_port: request.host_port,
            nat_type: "unknown".to_owned(),
            visible: request.visible.unwrap_or(true),
            category: request.category.clone(),
            game_version: game_version.clone(),
            loader: loader.clone(),
            client_type: "app".to_owned(),
            client_protocol_version: crate::CLIENT_PROTOCOL_VERSION,
            client_capabilities: services.capabilities.clone(),
            mod_version: crate::APP_VERSION.to_owned(),
            client_tag,
            password: request.password,
            auth_type,
            // 0 视为未知，按 Java 口径不发该字段。
            protocol_version: request.protocol_version.filter(|v| *v > 0),
            peer_port: request.peer_port.filter(|v| *v > 0),
            host_ipv6,
        };
        let created: CreatedRoom = services
            .api
            .post(&services.base_url, "/room/create", &body)
            .await?;
        let has_password = !body.password.is_empty();
        let mut room = json!({
            "code": created.code,
            "name": created.name,
            "hostIp": created.host_ip,
            "hostPort": created.host_port,
            "hostIpv6": created.host_ipv6,
            "maxPlayers": 20,
            "currentPlayers": 1,
            "hasPassword": has_password,
            "category": request.category,
            "gameVersion": game_version,
            "loader": loader,
            "clientType": "app",
            "visible": request.visible.unwrap_or(true),
            "expiresIn": created.expires_in,
            "isHost": true
        });
        if let Some(fed) = created.fed {
            crate::fed_state::apply_fed_create_payload(
                room.as_object_mut().expect("房间对象"),
                Some(&fed),
            );
        }
        if !self.inner.generation.lock().unwrap().is_current(generation) {
            return Err(APIError::new("CANCELLED", "create chain superseded"));
        }
        // 新一局开始前清掉上一局遗留的连接态，悬浮窗/GUI 才不会先读到旧地址。
        Self::clear_conn_state(&services.conn_state, &services.events);
        self.set_active(
            Role::Host,
            created.code.clone(),
            created.host_token.clone(),
            room.clone(),
        );
        self.start_runtime(
            self.snapshot().phase.session_id().unwrap_or(SessionId(0)),
            Role::Host,
            created.code.clone(),
            created.host_token.clone(),
            services,
        );
        // 房主建房后武装 HL 隧道（Go startFedTunnelForRoom）
        self.set_happy_link(
            room.as_object()
                .is_some_and(crate::fed_state::room_is_happy_link),
        );
        self.start_fed_tunnel(&room, created.host_port);
        self.arm_session_logs(&created.code, true, services);
        self.start_host_session_probe(&room, request_host_port, services);
        // 开房即预收集映射端口并保活：房客到达时映射已温热，省一次 STUN。
        self.start_host_port_precollect(created.host_port);
        self.start_peer_server(services).await;
        services
            .events
            .emit("session:state", json!({"state":"hosting","room":room}));
        Ok(json!({
            "code": created.code,
            "hostToken": created.host_token,
            "name": created.name,
            "hostIp": created.host_ip,
            "hostPort": created.host_port,
            "expiresIn": created.expires_in
        }))
    }

    pub async fn join_room(
        &self,
        request: JoinRoomRequest,
        services: &SessionServices,
    ) -> Result<Value, APIError> {
        let code = request.code.trim().to_ascii_uppercase();
        if !valid_join_code(&code) {
            return Err(APIError::new(
                "INVALID_PARAMS",
                "房间码必须为 6 位（字符集 A-Z 去掉 I/O、2-9 去掉 0/1）",
            ));
        }
        let generation = self.try_begin(SessionPhase::Joining)?;
        if let Some(logs) = &services.logs {
            logs.disarm();
        }
        let result = self
            .join_room_inner(
                code,
                request.password,
                request.game_version,
                generation,
                services,
            )
            .await;
        if result.is_err() || matches!(self.snapshot().phase, SessionPhase::Joining) {
            if let Some(logs) = &services.logs {
                logs.disarm();
            }
            self.release();
        }
        result
    }

    async fn join_room_inner(
        &self,
        code: String,
        password: String,
        game_version: String,
        generation: u64,
        services: &SessionServices,
    ) -> Result<Value, APIError> {
        let mut body = json!({
            "code": code,
            "clientType": "app",
            "clientProtocolVersion": crate::CLIENT_PROTOCOL_VERSION,
            "clientCapabilities": services.capabilities,
            "modVersion": crate::APP_VERSION,
            "idempotencyKey": self.nonce()
        });
        // 服务端会把它透传给房主做入房前版本预检；空串不发（老行为）。
        let game_version = game_version.trim();
        if !game_version.is_empty() {
            body["gameVersion"] = Value::String(game_version.to_owned());
        }
        if !password.is_empty() {
            body["password"] = Value::String(password);
        }
        let mut last_error = None;
        self.start_peer_server(services).await;
        for attempt in 0..MAX_JOIN_ATTEMPTS {
            if !self.inner.generation.lock().unwrap().is_current(generation) {
                last_error = Some(APIError::new("CANCELLED", "join chain superseded"));
                break;
            }
            match services
                .api
                .post::<JoinedRoom>(&services.base_url, "/room/join", &body)
                .await
            {
                Ok(joined) => {
                    if !self.inner.generation.lock().unwrap().is_current(generation) {
                        return Err(APIError::new("CANCELLED", "join chain superseded"));
                    }
                    let mut room = joined.room.unwrap_or_else(|| json!({}));
                    let object = room
                        .as_object_mut()
                        .ok_or_else(|| APIError::new("INTERNAL", "加入响应 room 必须是对象"))?;
                    object.insert("code".to_owned(), Value::String(code.clone()));
                    object.insert("isHost".to_owned(), Value::Bool(false));
                    // 服务端没回 clientType 时**不要**替它编一个 "app"：房主可能是模组房，
                    // 硬写 "app" 会让房间页显示"对方为应用端房间"、连接失败时还按"其他游戏"给提示，
                    // 全是错的。留空由前端显示"未知"，宁缺毋滥。
                    object
                        .entry("clientType")
                        .or_insert_with(|| Value::String(String::new()));
                    object
                        .entry("fedSource")
                        .or_insert_with(|| Value::String(String::new()));
                    object
                        .entry("fedAddress")
                        .or_insert_with(|| Value::String(String::new()));
                    crate::fed_state::apply_fed_join_payload(object);
                    self.set_guest_client_id(joined.client_id.clone());
                    // HappyLink 房：房客只走 fed 桥，不走 P2P/中继
                    self.set_happy_link(
                        room.as_object()
                            .is_some_and(crate::fed_state::room_is_happy_link),
                    );
                    Self::clear_conn_state(&services.conn_state, &services.events);
                    self.set_active(
                        Role::Guest,
                        code.clone(),
                        joined.client_token.clone(),
                        room.clone(),
                    );
                    self.start_fed_guest(&room, services);
                    self.start_runtime(
                        self.snapshot().phase.session_id().unwrap_or(SessionId(0)),
                        Role::Guest,
                        code.clone(),
                        joined.client_token.clone(),
                        services,
                    );
                    self.arm_session_logs(&code, false, services);
                    services
                        .events
                        .emit("session:state", json!({"state":"in_room","room":room}));
                    return Ok(json!({
                        "clientToken": joined.client_token,
                        "clientId": joined.client_id,
                        "room": room
                    }));
                }
                Err(error) => {
                    // QUEUED / SERVER_BUSY：服务端过载排队（503 + position）。
                    // 这是"等一会儿就能进"的临时状态，必须重试——不重试会让高负载时段
                    // 直接建房/加房失败；Java 走 TRANSIENT_ERRORS 集合同样重试。
                    let retryable = matches!(
                        error.code.as_str(),
                        "NETWORK_ERROR"
                            | "CDN_ERROR"
                            | "RATE_LIMITED"
                            | "NETWORK"
                            | "QUEUED"
                            | "SERVER_BUSY"
                    );
                    services.events.emit(
                        "net:log",
                        json!({"level":"warn","msg":format!("join_attempt_failed attempt={}/{} err={}",attempt+1,MAX_JOIN_ATTEMPTS,error)}),
                    );
                    // 限流窗口是分钟级：服务端 Retry-After 说明了还要等多久，
                    // 按固定短退避重试只会在窗口内再撞同一堵墙。
                    // 索引必须夹紧：重试次数与退避数组长度是两件事，
                    // 直接下标会在 attempts > backoff.len() 时越界 panic。
                    let base_ms = JOIN_BACKOFF_MS[attempt.min(JOIN_BACKOFF_MS.len() - 1)];
                    let wait_ms = if error.retry_after_secs > 0 {
                        Duration::from_millis(base_ms)
                            .max(Duration::from_secs(error.retry_after_secs))
                    } else {
                        Duration::from_millis(base_ms)
                    };
                    // 限流等待是分钟级，必须让用户看见"在等什么"，否则就是静默卡住。
                    if error.retry_after_secs > 0 {
                        services.events.emit(
                            "net:log",
                            json!({"level":"info","msg":format!(
                                "限流中：服务端要求 {} 秒后重试（第 {}/{} 次）",
                                error.retry_after_secs, attempt + 1, MAX_JOIN_ATTEMPTS)}),
                        );
                    }
                    last_error = Some(error);
                    if !retryable || attempt + 1 >= MAX_JOIN_ATTEMPTS {
                        break;
                    }
                    self.wait_or_interrupt(wait_ms).await;
                    if !self.inner.generation.lock().unwrap().is_current(generation) {
                        last_error = Some(APIError::new("CANCELLED", "join chain superseded"));
                        break;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| APIError::new("NETWORK", "加入房间失败")))
    }

    fn arm_session_logs(&self, code: &str, is_host: bool, services: &SessionServices) {
        if let Some(logs) = &services.logs {
            logs.arm(code, is_host);
        }
    }

    async fn start_peer_server(&self, services: &SessionServices) {
        let coordinator = self.clone();
        let cache: crate::net::peer_server::PeerCacheProvider = Arc::new(move || {
            let room = coordinator.snapshot().room.map(|room| room.0);
            crate::net::peer_server::PeerCacheValues {
                game_version: room
                    .as_ref()
                    .and_then(|room| room.get("gameVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                server_protocol_version: 0,
                mods: Vec::new(),
                geyser_loaded: false,
                voxlink_version: crate::APP_VERSION.to_owned(),
            }
        });
        let room_coordinator = self.clone();
        let room_provider: crate::net::peer_server::PeerRoomProvider = Arc::new(move || {
            let snapshot = room_coordinator.snapshot();
            let room = snapshot.room.map(|room| room.0)?;
            let (_, token, _, _) = room_coordinator.current_auth();
            Some((
                room.as_object()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                token,
            ))
        });
        let port =
            crate::net::peer_server::start_peer_server(Some(cache), Some(room_provider), None)
                .await;
        if port > 0 {
            services.events.emit(
                "net:log",
                json!({"level":"info","msg":format!("peer_server_started port={port}")}),
            );
        }
    }

    /// 房主开房即预收集映射端口并保活（对齐 Java HostPortPrecollect）。
    /// 与房客到达后再采 STUN 相比，省掉约 1~3 秒。
    fn start_host_port_precollect(&self, host_port: u16) {
        crate::relay::precollect::clear();
        let token = crate::relay::precollect::new_token();
        tokio::spawn(async move {
            crate::relay::precollect::run(host_port, token).await;
        });
    }

    fn start_host_session_probe(&self, room: &Value, host_port: u16, services: &SessionServices) {
        if !services.host_probe_enabled {
            return;
        }
        let settings = AppSettings::load(crate::settings::default_settings_path()).normalized();
        if !settings.auto_upnp() {
            return;
        }
        let code = room
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let name = room
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let host_ip = room
            .get("hostIp")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let host_ipv6 = room
            .get("hostIpv6")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let api = services.api.clone();
        let base_url = services.base_url.clone();
        let coordinator = self.clone();
        tokio::spawn(async move {
            let mut effective_port = i32::from(host_port);
            if let Ok(tcp) = crate::net::upnp::upnp_open_port(host_port, &name).await {
                if tcp.success {
                    effective_port = i32::from(tcp.external_port);
                }
            } else if let Ok(udp) = crate::net::upnp::upnp_open_udp_port(host_port, &name).await {
                if udp.success {
                    effective_port = i32::from(udp.external_port);
                }
            }
            let groups = crate::protocol::stun_probe::stun_server_groups_from_detector();
            let probe = crate::protocol::stun_probe::stun_probe_async(&groups)
                .join()
                .await;
            let nat_type = probe.nat_type.key().to_owned();
            if coordinator
                .update_host_nat(&code, &nat_type, effective_port)
                .await
            {
                let _ = crate::net::port_status::probe_created_room_ports(
                    &api,
                    &base_url,
                    &host_ip,
                    &host_ipv6,
                    effective_port,
                )
                .await;
            }
        });
    }

    async fn update_host_nat(&self, code: &str, nat_type: &str, effective_port: i32) -> bool {
        let (current_code, token, role, session_id) = self.current_auth();
        if current_code != code
            || role != Role::Host
            || self.snapshot().phase.session_id() != Some(session_id)
        {
            return false;
        }
        let (name, category, visible) = {
            let mut snapshot = self.inner.snapshot.write().unwrap();
            let Some(room) = snapshot.room.as_mut() else {
                return false;
            };
            let object = room.0.as_object_mut().expect("房间对象");
            object.insert("natType".to_owned(), json!(nat_type));
            if effective_port > 0 {
                object.insert("hostPort".to_owned(), json!(effective_port));
            }
            (
                object
                    .get("name")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
                object
                    .get("category")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
                object
                    .get("visible")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )
        };
        let base_url = self.inner.base_url.read().unwrap().clone();
        let body = json!({
            "code": current_code,
            "token": token,
            "isHost": true,
            "name": name,
            "category": category,
            "visible": visible
        });
        self.inner
            .api
            .post::<Value>(&base_url, "/room/update", &body)
            .await
            .is_ok()
    }

    fn stop_peer_server(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async { crate::net::peer_server::stop_peer_server().await });
        }
    }

    pub async fn leave_room(&self, services: &SessionServices) -> Value {
        let snapshot = self.snapshot();
        let had_session = snapshot.phase.session_id().is_some();
        let (code, token, role, _) = self.current_auth();
        if !had_session {
            return json!({"left":false});
        }
        self.interrupt();
        self.bump_generation();
        self.stop_runtime();
        // 退房统一拆数据面与 HL 隧道
        self.stop_engine();
        self.stop_fed_tunnel();
        self.stop_fed_guest();
        crate::relay::precollect::clear();
        self.set_happy_link(false);
        self.set_guest_client_id(String::new());
        if let Some(logs) = &services.logs {
            logs.disarm();
        }
        crate::net::port_status::reset_port_status_on_leave();
        self.stop_peer_server();
        if let Some(topology) = crate::overlay::topology::TopologyClient::get() {
            let topology = topology.clone();
            tokio::spawn(async move { topology.on_room_left().await });
        }
        *self.inner.snapshot.write().unwrap() = SessionSnapshot::default();
        let api = services.api.clone();
        let base_url = services.base_url.clone();
        tokio::spawn(async move {
            let _ = api
                .do_request(
                    &base_url,
                    reqwest::Method::POST,
                    "/room/leave",
                    &Default::default(),
                    Some(&json!({"code":code,"token":token,"isHost":role == Role::Host})),
                )
                .await;
        });
        *self.inner.code.lock().unwrap() = String::new();
        *self.inner.token.lock().unwrap() = String::new();
        *self.inner.role.lock().unwrap() = None;
        // 离房必须把连接态也归零：否则下一局会先读到上一局的连通地址/绿灯。
        Self::clear_conn_state(&services.conn_state, &services.events);
        services
            .events
            .emit("session:state", json!({"state":"idle"}));
        json!({"left":true})
    }

    pub async fn send_room_update(
        &self,
        request: Value,
        services: &SessionServices,
    ) -> Result<Value, APIError> {
        let object = request
            .as_object()
            .ok_or_else(|| APIError::new("INVALID_PARAMS", "参数必须是 JSON 对象"))?;
        let (mut code, mut token, role, session_id) = self.current_auth();
        if let Some(value) = object.get("code").and_then(Value::as_str) {
            code = value.to_owned();
        }
        if let Some(value) = object.get("token").and_then(Value::as_str) {
            token = value.to_owned();
        }
        if code.is_empty()
            || token.is_empty()
            || role != Role::Host
            || self.snapshot().phase.session_id() != Some(session_id)
        {
            return Err(APIError::new("NO_SESSION", "当前没有房间会话"));
        }
        let mut body = serde_json::Map::new();
        for key in ["name", "category", "visible", "password"] {
            if let Some(value) = object.get(key) {
                body.insert(key.to_owned(), value.clone());
            }
        }
        body.insert("code".to_owned(), Value::String(code));
        body.insert("token".to_owned(), Value::String(token));
        body.insert("isHost".to_owned(), Value::Bool(true));
        let response: Value = services
            .api
            .post::<Value>(&services.base_url, "/room/update", &body)
            .await?;
        // 服务端已接受更新：本地快照同步落地并广播 session:state，
        // 否则 GUI / 悬浮窗轮询拿到的仍是旧房名、旧“大厅可见”状态。
        let mut changed = false;
        {
            let mut snapshot = self.inner.snapshot.write().unwrap();
            if snapshot.phase.session_id() == Some(session_id) {
                if let Some(room) = snapshot.room.as_mut().and_then(|r| r.0.as_object_mut()) {
                    if let Some(name) = response
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        let existing = room.get("name").and_then(Value::as_str).unwrap_or("");
                        let existing_good =
                            !existing.is_empty() && existing != "name_pending_review";
                        // 占位名不得覆盖本地已有的好名字（等审核通过再替换）。
                        if !(name == "name_pending_review" && existing_good) && existing != name {
                            room.insert("name".to_owned(), Value::String(name.to_owned()));
                            changed = true;
                        }
                    }
                    if let Some(approved) = response.get("nameApproved").and_then(Value::as_bool) {
                        if room.get("nameApproved").and_then(Value::as_bool) != Some(approved) {
                            room.insert("nameApproved".to_owned(), Value::Bool(approved));
                            changed = true;
                        }
                    }
                    if let Some(raw_category) = object.get("category").and_then(Value::as_str) {
                        let mut category = raw_category.trim().to_lowercase();
                        if category.is_empty() {
                            category = "other".to_owned();
                        }
                        let category: String = category.chars().take(32).collect();
                        if room.get("category").and_then(Value::as_str) != Some(category.as_str()) {
                            room.insert("category".to_owned(), Value::String(category));
                            changed = true;
                        }
                    }
                    if let Some(visible) = object.get("visible").and_then(Value::as_bool) {
                        if room.get("visible").and_then(Value::as_bool) != Some(visible) {
                            room.insert("visible".to_owned(), Value::Bool(visible));
                            changed = true;
                        }
                    }
                    if let Some(password) = object.get("password") {
                        let has_password = password.as_str().is_some_and(|value| !value.is_empty());
                        if room.get("hasPassword").and_then(Value::as_bool) != Some(has_password) {
                            room.insert("hasPassword".to_owned(), Value::Bool(has_password));
                            changed = true;
                        }
                        // 与服务端一致：清空密码且本次没显式指定 visible 时，房间重新公开。
                        if !has_password
                            && object.get("visible").is_none()
                            && room.get("visible").and_then(Value::as_bool) != Some(true)
                        {
                            room.insert("visible".to_owned(), Value::Bool(true));
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            let wire = serde_json::to_value(self.snapshot()).unwrap_or(Value::Null);
            services.events.emit("session:state", wire);
        }
        Ok(response)
    }

    /// 房名审核信令（Go handleRoomNameSignal）：
    /// 三型 → 状态/原因/新名 → 两层去重门 → 写房间 + 播报。
    pub fn apply_name_moderation(
        &self,
        signal_type: &str,
        data: &Value,
        events: &EventBus,
    ) -> bool {
        let (status, approved) = match signal_type {
            "room_name_approved" => ("approved", true),
            "room_name_rejected" => ("rejected", false),
            "room_name_unavailable" => ("unavailable", false),
            _ => return false,
        };
        // 只有驳回型带原因
        let reason = if signal_type == "room_name_rejected" {
            data.get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
        } else {
            ""
        };
        let new_name = data.get("name").and_then(Value::as_str);
        let mut state = self.inner.moderation.lock().unwrap();
        let plan =
            crate::overlay::plan_name_moderation_update(&state, status, reason, new_name, approved);
        if !plan.apply {
            return true;
        }
        // 不在房里不写状态（Go :1968）
        let phase = self.snapshot().phase;
        if !matches!(phase, SessionPhase::Hosting(_) | SessionPhase::InRoom(_)) {
            return true;
        }
        state.last_status = status.to_owned();
        if let Some(name) = new_name {
            state.last_moderated_name = Some(name.to_owned());
        }
        drop(state);
        {
            let mut snapshot = self.inner.snapshot.write().unwrap();
            if let Some(room) = snapshot.room.as_mut() {
                if let Some(object) = room.0.as_object_mut() {
                    object.insert("nameApproved".to_owned(), Value::Bool(approved));
                    if let Some(name) = &plan.new_name {
                        object.insert("name".to_owned(), Value::String(name.clone()));
                    }
                }
            }
        }
        for notice in &plan.notices {
            events.emit(
                "net:log",
                json!({
                    "level": crate::overlay::moderation_level(notice),
                    "msg": format!("名字审核结果: {}", notice.key),
                }),
            );
            events.emit("room:notice", notice.to_value());
        }
        events.emit(
            "session:state",
            serde_json::to_value(self.snapshot()).unwrap_or(Value::Null),
        );
        true
    }

    /// 房主应答 mods_request：取本地清单 → POST /room/mods/answer。
    pub async fn answer_mods_request(
        &self,
        service: &crate::modsync::ModSyncService,
        message: &crate::session::signaling::SignalMessage,
        events: &EventBus,
    ) {
        if message.signal_type != "mods_request" {
            return;
        }
        // 房主只认 server 注入
        if message.from != "server" && message.from != "host" {
            return;
        }
        let request_id = message
            .data
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if request_id.is_empty() {
            return;
        }
        let scope = crate::modsync::normalize_scope(
            message
                .data
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let (code, token, role, session_id) = self.current_auth();
        if role != Role::Host
            || code.is_empty()
            || token.is_empty()
            || self.snapshot().phase.session_id() != Some(session_id)
        {
            events.emit(
                "net:log",
                json!({
                    "level": "warn",
                    "msg": format!("mods_request {request_id} ignored (not hosting)"),
                }),
            );
            return;
        }
        let manifest = match service.ensure_host_manifest(scope.as_str()).await {
            Ok(manifest) => manifest,
            Err(error) => {
                events.emit(
                    "net:log",
                    json!({
                        "level": "warn",
                        "msg": format!("answer mods_request {request_id} failed: {}", error.message),
                    }),
                );
                return;
            }
        };
        // 20s 预算（ModSyncManifestService.java:94）
        let body = json!({
            "code": code.to_ascii_uppercase(),
            "token": token,
            "requestId": request_id,
            "scope": scope,
            "manifest": manifest,
            "action": "answer_room_mods",
        });
        let base_url = self.inner.base_url.read().unwrap().clone();
        let api = self.inner.api.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            api.post::<Value>(&base_url, "/room/mods/answer", &body),
        );
        match result.await {
            Ok(Ok(_)) => events.emit(
                "net:log",
                json!({
                    "level": "info",
                    "msg": format!("mods_request {request_id} ({scope}) answered, success=true"),
                }),
            ),
            Ok(Err(error)) => events.emit(
                "net:log",
                json!({
                    "level": "warn",
                    "msg": format!("answer mods_request {request_id} failed: {}", error.message),
                }),
            ),
            Err(_) => events.emit(
                "net:log",
                json!({
                    "level": "warn",
                    "msg": format!("answer mods_request {request_id} timed out"),
                }),
            ),
        }
    }

    /// 把连接态重置为 idle；只有确实非 idle 时才广播 conn:state。
    fn clear_conn_state(conn_state: &Arc<RwLock<ConnState>>, events: &EventBus) {
        let default = ConnState::default();
        let changed = {
            let mut current = conn_state.write().unwrap();
            if *current == default {
                false
            } else {
                *current = default.clone();
                true
            }
        };
        if changed {
            events.emit(
                "conn:state",
                serde_json::to_value(&default).unwrap_or(Value::Null),
            );
        }
    }

    /// 心跳回包里的房间真值写入会话快照，变化时广播 session:state。
    pub(crate) fn apply_heartbeat_room(
        &self,
        session_id: SessionId,
        reply: &crate::session::runtime::HeartbeatReply,
        events: &EventBus,
    ) {
        let mut changed = false;
        {
            let mut snapshot = self.inner.snapshot.write().unwrap();
            if snapshot.phase.session_id() != Some(session_id) {
                return;
            }
            if let Some(room) = snapshot.room.as_mut().and_then(|r| r.0.as_object_mut()) {
                if let Some(players) = reply.current_players {
                    if room.get("currentPlayers").and_then(Value::as_u64)
                        != Some(u64::from(players))
                    {
                        room.insert("currentPlayers".to_owned(), json!(players));
                        changed = true;
                    }
                }
                if let Some(name) = reply.name.as_deref().filter(|value| !value.is_empty()) {
                    let existing = room.get("name").and_then(Value::as_str).unwrap_or("");
                    let existing_good = !existing.is_empty() && existing != "name_pending_review";
                    if !(name == "name_pending_review" && existing_good) && existing != name {
                        room.insert("name".to_owned(), Value::String(name.to_owned()));
                        changed = true;
                    }
                }
                if let Some(approved) = reply.name_approved {
                    if room.get("nameApproved").and_then(Value::as_bool) != Some(approved) {
                        room.insert("nameApproved".to_owned(), Value::Bool(approved));
                        changed = true;
                    }
                }
                if let Some(status) = &reply.name_moderation_status {
                    if room.get("nameModerationStatus").and_then(Value::as_str)
                        != Some(status.as_str())
                    {
                        room.insert(
                            "nameModerationStatus".to_owned(),
                            Value::String(status.clone()),
                        );
                        changed = true;
                    }
                }
                if let Some(reason) = &reply.name_moderation_reason {
                    if !reason.is_empty()
                        && room.get("nameModerationReason").and_then(Value::as_str)
                            != Some(reason.as_str())
                    {
                        room.insert(
                            "nameModerationReason".to_owned(),
                            Value::String(reason.clone()),
                        );
                        changed = true;
                    }
                }
            }
        }
        if changed {
            let wire = serde_json::to_value(self.snapshot()).unwrap_or(Value::Null);
            events.emit("session:state", wire);
        }
    }

    /// 服务端判死后的本地收尾：清会话快照/连接态/引擎，并补发 idle 供轮询方对齐。
    pub(crate) fn cleanup_fatal_session(
        &self,
        session_id: SessionId,
        events: &EventBus,
        conn_state: &Arc<RwLock<ConnState>>,
    ) {
        let snapshot = self.snapshot();
        if snapshot.phase.session_id() != Some(session_id) {
            return;
        }
        self.interrupt();
        self.bump_generation();
        self.stop_runtime();
        self.stop_engine();
        self.stop_fed_tunnel();
        self.stop_fed_guest();
        crate::relay::precollect::clear();
        self.set_happy_link(false);
        self.set_guest_client_id(String::new());
        crate::net::port_status::reset_port_status_on_leave();
        self.stop_peer_server();
        if let Some(topology) = crate::overlay::topology::TopologyClient::get() {
            let topology = topology.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { topology.on_room_left().await });
            }
        }
        *self.inner.snapshot.write().unwrap() = SessionSnapshot::default();
        *self.inner.code.lock().unwrap() = String::new();
        *self.inner.token.lock().unwrap() = String::new();
        *self.inner.role.lock().unwrap() = None;
        Self::clear_conn_state(conn_state, events);
        events.emit("session:state", json!({"state":"idle"}));
    }

    pub fn set_conn_state(&self, state: ConnState, services: &SessionServices) {
        *services.conn_state.write().unwrap() = state.clone();
        services.events.emit(
            "conn:state",
            serde_json::to_value(state).unwrap_or(Value::Null),
        );
    }

    pub fn shutdown(&self) {
        self.interrupt();
        self.stop_runtime();
        self.stop_engine();
        self.stop_fed_tunnel();
        self.stop_fed_guest();
        self.stop_peer_server();
        crate::relay::precollect::clear();
        if let Some(topology) = crate::overlay::topology::TopologyClient::get() {
            let topology = topology.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { topology.on_room_left().await });
            }
        }
        self.set_happy_link(false);
        self.set_guest_client_id(String::new());
        self.release();
    }

    /// 房主建房后武装 HappyLink 隧道（Go startFedTunnelForRoom）。
    /// 房间无 fed 凭据时静默跳过——非互通房本就没有隧道。
    pub fn start_fed_tunnel(&self, room: &Value, local_port: u16) {
        self.stop_fed_tunnel();
        let Some(map) = room.as_object() else {
            return;
        };
        let room_map = map.clone();
        let config = crate::fed::tunnel::FedTunnelConfig::from_room(&room_map, local_port);
        if config.host.is_empty() || config.tunnel_port == 0 {
            return;
        }
        let is_host = self.inner.role.lock().unwrap().map(|r| r == Role::Host) == Some(true);
        let coordinator = self.clone();
        let mut config = config;
        config.host_alive = Some(Arc::new(move || {
            coordinator.snapshot().phase.session_id().is_some()
        }));
        let code = config.code.clone();
        let host = config.host.clone();
        let tunnel_port = config.tunnel_port;
        let client = crate::fed::tunnel::FedTunnelClient::new(config);
        client.start();
        *self.inner.fed_tunnel.lock().unwrap() = Some(client);
        if is_host {
            // :1130-1131 日志用本房码
            let _ = (code, host, tunnel_port);
        }
    }

    /// 停隧道（Go stopFedTunnel）：幂等。
    pub fn stop_fed_tunnel(&self) {
        if let Some(client) = self.inner.fed_tunnel.lock().unwrap().take() {
            client.stop();
        }
    }

    /// 启动 HL 房客桥（Go connectFedIfHappyLink）。
    pub fn start_fed_guest(&self, room: &Value, services: &SessionServices) {
        self.stop_fed_guest();
        let Some(object) = room.as_object() else {
            return;
        };
        if !crate::fed_state::room_is_happy_link(object) {
            return;
        }
        let events = services.events.clone();
        let joiner = crate::fed::connect::FedJoiner::new(Some(Arc::new(move |message, _fatal| {
            events.emit("net:log", json!({"level":"info","msg":message}));
        })));
        let conn_state = services.conn_state.clone();
        let notify_events = services.events.clone();
        let notify: crate::fed::connect::FedNotify = Arc::new(move |status, address, text| {
            let (wire_status, emitted, detail) = match status {
                crate::fed::connect::FedStatus::Trying => {
                    ("trying", String::new(), text.to_owned())
                }
                crate::fed::connect::FedStatus::Success => {
                    ("success", address.to_owned(), String::new())
                }
                crate::fed::connect::FedStatus::Failed => {
                    ("failed", String::new(), text.to_owned())
                }
            };
            let state = ConnState {
                phase: crate::fed::connect::FED_PHASE.to_owned(),
                status: match wire_status {
                    "success" => crate::events::ConnStatus::Success,
                    "failed" => crate::events::ConnStatus::Failed,
                    _ => crate::events::ConnStatus::Trying,
                },
                address: emitted,
                detail,
                nat: None,
                progress: None,
            };
            *conn_state.write().unwrap() = state.clone();
            notify_events.emit(
                "conn:state",
                serde_json::to_value(state).unwrap_or(Value::Null),
            );
        });
        *self.inner.fed_guest.lock().unwrap() = Some(joiner.clone());
        crate::fed::connect::connect_fed_if_happy_link(&joiner, object, notify);
    }

    /// 停 HL 房客桥：幂等。
    pub fn stop_fed_guest(&self) {
        if let Some(joiner) = self.inner.fed_guest.lock().unwrap().take() {
            joiner.disconnect();
        }
    }

    /// 本会话是否 HappyLink 房（房客侧只走 fed 桥，不走 P2P）。
    pub fn set_happy_link(&self, value: bool) {
        self.inner.happy_link.store(value, Ordering::Release);
    }

    pub fn is_happy_link(&self) -> bool {
        self.inner.happy_link.load(Ordering::Acquire)
    }
}

/// 五路分发：事件 → 连接 → 拓扑 → 名审 → ModSync（异步）。
/// 分发器的在册房客判据取引擎房客表
pub(crate) fn wire_dispatcher_to_engine(
    dispatcher: &SignalDispatcher,
    engine: &crate::engine::Engine,
) {
    let engine = engine.clone();
    dispatcher.set_peer_source(Arc::new(move |peer| engine.has_peer(peer)));
}

fn signal_handlers(
    events: EventBus,
    coordinator: SessionCoordinator,
    modsync: Option<crate::modsync::ModSyncService>,
    engine: Option<crate::engine::Engine>,
) -> SignalHandlers {
    let event_events = events.clone();
    let conn_engine = engine;
    let topology_events = events.clone();
    let name_events = events.clone();
    let name_coordinator = coordinator.clone();
    let modsync_events = events;
    SignalHandlers {
        event: Some(Arc::new(move |message| {
            event_events.emit(
                "signal",
                json!({
                    "type": message.signal_type,
                    "from": message.from,
                    "data": message.data,
                    "timestamp": message.timestamp,
                }),
            );
        })),
        // 连接信令交给引擎（Go session.handleSignals → engine.onSignal）
        conn: Some(Arc::new(move |message| {
            if let Some(engine) = conn_engine.as_ref() {
                engine.on_signal(&message.signal_type, &message.from, message.data.clone());
            }
        })),
        topology: Some(Arc::new(move |message| {
            if crate::overlay::topology_handle_signal(&message.signal_type, &message.data) {
                topology_events.emit(
                    "net:log",
                    json!({"level":"info","msg":format!("topology_signal {}", message.signal_type)}),
                );
            }
        })),
        name_moderation: Some(Arc::new(move |message| {
            let applied = name_coordinator.apply_name_moderation(
                &message.signal_type,
                &message.data,
                &name_events,
            );
            if applied {
                name_events.emit(
                    "net:log",
                    json!({"level":"info","msg":format!("name_signal {}", message.signal_type)}),
                );
            }
        })),
        modsync: modsync.map(|service| {
            let coordinator = coordinator.clone();
            let events = modsync_events.clone();
            let handler: crate::session::signaling::ModSyncHandler = Arc::new(move |message| {
                let service = service.clone();
                let coordinator = coordinator.clone();
                let events = events.clone();
                Box::pin(async move {
                    coordinator
                        .answer_mods_request(&service, &message, &events)
                        .await;
                })
            });
            handler
        }),
    }
}

/// 引擎与宿主之间的桥（Go 里引擎直接持 *App）。
struct SessionEngineIo {
    events: EventBus,
    api: ApiClient,
    base_url: String,
    conn_state: Arc<RwLock<ConnState>>,
    coordinator: SessionCoordinator,
    logs: Option<crate::logupload::LogUploadManager>,
    /// ModSync 服务：房主响应补模索要时用它取本地 mods 目录。
    modsync: Option<crate::modsync::ModSyncService>,
    /// 中继节点 HTTP 基地址（补模直传目标；None=本轮不可用）。
    relay_base: Option<String>,
}

impl crate::engine::EngineIo for SessionEngineIo {
    fn log(&self, level: &str, msg: &str) {
        self.events
            .emit("net:log", json!({"level": level, "msg": msg}));
    }

    fn emit_conn_state(&self, state: ConnState) {
        *self.conn_state.write().unwrap() = state.clone();
        self.events.emit(
            "conn:state",
            serde_json::to_value(state).unwrap_or(Value::Null),
        );
    }

    fn api(&self) -> Option<ApiClient> {
        Some(self.api.clone())
    }

    fn base_url(&self) -> String {
        self.base_url.clone()
    }

    fn snapshot_room(&self) -> Option<Value> {
        self.coordinator.snapshot().room.map(|room| room.0)
    }

    fn relay_enabled(&self) -> bool {
        // 缺省回落 true（settings.go 同默认）
        AppSettings::load(crate::settings::default_settings_path())
            .relay_enabled
            .unwrap_or(true)
    }

    fn on_connected(&self) {
        if let Some(logs) = &self.logs {
            logs.on_connected();
        }
        self.events.emit(
            "net:log",
            json!({"level":"info","msg":"transport connected"}),
        );
    }

    fn on_disconnected(&self) {
        if let Some(logs) = &self.logs {
            logs.on_disconnected();
        }
        self.events.emit(
            "net:log",
            json!({"level":"warn","msg":"transport disconnected"}),
        );
    }

    fn on_terminal_failure(&self) {
        if let Some(logs) = &self.logs {
            logs.on_terminal_failure();
        }
        self.events.emit(
            "net:log",
            json!({"level":"warn","msg":"connection terminal failure"}),
        );
    }

    /// 信令降级保活中（TURN ready 看门狗据此展期，对齐 Java isSignalingDegraded）。
    fn signaling_degraded(&self) -> bool {
        self.coordinator
            .inner
            .runtime
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|rt| rt.is_signaling_degraded()))
            .unwrap_or(false)
    }

    /// 房主响应补模索要时扫的本地 mods 目录。
    /// 未配置 ModSync 实例时返回 None → 引擎直接回 ok=false，不让房客干等。
    fn mods_dir(&self) -> Option<std::path::PathBuf> {
        let mods_dir = self.modsync.as_ref()?.env().mods_dir;
        if mods_dir.trim().is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(mods_dir))
        }
    }

    /// 中继节点 HTTP 基地址（补模直传用）。
    fn relay_base_url(&self) -> Option<String> {
        self.relay_base.clone().filter(|base| !base.is_empty())
    }

    /// 房客收到房主补传回执：唤醒等待者让它重试探测。
    fn on_mods_fetch_done(&self, sha1: &str, ok: bool) {
        self.events.emit(
            "net:log",
            json!({"level":"info","msg":format!(
                "[ModSync] host fetch reply sha={} ok={ok}",
                &sha1[..sha1.len().min(8)]
            )}),
        );
    }
}

fn validate_create(request: &CreateRoomRequest) -> Result<(), APIError> {
    if request.name.trim().is_empty() {
        return Err(APIError::new("INVALID_PARAMS", "房间名不能为空"));
    }
    if !(1024..=65535).contains(&request.host_port) {
        return Err(APIError::new(
            "INVALID_PARAMS",
            "hostPort 必须在 1024-65535 之间",
        ));
    }
    Ok(())
}

fn nonempty_or_unknown(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

async fn probe_host_port(port: u16) -> bool {
    match tokio::time::timeout(
        PORT_PROBE_TIMEOUT,
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    {
        Ok(Ok(_)) => true,
        _ => false,
    }
}

pub fn valid_join_code(code: &str) -> bool {
    if code.len() == 7 && code.starts_with("HL") {
        return code[2..].bytes().all(|byte| byte.is_ascii_alphanumeric());
    }
    code.len() == 6
        && code.bytes().all(|byte| {
            byte.is_ascii_uppercase() && !matches!(byte, b'I' | b'O')
                || byte.is_ascii_digit() && !matches!(byte, b'0' | b'1')
        })
}

#[cfg(test)]
pub fn room_update_value(request: Value) -> Value {
    let mut output = HashMap::new();
    if let Some(object) = request.as_object() {
        for key in ["name", "category", "visible", "password"] {
            if let Some(value) = object.get(key) {
                output.insert(key.to_owned(), value.clone());
            }
        }
    }
    Value::Object(output.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_voxlink_and_happylink_codes() {
        assert!(valid_join_code("ABC234"));
        assert!(valid_join_code("HLABC2"));
        assert!(!valid_join_code("ABC23"));
        assert!(!valid_join_code("HLABC!"));
        assert!(!valid_join_code("ABCIO0"));
    }

    #[test]
    fn room_update_drops_server_owned_fields() {
        let value = room_update_value(json!({
            "name":"new","maxPlayers":99,"authType":"token","visible":false
        }));
        assert_eq!(value, json!({"name":"new","visible":false}));
    }

    #[tokio::test]
    async fn session_slot_is_reserved_and_released() {
        let coordinator = SessionCoordinator::new();
        let generation = coordinator.try_begin(SessionPhase::Creating).unwrap();
        assert_eq!(coordinator.snapshot().phase, SessionPhase::Creating);
        assert_eq!(
            coordinator
                .try_begin(SessionPhase::Joining)
                .unwrap_err()
                .code,
            "SESSION_ACTIVE"
        );
        assert!(coordinator
            .inner
            .generation
            .lock()
            .unwrap()
            .is_current(generation));
        coordinator.release();
        assert_eq!(coordinator.snapshot().phase, SessionPhase::Idle);
    }

    #[tokio::test]
    async fn active_session_emits_wire_snapshot() {
        let coordinator = SessionCoordinator::new();
        let events = EventBus::default();
        let mut receiver = events.subscribe();
        let services = SessionServices {
            api: ApiClient::new(),
            base_url: "http://127.0.0.1:1".to_owned(),
            events: events.clone(),
            conn_state: Arc::new(RwLock::new(ConnState::default())),
            capabilities: vec!["relay".to_owned()],
            modsync: None,
            logs: None,
            host_probe_enabled: false,
            relay_base_url: None,
        };
        let room = json!({"code":"ABC234"});
        coordinator.set_active(
            Role::Guest,
            "ABC234".to_owned(),
            "t".to_owned(),
            room.clone(),
        );
        assert_eq!(
            serde_json::to_value(coordinator.snapshot()).unwrap(),
            json!({"state":"in_room","room":room})
        );
        coordinator.set_conn_state(ConnState::default(), &services);
        let event = receiver.try_recv().unwrap();
        assert_eq!(event.event, "conn:state");
        assert_eq!(event.data["phase"], "");
    }
}
