//! 玩家中继候选池注册（relay_pool.go 移植）。
//! 会话内注册一次 + 每 60s 续约；服务端 peer TTL 120s，续约留一倍余量。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

use crate::api::APIError;
use crate::punch::{MappedAddr, NatClass};
use crate::relay::lock;
use crate::relay::relay_core::RELAY_MUX_CAPABILITY;

/// 续约周期 60s（模组 CM:11445）。
pub const RELAY_RENEW_INTERVAL: Duration = Duration::from_secs(60);
/// 服务端 peer TTL 120s（relaymanager.go:14）。
pub const RELAY_PEER_TTL: Duration = Duration::from_secs(120);
/// 现场探测单次 STUN 超时 1500ms。
pub const RELAY_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 现场探测单服务器尝试次数。
pub const RELAY_PROBE_TRIES: u32 = 2;
/// 现场探测最多采样台数。
pub const RELAY_PROBE_SERVERS: usize = 3;
/// 注册路由。
pub const RELAY_REGISTER_ROUTE: &str = "/relay/register";
/// 注销路由。
pub const RELAY_UNREGISTER_ROUTE: &str = "/relay/unregister";
/// 房主派生身份前缀 host-<房号>。
pub const RELAY_PEER_HOST_PREFIX: &str = "host-";

/// 注册请求体（对齐服务端 relayRegisterRequest）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationRequest {
    pub client_id: String,
    pub room_code: String,
    pub nat_type: String,
    pub mapped_ip: String,
    pub mapped_port: i32,
    pub relay_enabled: bool,
    pub token: String,
    /// 能力标记：旧服务端忽略该字段，向后兼容。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caps: Option<String>,
}

/// 注销请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationInput {
    pub client_id: String,
    pub room_code: String,
    pub token: String,
}

/// 一次注册的可观测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolRegistration {
    pub client_id: String,
    pub nat_type: String,
    pub mapped: MappedAddr,
    pub relay_enabled: bool,
}

/// 候选池注册的 HTTP 传输面（集成方给 ApiClient 适配器）。
#[async_trait]
pub trait RegistrationTransport: Send + Sync {
    async fn post(&self, route: &str, body: Value) -> Result<(), APIError>;
}

/// ApiClient 适配器。
pub struct ApiRegistrar {
    api: crate::api::ApiClient,
    base_url: String,
}

impl ApiRegistrar {
    pub fn new(api: crate::api::ApiClient, base_url: impl Into<String>) -> Self {
        Self {
            api,
            base_url: base_url.into(),
        }
    }
}

#[async_trait]
impl RegistrationTransport for ApiRegistrar {
    async fn post(&self, route: &str, body: Value) -> Result<(), APIError> {
        let _: Value = self.api.post(&self.base_url, route, &body).await?;
        Ok(())
    }
}

/// 本端映射地址来源（房客用打洞样本，房主现场探测）。
pub trait MappedSource: Send + Sync {
    /// 已知映射地址（无则 None）。
    fn mapped(&self) -> Option<MappedAddr>;
    /// 已知 NAT 串（空则未知）。
    fn nat_type(&self) -> String;
    /// 现场探测（探不到返回 None）。
    fn probe(&self) -> Option<(MappedAddr, NatClass)>;
}

/// 本端在册身份。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerIdentity {
    pub is_host: bool,
    pub room_code: String,
    pub client_id: String,
    pub token: String,
}

/// 房主用服务端派生身份 host-<房号>，房客用 join 响应里的 clientId。
pub fn relay_peer_id(identity: &PeerIdentity) -> String {
    if identity.is_host {
        if identity.room_code.is_empty() {
            return String::new();
        }
        return format!("{RELAY_PEER_HOST_PREFIX}{}", identity.room_code);
    }
    identity.client_id.clone()
}

