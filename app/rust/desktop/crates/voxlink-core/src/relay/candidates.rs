//! 房内候选派发机器（relay_candidates.go 移植）。
//! 只覆盖选谁、批次、拉黑窗口与总闸；信号发送由调用方实现。

use crate::punch::{MappedAddr, NatClass};
use crate::relay::lock;
use crate::relay::relay_core::{has_capability, RelayBridge, RELAY_MUX_CAPABILITY};
use async_trait::async_trait;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 一批并行候选上限（CM:190/10661）。
pub const MAX_RELAY_CANDIDATES: usize = 3;
/// 单批 8s 无回音整批拉黑（CM:192/10793）。
pub const RELAY_BATCH_TIMEOUT: Duration = Duration::from_secs(8);
/// 失败黑名单有效期 60s（CM:210/425）。
pub const RELAY_FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// 手动/自动中继总预算 90s（CM:1402/10511）。
pub const MANUAL_RELAY_TOTAL_DEADLINE: Duration = Duration::from_secs(90);
/// 中继断开切备用候选延迟（CM:13488）。
pub const RELAY_DISCONNECT_FAILOVER_DELAY: Duration = Duration::from_millis(500);
/// 候选必须声明的中继能力名（ProtocolNegotiator:12）。
pub const RELAY_CANDIDATE_CAPABILITY: &str = "relay";

/// 批次进度稳定键（CM:1438/10719）。
pub const RELAY_BATCH_INDEX_KEY: &str = "relay_batch_index";
/// 批次大小稳定键（CM:1449/10721）。
pub const RELAY_BATCH_SIZE_KEY: &str = "relay_batch_size";
/// 无候选分桶键（CM:10627）。
pub const RELAY_NO_CANDIDATES_KEY: &str = "voxlink.relay.failed_no_candidates";
/// 90s 超时分桶键（CM:10516）。
pub const RELAY_FAILED_TIMEOUT_KEY: &str = "voxlink.relay.failed_timeout";
/// 传输缺失时排序沉底（CM:10657 Long.MAX_VALUE）。
pub const RELAY_RTO_MISSING: i64 = i64::MAX;

/// 计时量：默认即模组常量，用例可拨表验证链路。
#[derive(Debug, Clone, Copy)]
pub struct CandidateTimings {
    pub batch_timeout: Duration,
    pub failure_window: Duration,
    pub total_deadline: Duration,
    pub failover_delay: Duration,
}

impl Default for CandidateTimings {
    fn default() -> Self {
        Self {
            batch_timeout: RELAY_BATCH_TIMEOUT,
            failure_window: RELAY_FAILURE_WINDOW,
            total_deadline: MANUAL_RELAY_TOTAL_DEADLINE,
            failover_delay: RELAY_DISCONNECT_FAILOVER_DELAY,
        }
    }
}

/// 房客的候选视图（房主在册房客的最小投影）。
#[derive(Debug, Clone, PartialEq)]
pub struct HostPeer {
    pub id: String,
    pub mapped: Option<MappedAddr>,
    pub nat: NatClass,
    pub caps: Vec<String>,
    /// 已有建立好的传输（CM:10589）。
    pub has_transport: bool,
    /// 传输真的已 mux 化（CM:10601-10605）。
    pub mux_enabled: bool,
    /// 传输 RTO 毫秒；无传输用 RELAY_RTO_MISSING。
    pub rto_ms: i64,
}

impl HostPeer {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            mapped: None,
            nat: NatClass::Cone,
            caps: Vec::new(),
            has_transport: false,
            mux_enabled: false,
            rto_ms: 100,
        }
    }

    /// mappedIp/mappedPort 有效（CM:10583-10585）。
    pub fn mapped_valid(&self) -> bool {
        self.mapped
            .as_ref()
            .map(|mapped| !mapped.ip.is_empty() && mapped.port > 0)
            .unwrap_or(false)
    }
}

/// 中继负载来源（RelayBridge 在转发数，CM:10639-10647）。
pub trait CandidateLoad: Send + Sync {
    fn relay_count_for_peer(&self, peer: &str) -> usize;
}

