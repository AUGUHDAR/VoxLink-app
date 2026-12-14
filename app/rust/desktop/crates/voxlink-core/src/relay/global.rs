//! 跨房全局大厅候选池（relay_global.go 移植）。
//! 候选者与请求方之间新建专用 mux 腿，绝不复用既有连接。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

use crate::punch::{nat_class_from_room_type, MappedAddr, NatClass};
use crate::relay::candidates::{
    CandidateMachine, DispatchSink, HostPeer, RelayTarget, RELAY_NO_CANDIDATES_KEY,
};
use crate::relay::lock;
use crate::relay::relay_core::{
    allocate_relay_mux_chan, has_capability, int_field, parse_socket, str_field, PunchRequest,
    Puncher, RelayBridge, RelayLeg, RelayResult, RelaySession, Signaling,
    StreamFactory, Transport,
    RELAY_MUX_CAPABILITY,
};

/// 一批并行尝试的全局候选上限（模组 Math.min(3, size)）。
pub const GLOBAL_RELAY_BATCH_N: usize = 3;
/// 全局批失败预算 8s（模组 schedule 8s）。
pub const GLOBAL_RELAY_BATCH_TIMEOUT: Duration = Duration::from_secs(8);
/// host↔候选者专用腿打洞超时 8s（模组 orTimeout 8s）。
pub const XRELAY_HOST_LEG_TIMEOUT: Duration = Duration::from_secs(8);
/// 候选者↔sym 房客直连腿打洞超时 15s（模组 15s）。
pub const XRELAY_PEER_LEG_TIMEOUT: Duration = Duration::from_secs(15);
/// 全局候选拉取路由。
pub const RELAY_CANDIDATES_ROUTE: &str = "/relay/candidates";
/// host 侧专用腿键前缀。
pub const XRELAY_LEG_PREFIX: &str = "xrelay-";
/// 候选者侧 mux 腿键前缀。
pub const XMUX_LEG_PREFIX: &str = "xmux-";

/// 全局候选行（/relay/candidates 响应元素）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalCandidate {
    #[serde(rename = "clientId", default)]
    pub client_id: String,
    #[serde(rename = "natType", default)]
    pub nat_type: String,
    #[serde(rename = "mappedIp", default)]
    pub mapped_ip: String,
    #[serde(rename = "mappedPort", default)]
    pub mapped_port: i32,
    #[serde(default)]
    pub caps: String,
}

impl GlobalCandidate {
    pub fn new(client_id: &str, nat_type: &str, mapped_ip: &str, mapped_port: i32) -> Self {
        Self {
            client_id: client_id.to_owned(),
            nat_type: nat_type.to_owned(),
            mapped_ip: mapped_ip.to_owned(),
            mapped_port,
            caps: RELAY_MUX_CAPABILITY.to_owned(),
        }
    }
}

/// 单候选门槛：字段齐、声明 relayMuxV1、NAT 明确锥型。
/// 注意不能对 natType 做 "strict" 子串匹配：port_restricted_cone 里嵌着 strict。
pub fn candidate_is_eligible(candidate: &GlobalCandidate) -> bool {
    if candidate.client_id.is_empty()
        || candidate.mapped_ip.is_empty()
        || candidate.mapped_port <= 0
    {
        return false;
    }
    if !candidate.caps.contains(RELAY_MUX_CAPABILITY) {
        return false;
    }
    nat_class_from_room_type(candidate.nat_type.trim().to_ascii_lowercase().as_str())
        == NatClass::Cone
}

/// 过滤并截断到 3 个（已解析行）。
pub fn select_global_candidates(candidates: &[GlobalCandidate]) -> Vec<GlobalCandidate> {
    let mut out = Vec::with_capacity(GLOBAL_RELAY_BATCH_N);
    for candidate in candidates {
        if !candidate_is_eligible(candidate) {
            continue;
        }
        out.push(candidate.clone());
        if out.len() >= GLOBAL_RELAY_BATCH_N {
            break;
        }
    }
    out
}

/// 解析 /relay/candidates 响应并过滤（relay_global.go:66-113）。
pub fn parse_global_candidates(payload: &Value) -> Vec<GlobalCandidate> {
    let rows = payload
        .get("candidates")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        if let Ok(candidate) = serde_json::from_value::<GlobalCandidate>(row) {
            parsed.push(candidate);
        }
    }
    select_global_candidates(&parsed)
}

/// 收到跨房 relay_setup 的合法请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossRoomRequest {
    pub reply_to: String,
    pub target: RelayTarget,
    pub host: SocketAddr,
    pub chan: u8,
    /// RelayBridge 会话键（xmuxrelay-<chan>-<peer>）。
    pub bridge_key: String,
    /// 候选者侧 mux 腿键（xmux-<peer>）。
    pub mux_leg_key: String,
}

/// 跨房 setup 的婉拒原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossRoomReject {
    RelayDisabled,
    NoMux,
    BadAddress,
    HostLegPunch,
    PeerLegPunch,
    Bridge,
}

impl CrossRoomReject {
    /// 稳定标签（日志不落地址）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RelayDisabled => "relay_disabled",
            Self::NoMux => "no_relay_mux",
            Self::BadAddress => "bad_address",
            Self::HostLegPunch => "host_leg_punch_failed",
            Self::PeerLegPunch => "peer_leg_punch_failed",
            Self::Bridge => "bridge_failed",
        }
    }
}