/// 把样本折算成服务端认的 natType 串（relay_pool.go:74-107）。
///
/// 对称 NAT 不能一刀切成 `symmetric`：端口如果**单调递增且步长有界**，
/// 就是顺序分配（EasySym），端口可预测、照样能打洞；只有乱序/大跳变
/// 才是真的不可预测（HardSym）。两者都含 "sym" 会被服务端候选池过滤，
/// 但至少打洞策略要据此区分，别把能打的当成打不了的。
pub fn nat_type_from_samples(samples: &[MappedAddr], fallback: &str) -> String {
    if samples.is_empty() {
        return if fallback.is_empty() {
            "unknown".to_owned()
        } else {
            fallback.to_owned()
        };
    }
    // 单样本推不出端口是否随目的地漂移，模组在该情形报 unknown。
    if samples.len() < 2 {
        return "unknown".to_owned();
    }
    let first = &samples[0];
    let last = &samples[samples.len() - 1];
    // 混族（一 v4 一 v6）推不出结论，不能宣称锥型。
    if first.ip.contains(':') != last.ip.contains(':') {
        return "unknown".to_owned();
    }
    // 判 cone 必须连公网 IP 一起比（StunProbe:927）。
    if first.ip == last.ip && last.port - first.port == 0 {
        return "port_restricted_cone".to_owned();
    }
    if first.ip == last.ip && is_sequential_port_drift(samples) {
        return "symmetric_easy_inc".to_owned();
    }
    "symmetric".to_owned()
}

/// 端口是否呈"单调递增 + 步长有界"的顺序分配特征。
///
/// 实测 CGNAT 典型样本：42427→42436→42444→42449→42458，相邻步长 5~9。
/// 这种映射是可预测的，用端口预测打洞有机会成功，不该按硬对称处理。
/// 判定要求：全部同向（不回溯）、单步不超过 64、总漂移不超过 65536。
fn is_sequential_port_drift(samples: &[MappedAddr]) -> bool {
    if samples.len() < 2 {
        return false;
    }
    let mut increasing = true;
    let mut decreasing = true;
    for pair in samples.windows(2) {
        let step = pair[1].port - pair[0].port;
        if step == 0 {
            continue;
        }
        if step > 0 {
            decreasing = false;
        } else {
            increasing = false;
        }
        if step.abs() > 64 {
            // 单步跳太大，不属于顺序分配。
            return false;
        }
    }
    if !increasing && !decreasing {
        // 来回摆动，端口不可预测。
        return false;
    }
    let total = (samples[samples.len() - 1].port - samples[0].port).abs();
    total <= 65_536
}

/// 以 NatClass 形态给出的同款折算（落回既有分级串）。
pub fn pool_nat_type_from_samples(samples: &[MappedAddr], fallback: NatClass) -> String {
    if samples.len() >= 2 {
        return nat_type_from_samples(samples, "");
    }
    let fallback_text = match fallback {
        NatClass::Cone => "port_restricted_cone",
        NatClass::EasySym | NatClass::HardSym => "symmetric",
        NatClass::Unknown => "unknown",
    };
    if samples.is_empty() {
        fallback_text.to_owned()
    } else {
        // 单样本：与 nat_type_from_samples 同结论。
        "unknown".to_owned()
    }
}

/// 候选池用的 natType：优先采用 RFC 5780 的行为判定结果。
///
/// 端口差法要把两次 STUN 采样映射端口比到**完全相等**才认锥型，而 CGNAT 下
/// 同一 socket 连问几台服务器端口就顺序漂移（实测 42494→42497），于是几乎
/// 一律被判 symmetric，服务端 `contains("sym")` 直接把人踢出候选池。
/// RFC 5780 看的是"换端口后映射是否跟着变"，那才是 NAT 的真实行为。
pub fn pool_nat_type_from_behavior(
    behavior: crate::protocol::stun_probe::Rfc5780Behavior,
    samples: &[MappedAddr],
    fallback: NatClass,
) -> String {
    use crate::protocol::stun_probe::Rfc5780Behavior as B;
    match behavior {
        B::FullCone => "full_cone",
        B::RestrictedCone => "restricted_cone",
        B::PortRestrictedCone => "port_restricted_cone",
        B::Symmetric => "symmetric",
        // 服务器不支持 RFC 5780 时才退回端口差法。
        B::Unsupported => return pool_nat_type_from_samples(samples, fallback),
    }
    .to_owned()
}

struct PoolState {
    generation: u64,
    task: Option<JoinHandle<()>>,
}

/// 候选池注册器：立即注册一次，然后每 60s 续约。
pub struct RelayPool {
    transport: Arc<dyn RegistrationTransport>,
    source: Arc<dyn MappedSource>,
    identity: Mutex<PeerIdentity>,
    relay_enabled: AtomicBool,
    state: Mutex<PoolState>,
    ticks: AtomicU32,
    interval: Duration,
    gate: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
}