impl CandidateLoad for RelayBridge {
    fn relay_count_for_peer(&self, peer: &str) -> usize {
        self.count_for_peer(peer)
    }
}

/// 被中继的房客（开批信令的目标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayTarget {
    pub client_id: String,
    pub ip: String,
    pub port: i32,
}

impl RelayTarget {
    pub fn new(client_id: impl Into<String>, ip: impl Into<String>, port: i32) -> Self {
        Self {
            client_id: client_id.into(),
            ip: ip.into(),
            port,
        }
    }
}

/// 派发侧回调（信号发送与日志由集成方实现）。
#[async_trait]
pub trait DispatchSink: Send + Sync {
    /// 逐候选发 relay_setup 与 relay_notify（CM:10736-10753）。
    async fn send_batch(&self, batch: &[HostPeer], index: u64, size: usize);
    async fn log(&self, level: &str, message: &str);
    /// 失败统一出口（relayFailOrAuto，CM:12849-12905）。
    async fn fail_or_auto(&self, reason_key: &str, reason_text: &str);
    /// 房内池空后转全局大厅池（v3）。
    async fn dispatch_global(&self, target: &RelayTarget);
}

/// 一批候选的快照（诊断/用例读侧）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateSnapshot {
    pub index: u64,
    pub size: usize,
    pub current: String,
    pub batch: Vec<String>,
    pub in_progress: bool,
    pub deadline_ms: i64,
    pub failed: Vec<(String, i64)>,
}

/// 一批派发的机器可读结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchBatch {
    pub index: u64,
    pub size: usize,
}

/// 派发结局（对齐 CM:10511-10631）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// 已开批；8s 计时在跑。
    Started(DispatchBatch),
    /// 房内无候选，调用方转全局大厅池（v3）。
    NoCandidates,
    /// 90s 总闸已到，调用方按 failed_timeout 收口。
    DeadlineExpired,
}

impl DispatchOutcome {
    pub fn started(self) -> bool {
        matches!(self, Self::Started(_))
    }

