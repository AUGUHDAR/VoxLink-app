use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use crate::api::ApiClient;
use crate::events::{ConnState, EventBus, SessionSnapshot};
use crate::lobby::Lobby;
use crate::logupload::{LogUploadConfig, LogUploadManager};
use crate::modsync::ModSyncService;
use crate::session::SessionServices;
use crate::settings::home_dir;
use crate::update::{UpdateConfig, UpdateManager};

pub struct ServiceState {
    pub lobby: Lobby,
    pub api: ApiClient,
    pub tickets_path: PathBuf,
    pub logs: LogUploadManager,
    pub updates: UpdateManager,
    pub modsync: ModSyncService,
    pub events: EventBus,
    pub session: crate::session::SessionCoordinator,
    pub conn_state: Arc<RwLock<ConnState>>,
}

impl ServiceState {
    pub fn tickets_path(&self) -> &std::path::Path {
        &self.tickets_path
    }

    pub fn new() -> Self {
        let home = home_dir();
        let events = EventBus::default();
        let lobby = Lobby::default_url();
        let modsync = ModSyncService::new(home.clone(), lobby.base_url.clone())
            .expect("初始化 ModSync 服务失败");
        let update_events = events.clone();
        let log_events = events.clone();
        let update_sink: crate::update::EventSink = Arc::new(move |event, data| {
            update_events.emit(event, data);
        });
        let log_sink: Arc<dyn Fn(&str, &str) + Send + Sync> = Arc::new(move |level, message| {
            log_events.emit(
                "net:log",
                serde_json::json!({"level": level, "msg": message}),
            );
        });
        let topology_log_events = events.clone();
        let stun_log_events = events.clone();
        crate::protocol::stun_probe::set_stun_probe_logf(Arc::new(move |level, message| {
            stun_log_events.emit(
                "net:log",
                serde_json::json!({"level": level, "msg": message}),
            );
        }));
        let topology = crate::overlay::topology::TopologyClient::new(
            ApiClient::new(),
            lobby.base_url.clone(),
            Arc::new(move |level, message| {
                topology_log_events.emit(
                    "net:log",
                    serde_json::json!({"level": level, "msg": message}),
                );
            }),
        );
        topology.install();
        let logs = LogUploadManager::new(
            LogUploadConfig::new(home.join("settings.json")).with_log_sink(log_sink),
        );
        // 传输层 → 日志样本的两个上报口。模组端这两个钩子分别挂在
        // ReliableUdpTransport(:609 活跃) 与四个判死点(onLinkDead)；
        // Rust 侧此前是空桩/未接线，导致 last_active_ms 永不更新、
        // 判死样本永远等不到快传。
        {
            let activity_logs = logs.clone();
            crate::transport::set_transport_activity_hook(Some(Arc::new(move || {
                activity_logs.on_transport_activity();
            })));
            let dead_logs = logs.clone();
            let dead_events = events.clone();
            crate::transport::set_transport_link_dead_hook(Some(Arc::new(move |reason| {
                dead_logs.on_link_dead();
                dead_events.emit(
                    "net:log",
                    serde_json::json!({"level":"warn","msg":format!("transport link dead: {reason}")}),
                );
            })));
        }
        Self {
            lobby,
            api: ApiClient::new(),
            tickets_path: home.join("tickets.json"),
            logs,
            updates: UpdateManager::new(UpdateConfig {
                event_sink: Some(update_sink),
                ..UpdateConfig::default()
            }),
            modsync,
            events,
            session: crate::session::SessionCoordinator::new(),
            conn_state: Arc::new(RwLock::new(ConnState::default())),
        }
    }

    pub fn session_snapshot(&self) -> SessionSnapshot {
        self.session.snapshot().to_wire()
    }

    pub fn conn_snapshot(&self) -> ConnState {
        self.conn_state.read().unwrap().clone()
    }

    pub fn session_services(&self) -> SessionServices {
        let base_capabilities = vec![
            "relay".to_owned(),
            "ice_restart".to_owned(),
            "continuous_retry".to_owned(),
            "punchAuthV1".to_owned(),
            "overlayAuthV1".to_owned(),
            "stdTurnV1".to_owned(),
            "relayMuxV1".to_owned(),
            // 常驻桥：房主侧一条载具跨多条 MC 会话常驻；双方声明时 TURN 承载也开 mux。
            crate::transport::RESIDENT_BRIDGE_CAPABILITY.to_owned(),
            // 房主提早就绪：房客在 punch_info 里带 caps，房主收到就分批下发
            // holepunch_mapped（more=true），不必等完整多 socket STUN 扫完。
            crate::relay::trickle::CAP_HOST_TRICKLE_V1.to_owned(),
        ];
        SessionServices {
            api: self.api.clone(),
            base_url: self.lobby.base_url.clone(),
            events: self.events.clone(),
            conn_state: self.conn_state.clone(),
            capabilities: self.modsync.capabilities(&base_capabilities),
            modsync: Some(self.modsync.clone()),
            logs: Some(self.logs.clone()),
            host_probe_enabled: true,
            // 补模直传目标：本轮会话由 RelayOrchestrator 选节点后回填，
            // 建会话这一刻通常还没有（拿不到就由引擎回 ok=false）。
            relay_base_url: None,
        }
    }

    pub fn start_event_bridges(&self) {
        let events = self.events.clone();
        let receiver = self.modsync.subscribe();
        Self::bridge_modsync_events(events, receiver);
    }

    fn bridge_modsync_events(
        events: EventBus,
        mut receiver: tokio::sync::broadcast::Receiver<serde_json::Value>,
    ) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                while let Ok(event) = receiver.recv().await {
                    if let Some(name) = event.get("event").and_then(serde_json::Value::as_str) {
                        events.emit(
                            name,
                            event
                                .get("data")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null),
                        );
                    }
                }
            });
        }
    }
}

impl Default for ServiceState {
    fn default() -> Self {
        Self::new()
    }
}