impl std::fmt::Display for CrossRoomReject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 解析并校验跨房 setup（relay_global.go:301-334）。
pub fn cross_room_request(
    data: &Value,
    relay_enabled: bool,
    self_mux: bool,
) -> Result<CrossRoomRequest, CrossRoomReject> {
    let mut reply_to = str_field(data, "replyHostId");
    if reply_to.is_empty() {
        reply_to = "host".to_owned();
    }
    if !relay_enabled {
        return Err(CrossRoomReject::RelayDisabled);
    }
    if !self_mux {
        return Err(CrossRoomReject::NoMux);
    }
    let target_ip = str_field(data, "targetIp");
    let target_port = int_field(data, "targetPort");
    let host_ip = str_field(data, "hostIp");
    let host_port = int_field(data, "hostPort");
    let _target_addr = parse_socket(&target_ip, target_port).ok_or(CrossRoomReject::BadAddress)?;
    let host_addr = parse_socket(&host_ip, host_port).ok_or(CrossRoomReject::BadAddress)?;
    let target_id = str_field(data, "targetClientId");
    let peer_id = if target_id.is_empty() {
        "sym".to_owned()
    } else {
        target_id.clone()
    };
    let chan = match int_field(data, "chan") {
        0 => {
            let allocated = allocate_relay_mux_chan();
            if allocated == 0 {
                // 通道号耗尽（房间已有 7 条被中继会话）：诚实拒绝这次跨房中继，
                // 绝不覆盖别人正在用的通道——那会让两条会话一起损坏。
                // 归到 NoMux（子通道资源不可用），复用既有的拒绝回执路径。
                return Err(CrossRoomReject::NoMux);
            }
            allocated
        }
        value => value as u8,
    };
    Ok(CrossRoomRequest {
        reply_to,
        target: RelayTarget::new(target_id, target_ip, target_port),
        host: host_addr,
        chan,
        bridge_key: format!("xmuxrelay-{chan}-{peer_id}"),
        mux_leg_key: format!("{XMUX_LEG_PREFIX}{peer_id}"),
    })
}

/// 单个候选要发的两条信令（relay_global.go:147-166）。
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchStep {
    pub candidate: GlobalCandidate,
    pub setup: Value,
    pub notify: Value,
}

/// 生成派发步骤：跨房 relay_setup + 房内 relay_notify。
pub fn dispatch_steps(
    target: &RelayTarget,
    candidates: &[GlobalCandidate],
    host_mapped: &MappedAddr,
    reply_host_id: &str,
) -> Vec<DispatchStep> {
    candidates
        .iter()
        .map(|candidate| DispatchStep {
            candidate: candidate.clone(),
            setup: json!({
                "targetClientId": target.client_id,
                "targetIp": target.ip,
                "targetPort": target.port,
                "hostIp": host_mapped.ip,
                "hostPort": host_mapped.port,
                "replyHostId": reply_host_id,
                "crossRoom": true,
            }),
            notify: json!({
                "relayIp": candidate.mapped_ip,
                "relayPort": candidate.mapped_port,
            }),
        })
        .collect()
}

/// 一条已就绪的专用腿。
#[derive(Clone)]
pub struct RelayLegHandle {
    pub key: String,
    pub transport: Arc<dyn Transport>,
}

impl std::fmt::Debug for RelayLegHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RelayLegHandle")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl RelayLegHandle {
    pub fn close(&self) {
        self.transport.close();
    }
}

struct LegEntry {
    generation: u64,
    transport: Option<Arc<dyn Transport>>,
}

#[derive(Default)]
struct LegState {
    legs: HashMap<String, LegEntry>,
    budget_until_ms: i64,
    budget_generation: u64,
    budget_task: Option<JoinHandle<()>>,
}

/// host 侧全局派发器：专用腿生命周期 + 8s 失败预算。
pub struct GlobalRelayDispatcher {
    signaling: Arc<dyn Signaling>,
    puncher: Arc<dyn Puncher>,
    machine: Arc<CandidateMachine>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    state: Mutex<LegState>,
    /// 腿代次：跨异步写回屏障。
    leg_generation: AtomicU64,
    /// 会话纪元：退房即作废全部在途腿。
    epoch: AtomicU64,
}

impl std::fmt::Debug for GlobalRelayDispatcher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GlobalRelayDispatcher")
            .field("legs", &self.legs().len())
            .finish_non_exhaustive()
    }
}

impl GlobalRelayDispatcher {
    pub fn new(
        signaling: Arc<dyn Signaling>,
        puncher: Arc<dyn Puncher>,
        machine: Arc<CandidateMachine>,
    ) -> Arc<Self> {
        Self::with_clock(
            signaling,
            puncher,
            machine,
            Arc::new(crate::relay::system_now_ms),
        )
    }