    pub fn batch(self) -> Option<DispatchBatch> {
        match self {
            Self::Started(batch) => Some(batch),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct MachineState {
    failed: HashMap<String, i64>,
    batch_index: u64,
    batch_size: usize,
    in_progress: bool,
    deadline_ms: i64,
    current: String,
    batch: Vec<String>,
    /// 批次令牌：新批/取消/复位即失效在途计时。
    batch_token: u64,
    /// 会话纪元：换会话/退房即作废全部异步写回。
    epoch: u64,
    /// 全局派发的 8s 预算截止（relay_global.go:172）。
    global_until_ms: i64,
}

/// 房主侧候选派发机器（CM:212-223 字段集合体）。
pub struct CandidateMachine {
    state: Mutex<MachineState>,
    timings: CandidateTimings,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    alive: AtomicBool,
}

impl std::fmt::Debug for CandidateMachine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CandidateMachine")
            .field("snapshot", &self.snapshot())
            .field("timings", &self.timings)
            .finish()
    }
}

impl Default for CandidateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl CandidateMachine {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(crate::relay::system_now_ms))
    }

    pub fn with_clock(clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self::with_timings_and_clock(CandidateTimings::default(), clock)
    }

    pub fn with_timings(timings: CandidateTimings) -> Self {
        Self::with_timings_and_clock(timings, Arc::new(crate::relay::system_now_ms))
    }

    pub fn with_timings_and_clock(
        timings: CandidateTimings,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            state: Mutex::new(MachineState::default()),
            timings,
            clock,
            alive: AtomicBool::new(true),
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn timings(&self) -> CandidateTimings {
        self.timings
    }

    /// 会话起点：标记存活并推进纪元。
    pub fn start_session(&self) -> u64 {
        self.alive.store(true, Ordering::Release);
        let mut state = lock(&self.state);
        state.epoch = state.epoch.wrapping_add(1);
        state.epoch
    }

    /// 退房/终局：停批、清账、纪元 +1 作废在途写回（CM:15861）。
    pub fn reset(&self) {
        self.alive.store(false, Ordering::Release);
        let mut state = lock(&self.state);
        state.epoch = state.epoch.wrapping_add(1);
        state.batch_token = state.batch_token.wrapping_add(1);
        state.batch.clear();
        state.current.clear();
        state.in_progress = false;
        state.deadline_ms = 0;
        state.global_until_ms = 0;
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn epoch(&self) -> u64 {
        lock(&self.state).epoch
    }

    pub fn snapshot(&self) -> CandidateSnapshot {
        let state = lock(&self.state);
        let mut failed: Vec<(String, i64)> = state
            .failed
            .iter()
            .map(|(key, value)| (key.clone(), *value))
            .collect();
        failed.sort_by(|left, right| left.0.cmp(&right.0));
        CandidateSnapshot {
            index: state.batch_index,
            size: state.batch_size,
            current: state.current.clone(),
            batch: state.batch.clone(),
            in_progress: state.in_progress,
            deadline_ms: state.deadline_ms,
            failed,
        }
    }

    // ---- 黑名单（CM:210/:417-435/:10779/:13480）----

    /// 拉黑到失败窗口（CM:10779 批超时、CM:13480 断开切换同形态）。
    pub fn mark_failed(&self, peer_id: &str) {
        if peer_id.is_empty() {
            return;
        }
        let now = self.now();
        lock(&self.state).failed.insert(peer_id.to_owned(), now);
    }

    /// 失败窗口判，过期顺手剔除（CM:417-435）。
    pub fn peer_failed(&self, peer_id: &str) -> bool {
        let now = self.now();
        let mut state = lock(&self.state);
        let window = self.timings.failure_window.as_millis() as i64;
        match state.failed.get(peer_id).copied() {
            Some(stamp) if now - stamp > window => {
                state.failed.remove(peer_id);
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    /// 清空黑名单（CM:10623 无候选即清、CM:13518 终局失败即清）。
    pub fn clear_failures(&self) {
        lock(&self.state).failed.clear();
    }

    pub fn failed_count(&self) -> usize {
        lock(&self.state).failed.len()
    }

    // ---- 候选筛选与排序（CM:10577-10663）----

    /// 选本批候选（≤3）。判据次序照抄 CM:10581-10611。
    pub fn pick_candidates(
        &self,
        peers: &[HostPeer],
        target_id: &str,
        load: &dyn CandidateLoad,
    ) -> Vec<HostPeer> {
        let mut list: Vec<HostPeer> = Vec::new();
        for peer in peers {
            // CM:10581-10595 硬门槛。
            if !peer.mapped_valid() {
                continue;
            }
            if peer.nat.is_symmetric() || peer.nat == NatClass::Unknown {
                continue;
            }
            if !peer.has_transport {
                continue;
            }
            // CM:10597-10605 能力门槛。
            if !has_capability(&peer.caps, RELAY_CANDIDATE_CAPABILITY) {
                continue;
            }
            if !has_capability(&peer.caps, RELAY_MUX_CAPABILITY) || !peer.mux_enabled {
                continue;
            }
            // 目标自己永不进候选池。
            if peer.id == target_id {
                continue;
            }
            if self.peer_failed(&peer.id) {
                continue;
            }
            list.push(peer.clone());
        }

        if list.is_empty() {
            // CM:10621-10623：留痕（只报数量）→ 清黑名单 → 调用方走无候选。
            self.clear_failures();
            return Vec::new();
        }

        // CM:10639-10659：负载升序，同载荷再按 RTO 升序（稳定排序）。
        list.sort_by(|left, right| {
            let left_load = load.relay_count_for_peer(&left.id);
            let right_load = load.relay_count_for_peer(&right.id);
            left_load
                .cmp(&right_load)
                .then(left.rto_ms.cmp(&right.rto_ms))
        });
        list.truncate(MAX_RELAY_CANDIDATES);
        list
    }

    // ---- 批次生命周期（CM:10717-10793）----

    /// 开批：current 置批首、批次号 +1、批大小登记。
    pub fn batch_begin(&self, candidates: &[HostPeer]) -> DispatchBatch {
        let mut state = lock(&self.state);
        if let Some(first) = candidates.first() {
            state.current = first.id.clone();
        }
        state.batch = candidates.iter().map(|peer| peer.id.clone()).collect();
        state.batch_index = state.batch_index.wrapping_add(1);
        state.batch_size = candidates.len();
        state.batch_token = state.batch_token.wrapping_add(1);
        DispatchBatch {
            index: state.batch_index,
            size: state.batch_size,
        }
    }

    /// 挂 8s 批超时：整批拉黑后递归下一批（CM:10771-10793）。
    pub fn arm_batch_timeout(
        self: &Arc<Self>,
        peers: Arc<Vec<HostPeer>>,
        target: RelayTarget,
        load: Arc<dyn CandidateLoad>,
        sink: Arc<dyn DispatchSink>,
    ) {
        let (epoch, token, batch) = {
            let state = lock(&self.state);
            (state.epoch, state.batch_token, state.batch.clone())
        };
        let owner = Arc::clone(self);
        let timeout = self.timings.batch_timeout;
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            // 写回屏障：换会话、取消或新批即作废。
            {
                let state = lock(&owner.state);
                if state.epoch != epoch || state.batch_token != token {
                    return;
                }
            }
            if !owner.alive.load(Ordering::Acquire) {
                return;
            }
            sink.log(
                "warn",
                &format!("relay batch timeout: mark {} failed", batch.len()),
            )
            .await;
            for peer_id in &batch {
                owner.mark_failed(peer_id);
            }
            {
                let mut state = lock(&owner.state);
                if state.epoch != epoch || state.batch_token != token {
                    return;
                }
                state.current.clear();
                state.batch.clear();
            }
            let outcome = owner
                .clone()
                .dispatch_once(peers, target.clone(), load, Arc::clone(&sink))
                .await;
            if !outcome.started() {
                sink.dispatch_global(&target).await;
            }
        });
    }

    /// 撤掉在途批次（成桥成功/手动终止，CM:11136-11142）。
    pub fn batch_cancel(&self) {
        let mut state = lock(&self.state);
        state.batch_token = state.batch_token.wrapping_add(1);
        state.batch.clear();
        state.current.clear();
    }

    /// 现在的在池中继者（CM:214 读侧）。
    pub fn current_peer(&self) -> String {
        lock(&self.state).current.clone()
    }

    pub fn batch_size(&self) -> usize {
        lock(&self.state).batch_size
    }

    // ---- 90s 总时限（CM:1398/:1402/:10511-10517/:1514）----

    /// 手动中继开闸：inProgress + deadline=now+90s。
    pub fn begin_manual_relay(&self) {
        let deadline = self.now() + self.timings.total_deadline.as_millis() as i64;
        let mut state = lock(&self.state);
        state.in_progress = true;
        state.deadline_ms = deadline;
    }

    /// 每批入口的总时限门：到期即清 deadline 并返回 true（CM:10511-10514）。
    pub fn deadline_expired(&self) -> bool {
        let now = self.now();
        let mut state = lock(&self.state);
        let expired = state.in_progress && state.deadline_ms > 0 && now >= state.deadline_ms;
        if expired {
            state.deadline_ms = 0;
        }
        expired
    }

    /// 中继有结果时收口：停批、清 current、撤全局预算（CM:1514/:11138/:13486）。
    pub fn end_manual_relay(&self) {
        let mut state = lock(&self.state);
        state.in_progress = false;
        state.deadline_ms = 0;
        state.batch_token = state.batch_token.wrapping_add(1);
        state.batch.clear();
        state.current.clear();
        // v3：全局派发的 8s 失败预算一并撤销。
        state.global_until_ms = 0;
    }

    /// 全局 8s 预算截止（0=未设）。
    pub fn global_until_ms(&self) -> i64 {
        lock(&self.state).global_until_ms
    }

    /// 记全局批预算（relay_global.go:172）。
    pub fn set_global_until(&self, until_ms: i64) {
        lock(&self.state).global_until_ms = until_ms;
    }

    /// 8s 到点只有仍未撤销才算数（relay_global.go:179）。
    pub fn take_global_expired(&self, now: i64) -> bool {
        let mut state = lock(&self.state);
        if state.global_until_ms > 0 && now >= state.global_until_ms {
            state.global_until_ms = 0;
            true
        } else {
            false
        }
    }

    // ---- 断开切备（CM:13472-13498）----

    /// 在途中继被宣告断开：拉黑 current、收口、500ms 后重开派发。
    pub fn failover_on_disconnect(self: &Arc<Self>, retry: Arc<dyn Fn() + Send + Sync>) {
        let current = self.current_peer();
        if !current.is_empty() {
            self.mark_failed(&current);
        }
        self.batch_cancel();
        let epoch = lock(&self.state).epoch;
        let owner = Arc::clone(self);
        let delay = self.timings.failover_delay;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // 写回屏障：换会话/退房后不再重开。
            if !owner.alive.load(Ordering::Acquire) || lock(&owner.state).epoch != epoch {
                return;
            }
            retry();
        });
    }

    // ---- 一站式派发（CM:10571-10793 房主分支主体）----

    /// 一批派发；8s 超时由 arm_batch_timeout 递归回来。
    pub fn dispatch_once<'a>(
        self: &'a Arc<Self>,
        peers: Arc<Vec<HostPeer>>,
        target: RelayTarget,
        load: Arc<dyn CandidateLoad>,
        sink: Arc<dyn DispatchSink>,
    ) -> Pin<Box<dyn Future<Output = DispatchOutcome> + Send + 'a>> {
        Box::pin(async move {
            if self.deadline_expired() {
                // CM:10513-10516：留痕后终结在 failed_timeout。
                sink.log("warn", RELAY_FAILED_TIMEOUT_KEY).await;
                sink.fail_or_auto(RELAY_FAILED_TIMEOUT_KEY, "中继总超时（90s）")
                    .await;
                return DispatchOutcome::DeadlineExpired;
            }
            let picked = self.pick_candidates(&peers, &target.client_id, load.as_ref());
            if picked.is_empty() {
                // 空候选不在本层终结：v3 要转全局大厅池。
                sink.log("info", "房内无可用中继候选，转全局大厅候选池")
                    .await;
                return DispatchOutcome::NoCandidates;
            }
            let batch = self.batch_begin(&picked);
            sink.log(
                "info",
                &format!(
                    "{RELAY_BATCH_INDEX_KEY}={} {RELAY_BATCH_SIZE_KEY}={}",
                    batch.index, batch.size
                ),
            )
            .await;
            sink.send_batch(&picked, batch.index, batch.size).await;
            self.arm_batch_timeout(
                Arc::clone(&peers),
                target,
                Arc::clone(&load),
                Arc::clone(&sink),
            );
            DispatchOutcome::Started(batch)
        })
    }
}