impl std::fmt::Debug for RelayPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RelayPool")
            .field("ticks", &self.ticks.load(Ordering::Relaxed))
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

impl RelayPool {
    pub fn new(transport: Arc<dyn RegistrationTransport>, source: Arc<dyn MappedSource>) -> Self {
        Self::with_interval(transport, source, RELAY_RENEW_INTERVAL)
    }

    pub fn with_interval(
        transport: Arc<dyn RegistrationTransport>,
        source: Arc<dyn MappedSource>,
        interval: Duration,
    ) -> Self {
        Self {
            transport,
            source,
            identity: Mutex::new(PeerIdentity::default()),
            relay_enabled: AtomicBool::new(true),
            state: Mutex::new(PoolState {
                generation: 0,
                task: None,
            }),
            ticks: AtomicU32::new(0),
            interval,
            gate: Mutex::new(None),
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn ticks(&self) -> u32 {
        self.ticks.load(Ordering::Acquire)
    }

    pub fn set_identity(&self, identity: PeerIdentity) {
        *lock(&self.identity) = identity;
    }

    pub fn identity(&self) -> PeerIdentity {
        lock(&self.identity).clone()
    }

    pub fn set_relay_enabled(&self, enabled: bool) {
        self.relay_enabled.store(enabled, Ordering::Release);
    }

    pub fn relay_enabled(&self) -> bool {
        self.relay_enabled.load(Ordering::Acquire)
    }

    /// 续约门：会话仍在、本端还没连上（relay_pool.go:206-215）。
    pub fn set_gate(&self, gate: Arc<dyn Fn() -> bool + Send + Sync>) {
        *lock(&self.gate) = Some(gate);
    }

    /// 本端可对外暴露的映射地址：先取已知样本，缺则现场探测。
    pub fn self_mapped(&self) -> Option<(MappedAddr, String)> {
        if let Some(mapped) = self.source.mapped() {
            if !mapped.ip.is_empty() && mapped.port > 0 {
                return Some((mapped, self.source.nat_type()));
            }
        }
        let (probed, nat) = self.source.probe()?;
        if probed.ip.is_empty() || probed.port <= 0 {
            return None;
        }
        Some((probed, nat.as_str().to_ascii_lowercase()))
    }

    /// 构造注册体（relay_pool.go:112-141）。
    pub fn registration(&self) -> Option<(RegistrationRequest, PoolRegistration)> {
        let identity = self.identity();
        let client_id = relay_peer_id(&identity);
        if client_id.is_empty() || identity.room_code.is_empty() || identity.token.is_empty() {
            return None;
        }
        let (mapped, nat_type) = self.self_mapped()?;
        let nat_type = if nat_type.is_empty() {
            "unknown".to_owned()
        } else {
            nat_type
        };
        let relay_enabled = self.relay_enabled();
        // v3：上报 mux 能力标记，服务端按此过滤。
        let caps = Some(RELAY_MUX_CAPABILITY.to_owned());
        let request = RegistrationRequest {
            client_id: client_id.clone(),
            room_code: identity.room_code.clone(),
            nat_type: nat_type.clone(),
            mapped_ip: mapped.ip.clone(),
            mapped_port: mapped.port,
            relay_enabled,
            token: identity.token.clone(),
            caps,
        };
        Some((
            request,
            PoolRegistration {
                client_id,
                nat_type,
                mapped,
                relay_enabled,
            },
        ))
    }

    /// 向候选池登记本端（relay_pool.go:112-149）。
    pub async fn register(&self) -> Result<PoolRegistration, APIError> {
        let (request, registration) = self
            .registration()
            .ok_or_else(|| APIError::new("RELAY_POOL_NOT_READY", "候选池注册前置条件缺失"))?;
        let body = serde_json::to_value(&request)
            .map_err(|error| APIError::new("INTERNAL", error.to_string()))?;
        self.transport.post(RELAY_REGISTER_ROUTE, body).await?;
        Ok(registration)
    }

    /// 注册并吞掉错误（失败只影响别人能否借我中继）。
    pub async fn register_quiet(&self) -> bool {
        self.register().await.is_ok()
    }

    /// 退房/关房时注销（relay_pool.go:164-177）。失败靠服务端 TTL 回收。
    pub async fn unregister(&self) -> Result<(), APIError> {
        let identity = self.identity();
        let client_id = relay_peer_id(&identity);
        if client_id.is_empty() || identity.room_code.is_empty() {
            return Ok(());
        }
        let body = serde_json::to_value(RegistrationInput {
            client_id,
            room_code: identity.room_code,
            token: identity.token,
        })
        .map_err(|error| APIError::new("INTERNAL", error.to_string()))?;
        self.transport.post(RELAY_UNREGISTER_ROUTE, body).await
    }

    /// 会话期注册循环：立刻试一次，然后每 60s 续约（relay_pool.go:182-203）。
    pub fn start(self: &Arc<Self>) {
        self.stop_loop();
        let generation = {
            let mut state = lock(&self.state);
            state.generation = state.generation.wrapping_add(1);
            state.generation
        };
        let owner = Arc::clone(self);
        let interval = self.interval;
        let handle = tokio::spawn(async move {
            // 首拍立即注册：interval 的第一个 tick 即刻就绪。
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                // 写回屏障：stop/restart 换了代次即退出。
                if lock(&owner.state).generation != generation {
                    return;
                }
                owner.tick_once().await;
            }
        });
        let mut state = lock(&self.state);
        if let Some(old) = state.task.replace(handle) {
            old.abort();
        }
    }

    /// 一拍：条件不满足就什么也不做（relay_pool.go:206-215）。
    pub async fn tick_once(&self) -> bool {
        let allowed = lock(&self.gate).as_ref().map(|gate| gate()).unwrap_or(true);
        if !allowed {
            return false;
        }
        self.ticks.fetch_add(1, Ordering::AcqRel);
        self.register_quiet().await
    }

    /// 停循环并注销（幂等）。
    pub async fn stop(&self) {
        self.stop_loop();
        let _ = self.unregister().await;
    }

    /// 只停循环不注销（会话已被服务端回收的场景用）。
    pub fn stop_loop(&self) {
        let mut state = lock(&self.state);
        state.generation = state.generation.wrapping_add(1);
        if let Some(old) = state.task.take() {
            old.abort();
        }
    }

    pub fn running(&self) -> bool {
        lock(&self.state).task.is_some()
    }
}

impl Drop for RelayPool {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(task) = state.task.take() {
                task.abort();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct RecordingTransport {
        posts: StdMutex<Vec<(String, Value)>>,
        fail: AtomicBool,
    }