    pub fn with_clock(
        signaling: Arc<dyn Signaling>,
        puncher: Arc<dyn Puncher>,
        machine: Arc<CandidateMachine>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            signaling,
            puncher,
            machine,
            clock,
            state: Mutex::new(LegState::default()),
            leg_generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
        })
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    pub(crate) fn machine(&self) -> Arc<CandidateMachine> {
        Arc::clone(&self.machine)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// 会话起点：推进纪元，作废上一场在途腿。
    pub fn reset(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.stop_all_legs();
        self.cancel_budget();
    }

    /// host 侧 v3 派发（relay_global.go:117-191）。
    /// 返回 false 表示已 decline（无候选或本端缺映射地址）。
    pub async fn dispatch(
        self: &Arc<Self>,
        target: &RelayTarget,
        room_code: &str,
        reply_host_id: &str,
        host_mapped: Option<&MappedAddr>,
        candidates: Vec<GlobalCandidate>,
        guard: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> bool {
        let candidates = select_global_candidates(&candidates);
        self.stop_all_legs();
        self.cancel_budget();
        if candidates.is_empty() {
            // 空候选：清黑名单后按无候选收场。
            self.machine.clear_failures();
            self.decline(&target.client_id, RELAY_NO_CANDIDATES_KEY)
                .await;
            return false;
        }
        let Some(host_mapped) = host_mapped else {
            // 跨房 setup 需要本端对外映射地址。
            self.machine.clear_failures();
            self.decline(&target.client_id, RELAY_NO_CANDIDATES_KEY)
                .await;
            return false;
        };
        if host_mapped.ip.is_empty() || host_mapped.port <= 0 {
            self.machine.clear_failures();
            self.decline(&target.client_id, RELAY_NO_CANDIDATES_KEY)
                .await;
            return false;
        }
        let reply = if reply_host_id.is_empty() {
            let room = room_code.trim().to_uppercase();
            format!("host-{room}")
        } else {
            reply_host_id.to_owned()
        };

        for step in dispatch_steps(target, &candidates, host_mapped, &reply) {
            // ① host↔候选者专用 mux 腿（新建，绝不复用）。
            self.start_xrelay_leg(&step.candidate);
            // ② 跨房 relay_setup。
            let _ = self
                .signaling
                .send("relay_setup", &step.candidate.client_id, step.setup)
                .await;
            // ③ sym 房客照旧收房内 relay_notify。
            let _ = self
                .signaling
                .send("relay_notify", &target.client_id, step.notify)
                .await;
        }
        self.arm_budget(target.client_id.clone(), guard);
        true
    }

    /// 挂 8s 失败预算：无 accept 即按无候选收场。
    fn arm_budget(self: &Arc<Self>, target_id: String, guard: Arc<dyn Fn() -> bool + Send + Sync>) {
        let generation = self.leg_generation.load(Ordering::SeqCst).wrapping_add(1);
        self.leg_generation.store(generation, Ordering::SeqCst);
        let epoch = self.epoch();
        {
            let mut state = lock(&self.state);
            state.budget_until_ms = self.now() + GLOBAL_RELAY_BATCH_TIMEOUT.as_millis() as i64;
            state.budget_generation = generation;
        }
        let owner = Arc::clone(self);
        let handle = tokio::spawn(async move {
            tokio::time::sleep(GLOBAL_RELAY_BATCH_TIMEOUT).await;
            owner
                .on_budget_timeout(generation, epoch, target_id, guard)
                .await;
        });
        let mut state = lock(&self.state);
        if let Some(old) = state.budget_task.replace(handle) {
            old.abort();
        }
    }

    async fn on_budget_timeout(
        &self,
        generation: u64,
        epoch: u64,
        target_id: String,
        guard: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
        let still = {
            let mut state = lock(&self.state);
            let still = state.budget_generation == generation
                && state.budget_until_ms > 0
                && self.now() >= state.budget_until_ms;
            if still {
                state.budget_until_ms = 0;
            }
            still
        };
        // 写回屏障：代次变化、换会话或会话已散即作废。
        if !still || self.epoch() != epoch || !guard() {
            return;
        }
        self.decline(&target_id, RELAY_NO_CANDIDATES_KEY).await;
    }

    /// 成桥收口：撤销 8s 全局预算（relay_end_manual_relay 对应件）。
    pub fn cancel_budget(&self) {
        let mut state = lock(&self.state);
        state.budget_until_ms = 0;
        state.budget_generation = state.budget_generation.wrapping_add(1);
        if let Some(old) = state.budget_task.take() {
            old.abort();
        }
    }

    pub fn budget_until_ms(&self) -> i64 {
        lock(&self.state).budget_until_ms
    }

    async fn decline(&self, to: &str, reason: &str) {
        let _ = self
            .signaling
            .send("relay_declined", to, json!({"reason": reason}))
            .await;
    }

    /// host→全局候选者的专用 mux 腿，键 xrelay-<clientId>。
    pub fn start_xrelay_leg(self: &Arc<Self>, candidate: &GlobalCandidate) {
        let key = format!("{XRELAY_LEG_PREFIX}{}", candidate.client_id);
        let generation = self.leg_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let epoch = self.epoch();
        {
            let mut state = lock(&self.state);
            if state
                .legs
                .get(&key)
                .map(|entry| entry.transport.is_some())
                .unwrap_or(false)
            {
                return;
            }
            // 占位防重复起腿。
            state.legs.insert(
                key.clone(),
                LegEntry {
                    generation,
                    transport: None,
                },
            );
        }
        let Some(target) = parse_socket(&candidate.mapped_ip, candidate.mapped_port) else {
            lock(&self.state).legs.remove(&key);
            self.machine.mark_failed(&candidate.client_id);
            return;
        };
        let owner = Arc::clone(self);
        let client_id = candidate.client_id.clone();
        tokio::spawn(async move {
            let punched = owner
                .puncher
                .punch(PunchRequest {
                    target,
                    timeout: XRELAY_HOST_LEG_TIMEOUT,
                })
                .await;
            let punched = match punched {
                Ok(Some(punched)) => punched,
                _ => {
                    owner.fail_leg(&key, generation, epoch, &client_id);
                    return;
                }
            };
            // 双方均 mux：线上字节=子通道帧。
            punched.transport.set_mux(true);
            let mut state = lock(&owner.state);
            // 写回屏障：会话纪元不符即丢弃。
            if owner.epoch() != epoch {
                drop(state);
                punched.transport.close();
                return;
            }
            match state.legs.get_mut(&key) {
                Some(entry) if entry.generation == generation => {
                    entry.transport = Some(Arc::clone(&punched.transport));
                }
                _ => {
                    drop(state);
                    punched.transport.close();
                }
            }
        });
    }

    fn fail_leg(&self, key: &str, generation: u64, epoch: u64, client_id: &str) {
        {
            let mut state = lock(&self.state);
            let current = state
                .legs
                .get(key)
                .map(|entry| entry.generation)
                .unwrap_or_default();
            if current == generation {
                state.legs.remove(key);
            }
        }
        if self.epoch() == epoch {
            self.machine.mark_failed(client_id);
        }
    }

    /// 取一条就绪的腿（relay_accept 找腿用）。
    pub fn relay_leg(&self, key: &str) -> Option<Arc<dyn Transport>> {
        lock(&self.state)
            .legs
            .get(key)
            .and_then(|entry| entry.transport.as_ref().map(Arc::clone))
    }

    /// 全部就绪腿（诊断/退房清理）。
    pub fn legs(&self) -> Vec<RelayLegHandle> {
        lock(&self.state)
            .legs
            .iter()
            .filter_map(|(key, entry)| {
                entry.transport.as_ref().map(|transport| RelayLegHandle {
                    key: key.clone(),
                    transport: Arc::clone(transport),
                })
            })
            .collect()
    }

    /// 请求方显式中止时关闭并移除一条在途/就绪腿。
    pub fn drop_relay_leg(&self, key: &str) {
        self.leg_generation.fetch_add(1, Ordering::SeqCst);
        let transport = {
            let mut state = lock(&self.state);
            state.legs.remove(key).and_then(|entry| entry.transport)
        };
        if let Some(transport) = transport {
            transport.close();
        }
    }

    /// 退房/终局清全部专用腿。
    pub fn stop_all_legs(&self) {
        let transports: Vec<Arc<dyn Transport>> = {
            let mut state = lock(&self.state);
            state
                .legs
                .drain()
                .filter_map(|(_, entry)| entry.transport)
                .collect()
        };
        for transport in transports {
            transport.close();
        }
    }

    /// 候选者侧跨房 setup：两条腿 + 一条桥（relay_global.go:301-411）。
    pub async fn handle_cross_room_setup(
        self: &Arc<Self>,
        data: &Value,
        relay_enabled: bool,
        self_mux: bool,
        factory: Arc<dyn StreamFactory>,
        bridge: &Arc<RelayBridge>,
    ) -> Result<CrossRoomRequest, CrossRoomReject> {
        let request = match cross_room_request(data, relay_enabled, self_mux) {
            Ok(request) => request,
            Err(reject) => {
                let reply = {
                    let reply = str_field(data, "replyHostId");
                    if reply.is_empty() {
                        "host".to_owned()
                    } else {
                        reply
                    }
                };
                self.decline(&reply, reject.as_str()).await;
                return Err(reject);
            }
        };
        self.stop_all_legs();
        // ① 打请求方房主（专用 mux 腿）。
        let host_leg = match self.punch_leg(request.host, XRELAY_HOST_LEG_TIMEOUT).await {
            Some(leg) => leg,
            None => {
                self.decline(&request.reply_to, CrossRoomReject::HostLegPunch.as_str())
                    .await;
                return Err(CrossRoomReject::HostLegPunch);
            }
        };
        host_leg.set_mux(true);
        // ② 打需中继房客（端口预测腿）。
        let peer_addr = match parse_socket(&request.target.ip, request.target.port) {
            Some(addr) => addr,
            None => {
                host_leg.close();
                return Err(CrossRoomReject::BadAddress);
            }
        };
        let peer_leg = match self.punch_leg(peer_addr, XRELAY_PEER_LEG_TIMEOUT).await {
            Some(leg) => leg,
            None => {
                host_leg.close();
                self.decline(&request.reply_to, CrossRoomReject::PeerLegPunch.as_str())
                    .await;
                return Err(CrossRoomReject::PeerLegPunch);
            }
        };
        // ③ host 腿 chan 子通道 ↔ sym 直连腿。
        let host_stream = match factory.mux(Arc::clone(&host_leg), request.chan).await {
            Ok(stream) => stream,
            Err(_) => {
                host_leg.close();
                peer_leg.close();
                self.decline(&request.reply_to, CrossRoomReject::Bridge.as_str())
                    .await;
                return Err(CrossRoomReject::Bridge);
            }
        };
        let peer_stream = match factory.whole(Arc::clone(&peer_leg)).await {
            Ok(stream) => stream,
            Err(_) => {
                host_leg.close();
                peer_leg.close();
                self.decline(&request.reply_to, CrossRoomReject::Bridge.as_str())
                    .await;
                return Err(CrossRoomReject::Bridge);
            }
        };
        let closed_host = Arc::clone(&host_leg);
        let closed_peer = Arc::clone(&peer_leg);
        let session = RelaySession {
            key: request.bridge_key.clone(),
            peer_a: format!("xhost-chan{}", request.chan),
            peer_b: request.target.client_id.clone(),
        };
        let started = bridge.start(
            session,
            RelayLeg {
                stream: host_stream,
                close: Arc::new(move || closed_host.close()),
            },
            RelayLeg {
                stream: peer_stream,
                close: Arc::new(move || closed_peer.close()),
            },
        );
        if !started {
            host_leg.close();
            peer_leg.close();
            self.decline(&request.reply_to, CrossRoomReject::Bridge.as_str())
                .await;
            return Err(CrossRoomReject::Bridge);
        }
        {
            // 候选者侧两条腿随会话存，退房统一关。
            let mut state = lock(&self.state);
            let generation = self.leg_generation.fetch_add(1, Ordering::SeqCst) + 1;
            state.legs.insert(
                request.mux_leg_key.clone(),
                LegEntry {
                    generation,
                    transport: Some(host_leg),
                },
            );
            let generation = self.leg_generation.fetch_add(1, Ordering::SeqCst) + 1;
            state.legs.insert(
                format!("{}-peer", request.mux_leg_key),
                LegEntry {
                    generation,
                    transport: Some(peer_leg),
                },
            );
        }
        // ④ 回执：跨房 to=replyHostId。
        let accept = json!({
            "forClientId": request.target.client_id,
            "chan": request.chan,
            "crossRoom": true,
        });
        let _ = self
            .signaling
            .send("relay_accept", &request.reply_to, accept)
            .await;
        Ok(request)
    }

    async fn punch_leg(&self, target: SocketAddr, timeout: Duration) -> Option<Arc<dyn Transport>> {
        let punched = self
            .puncher
            .punch(PunchRequest { target, timeout })
            .await
            .ok()
            .flatten()?;
        Some(punched.transport)
    }
}

/// 房内池空后的全局派发入口（供 DispatchSink 实现直连）。
#[async_trait]
pub trait GlobalDispatchSinkExt {
    async fn dispatch_global_with(&self, target: &RelayTarget, candidates: Vec<GlobalCandidate>);
}

/// 房内候选到全局候选的落点适配：把 HostPeer 列表转成派发步骤（保守空实现见用例）。
pub fn host_peers_to_candidates(peers: &[HostPeer]) -> Vec<GlobalCandidate> {
    peers
        .iter()
        .filter_map(|peer| {
            peer.mapped.as_ref().map(|mapped| GlobalCandidate {
                client_id: peer.id.clone(),
                nat_type: peer.nat.as_str().to_ascii_lowercase(),
                mapped_ip: mapped.ip.clone(),
                mapped_port: mapped.port,
                caps: peer.caps.join(","),
            })
        })
        .collect()
}

/// 全局候选是否声明了 mux 能力。
pub fn candidate_has_mux(candidate: &GlobalCandidate) -> bool {
    has_capability(
        &candidate
            .caps
            .split(',')
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        RELAY_MUX_CAPABILITY,
    )
}

/// 派发回调的默认落点：交给集成方的 DispatchSink 转全局。
pub async fn dispatch_global_via_sink(
    sink: &dyn DispatchSink,
    target: &RelayTarget,
) -> RelayResult<()> {
    sink.dispatch_global(target).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::APIError;
    use crate::relay::relay_core::{
        AsyncReadWrite, Epoch, PunchedTransport, RelayError, RelayResult, Signal, TransportKey,
    };
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct RecordingSignaling {
        sent: StdMutex<Vec<(String, String, Value)>>,
    }

    impl RecordingSignaling {
        fn take(&self) -> Vec<(String, String, Value)> {
            self.sent.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Signaling for RecordingSignaling {
        async fn send(&self, kind: &str, to: &str, data: Value) -> RelayResult<()> {
            self.sent
                .lock()
                .unwrap()
                .push((kind.to_owned(), to.to_owned(), data));
            Ok(())
        }

        async fn recv(&self) -> RelayResult<Signal> {
            Err(RelayError::Closed)
        }
    }

    struct FixedPuncher {
        succeed: bool,
    }

    #[async_trait]
    impl Puncher for FixedPuncher {
        async fn punch(&self, request: PunchRequest) -> RelayResult<Option<PunchedTransport>> {
            if !self.succeed {
                return Ok(None);
            }
            let socket = Arc::new(
                tokio::net::UdpSocket::bind("127.0.0.1:0")
                    .await
                    .map_err(|error| RelayError::Transport(error.to_string()))?,
            );
            Ok(Some(PunchedTransport::new(
                socket,
                request.target,
                Arc::new(TestTransport::default()),
            )))
        }
    }

    #[derive(Default)]
    struct TestTransport {
        epoch: u64,
        mux: std::sync::atomic::AtomicBool,
        closed: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Transport for TestTransport {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn key(&self) -> TransportKey {
            TransportKey("test".into())
        }

        fn epoch(&self) -> Epoch {
            Epoch(self.epoch)
        }

        fn mux(&self) -> bool {
            self.mux.load(Ordering::Acquire)
        }

        fn set_mux(&self, enabled: bool) {
            self.mux.store(enabled, Ordering::Release);
        }

        fn rto_ms(&self) -> i64 {
            10
        }

        fn connected(&self) -> bool {
            !self.closed.load(Ordering::Acquire)
        }

        fn close(&self) {
            self.closed.store(true, Ordering::Release);
        }

        fn streams(&self) -> Vec<Arc<AsyncReadWrite>> {
            Vec::new()
        }
    }

    struct FakeFactory;

    #[async_trait]
    impl StreamFactory for FakeFactory {
        async fn whole(&self, _transport: Arc<dyn Transport>) -> RelayResult<Arc<AsyncReadWrite>> {
            Ok(new_stream())
        }

        async fn mux(
            &self,
            _transport: Arc<dyn Transport>,
            _channel: u8,
        ) -> RelayResult<Arc<AsyncReadWrite>> {
            Ok(new_stream())
        }
    }

    /// 每条腿独立一条双工流：同一流会被 RelayBridge::start 当重复会话拒掉。
    fn new_stream() -> Arc<AsyncReadWrite> {
        Arc::new(tokio::io::duplex(64).0) as Arc<AsyncReadWrite>
    }

    fn candidate(id: &str, nat: &str, port: i32) -> GlobalCandidate {
        GlobalCandidate::new(id, nat, "9.9.9.9", port)
    }

    fn target() -> RelayTarget {
        RelayTarget::new("guest-1", "5.6.7.8", 25565)
    }

    fn mapped() -> MappedAddr {
        MappedAddr {
            ip: "1.2.3.4".into(),
            port: 40000,
        }
    }

    fn dispatcher(
        succeed: bool,
    ) -> (
        Arc<RecordingSignaling>,
        Arc<GlobalRelayDispatcher>,
        Arc<CandidateMachine>,
    ) {
        dispatcher_with_clock(succeed, Arc::new(crate::relay::system_now_ms))
    }

    fn dispatcher_with_clock(
        succeed: bool,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> (
        Arc<RecordingSignaling>,
        Arc<GlobalRelayDispatcher>,
        Arc<CandidateMachine>,
    ) {
        let signaling = Arc::new(RecordingSignaling::default());
        let machine = Arc::new(CandidateMachine::with_clock(Arc::clone(&clock)));
        let dispatcher = GlobalRelayDispatcher::with_clock(
            Arc::clone(&signaling) as Arc<dyn Signaling>,
            Arc::new(FixedPuncher { succeed }),
            Arc::clone(&machine),
            clock,
        );
        (signaling, dispatcher, machine)
    }

    /// 跟随 tokio 暂停时钟的毫秒源。
    fn paused_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let origin = tokio::time::Instant::now();
        Arc::new(move || origin.elapsed().as_millis() as i64)
    }

    #[test]
    fn constants_match_module_source() {
        assert_eq!(GLOBAL_RELAY_BATCH_N, 3);
        assert_eq!(GLOBAL_RELAY_BATCH_TIMEOUT, Duration::from_secs(8));
        assert_eq!(XRELAY_HOST_LEG_TIMEOUT, Duration::from_secs(8));
        assert_eq!(XRELAY_PEER_LEG_TIMEOUT, Duration::from_secs(15));
        assert_eq!(RELAY_CANDIDATES_ROUTE, "/relay/candidates");
        assert_eq!(XRELAY_LEG_PREFIX, "xrelay-");
        assert_eq!(XMUX_LEG_PREFIX, "xmux-");
    }

    #[test]
    fn filter_requires_mux_and_cone_nat() {
        let mut no_mux = candidate("no-mux", "port_restricted_cone", 1000);
        no_mux.caps = String::new();
        let sym = candidate("sym", "symmetric", 1000);
        let rows = vec![
            candidate("cone", "port_restricted_cone", 1000),
            no_mux,
            sym,
            candidate("unknown", "unknown", 1000),
            candidate("no-ip", "cone", 0),
        ];
        let selected = select_global_candidates(&rows);
        assert_eq!(
            selected
                .iter()
                .map(|row| row.client_id.as_str())
                .collect::<Vec<_>>(),
            vec!["cone"]
        );
    }

    #[test]
    fn cone_nat_is_not_killed_by_strict_substring() {
        // 子串匹配 "strict" 会误杀 port_restricted_cone。
        assert!(candidate_is_eligible(&candidate(
            "a",
            "port_restricted_cone",
            1000
        )));
        assert!(candidate_is_eligible(&candidate(
            "b",
            "restricted_cone",
            1000
        )));
        assert!(!candidate_is_eligible(&candidate("c", "strict", 1000)));
    }

    #[test]
    fn selection_caps_at_three_preserving_order() {
        let rows: Vec<_> = (0..6)
            .map(|index| candidate(&format!("c{index}"), "cone", 1000))
            .collect();
        let selected = select_global_candidates(&rows);
        assert_eq!(selected.len(), GLOBAL_RELAY_BATCH_N);
        assert_eq!(selected[0].client_id, "c0");
        assert_eq!(selected[2].client_id, "c2");
    }

    #[test]
    fn parse_payload_skips_malformed_rows() {
        let payload = json!({
            "candidates": [
                {"clientId": "a", "natType": "cone", "mappedIp": "1.1.1.1", "mappedPort": 1000, "caps": "relayMuxV1"},
                {"clientId": "b"},
                {"clientId": "", "natType": "cone", "mappedIp": "1.1.1.1", "mappedPort": 1, "caps": "relayMuxV1"},
                {"natType": "cone"}
            ]
        });
        let parsed = parse_global_candidates(&payload);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].client_id, "a");
    }

    #[test]
    fn parse_payload_without_field_is_empty() {
        assert!(parse_global_candidates(&json!({})).is_empty());
        assert!(parse_global_candidates(&Value::Null).is_empty());
    }

    #[test]
    fn dispatch_steps_carry_cross_room_fields() {
        let steps = dispatch_steps(
            &target(),
            &[candidate("c1", "cone", 1000)],
            &mapped(),
            "host-ABC",
        );
        assert_eq!(steps.len(), 1);
        let setup = &steps[0].setup;
        assert_eq!(setup["targetClientId"], "guest-1");
        assert_eq!(setup["targetIp"], "5.6.7.8");
        assert_eq!(setup["targetPort"], 25565);
        assert_eq!(setup["hostIp"], "1.2.3.4");
        assert_eq!(setup["hostPort"], 40000);
        assert_eq!(setup["replyHostId"], "host-ABC");
        assert_eq!(setup["crossRoom"], true);
        assert_eq!(steps[0].notify["relayIp"], "9.9.9.9");
        assert_eq!(steps[0].notify["relayPort"], 1000);
    }

    #[test]
    fn cross_room_request_defaults_and_validation() {
        let data = json!({
            "targetClientId": "guest-1",
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
        });
        let request = cross_room_request(&data, true, true).unwrap();
        assert_eq!(request.reply_to, "host");
        assert!((1..=7).contains(&request.chan));
        assert_eq!(
            request.bridge_key,
            format!("xmuxrelay-{}-guest-1", request.chan)
        );
        assert_eq!(request.mux_leg_key, "xmux-guest-1");

        assert_eq!(
            cross_room_request(&data, false, true),
            Err(CrossRoomReject::RelayDisabled)
        );
        assert_eq!(
            cross_room_request(&data, true, false),
            Err(CrossRoomReject::NoMux)
        );
        let mut bad = data.clone();
        bad["hostIp"] = json!("not-an-ip");
        assert_eq!(
            cross_room_request(&bad, true, true),
            Err(CrossRoomReject::BadAddress)
        );
    }

    #[test]
    fn cross_room_request_keeps_reply_host_id() {
        let data = json!({
            "replyHostId": "host-XYZ",
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
        });
        let request = cross_room_request(&data, true, true).unwrap();
        assert_eq!(request.reply_to, "host-XYZ");
        // 缺 targetClientId 时用 sym 兜底。
        assert_eq!(request.target.client_id, "");
        assert_eq!(request.mux_leg_key, "xmux-sym");
    }

    #[tokio::test]
    async fn dispatch_declines_when_no_candidates() {
        let (signaling, dispatcher, _machine) = dispatcher(true);
        let ok = dispatcher
            .dispatch(
                &target(),
                "ABC",
                "host-ABC",
                Some(&mapped()),
                Vec::new(),
                Arc::new(|| true),
            )
            .await;
        assert!(!ok);
        let sent = signaling.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "relay_declined");
        assert_eq!(sent[0].1, "guest-1");
        assert_eq!(sent[0].2["reason"], RELAY_NO_CANDIDATES_KEY);
    }

    #[tokio::test]
    async fn dispatch_declines_without_host_mapped() {
        let (signaling, dispatcher, _machine) = dispatcher(true);
        let ok = dispatcher
            .dispatch(
                &target(),
                "ABC",
                "host-ABC",
                None,
                vec![candidate("c1", "cone", 1000)],
                Arc::new(|| true),
            )
            .await;
        assert!(!ok);
        assert_eq!(signaling.take()[0].0, "relay_declined");
    }

    #[tokio::test(start_paused = true)]
    async fn dispatch_sends_setup_notify_and_arms_eight_second_budget() {
        let (signaling, dispatcher, _machine) = dispatcher_with_clock(true, paused_clock());
        let ok = dispatcher
            .dispatch(
                &target(),
                "abc",
                "",
                Some(&mapped()),
                vec![candidate("c1", "cone", 1000)],
                Arc::new(|| true),
            )
            .await;
        assert!(ok);
        let sent = signaling.take();
        let kinds: Vec<_> = sent.iter().map(|(kind, _, _)| kind.as_str()).collect();
        assert!(kinds.contains(&"relay_setup"));
        assert!(kinds.contains(&"relay_notify"));
        // 缺省 replyHostId 派生 host-<房号大写>。
        let setup = sent
            .iter()
            .find(|(kind, _, _)| kind == "relay_setup")
            .map(|(_, _, data)| data.clone())
            .unwrap();
        assert_eq!(setup["replyHostId"], "host-ABC");
        assert!(dispatcher.budget_until_ms() > 0);

        // 8s 到点仍无 accept：按无候选收场。
        tokio::time::sleep(Duration::from_millis(8_001)).await;
        let late = signaling.take();
        assert!(late
            .iter()
            .any(|(kind, _, data)| kind == "relay_declined"
                && data["reason"] == RELAY_NO_CANDIDATES_KEY));
        assert_eq!(dispatcher.budget_until_ms(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_budget_suppresses_decline() {
        let (signaling, dispatcher, _machine) = dispatcher_with_clock(true, paused_clock());
        dispatcher
            .dispatch(
                &target(),
                "ABC",
                "host-ABC",
                Some(&mapped()),
                vec![candidate("c1", "cone", 1000)],
                Arc::new(|| true),
            )
            .await;
        dispatcher.cancel_budget();
        tokio::time::sleep(Duration::from_millis(8_100)).await;
        assert!(!signaling
            .take()
            .iter()
            .any(|(kind, _, _)| kind == "relay_declined"));
    }

    #[tokio::test]
    async fn xrelay_leg_becomes_ready_under_key() {
        let (_signaling, dispatcher, _machine) = dispatcher(true);
        dispatcher.start_xrelay_leg(&candidate("c1", "cone", 1000));
        for _ in 0..200 {
            if dispatcher.relay_leg("xrelay-c1").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let leg = dispatcher.relay_leg("xrelay-c1").expect("leg ready");
        assert!(leg.mux(), "专用腿必须 mux 化");
        assert_eq!(dispatcher.legs().len(), 1);
        dispatcher.stop_all_legs();
        assert!(dispatcher.legs().is_empty());
    }

    #[tokio::test]
    async fn xrelay_leg_failure_blacklists_candidate() {
        let (_signaling, dispatcher, machine) = dispatcher(false);
        dispatcher.start_xrelay_leg(&candidate("c2", "cone", 1000));
        for _ in 0..200 {
            if machine.peer_failed("c2") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(machine.peer_failed("c2"));
        assert!(dispatcher.relay_leg("xrelay-c2").is_none());
    }

    #[tokio::test]
    async fn cross_room_setup_builds_bridge_and_replies_accept() {
        let (signaling, dispatcher, _machine) = dispatcher(true);
        let bridge = RelayBridge::new();
        let factory = Arc::new(FakeFactory);
        let data = json!({
            "replyHostId": "host-XYZ",
            "targetClientId": "guest-1",
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
        });
        let request = dispatcher
            .handle_cross_room_setup(&data, true, true, factory, &bridge)
            .await
            .unwrap();
        assert_eq!(request.reply_to, "host-XYZ");
        assert_eq!(bridge.session_count(), 1);
        let sent = signaling.take();
        let accept = sent
            .iter()
            .find(|(kind, _, _)| kind == "relay_accept")
            .map(|(_, to, data)| (to.clone(), data.clone()))
            .expect("accept sent");
        assert_eq!(accept.0, "host-XYZ");
        assert_eq!(accept.1["forClientId"], "guest-1");
        assert_eq!(accept.1["chan"], request.chan);
        assert_eq!(accept.1["crossRoom"], true);
        assert!(dispatcher.relay_leg(&request.mux_leg_key).is_some());
        dispatcher.stop_all_legs();
        bridge.stop_all();
    }

    #[tokio::test]
    async fn cross_room_setup_accepts_legacy_chan_field() {
        let (signaling, dispatcher, _machine) = dispatcher(true);
        let bridge = RelayBridge::new();
        let factory = Arc::new(FakeFactory);
        let data = json!({
            "replyHostId": "host-XYZ",
            "targetClientId": "guest-1",
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
            "chan": 5,
        });
        let request = dispatcher
            .handle_cross_room_setup(&data, true, true, factory, &bridge)
            .await
            .unwrap();
        assert_eq!(request.chan, 5, "wire chan 字段必须兼容");
        let sent = signaling.take();
        let accept = sent
            .iter()
            .find(|(kind, _, _)| kind == "relay_accept")
            .unwrap();
        assert_eq!(accept.2["chan"], 5);
        dispatcher.stop_all_legs();
        bridge.stop_all();
    }

    #[tokio::test]
    async fn cross_room_setup_declines_when_relay_disabled() {
        let (signaling, dispatcher, _machine) = dispatcher(true);
        let bridge = RelayBridge::new();
        let factory = Arc::new(FakeFactory);
        let data = json!({
            "replyHostId": "host-XYZ",
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
        });
        let result = dispatcher
            .handle_cross_room_setup(&data, false, true, factory, &bridge)
            .await;
        assert_eq!(result, Err(CrossRoomReject::RelayDisabled));
        let sent = signaling.take();
        assert_eq!(sent[0].0, "relay_declined");
        assert_eq!(sent[0].1, "host-XYZ");
        assert_eq!(bridge.session_count(), 0);
    }

    #[tokio::test]
    async fn cross_room_setup_rejects_bad_address() {
        let (_signaling, dispatcher, _machine) = dispatcher(true);
        let bridge = RelayBridge::new();
        let factory = Arc::new(FakeFactory);
        let data = json!({
            "targetIp": "5.6.7.8",
            "targetPort": 0,
            "hostIp": "1.2.3.4",
            "hostPort": 40000,
        });
        assert_eq!(
            dispatcher
                .handle_cross_room_setup(&data, true, true, factory, &bridge)
                .await,
            Err(CrossRoomReject::BadAddress)
        );
    }

    #[test]
    fn host_peers_to_candidates_keeps_caps() {
        let peer = HostPeer {
            id: "p".into(),
            mapped: Some(mapped()),
            nat: NatClass::Cone,
            caps: vec![RELAY_MUX_CAPABILITY.to_owned()],
            has_transport: true,
            mux_enabled: true,
            rto_ms: 10,
        };
        let rows = host_peers_to_candidates(&[peer]);
        assert_eq!(rows.len(), 1);
        assert!(candidate_has_mux(&rows[0]));
    }

    #[test]
    fn api_error_stays_out_of_logs() {
        // 日志纪律：只暴露错误码，不带地址。
        let error = APIError::new("NETWORK", "http://1.2.3.4:9000 失败");
        assert_eq!(crate::relay::relay_core::safe_error(&error), "NETWORK");
    }
}