impl Drop for CandidateMachine {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI64;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Recorder {
        logs: StdMutex<Vec<(String, String)>>,
        batches: StdMutex<Vec<(u64, usize, Vec<String>)>>,
        failures: StdMutex<Vec<(String, String)>>,
        global: StdMutex<Vec<RelayTarget>>,
    }

    #[async_trait]
    impl DispatchSink for Recorder {
        async fn send_batch(&self, batch: &[HostPeer], index: u64, size: usize) {
            let ids = batch.iter().map(|peer| peer.id.clone()).collect();
            self.batches.lock().unwrap().push((index, size, ids));
        }

        async fn log(&self, level: &str, message: &str) {
            self.logs
                .lock()
                .unwrap()
                .push((level.to_owned(), message.to_owned()));
        }

        async fn fail_or_auto(&self, reason_key: &str, reason_text: &str) {
            self.failures
                .lock()
                .unwrap()
                .push((reason_key.to_owned(), reason_text.to_owned()));
        }

        async fn dispatch_global(&self, target: &RelayTarget) {
            self.global.lock().unwrap().push(target.clone());
        }
    }

    struct FixedLoad(HashMap<String, usize>);

    impl CandidateLoad for FixedLoad {
        fn relay_count_for_peer(&self, peer: &str) -> usize {
            self.0.get(peer).copied().unwrap_or(0)
        }
    }