    #[async_trait]
    impl RegistrationTransport for RecordingTransport {
        async fn post(&self, route: &str, body: Value) -> Result<(), APIError> {
            if self.fail.load(Ordering::Acquire) {
                return Err(APIError::new("NETWORK", "boom"));
            }
            self.posts.lock().unwrap().push((route.to_owned(), body));
            Ok(())
        }
    }

    struct FixedSource {
        mapped: Option<MappedAddr>,
        nat: String,
        probed: Option<(MappedAddr, NatClass)>,
        probes: StdMutex<u32>,
    }

    impl FixedSource {
        fn new(mapped: Option<MappedAddr>, nat: &str) -> Self {
            Self {
                mapped,
                nat: nat.to_owned(),
                probed: None,
                probes: StdMutex::new(0),
            }
        }

        fn probing(probed: (MappedAddr, NatClass)) -> Self {
            Self {
                mapped: None,
                nat: String::new(),
                probed: Some(probed),
                probes: StdMutex::new(0),
            }
        }
    }

    impl MappedSource for FixedSource {
        fn mapped(&self) -> Option<MappedAddr> {
            self.mapped.clone()
        }

        fn nat_type(&self) -> String {
            self.nat.clone()
        }

        fn probe(&self) -> Option<(MappedAddr, NatClass)> {
            *self.probes.lock().unwrap() += 1;
            self.probed.clone()
        }
    }

    fn addr(ip: &str, port: i32) -> MappedAddr {
        MappedAddr {
            ip: ip.to_owned(),
            port,
        }
    }