    fn test_clock() -> (Arc<dyn Fn() -> i64 + Send + Sync>, Arc<AtomicI64>) {
        let value = Arc::new(AtomicI64::new(1_000_000));
        let reader = Arc::clone(&value);
        (
            Arc::new(move || reader.load(Ordering::SeqCst)) as Arc<dyn Fn() -> i64 + Send + Sync>,
            value,
        )
    }

    fn ready_peer(id: &str) -> HostPeer {
        HostPeer {
            id: id.to_owned(),
            mapped: Some(MappedAddr {
                ip: "1.2.3.4".into(),
                port: 50000,
            }),
            nat: NatClass::Cone,
            caps: vec![
                RELAY_CANDIDATE_CAPABILITY.to_owned(),
                RELAY_MUX_CAPABILITY.to_owned(),
            ],
            has_transport: true,
            mux_enabled: true,
            rto_ms: 100,
        }
    }

    fn fast_timings() -> CandidateTimings {
        CandidateTimings {
            batch_timeout: Duration::from_millis(40),
            failure_window: Duration::from_millis(40),
            total_deadline: Duration::from_millis(60),
            failover_delay: Duration::from_millis(20),
        }
    }

    fn fast_machine() -> Arc<CandidateMachine> {
        let (clock, _value) = test_clock();
        Arc::new(CandidateMachine::with_timings_and_clock(
            fast_timings(),
            clock,
        ))
    }

    fn target() -> RelayTarget {
        RelayTarget::new("target", "5.6.7.8", 25565)
    }

    #[test]
    fn constants_match_module_source() {
        assert_eq!(MAX_RELAY_CANDIDATES, 3);
        assert_eq!(RELAY_BATCH_TIMEOUT, Duration::from_secs(8));
        assert_eq!(RELAY_FAILURE_WINDOW, Duration::from_secs(60));
        assert_eq!(MANUAL_RELAY_TOTAL_DEADLINE, Duration::from_secs(90));
        assert_eq!(RELAY_DISCONNECT_FAILOVER_DELAY, Duration::from_millis(500));
        assert_eq!(
            RELAY_NO_CANDIDATES_KEY,
            "voxlink.relay.failed_no_candidates"
        );
        assert_eq!(RELAY_FAILED_TIMEOUT_KEY, "voxlink.relay.failed_timeout");
        assert_eq!(RELAY_BATCH_INDEX_KEY, "relay_batch_index");
        assert_eq!(RELAY_BATCH_SIZE_KEY, "relay_batch_size");
        assert_eq!(RELAY_CANDIDATE_CAPABILITY, "relay");
        assert_eq!(RELAY_RTO_MISSING, i64::MAX);
    }

    #[test]
    fn pick_filters_non_candidates() {
        let machine = CandidateMachine::new();
        let mut no_mapped = ready_peer("no-mapped");
        no_mapped.mapped = None;
        let mut sym = ready_peer("sym");
        sym.nat = NatClass::EasySym;
        let mut unknown = ready_peer("unknown");
        unknown.nat = NatClass::Unknown;
        let mut no_transport = ready_peer("no-transport");
        no_transport.has_transport = false;
        let mut legacy = ready_peer("legacy");
        legacy.caps = vec![RELAY_MUX_CAPABILITY.to_owned()];
        let mut not_mux = ready_peer("not-mux");
        not_mux.mux_enabled = false;
        let peers = vec![
            no_mapped,
            sym,
            unknown,
            no_transport,
            legacy,
            not_mux,
            ready_peer("ok"),
        ];
        let picked = machine.pick_candidates(&peers, "target", &FixedLoad(HashMap::new()));
        assert_eq!(
            picked
                .iter()
                .map(|peer| peer.id.as_str())
                .collect::<Vec<_>>(),
            vec!["ok"]
        );
    }