    fn pool_with(transport: Arc<RecordingTransport>, source: Arc<FixedSource>) -> RelayPool {
        let pool = RelayPool::new(
            Arc::clone(&transport) as Arc<dyn RegistrationTransport>,
            Arc::clone(&source) as Arc<dyn MappedSource>,
        );
        pool.set_identity(PeerIdentity {
            is_host: false,
            room_code: "ABC123".into(),
            client_id: "client-1".into(),
            token: "tok".into(),
        });
        pool
    }

    #[test]
    fn constants_match_module_source() {
        assert_eq!(RELAY_RENEW_INTERVAL, Duration::from_secs(60));
        assert_eq!(RELAY_PEER_TTL, Duration::from_secs(120));
        assert_eq!(RELAY_PROBE_TIMEOUT, Duration::from_millis(1500));
        assert_eq!(RELAY_PROBE_TRIES, 2);
        assert_eq!(RELAY_PROBE_SERVERS, 3);
        assert_eq!(RELAY_REGISTER_ROUTE, "/relay/register");
        assert_eq!(RELAY_UNREGISTER_ROUTE, "/relay/unregister");
        assert_eq!(RELAY_PEER_HOST_PREFIX, "host-");
    }

    #[test]
    fn host_identity_is_derived_from_room_code() {
        let identity = PeerIdentity {
            is_host: true,
            room_code: "ABC123".into(),
            client_id: "ignored".into(),
            token: "tok".into(),
        };
        assert_eq!(relay_peer_id(&identity), "host-ABC123");
        let no_code = PeerIdentity {
            is_host: true,
            room_code: String::new(),
            ..identity
        };
        assert_eq!(relay_peer_id(&no_code), "");
    }

    #[test]
    fn guest_identity_is_client_id() {
        let identity = PeerIdentity {
            is_host: false,
            room_code: "ABC123".into(),
            client_id: "client-9".into(),
            token: "tok".into(),
        };
        assert_eq!(relay_peer_id(&identity), "client-9");
    }

    #[test]
    fn nat_type_needs_two_samples() {
        assert_eq!(nat_type_from_samples(&[], ""), "unknown");
        assert_eq!(nat_type_from_samples(&[], "symmetric"), "symmetric");
        assert_eq!(
            nat_type_from_samples(&[addr("1.2.3.4", 1000)], "symmetric"),
            "unknown"
        );
    }

    #[test]
    fn nat_type_cone_requires_same_ip_and_port() {
        let same = [addr("1.2.3.4", 1000), addr("1.2.3.4", 1000)];
        assert_eq!(
            nat_type_from_samples(&same, "unknown"),
            "port_restricted_cone"
        );
        // 小步单调漂移 = 顺序分配，端口可预测（EasySym），不是硬对称。
        let drift = [addr("1.2.3.4", 1000), addr("1.2.3.4", 1005)];
        assert_eq!(
            nat_type_from_samples(&drift, "unknown"),
            "symmetric_easy_inc",
            "同 IP 且步长有界的单调漂移应判 EasySym"
        );
        // 换 IP = 映射地址本身在变，按硬对称处理。
        let mixed_ip = [addr("1.2.3.4", 1000), addr("5.6.7.8", 1000)];
        assert_eq!(nat_type_from_samples(&mixed_ip, "unknown"), "symmetric");
        let families = [addr("1.2.3.4", 1000), addr("2001:db8::1", 1000)];
        assert_eq!(nat_type_from_samples(&families, "unknown"), "unknown");
    }

    /// 顺序漂移 vs 乱序漂移必须区分：前者能预测端口、能打洞，后者不能。
    #[test]
    fn sequential_port_drift_is_easy_sym_not_hard_sym() {
        // 实测 CGNAT 典型序列
        let sequential = [
            addr("39.158.48.114", 42427),
            addr("39.158.48.114", 42436),
            addr("39.158.48.114", 42444),
            addr("39.158.48.114", 42449),
        ];
        assert_eq!(
            nat_type_from_samples(&sequential, "unknown"),
            "symmetric_easy_inc"
        );

        // 来回摆动 = 不可预测
        let zigzag = [
            addr("39.158.48.114", 42427),
            addr("39.158.48.114", 42460),
            addr("39.158.48.114", 42430),
        ];
        assert_eq!(nat_type_from_samples(&zigzag, "unknown"), "symmetric");

        // 单步跳太大 = 不属于顺序分配
        let jump = [addr("39.158.48.114", 42427), addr("39.158.48.114", 50000)];
        assert_eq!(nat_type_from_samples(&jump, "unknown"), "symmetric");
    }