    #[test]
    fn pick_excludes_target_and_blacklisted() {
        let machine = CandidateMachine::new();
        machine.mark_failed("blocked");
        let peers = vec![
            ready_peer("target"),
            ready_peer("blocked"),
            ready_peer("ok"),
        ];
        let picked = machine.pick_candidates(&peers, "target", &FixedLoad(HashMap::new()));
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, "ok");
    }

    #[test]
    fn pick_sorts_by_load_then_rto_and_caps_three() {
        let machine = CandidateMachine::new();
        let mut busy = ready_peer("busy");
        busy.rto_ms = 1;
        let mut idle_slow = ready_peer("idle-slow");
        idle_slow.rto_ms = 500;
        let mut idle_fast = ready_peer("idle-fast");
        idle_fast.rto_ms = 50;
        let mut idle_mid = ready_peer("idle-mid");
        idle_mid.rto_ms = 200;
        let peers = vec![busy, idle_slow, idle_fast, idle_mid];
        let mut load = HashMap::new();
        load.insert("busy".to_owned(), 7);
        let picked = machine.pick_candidates(&peers, "target", &FixedLoad(load));
        let ids: Vec<_> = picked.iter().map(|peer| peer.id.as_str()).collect();
        assert_eq!(ids, vec!["idle-fast", "idle-mid", "idle-slow"]);
    }

    #[test]
    fn empty_pick_clears_blacklist() {
        let machine = CandidateMachine::new();
        machine.mark_failed("gone");
        assert_eq!(machine.failed_count(), 1);
        let picked = machine.pick_candidates(&[], "target", &FixedLoad(HashMap::new()));
        assert!(picked.is_empty());
        assert_eq!(machine.failed_count(), 0);
    }

    #[test]
    fn pick_filters_all_ineligible_peers_before_clearing_blacklist() {
        let machine = CandidateMachine::new();
        machine.mark_failed("gone");
        let mut not_mux = ready_peer("not-mux");
        not_mux.mux_enabled = false;
        let picked = machine.pick_candidates(&[not_mux], "target", &FixedLoad(HashMap::new()));
        assert!(picked.is_empty());
        assert_eq!(
            machine.failed_count(),
            0,
            "过滤后的真空候选路径必须清黑名单"
        );
    }

    #[test]
    fn failure_window_expires_after_sixty_seconds() {
        let (clock, value) = test_clock();
        let machine = CandidateMachine::with_clock(clock);
        machine.mark_failed("peer");
        assert!(machine.peer_failed("peer"));
        value.fetch_add(59_000, Ordering::SeqCst);
        assert!(machine.peer_failed("peer"));
        value.fetch_add(2_000, Ordering::SeqCst);
        assert!(!machine.peer_failed("peer"));
        assert_eq!(machine.failed_count(), 0);
    }

    #[test]
    fn deadline_gate_expires_once_at_ninety_seconds() {
        let (clock, value) = test_clock();
        let machine = CandidateMachine::with_clock(clock);
        machine.begin_manual_relay();
        assert!(machine.snapshot().in_progress);
        value.fetch_add(89_000, Ordering::SeqCst);
        assert!(!machine.deadline_expired());
        value.fetch_add(1_100, Ordering::SeqCst);
        assert!(machine.deadline_expired());
        assert!(!machine.deadline_expired());
    }

    #[test]
    fn batch_begin_sets_current_index_size() {
        let machine = CandidateMachine::new();
        let batch = machine.batch_begin(&[ready_peer("a"), ready_peer("b")]);
        assert_eq!((batch.index, batch.size), (1, 2));
        let snapshot = machine.snapshot();
        assert_eq!(snapshot.current, "a");
        assert_eq!(snapshot.batch, vec!["a", "b"]);
        assert_eq!(snapshot.size, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_timeout_blacklists_batch_then_falls_to_global() {
        let machine = fast_machine();
        let sink = Arc::new(Recorder::default());
        let peers = Arc::new(vec![ready_peer("a"), ready_peer("b")]);
        let outcome = machine
            .clone()
            .dispatch_once(
                Arc::clone(&peers),
                target(),
                Arc::new(FixedLoad(HashMap::new())),
                Arc::clone(&sink) as Arc<dyn DispatchSink>,
            )
            .await;
        assert!(outcome.started());
        assert_eq!(sink.batches.lock().unwrap().len(), 1);

        tokio::time::sleep(Duration::from_millis(50)).await;
        // 批超时已整批拉黑（见下方日志断言）；递归 pick 为空又清黑名单（CM:10623）。
        assert_eq!(machine.failed_count(), 0);
        assert_eq!(sink.batches.lock().unwrap().len(), 1);
        // 递归下一批：黑名单已排除全部候选 → 转全局。
        for _ in 0..50 {
            if !sink.global.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(sink.global.lock().unwrap().len(), 1);
        assert!(sink
            .logs
            .lock()
            .unwrap()
            .iter()
            .any(|(_, message)| message.contains("relay batch timeout: mark 2 failed")));
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_gate_stops_recursion() {
        let (clock, value) = test_clock();
        let machine = Arc::new(CandidateMachine::with_timings_and_clock(
            fast_timings(),
            clock,
        ));
        let sink = Arc::new(Recorder::default());
        machine.begin_manual_relay();
        value.fetch_add(90_100, Ordering::SeqCst);
        let outcome = machine
            .clone()
            .dispatch_once(
                Arc::new(vec![ready_peer("a")]),
                target(),
                Arc::new(FixedLoad(HashMap::new())),
                Arc::clone(&sink) as Arc<dyn DispatchSink>,
            )
            .await;
        assert_eq!(outcome, DispatchOutcome::DeadlineExpired);
        let failures = sink.failures.lock().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, RELAY_FAILED_TIMEOUT_KEY);
        drop(failures);
        assert_eq!(machine.snapshot().deadline_ms, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn no_candidates_reports_global_fallback() {
        let machine = fast_machine();
        let sink = Arc::new(Recorder::default());
        let outcome = machine
            .clone()
            .dispatch_once(
                Arc::new(Vec::new()),
                target(),
                Arc::new(FixedLoad(HashMap::new())),
                Arc::clone(&sink) as Arc<dyn DispatchSink>,
            )
            .await;
        assert_eq!(outcome, DispatchOutcome::NoCandidates);
        assert!(sink.batches.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failover_marks_current_and_retries_after_delay() {
        let machine = fast_machine();
        machine.batch_begin(&[ready_peer("cur")]);
        let hits = Arc::new(StdMutex::new(0_u32));
        let counter = Arc::clone(&hits);
        machine.failover_on_disconnect(Arc::new(move || {
            *counter.lock().unwrap() += 1;
        }));
        assert!(machine.peer_failed("cur"));
        assert_eq!(machine.current_peer(), "");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*hits.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn reset_barrier_drops_pending_batch_timeout() {
        let machine = fast_machine();
        let sink = Arc::new(Recorder::default());
        machine
            .clone()
            .dispatch_once(
                Arc::new(vec![ready_peer("a")]),
                target(),
                Arc::new(FixedLoad(HashMap::new())),
                Arc::clone(&sink) as Arc<dyn DispatchSink>,
            )
            .await;
        machine.reset();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // 纪元屏障：复位后不得再拉黑或重开批。
        assert_eq!(machine.failed_count(), 0);
        assert_eq!(sink.batches.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn batch_cancel_suppresses_timeout() {
        let machine = fast_machine();
        let sink = Arc::new(Recorder::default());
        machine
            .clone()
            .dispatch_once(
                Arc::new(vec![ready_peer("a")]),
                target(),
                Arc::new(FixedLoad(HashMap::new())),
                Arc::clone(&sink) as Arc<dyn DispatchSink>,
            )
            .await;
        machine.batch_cancel();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(machine.failed_count(), 0);
        assert_eq!(machine.current_peer(), "");
    }

    #[test]
    fn global_budget_expiry_is_single_use() {
        let machine = CandidateMachine::new();
        machine.set_global_until(1_000);
        assert!(!machine.take_global_expired(999));
        assert!(machine.take_global_expired(1_000));
        assert!(!machine.take_global_expired(2_000));
    }

    #[test]
    fn end_manual_relay_clears_global_budget() {
        let machine = CandidateMachine::new();
        machine.begin_manual_relay();
        machine.set_global_until(5_000);
        machine.end_manual_relay();
        assert_eq!(machine.global_until_ms(), 0);
        let snapshot = machine.snapshot();
        assert!(!snapshot.in_progress);
        assert_eq!(snapshot.deadline_ms, 0);
    }
}