    #[test]
    fn pool_nat_type_maps_nat_class_fallback() {
        assert_eq!(
            pool_nat_type_from_samples(&[], NatClass::Cone),
            "port_restricted_cone"
        );
        assert_eq!(
            pool_nat_type_from_samples(&[], NatClass::EasySym),
            "symmetric"
        );
        assert_eq!(
            pool_nat_type_from_samples(&[], NatClass::HardSym),
            "symmetric"
        );
        assert_eq!(
            pool_nat_type_from_samples(&[], NatClass::Unknown),
            "unknown"
        );
    }

    /// 候选池门槛只看 natType 是否含 "sym"；端口差法在 CGNAT 下会把可打洞的
    /// 端口受限锥型误判成 symmetric，直接把人踢出候选池。RFC 5780 结论优先。
    #[test]
    fn pool_nat_type_prefers_rfc5780_behavior_over_port_delta() {
        use crate::protocol::stun_probe::Rfc5780Behavior as B;
        use crate::punch::NatClass;
        // 端口差法看到的是顺序漂移（两份不同端口的样本）
        let drifted = vec![addr("1.2.3.4", 40000), addr("1.2.3.4", 40005)];
        // 端口差法现在能识别出"顺序分配"，判 EasySym；仍含 sym，会被候选池挡下
        assert_eq!(
            pool_nat_type_from_samples(&drifted, NatClass::Unknown),
            "symmetric_easy_inc"
        );
        // RFC 5780 判定为端口受限锥型时必须以此为准，否则候选池永远空
        assert_eq!(
            pool_nat_type_from_behavior(B::PortRestrictedCone, &drifted, NatClass::Unknown),
            "port_restricted_cone"
        );
        assert_eq!(
            pool_nat_type_from_behavior(B::FullCone, &drifted, NatClass::Unknown),
            "full_cone"
        );
        assert_eq!(
            pool_nat_type_from_behavior(B::RestrictedCone, &drifted, NatClass::Unknown),
            "restricted_cone"
        );
        // 真对称 NAT 仍然照实报
        assert_eq!(
            pool_nat_type_from_behavior(B::Symmetric, &drifted, NatClass::Unknown),
            "symmetric"
        );
        // 服务器不支持时才退回端口差法
        assert_eq!(
            pool_nat_type_from_behavior(B::Unsupported, &drifted, NatClass::Unknown),
            "symmetric_easy_inc"
        );
    }

    #[test]
    fn registration_requires_identity_and_mapped() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(None, ""));
        let pool = RelayPool::new(
            Arc::clone(&transport) as Arc<dyn RegistrationTransport>,
            Arc::clone(&source) as Arc<dyn MappedSource>,
        );
        assert!(pool.registration().is_none());

        pool.set_identity(PeerIdentity {
            is_host: false,
            room_code: "ABC123".into(),
            client_id: "client-1".into(),
            token: "tok".into(),
        });
        assert!(pool.registration().is_none());
    }

    #[test]
    fn registration_builds_wire_body() {
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = pool_with(Arc::new(RecordingTransport::default()), source);
        let (request, registration) = pool.registration().unwrap();
        assert_eq!(request.client_id, "client-1");
        assert_eq!(request.room_code, "ABC123");
        assert_eq!(request.nat_type, "cone");
        assert_eq!(request.mapped_ip, "1.2.3.4");
        assert_eq!(request.mapped_port, 40000);
        assert!(request.relay_enabled);
        assert_eq!(request.caps.as_deref(), Some(RELAY_MUX_CAPABILITY));
        assert_eq!(registration.client_id, "client-1");
    }

    #[test]
    fn probe_used_when_no_known_mapping() {
        let source = Arc::new(FixedSource::probing((
            addr("9.9.9.9", 50000),
            NatClass::Cone,
        )));
        let pool = pool_with(Arc::new(RecordingTransport::default()), Arc::clone(&source));
        let (mapped, nat) = pool.self_mapped().unwrap();
        assert_eq!(mapped.port, 50000);
        assert_eq!(nat, "cone");
        assert_eq!(*source.probes.lock().unwrap(), 1);
    }

    #[test]
    fn known_mapping_skips_probe() {
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = pool_with(Arc::new(RecordingTransport::default()), Arc::clone(&source));
        let (mapped, _) = pool.self_mapped().unwrap();
        assert_eq!(mapped.port, 40000);
        assert_eq!(*source.probes.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn register_posts_expected_body() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = pool_with(Arc::clone(&transport), source);
        let registration = pool.register().await.unwrap();
        assert_eq!(registration.nat_type, "cone");
        let posts = transport.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, RELAY_REGISTER_ROUTE);
        assert_eq!(posts[0].1["clientId"], "client-1");
        assert_eq!(posts[0].1["roomCode"], "ABC123");
        assert_eq!(posts[0].1["token"], "tok");
        assert_eq!(posts[0].1["relayEnabled"], true);
        assert_eq!(posts[0].1["caps"], RELAY_MUX_CAPABILITY);
    }

    #[tokio::test]
    async fn register_quiet_swallows_network_error() {
        let transport = Arc::new(RecordingTransport::default());
        transport.fail.store(true, Ordering::Release);
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = pool_with(Arc::clone(&transport), source);
        assert!(!pool.register_quiet().await);
        assert!(pool.register().await.is_err());
    }

    #[tokio::test]
    async fn unregister_uses_identity() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = pool_with(Arc::clone(&transport), source);
        pool.unregister().await.unwrap();
        let posts = transport.posts.lock().unwrap();
        assert_eq!(posts[0].0, RELAY_UNREGISTER_ROUTE);
        assert_eq!(posts[0].1["clientId"], "client-1");
        assert_eq!(posts[0].1["roomCode"], "ABC123");
    }

    #[tokio::test]
    async fn unregister_without_identity_is_noop() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(None, ""));
        let pool = RelayPool::new(
            Arc::clone(&transport) as Arc<dyn RegistrationTransport>,
            source,
        );
        pool.unregister().await.unwrap();
        assert!(transport.posts.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn loop_registers_immediately_then_every_sixty_seconds() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = Arc::new(pool_with(Arc::clone(&transport), source));
        pool.start();
        // 首拍立即注册。
        for _ in 0..50 {
            if !transport.posts.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.posts.lock().unwrap().len(), 1);
        tokio::time::sleep(Duration::from_secs(59)).await;
        assert_eq!(transport.posts.lock().unwrap().len(), 1);
        // 虚拟时钟下 sleep(1) 可能与 tick 同刻，多让一拍
        tokio::time::sleep(Duration::from_secs(1)).await;
        for _ in 0..50 {
            if transport.posts.lock().unwrap().len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.posts.lock().unwrap().len(), 2);
        tokio::time::sleep(Duration::from_secs(60)).await;
        for _ in 0..50 {
            if transport.posts.lock().unwrap().len() == 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(transport.posts.lock().unwrap().len(), 3);
        pool.stop_loop();
    }

    #[tokio::test(start_paused = true)]
    async fn gate_blocks_renewal() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = Arc::new(pool_with(Arc::clone(&transport), source));
        let blocked = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&blocked);
        pool.set_gate(Arc::new(move || !flag.load(Ordering::Acquire)));
        pool.start();
        tokio::time::sleep(Duration::from_secs(61)).await;
        assert!(transport.posts.lock().unwrap().is_empty());
        blocked.store(false, Ordering::Release);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(transport.posts.lock().unwrap().len(), 1);
        pool.stop_loop();
    }

    #[tokio::test(start_paused = true)]
    async fn stop_loop_cancels_renewal() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = Arc::new(pool_with(Arc::clone(&transport), source));
        pool.start();
        for _ in 0..50 {
            if !transport.posts.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(pool.running());
        pool.stop_loop();
        assert!(!pool.running());
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(transport.posts.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_unregisters() {
        let transport = Arc::new(RecordingTransport::default());
        let source = Arc::new(FixedSource::new(Some(addr("1.2.3.4", 40000)), "cone"));
        let pool = Arc::new(pool_with(Arc::clone(&transport), source));
        pool.start();
        // 等首拍注册落地（暂停时钟下循环任务需显式让出）。
        for _ in 0..50 {
            if !transport.posts.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        pool.stop().await;
        let posts = transport.posts.lock().unwrap();
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[1].0, RELAY_UNREGISTER_ROUTE);
    }
}
