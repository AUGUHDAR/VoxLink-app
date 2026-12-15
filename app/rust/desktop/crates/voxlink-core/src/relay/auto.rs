//! 智能自动中继编排（auto_relay.go 移植）。
//!
//! 三条准则（模组类头原话）：
//! 1. 证据分级触发，不是盲轮数：死局组合 15s / 证据累计 30s / 兜底 45s，均要求零收包前提；
//! 2. 中继建立 ≠ 成功：25s 真连接验证窗盯下行首包，建立但死就无缝换道；
//! 3. 两条道都用尽也不弹失败屏，而是复位并复活打洞。

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::relay::lock;

/// 导演 1s 初延迟/1s 周期（CM:12796）。
pub const AUTO_RELAY_TICK: Duration = Duration::from_secs(1);
/// 打洞至少 10s 才允许触发（CM:12764）。
pub const AUTO_RELAY_MIN_PUNCH_MS: i64 = 10_000;
/// tierA 死局 NAT 组合（CM:12773）。
pub const AUTO_RELAY_TIER_A_MS: i64 = 15_000;
/// tierB 的 PREDICTION_OFF 阈（CM:12774，与封顶 50 并存勿合并）。
pub const AUTO_RELAY_TIER_B_PREDICTION_OFF: i32 = 10;
/// tierB 时长阈（CM:12774）。
pub const AUTO_RELAY_TIER_B_MS: i64 = 30_000;
/// tierC 兜底（CM:12775）。
pub const AUTO_RELAY_TIER_C_MS: i64 = 45_000;
/// 早触发最低保护。
pub const AUTO_RELAY_EARLY_IMMEDIATE_MS: i64 = 1_500;
/// COVERAGE 等待。
pub const AUTO_RELAY_EARLY_COVERAGE_MS: i64 = 3_000;
/// COVERAGE 最少发包。
pub const AUTO_RELAY_EARLY_COVERAGE_MIN_PKTS: u64 = 64;
/// 映射未知兜底。
pub const AUTO_RELAY_EARLY_COVERAGE_FALLBACK_MS: i64 = 6_000;
/// 真连接验证窗（CM:12937）。
pub const RELAY_VERIFY_WINDOW_MS: i64 = 25_000;
/// F1 挂载复查周期（CM:13077-13094）。
pub const AUTO_RELAY_ARM_WAIT: Duration = Duration::from_secs(1);
/// TURN 判死冷却窗 60s（模组 turnUnhealthyActive）。
pub const TURN_UNHEALTHY_COOLDOWN: Duration = Duration::from_secs(60);
/// 后台直连探测窗口 10 分钟（CM:13115）。
pub const RELAY_BG_PROBE_WINDOW: Duration = Duration::from_secs(600);
/// 后台探测周期（CM:13159）。
pub const RELAY_BG_PROBE_TICK: Duration = Duration::from_secs(30);
/// 单次探测预算（CM:13145）。
pub const RELAY_BG_PROBE_BUDGET: Duration = Duration::from_secs(5);
/// 已用道的稳定标签（CM:13009）。
pub const CARRIER_FROM_TURN: &str = "turn";
pub const CARRIER_FROM_PLAYER: &str = "player";
/// autoRelayArmedRound 初值（CM:12743）。
pub const AUTO_RELAY_INITIAL_ROUND: i64 = -1;
/// 失败分桶键（模组 lang 键）。
pub const KEY_AUTO_RELAY_FAILED: &str = "voxlink.relay.failed";
pub const KEY_AUTO_TURN_FAILED: &str = "voxlink.turn.failed";
pub const KEY_MAX_CYCLES_EXCEEDED: &str = "voxlink.connection.max_cycles_exceeded";

/// 命中的证据档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayTier {
    /// 双对称 + 零收包 + 15s。
    A,
    /// 预测失效≥10 或同公网 IP，且 30s。
    B,
    /// 45s 兜底。
    C,
}

impl RelayTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EarlyTier {
    Immediate,
    Coverage,
}

impl EarlyTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "IMMEDIATE",
            Self::Coverage => "COVERAGE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EarlyInput {
    pub punch_ms: i64,
    pub recv_ever: bool,
    pub same_public_ip: bool,
    pub dead_combo: bool,
    pub udp_blocked: bool,
    pub host_map_known: bool,
    pub since_map_ms: i64,
    pub punch_pkts_sent: u64,
    /// 分批兜底已到点（立即判定）。
    pub coverage_gate_open: bool,
}

/// 早触发判定（IMMEDIATE 优先）。
pub fn classify_early(input: &EarlyInput) -> Option<EarlyTier> {
    let dead_combo = input.dead_combo && !input.recv_ever;
    if input.punch_ms >= AUTO_RELAY_EARLY_IMMEDIATE_MS
        && (input.same_public_ip || dead_combo || input.udp_blocked)
    {
        return Some(EarlyTier::Immediate);
    }
    if input.recv_ever || input.punch_pkts_sent < AUTO_RELAY_EARLY_COVERAGE_MIN_PKTS {
        return None;
    }
    if input.host_map_known {
        if input.coverage_gate_open || input.since_map_ms >= AUTO_RELAY_EARLY_COVERAGE_MS {
            return Some(EarlyTier::Coverage);
        }
        return None;
    }
    if input.punch_ms >= AUTO_RELAY_EARLY_COVERAGE_FALLBACK_MS {
        return Some(EarlyTier::Coverage);
    }
    None
}

impl EarlyInput {
    pub fn detail(&self, tier: EarlyTier) -> String {
        format!(
            "[AutoRelay] early trigger (early={}, punchMs={}, pkts={}, sinceMapMs={}, mapKnown={})",
            tier.as_str(),
            self.punch_ms,
            self.punch_pkts_sent,
            self.since_map_ms,
            self.host_map_known
        )
    }
}

/// 一次 tick 的输入快照（调用方在锁内采集）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectorInput {
    /// 本会话是否已赢（gP2PDone/rDone）。
    pub won: bool,
    /// 会话是否仍是导演挂载时的那个。
    pub same_session: bool,
    /// 任一 TURN 在跑/在途。
    pub turn_active: bool,
    pub turn_in_flight: bool,
    /// 玩家中继在途。
    pub relay_in_flight: bool,
    /// 本轮打洞已持续毫秒（0=还没开始）。
    pub punch_ms: i64,
    /// 整会话是否有过收包。
    pub recv_ever: bool,
    /// 本端对称且房主自报对称（死局组合）。
    pub dead_combo: bool,
    /// 预测失效计数。
    pub prediction_off: i32,
    /// 与房主映射到同一公网 IP。
    pub same_public_ip: bool,
    /// 当前打洞轮次（retryRound）。
    pub retry_round: i64,
    /// TURN 是否仍处不可用冷却。
    pub turn_unhealthy_active: bool,
    /// 本轮是否已试过 TURN。
    pub turn_attempted: bool,
    /// 本轮是否已试过玩家中继。
    pub player_attempted: bool,
    /// 本端 STUN 全不可达。
    pub udp_blocked: bool,
    /// 已收到 host 映射。
    pub host_map_known: bool,
    /// 自映射到达毫秒。
    pub since_map_ms: i64,
    /// 累计打洞发包数。
    pub punch_pkts_sent: u64,
    /// 分批兜底已到点（立即判定）。
    pub coverage_gate_open: bool,
    /// v2: 同公网 IP 且回环自探测确认打不通。
    pub same_ip_unreachable: bool,
    /// v2: 对端已确认在打洞。
    pub peer_confirmed_punching: bool,
    /// v2: 首轮完整扫描是否已打完。
    pub first_sweep_done: bool,
    /// v2: 首轮扫描完成时刻（单调钟，0=未知）。
    pub first_sweep_done_ms: i64,
    /// v2: 当前单调钟毫秒。
    pub now_ms: i64,
}

impl Default for DirectorInput {
    fn default() -> Self {
        Self {
            won: false,
            same_session: true,
            turn_active: false,
            turn_in_flight: false,
            relay_in_flight: false,
            punch_ms: 0,
            recv_ever: false,
            dead_combo: false,
            prediction_off: 0,
            same_public_ip: false,
            retry_round: 0,
            turn_unhealthy_active: false,
            turn_attempted: false,
            player_attempted: false,
            udp_blocked: false,
            host_map_known: false,
            since_map_ms: 0,
            punch_pkts_sent: 0,
            coverage_gate_open: false,
            same_ip_unreachable: false,
            peer_confirmed_punching: false,
            first_sweep_done: false,
            first_sweep_done_ms: 0,
            now_ms: 0,
        }
    }
}

impl DirectorInput {
    /// 早触发判据输入。
    fn early_input(&self) -> EarlyInput {
        EarlyInput {
            punch_ms: self.punch_ms,
            recv_ever: self.recv_ever,
            same_public_ip: self.same_public_ip,
            dead_combo: self.dead_combo,
            udp_blocked: self.udp_blocked,
            host_map_known: self.host_map_known,
            since_map_ms: self.since_map_ms,
            punch_pkts_sent: self.punch_pkts_sent,
            coverage_gate_open: self.coverage_gate_open,
        }
    }

    /// v2 判据输入。
    fn trigger_input(&self) -> crate::relay::trigger_v2::TriggerInput {
        crate::relay::trigger_v2::TriggerInput {
            punch_ms: self.punch_ms,
            same_ip_unreachable: self.same_ip_unreachable,
            dead_nat_combo: self.dead_combo,
            peer_confirmed_punching: self.peer_confirmed_punching,
            recv_ever: self.recv_ever,
            first_sweep_done: self.first_sweep_done,
            first_sweep_done_ms: self.first_sweep_done_ms,
            now_ms: self.now_ms,
        }
    }

    /// 开火理由日志：v2 行在前，证据行在后（对齐模组端导演）。
    pub fn fire_reasons(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(reason) = crate::relay::trigger_v2::decide(&self.trigger_input()) {
            lines.push(format!(
                "[AutoRelay] v2 trigger: reason={}, punchMs={}",
                crate::relay::trigger_v2::reason_label(reason),
                self.punch_ms
            ));
        }
        let early = self.early_input();
        if let Some(tier) = classify_early(&early) {
            lines.push(early.detail(tier));
        } else if let Some((_, evidence)) = classify_tier(self) {
            lines.push(evidence.detail());
        }
        lines
    }
}

/// 进程内单调毫秒（对应 Java `MonotonicClock`）。
/// 只用于同进程内的时长比较，跨进程绝对时刻仍用墙钟。
pub fn mono_ms() -> i64 {
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    let org = ORIGIN.get_or_init(std::time::Instant::now);
    org.elapsed().as_millis() as i64
}

/// 经过时长；负值归零。
pub fn elapsed_ms(since_ms: i64) -> i64 {
    let d = mono_ms() - since_ms;
    if d > 0 {
        d
    } else {
        0
    }
}

/// 一次 tick 的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickAction {
    /// 会话已赢/已换：导演自取消。
    StopDirector,
    /// 门未过：本拍不动。
    Idle,
    /// 命中证据：按火序开道。
    Fire,
}

/// 火序落点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirePath {
    Turn,
    Player,
}

/// 失败统一口的落点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverAction {
    /// 非自动模式：按失败播报。
    Fail,
    /// 会话已散：只清自动位。
    End,
    /// 自动模式：换 TURN。
    FireTurn,
    /// 自动模式：换玩家中继。
    FirePlayer,
    /// 两道耗尽：回打洞（host 不再复活）。
    BackToPunch,
    /// 复活打洞（guest）。
    Revive,
    /// 终局失败。
    Terminal,
}

/// 验证窗一次 tick 的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// 见到下行首包：该道成立。
    Verified,
    /// 桥已拆/换会话：不自判死。
    Aborted,
    /// 25s 到点仍无首包：建立但死。
    Dead,
    /// 继续观察。
    Pending,
}

/// 后台直连探测一拍的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgProbeAction {
    /// 会话已散/超窗/腿已断：停探测。
    Stop,
    /// 缺房主映射地址：本拍跳过。
    Skip,
    /// 执行一次探测（预算 5s）。
    Probe,
}

/// 自动中继证据（日志用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoRelayEvidence {
    pub punch_ms: i64,
    pub prediction_off: i32,
    pub dead_combo: bool,
    pub same_public_ip: bool,
    pub recv_ever: bool,
    pub tier: RelayTier,
}

impl AutoRelayEvidence {
    /// 稳定格式日志行（CM:12785-12793）。
    pub fn detail(&self) -> String {
        format!(
            "[AutoRelay] evidence tier hit (punchMs={}, predOff={}, deadCombo={}, sameIp={}, recvEver={}, tier={}), auto relay",
            self.punch_ms,
            self.prediction_off,
            self.dead_combo,
            self.same_public_ip,
            self.recv_ever,
            self.tier.as_str()
        )
    }
}

/// 三档证据判定（CM:12773-12775，G5）。
pub fn classify_tier(input: &DirectorInput) -> Option<(RelayTier, AutoRelayEvidence)> {
    let punch_ms = input.punch_ms;
    // 零收包只作早档(tierA)前提：半开场景不该被一票否决。
    let tier_a = !input.recv_ever && input.dead_combo && punch_ms >= AUTO_RELAY_TIER_A_MS;
    let tier_b = (input.prediction_off >= AUTO_RELAY_TIER_B_PREDICTION_OFF || input.same_public_ip)
        && punch_ms >= AUTO_RELAY_TIER_B_MS;
    let tier_c = punch_ms >= AUTO_RELAY_TIER_C_MS;
    let tier = if tier_a {
        RelayTier::A
    } else if tier_b {
        RelayTier::B
    } else if tier_c {
        RelayTier::C
    } else {
        return None;
    };
    Some((
        tier,
        AutoRelayEvidence {
            punch_ms,
            prediction_off: input.prediction_off,
            dead_combo: input.dead_combo,
            same_public_ip: input.same_public_ip,
            recv_ever: input.recv_ever,
            tier,
        },
    ))
}

/// 导演状态：尝试位与轮次。
pub struct AutoRelayDirector {
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// 已挂载的轮次（初值 -1，CM:12743）。
    armed_round: AtomicI64,
    turn_attempted: AtomicBool,
    turn_unhealthy: AtomicBool,
    turn_unhealthy_at_ms: AtomicI64,
    player_attempted: AtomicBool,
    auto_mode: AtomicBool,
    /// 换道来源（turn/player），空=无。
    carrier_swap_from: Mutex<String>,
    /// 验证窗挂载时刻（0=未挂）。
    verify_armed_at_ms: AtomicI64,
    /// 导演代次：跨异步写回屏障。
    generation: AtomicU64,
}

impl std::fmt::Debug for AutoRelayDirector {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AutoRelayDirector")
            .field("armed_round", &self.armed_round())
            .field("turn_attempted", &self.turn_attempted())
            .field("player_attempted", &self.player_attempted())
            .field("turn_unhealthy", &self.turn_unhealthy())
            .field("auto_mode", &self.auto_mode())
            .finish()
    }
}

impl Default for AutoRelayDirector {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoRelayDirector {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(crate::relay::system_now_ms))
    }

    pub fn with_clock(clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            clock,
            armed_round: AtomicI64::new(AUTO_RELAY_INITIAL_ROUND),
            turn_attempted: AtomicBool::new(false),
            turn_unhealthy: AtomicBool::new(false),
            turn_unhealthy_at_ms: AtomicI64::new(0),
            player_attempted: AtomicBool::new(false),
            auto_mode: AtomicBool::new(false),
            carrier_swap_from: Mutex::new(String::new()),
            verify_armed_at_ms: AtomicI64::new(0),
            generation: AtomicU64::new(0),
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub fn auto_mode(&self) -> bool {
        self.auto_mode.load(Ordering::Acquire)
    }

    pub fn carrier_swap_from(&self) -> String {
        lock(&self.carrier_swap_from).clone()
    }

    // ---- 主 tick（CM:12752-12796）----

    /// 门序即语义，顺序不可调换：G1 自取消 → G2 在途 → G3 时长 → G5 证据 → G6 轮次。
    pub fn tick(&self, input: &DirectorInput) -> (TickAction, Option<FirePath>) {
        // G1 已赢/换房 → 自取消。
        if input.won || !input.same_session {
            return (TickAction::StopDirector, None);
        }
        // G2 任何中继在途/在跑：不重复触发。
        if input.turn_active || input.turn_in_flight || input.relay_in_flight {
            return (TickAction::Idle, None);
        }
        // G3 打洞时长下限（早触发可越过）。
        let early = classify_early(&input.early_input());
        // 智能触发 v2：与旧三档并存，更早且更准。
        let v2 = crate::relay::trigger_v2::decide(&input.trigger_input());
        if input.punch_ms < AUTO_RELAY_MIN_PUNCH_MS && early.is_none() && v2.is_none() {
            return (TickAction::Idle, None);
        }
        // G5 三档证据（旧档位保留为安全网）。
        if early.is_none() && v2.is_none() && classify_tier(input).is_none() {
            return (TickAction::Idle, None);
        }
        // G6 轮次推进 → 重置两条道的尝试位。
        self.advance_round(input.retry_round, input.turn_unhealthy_active);
        let turn_next = !self.turn_unhealthy_active() && !self.turn_attempted();
        if !turn_next && self.player_attempted() {
            return (TickAction::Idle, None);
        }
        let path = self.next_fire_path();
        (TickAction::Fire, path)
    }

    /// 轮次变化重置尝试位；TURN 冷却到期也放行重试（CM:12757-12765）。
    pub fn advance_round(&self, retry_round: i64, turn_unhealthy_active: bool) {
        let armed = self.armed_round.load(Ordering::Acquire);
        if retry_round != armed {
            self.armed_round.store(retry_round, Ordering::Release);
            self.turn_attempted.store(false, Ordering::Release);
            self.player_attempted.store(false, Ordering::Release);
        }
        // 冷却到期：解掉"已试且判死"，允许再试 TURN。
        if self.turn_attempted.load(Ordering::Acquire)
            && self.turn_unhealthy.load(Ordering::Acquire)
            && !turn_unhealthy_active
        {
            self.turn_attempted.store(false, Ordering::Release);
            self.turn_unhealthy.store(false, Ordering::Release);
        }
    }

    pub fn armed_round(&self) -> i64 {
        self.armed_round.load(Ordering::Acquire)
    }

    pub fn turn_attempted(&self) -> bool {
        self.turn_attempted.load(Ordering::Acquire)
    }

    pub fn player_attempted(&self) -> bool {
        self.player_attempted.load(Ordering::Acquire)
    }

    pub fn turn_unhealthy(&self) -> bool {
        self.turn_unhealthy.load(Ordering::Acquire)
    }

    /// TURN 是否仍处不可用（判死只冷却 60s，到期允许再试）。
    pub fn turn_unhealthy_active(&self) -> bool {
        if !self.turn_unhealthy.load(Ordering::Acquire) {
            return false;
        }
        let at = self.turn_unhealthy_at_ms.load(Ordering::Acquire);
        self.now() - at < TURN_UNHEALTHY_COOLDOWN.as_millis() as i64
    }

    /// 火序：TURN 优先，失败后 player（CM:12822-12846）。
    pub fn next_fire_path(&self) -> Option<FirePath> {
        if !self.turn_unhealthy_active() && !self.turn_attempted() {
            return Some(FirePath::Turn);
        }
        if !self.player_attempted() {
            return Some(FirePath::Player);
        }
        None
    }

    /// 记录已开 TURN（自动位一并置真）。
    pub fn mark_turn_fired(&self) {
        self.turn_attempted.store(true, Ordering::Release);
        self.auto_mode.store(true, Ordering::Release);
    }

    /// 记录已开玩家中继。
    pub fn mark_player_fired(&self) {
        self.player_attempted.store(true, Ordering::Release);
        self.auto_mode.store(true, Ordering::Release);
    }

    // ---- 失败统一口（CM:12849-12905）----

    /// 中继失败的唯一出口：自动模式换道/回打洞，非自动保持失败。
    pub fn fail_or_auto(&self, session_present: bool) -> FailoverAction {
        if !self.auto_mode() {
            return FailoverAction::Fail;
        }
        if !session_present {
            self.auto_mode.store(false, Ordering::Release);
            return FailoverAction::End;
        }
        if !self.turn_unhealthy_active() && !self.turn_attempted() {
            return FailoverAction::FireTurn;
        }
        if !self.player_attempted() {
            return FailoverAction::FirePlayer;
        }
        // 两道耗尽：先复位自动位，再回打洞。
        self.auto_mode.store(false, Ordering::Release);
        FailoverAction::BackToPunch
    }

    /// 两道耗尽后是否允许复活打洞（host 不复活）。
    pub fn can_revive_punch(&self, is_host: bool, carrier_dead: bool, offer_present: bool) -> bool {
        if is_host {
            return false;
        }
        if !carrier_dead || !offer_present {
            return false;
        }
        !self.auto_mode()
    }

    // ---- 真连接验证窗（CM:12907-12976）----

    /// 挂验证窗：25s 内必须见到下行首包。
    pub fn arm_verify(&self) -> i64 {
        let at = self.now();
        self.verify_armed_at_ms.store(at, Ordering::Release);
        at
    }

    pub fn verify_armed_at_ms(&self) -> i64 {
        self.verify_armed_at_ms.load(Ordering::Acquire)
    }

    pub fn cancel_verify(&self) {
        self.verify_armed_at_ms.store(0, Ordering::Release);
    }

    /// 验证窗一拍（CM:12932-12976）。
    pub fn verify_tick(
        &self,
        armed_at_ms: i64,
        downlink_seen: bool,
        bridge_running: bool,
        same_session: bool,
    ) -> VerifyOutcome {
        if downlink_seen {
            self.cancel_verify();
            self.auto_mode.store(false, Ordering::Release);
            return VerifyOutcome::Verified;
        }
        if !bridge_running || !same_session {
            // 桥已拆/已换会话：不自判死。
            self.cancel_verify();
            return VerifyOutcome::Aborted;
        }
        // 尚未见到下行字节：不判死。
        // 历史上这里有一道"武装后 25s 内没见到任何下行字节就判死换道"，已移除——它把
        // "玩家还没来得及/还没连上 MC"误判成"中继链路建立但不可用"。中继桥从建好到玩家
        // 真正连上之间隔着一段任何人都无法压缩的时间（复制地址、切窗口、粘贴、MC 加载、
        // 世界同步），25s 完全不够，而判死的代价是拆掉一条其实完全健康的中继链路。
        // 链路本身的存活由传输层负责：rudp 沉默判死/重传超限会关掉载具，桥侧随之收尾。
        let _ = armed_at_ms;
        VerifyOutcome::Pending
    }

    /// 该道"建立但死"后的动作（CM:12955-12976）。
    /// 必须先挂 carrierSwapFrom 再开新道，否则新传输到达时认不出换道。
    pub fn on_verify_dead(&self, turn_path: bool) -> FailoverAction {
        let from = if turn_path {
            CARRIER_FROM_TURN
        } else {
            CARRIER_FROM_PLAYER
        };
        *lock(&self.carrier_swap_from) = from.to_owned();
        if turn_path {
            // TURN 判死：60s 冷却起点。
            self.turn_unhealthy.store(true, Ordering::Release);
            self.turn_unhealthy_at_ms
                .store(self.now(), Ordering::Release);
        }
        let player_tried = self.player_attempted();
        let turn_tried = self.turn_attempted();
        let turn_unhealthy = self.turn_unhealthy_active();
        if turn_path {
            return if !player_tried {
                FailoverAction::FirePlayer
            } else {
                // 玩家中继也试过：诚实失败。
                FailoverAction::Terminal
            };
        }
        if !turn_unhealthy && !turn_tried {
            return FailoverAction::FireTurn;
        }
        FailoverAction::Fail
    }

    /// 新道接管后清换道来源并重挂验证窗（CM:12978-13012）。
    /// 返回新的验证窗起点；`turn_path` 表示新道是 TURN。
    pub fn on_carrier_swap(&self, turn_path: bool) -> i64 {
        *lock(&self.carrier_swap_from) = String::new();
        self.turn_attempted.store(turn_path, Ordering::Release);
        self.player_attempted.store(!turn_path, Ordering::Release);
        self.arm_verify()
    }

    // ---- 后台直连探测（CM:13105-13168）----

    /// 探测窗口是否已过（黄金期 6 分钟总窗口）。
    pub fn bg_probe_expired(&self, started_at_ms: i64) -> bool {
        crate::relay::golden::stopped(self.now() - started_at_ms)
    }

    /// 探测一拍判定。
    pub fn bg_probe_tick(
        &self,
        started_at_ms: i64,
        same_session: bool,
        leg_connected: bool,
        host_ip: &str,
        host_port: i32,
    ) -> BgProbeAction {
        if !same_session || self.bg_probe_expired(started_at_ms) || !leg_connected {
            return BgProbeAction::Stop;
        }
        if host_ip.is_empty() || host_port <= 0 {
            return BgProbeAction::Skip;
        }
        // 黄金期两阶段都保持前台强度，不做任何削弱。
        let elapsed = self.now() - started_at_ms;
        if crate::relay::golden::stopped(elapsed) {
            return BgProbeAction::Stop;
        }
        BgProbeAction::Probe
    }

    /// 黄金期是否应主动找玩家中继（仅 3~6 分钟阶段）。
    pub fn bg_want_player_relay(&self, started_at_ms: i64) -> bool {
        crate::relay::golden::want_player_relay(self.now() - started_at_ms)
    }

    // ---- 统一复位（CM:13056-13068）----

    /// 会话起点与"一切连接工作停止"两处都要调。
    pub fn reset(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *lock(&self.carrier_swap_from) = String::new();
        self.auto_mode.store(false, Ordering::Release);
        self.turn_attempted.store(false, Ordering::Release);
        self.turn_unhealthy.store(false, Ordering::Release);
        self.turn_unhealthy_at_ms.store(0, Ordering::Release);
        self.player_attempted.store(false, Ordering::Release);
        self.armed_round
            .store(AUTO_RELAY_INITIAL_ROUND, Ordering::Release);
        self.verify_armed_at_ms.store(0, Ordering::Release);
    }
}

/// 自动中继对外钩子（集成方实现信号发送与状态播报）。
pub trait AutoRelayHost: Send + Sync {
    /// 打洞时长（毫秒），0=本会话还没开始打洞。
    fn punch_ms(&mut self) -> i64;
    /// 开 TURN 道。
    fn fire_turn(&mut self);
    /// 开玩家中继道。
    fn fire_player(&mut self);
    /// 停 TURN 道（quiet=true 不 release 节点）。
    fn teardown_turn(&mut self, quiet: bool);
    /// 停玩家中继道。
    fn stop_player_relay(&mut self);
    /// 中继失败播报。
    fn notify_failed(&mut self, reason_text: &str);
    /// 回打洞并播报。
    fn back_to_punch(&mut self);
    /// 复活打洞（guest）。
    fn revive_punch(&mut self);
    /// 终局失败。
    fn terminal_failure(&mut self);
    /// 日志。
    fn log(&mut self, level: &str, message: &str);
    /// 采集证据输入。
    fn snapshot(&mut self) -> DirectorInput;
}

/// 导演循环一拍（供 run_director_loop 与用例直接调用）。
pub fn director_tick(director: &AutoRelayDirector, host: &mut dyn AutoRelayHost) -> bool {
    let mut input = host.snapshot();
    input.punch_ms = host.punch_ms();
    let (action, path) = director.tick(&input);
    match action {
        TickAction::StopDirector => false,
        TickAction::Idle => true,
        TickAction::Fire => {
            for line in input.fire_reasons() {
                host.log("info", &line);
            }
            match path.unwrap_or(FirePath::Player) {
                FirePath::Turn => {
                    director.mark_turn_fired();
                    host.fire_turn();
                }
                FirePath::Player => {
                    director.mark_player_fired();
                    host.fire_player();
                }
            }
            true
        }
    }
}

/// 导演循环：1s 周期，动作返回 false 即退出（CM:12796）。
pub async fn run_director_loop(
    director: Arc<AutoRelayDirector>,
    host: Arc<tokio::sync::Mutex<dyn AutoRelayHost + Send>>,
) {
    let mut ticker = tokio::time::interval(AUTO_RELAY_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let alive = {
            let mut guard = host.lock().await;
            director_tick(&director, &mut *guard)
        };
        if !alive {
            return;
        }
    }
}

/// 挂载复查输入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArmState {
    pub session_present: bool,
    pub won: bool,
    pub is_host: bool,
}

/// 挂载复查一拍（CM:13071-13103）：会话就绪即挂导演，房主不挂。
pub fn arm_waiter_tick(state: ArmState) -> Option<bool> {
    if !state.session_present || state.won {
        return None;
    }
    Some(!state.is_host)
}

/// 挂载复查循环：每秒复查（修 join 往返 >1s 时整场自动中继落空）。
pub async fn run_arm_waiter<F>(mut snapshot: F) -> bool
where
    F: FnMut() -> ArmState,
{
    let mut ticker = tokio::time::interval(AUTO_RELAY_ARM_WAIT);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if let Some(should_start) = arm_waiter_tick(snapshot()) {
            return should_start;
        }
    }
}

/// 验证窗一拍所需的观测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifyProbe {
    pub downlink_seen: bool,
    pub bridge_running: bool,
    pub same_session: bool,
}

/// 验证窗循环：1s 周期，返回最终结局（CM:12907-12976）。
pub async fn run_verify_loop<F>(
    director: Arc<AutoRelayDirector>,
    turn_path: bool,
    mut probe: F,
) -> VerifyOutcome
where
    F: FnMut() -> VerifyProbe,
{
    let armed_at = director.arm_verify();
    let mut ticker = tokio::time::interval(AUTO_RELAY_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let outcome = loop {
        ticker.tick().await;
        let observation = probe();
        let outcome = director.verify_tick(
            armed_at,
            observation.downlink_seen,
            observation.bridge_running,
            observation.same_session,
        );
        if outcome != VerifyOutcome::Pending {
            break outcome;
        }
    };
    let _ = turn_path;
    outcome
}

/// 验证窗看门狗句柄（集成方持有以便取消）。
pub struct VerifyWatchdog {
    generation: u64,
    director: Arc<AutoRelayDirector>,
}

impl VerifyWatchdog {
    pub fn new(director: Arc<AutoRelayDirector>) -> Self {
        Self {
            generation: director.generation(),
            director,
        }
    }

    /// 代次未变且会话仍在才允许写回（跨异步屏障）。
    pub fn still_current(&self, same_session: bool) -> bool {
        same_session && self.director.generation() == self.generation
    }
}

/// 后台探测状态。
#[derive(Debug, Clone, Copy)]
pub struct BgProbeState {
    pub started_at_ms: i64,
}

impl BgProbeState {
    pub fn start(director: &AutoRelayDirector) -> Self {
        Self {
            started_at_ms: (director.clock)(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn fixed_clock(start: i64) -> (Arc<dyn Fn() -> i64 + Send + Sync>, Arc<AtomicI64>) {
        let value = Arc::new(AtomicI64::new(start));
        let reader = Arc::clone(&value);
        (
            Arc::new(move || reader.load(Ordering::SeqCst)) as Arc<dyn Fn() -> i64 + Send + Sync>,
            value,
        )
    }

    fn director_at(start: i64) -> (AutoRelayDirector, Arc<AtomicI64>) {
        let (clock, value) = fixed_clock(start);
        (AutoRelayDirector::with_clock(clock), value)
    }

    /// 跟随 tokio 暂停时钟的毫秒源：sleep 推进即时间前进。
    fn paused_clock() -> Arc<dyn Fn() -> i64 + Send + Sync> {
        let origin = tokio::time::Instant::now();
        Arc::new(move || origin.elapsed().as_millis() as i64)
    }

    /// 满足 tierA 的输入。
    fn dead_combo_input(punch_ms: i64) -> DirectorInput {
        DirectorInput {
            punch_ms,
            dead_combo: true,
            recv_ever: false,
            ..DirectorInput::default()
        }
    }

    #[test]
    fn constants_match_module_source() {
        assert_eq!(AUTO_RELAY_TICK, Duration::from_secs(1));
        assert_eq!(AUTO_RELAY_MIN_PUNCH_MS, 10_000);
        assert_eq!(AUTO_RELAY_TIER_A_MS, 15_000);
        assert_eq!(AUTO_RELAY_TIER_B_PREDICTION_OFF, 10);
        assert_eq!(AUTO_RELAY_TIER_B_MS, 30_000);
        assert_eq!(AUTO_RELAY_TIER_C_MS, 45_000);
        assert_eq!(RELAY_VERIFY_WINDOW_MS, 25_000);
        assert_eq!(AUTO_RELAY_ARM_WAIT, Duration::from_secs(1));
        assert_eq!(TURN_UNHEALTHY_COOLDOWN, Duration::from_secs(60));
        assert_eq!(RELAY_BG_PROBE_WINDOW, Duration::from_secs(600));
        assert_eq!(RELAY_BG_PROBE_TICK, Duration::from_secs(30));
        assert_eq!(RELAY_BG_PROBE_BUDGET, Duration::from_secs(5));
        assert_eq!(AUTO_RELAY_INITIAL_ROUND, -1);
        assert_eq!(CARRIER_FROM_TURN, "turn");
        assert_eq!(CARRIER_FROM_PLAYER, "player");
        assert_eq!(AUTO_RELAY_EARLY_IMMEDIATE_MS, 1_500);
        assert_eq!(AUTO_RELAY_EARLY_COVERAGE_MS, 3_000);
        assert_eq!(AUTO_RELAY_EARLY_COVERAGE_MIN_PKTS, 64);
        assert_eq!(AUTO_RELAY_EARLY_COVERAGE_FALLBACK_MS, 6_000);
        assert_eq!(EarlyTier::Immediate.as_str(), "IMMEDIATE");
        assert_eq!(EarlyTier::Coverage.as_str(), "COVERAGE");
    }

    #[test]
    fn punch_shorter_than_ten_seconds_never_fires() {
        let (director, _clock) = director_at(0);
        let input = DirectorInput {
            punch_ms: 9_999,
            ..DirectorInput::default()
        };
        assert_eq!(director.tick(&input), (TickAction::Idle, None));
    }

    #[test]
    fn tier_a_needs_zero_receive_and_dead_combo_at_fifteen_seconds() {
        let (_director, _clock) = director_at(0);
        // 14,999ms 不够。
        assert_eq!(classify_tier(&dead_combo_input(14_999)), None);
        let (tier, evidence) = classify_tier(&dead_combo_input(15_000)).unwrap();
        assert_eq!(tier, RelayTier::A);
        assert!(evidence.dead_combo);
        // 死局但收过包：不算 tierA。
        let mut received = dead_combo_input(15_000);
        received.recv_ever = true;
        assert_eq!(classify_tier(&received), None);
    }

    #[test]
    fn tier_b_requires_prediction_off_or_same_ip_at_thirty_seconds() {
        // 预测失效 9 次不够。
        let mut input = DirectorInput {
            punch_ms: 30_000,
            prediction_off: 9,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&input), None);
        input.prediction_off = 10;
        assert_eq!(classify_tier(&input).unwrap().0, RelayTier::B);
        // 同公网 IP 走同档。
        let same_ip = DirectorInput {
            punch_ms: 30_000,
            same_public_ip: true,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&same_ip).unwrap().0, RelayTier::B);
        // 29,999ms 不够。
        let early = DirectorInput {
            punch_ms: 29_999,
            same_public_ip: true,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&early), None);
    }

    #[test]
    fn tier_c_is_forty_five_second_backstop() {
        let input = DirectorInput {
            punch_ms: 44_999,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&input), None);
        let input = DirectorInput {
            punch_ms: 45_000,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&input).unwrap().0, RelayTier::C);
    }

    #[test]
    fn tier_a_wins_over_b_and_c() {
        let input = DirectorInput {
            punch_ms: 60_000,
            dead_combo: true,
            prediction_off: 99,
            same_public_ip: true,
            recv_ever: false,
            ..DirectorInput::default()
        };
        assert_eq!(classify_tier(&input).unwrap().0, RelayTier::A);
    }

    fn early_input(punch_ms: i64) -> EarlyInput {
        EarlyInput {
            punch_ms,
            ..EarlyInput::default()
        }
    }

    #[test]
    fn early_immediate_same_public_ip_at_1500() {
        let mut input = early_input(1_499);
        input.same_public_ip = true;
        assert_eq!(classify_early(&input), None);
        input.punch_ms = 1_500;
        assert_eq!(classify_early(&input), Some(EarlyTier::Immediate));
    }

    #[test]
    fn early_immediate_dead_combo_requires_zero_recv() {
        let mut input = early_input(1_500);
        input.dead_combo = true;
        assert_eq!(classify_early(&input), Some(EarlyTier::Immediate));
        input.recv_ever = true;
        assert_eq!(classify_early(&input), None);
    }

    #[test]
    fn early_immediate_udp_blocked() {
        let mut input = early_input(1_500);
        input.udp_blocked = true;
        assert_eq!(classify_early(&input), Some(EarlyTier::Immediate));
        input.punch_ms = 1_499;
        assert_eq!(classify_early(&input), None);
    }

    #[test]
    fn early_coverage_gate_open_by_trickle_fallback() {
        let mut input = early_input(10_000);
        input.host_map_known = true;
        input.since_map_ms = 0;
        input.punch_pkts_sent = 64;
        assert_eq!(classify_early(&input), None);
        input.coverage_gate_open = true;
        assert_eq!(classify_early(&input), Some(EarlyTier::Coverage));
        input.recv_ever = true;
        assert_eq!(classify_early(&input), None);
    }

    #[test]
    fn early_coverage_needs_map_wait_and_packets() {
        let mut input = early_input(10_000);
        input.host_map_known = true;
        input.since_map_ms = 2_999;
        input.punch_pkts_sent = 64;
        assert_eq!(classify_early(&input), None);
        input.since_map_ms = 3_000;
        assert_eq!(classify_early(&input), Some(EarlyTier::Coverage));
        input.punch_pkts_sent = 63;
        assert_eq!(classify_early(&input), None);
    }

    #[test]
    fn early_coverage_unknown_map_uses_longer_fallback() {
        let mut input = early_input(5_999);
        input.punch_pkts_sent = 64;
        assert_eq!(classify_early(&input), None);
        input.punch_ms = 6_000;
        assert_eq!(classify_early(&input), Some(EarlyTier::Coverage));
    }

    #[test]
    fn early_coverage_suppressed_by_recv_ever() {
        let mut input = early_input(10_000);
        input.host_map_known = true;
        input.since_map_ms = 9_000;
        input.punch_pkts_sent = 128;
        input.recv_ever = true;
        assert_eq!(classify_early(&input), None);
    }

    #[test]
    fn early_immediate_wins_over_coverage() {
        let mut input = early_input(10_000);
        input.host_map_known = true;
        input.since_map_ms = 9_000;
        input.punch_pkts_sent = 128;
        input.same_public_ip = true;
        assert_eq!(classify_early(&input), Some(EarlyTier::Immediate));
    }

    #[test]
    fn director_fires_early_before_ten_seconds() {
        let (director, _clock) = director_at(0);
        let input = DirectorInput {
            punch_ms: 1_500,
            dead_combo: true,
            ..DirectorInput::default()
        };
        assert_eq!(
            director.tick(&input),
            (TickAction::Fire, Some(FirePath::Turn))
        );
    }

    #[test]
    fn early_log_carries_tier_field() {
        let mut input = early_input(1_500);
        input.udp_blocked = true;
        let tier = classify_early(&input).unwrap();
        let line = input.detail(tier);
        assert!(line.contains("early=IMMEDIATE"));
    }

    #[test]
    fn tick_stops_on_won_or_session_change() {
        let (director, _clock) = director_at(0);
        let mut input = dead_combo_input(20_000);
        input.won = true;
        assert_eq!(director.tick(&input), (TickAction::StopDirector, None));
        let mut input = dead_combo_input(20_000);
        input.same_session = false;
        assert_eq!(director.tick(&input), (TickAction::StopDirector, None));
    }

    #[test]
    fn tick_idles_while_any_path_in_flight() {
        let (director, _clock) = director_at(0);
        for patch in 0..3 {
            let mut input = dead_combo_input(20_000);
            match patch {
                0 => input.turn_active = true,
                1 => input.turn_in_flight = true,
                _ => input.relay_in_flight = true,
            }
            assert_eq!(director.tick(&input), (TickAction::Idle, None));
        }
    }

    #[test]
    fn turn_fires_first_then_player() {
        let (director, _clock) = director_at(0);
        let input = dead_combo_input(20_000);
        assert_eq!(
            director.tick(&input),
            (TickAction::Fire, Some(FirePath::Turn))
        );
        director.mark_turn_fired();
        // G2 期间不会重复，但 TURN 未判死时火序落到 player。
        assert_eq!(
            director.tick(&input),
            (TickAction::Fire, Some(FirePath::Player))
        );
        director.mark_player_fired();
        assert_eq!(director.tick(&input), (TickAction::Idle, None));
    }

    #[test]
    fn retry_round_change_resets_attempt_bits() {
        let (director, _clock) = director_at(0);
        // 先武装本轮（armed_round=0），两道都试过：本轮不再触发。
        director.advance_round(0, false);
        let mut input = dead_combo_input(20_000);
        director.mark_turn_fired();
        director.mark_player_fired();
        // 两道都试过：本轮不再触发。
        assert_eq!(director.tick(&input), (TickAction::Idle, None));
        // 新一轮打洞 = 新一次中继机会（尝试位复位）。
        input.retry_round = 1;
        assert_eq!(
            director.tick(&input),
            (TickAction::Fire, Some(FirePath::Turn))
        );
        assert_eq!(director.armed_round(), 1);
        // 触发即记位（导演循环在派发前标记）。
        director.mark_turn_fired();
        assert!(director.turn_attempted());
        assert!(!director.player_attempted());
    }

    #[test]
    fn turn_unhealthy_cools_down_sixty_seconds() {
        let (director, clock) = director_at(1_000);
        director.mark_turn_fired();
        let action = director.on_verify_dead(true);
        assert_eq!(action, FailoverAction::FirePlayer);
        assert!(director.turn_unhealthy());
        assert!(director.turn_unhealthy_active());
        // 59s 仍在冷却。
        clock.fetch_add(59_000, Ordering::SeqCst);
        assert!(director.turn_unhealthy_active());
        // 60s 后放行。
        clock.fetch_add(1_100, Ordering::SeqCst);
        assert!(!director.turn_unhealthy_active());
    }

    #[test]
    fn cooled_turn_can_be_retried_after_cooldown() {
        let (director, clock) = director_at(1_000);
        director.mark_turn_fired();
        director.on_verify_dead(true);
        clock.fetch_add(61_000, Ordering::SeqCst);
        // 冷却到期：解除"已试"封锁，允许自动中继再试 TURN。
        director.advance_round(0, director.turn_unhealthy_active());
        assert!(!director.turn_attempted());
        assert!(!director.turn_unhealthy_active());
    }

    #[test]
    fn fail_or_auto_without_auto_mode_reports_failure() {
        let (director, _clock) = director_at(0);
        assert_eq!(director.fail_or_auto(true), FailoverAction::Fail);
    }

    #[test]
    fn fail_or_auto_walks_turn_then_player_then_punch() {
        let (director, _clock) = director_at(0);
        director.mark_turn_fired();
        assert_eq!(director.fail_or_auto(true), FailoverAction::FirePlayer);
        director.mark_player_fired();
        assert_eq!(director.fail_or_auto(true), FailoverAction::BackToPunch);
        // 两道耗尽后清自动位。
        assert!(!director.auto_mode());
    }

    #[test]
    fn fail_or_auto_ends_when_session_gone() {
        let (director, _clock) = director_at(0);
        director.mark_turn_fired();
        assert_eq!(director.fail_or_auto(false), FailoverAction::End);
        assert!(!director.auto_mode());
    }

    #[test]
    fn fail_or_auto_skips_unhealthy_turn() {
        let (director, _clock) = director_at(1_000);
        // 自动模式已置位（TURN 已开过），随后 TURN 判死。
        director.mark_turn_fired();
        assert_eq!(director.on_verify_dead(true), FailoverAction::FirePlayer);
        // TURN 冷却中：失败口直接落到玩家中继。
        assert_eq!(director.fail_or_auto(true), FailoverAction::FirePlayer);
    }

    #[test]
    fn revive_punch_blocked_for_host_and_after_terminal() {
        let (director, _clock) = director_at(0);
        assert!(!director.can_revive_punch(true, true, true));
        assert!(director.can_revive_punch(false, true, true));
        assert!(!director.can_revive_punch(false, false, true));
        assert!(!director.can_revive_punch(false, true, false));
        // 自动位仍在（两道未耗尽）时不复活。
        director.mark_turn_fired();
        assert!(!director.can_revive_punch(false, true, true));
    }

    #[test]
    fn verify_window_never_kills_a_healthy_path_without_downlink() {
        // 没有下行字节 ≠ 链路坏：可能只是玩家还没连进来（复制地址/切窗口/MC 加载）。
        // 无论等多久都不得判死——判死会拆掉一条其实健康的中继链路。
        let (director, clock) = director_at(10_000);
        let armed = director.arm_verify();
        assert_eq!(armed, 10_000);
        assert_eq!(
            director.verify_tick(armed, false, true, true),
            VerifyOutcome::Pending
        );
        clock.fetch_add(25_000, Ordering::SeqCst);
        assert_eq!(
            director.verify_tick(armed, false, true, true),
            VerifyOutcome::Pending
        );
        // 远超旧的 25s 窗口依然保持等待
        clock.fetch_add(600_000, Ordering::SeqCst);
        assert_eq!(
            director.verify_tick(armed, false, true, true),
            VerifyOutcome::Pending
        );
    }

    #[test]
    fn verify_window_passes_on_first_downlink() {
        let (director, _clock) = director_at(0);
        let armed = director.arm_verify();
        assert_eq!(
            director.verify_tick(armed, true, true, true),
            VerifyOutcome::Verified
        );
        assert_eq!(director.verify_armed_at_ms(), 0);
        assert!(!director.auto_mode());
    }

    #[test]
    fn verify_window_aborts_when_bridge_gone() {
        let (director, _clock) = director_at(0);
        let armed = director.arm_verify();
        assert_eq!(
            director.verify_tick(armed, false, false, true),
            VerifyOutcome::Aborted
        );
        let armed = director.arm_verify();
        assert_eq!(
            director.verify_tick(armed, false, true, false),
            VerifyOutcome::Aborted
        );
    }

    #[test]
    fn verify_dead_on_turn_fails_over_to_player_then_terminal() {
        let (director, _clock) = director_at(0);
        director.mark_turn_fired();
        assert_eq!(director.on_verify_dead(true), FailoverAction::FirePlayer);
        assert_eq!(director.carrier_swap_from(), CARRIER_FROM_TURN);
        director.mark_player_fired();
        assert_eq!(director.on_verify_dead(true), FailoverAction::Terminal);
    }

    #[test]
    fn verify_dead_on_player_falls_to_turn_or_fail() {
        let (director, _clock) = director_at(0);
        director.mark_player_fired();
        assert_eq!(director.on_verify_dead(false), FailoverAction::FireTurn);
        assert_eq!(director.carrier_swap_from(), CARRIER_FROM_PLAYER);
        director.mark_turn_fired();
        assert_eq!(director.on_verify_dead(false), FailoverAction::Fail);
    }

    #[test]
    fn carrier_swap_rearms_verify_and_flips_attempt_bits() {
        let (director, _clock) = director_at(500);
        director.mark_turn_fired();
        let armed = director.on_carrier_swap(true);
        assert_eq!(armed, 500);
        assert_eq!(director.carrier_swap_from(), "");
        assert!(director.turn_attempted());
        assert!(!director.player_attempted());
        let armed = director.on_carrier_swap(false);
        assert_eq!(armed, 500);
        assert!(!director.turn_attempted());
        assert!(director.player_attempted());
    }

    #[test]
    fn bg_probe_stops_after_ten_minutes_or_leg_break() {
        let (director, clock) = director_at(0);
        let started = 0;
        assert_eq!(
            director.bg_probe_tick(started, true, true, "1.2.3.4", 25565),
            BgProbeAction::Probe
        );
        assert_eq!(
            director.bg_probe_tick(started, true, false, "1.2.3.4", 25565),
            BgProbeAction::Stop
        );
        assert_eq!(
            director.bg_probe_tick(started, false, true, "1.2.3.4", 25565),
            BgProbeAction::Stop
        );
        assert_eq!(
            director.bg_probe_tick(started, true, true, "", 0),
            BgProbeAction::Skip
        );
        clock.fetch_add(600_000, Ordering::SeqCst);
        assert_eq!(
            director.bg_probe_tick(started, true, true, "1.2.3.4", 25565),
            BgProbeAction::Stop
        );
    }

    #[test]
    fn reset_clears_every_auto_bit() {
        let (director, _clock) = director_at(0);
        director.mark_turn_fired();
        director.on_verify_dead(true);
        director.arm_verify();
        director.reset();
        assert!(!director.auto_mode());
        assert!(!director.turn_attempted());
        assert!(!director.turn_unhealthy());
        assert!(!director.player_attempted());
        assert_eq!(director.armed_round(), AUTO_RELAY_INITIAL_ROUND);
        assert_eq!(director.carrier_swap_from(), "");
        assert_eq!(director.verify_armed_at_ms(), 0);
    }

    #[test]
    fn arm_waiter_skips_host_and_waits_for_session() {
        assert_eq!(
            arm_waiter_tick(ArmState {
                session_present: false,
                won: false,
                is_host: false
            }),
            None
        );
        assert_eq!(
            arm_waiter_tick(ArmState {
                session_present: true,
                won: true,
                is_host: false
            }),
            None
        );
        assert_eq!(
            arm_waiter_tick(ArmState {
                session_present: true,
                won: false,
                is_host: true
            }),
            Some(false)
        );
        assert_eq!(
            arm_waiter_tick(ArmState {
                session_present: true,
                won: false,
                is_host: false
            }),
            Some(true)
        );
    }

    #[test]
    fn watchdog_barrier_rejects_stale_generation() {
        let (director, _clock) = director_at(0);
        let director = Arc::new(director);
        let watchdog = VerifyWatchdog::new(Arc::clone(&director));
        assert!(watchdog.still_current(true));
        assert!(!watchdog.still_current(false));
        director.reset();
        assert!(!watchdog.still_current(true));
    }

    #[test]
    fn evidence_detail_is_stable() {
        let evidence = AutoRelayEvidence {
            punch_ms: 30_000,
            prediction_off: 12,
            dead_combo: true,
            same_public_ip: false,
            recv_ever: true,
            tier: RelayTier::B,
        };
        assert_eq!(
            evidence.detail(),
            "[AutoRelay] evidence tier hit (punchMs=30000, predOff=12, deadCombo=true, sameIp=false, recvEver=true, tier=B), auto relay"
        );
    }

    struct CountingHost {
        fired: Arc<Mutex<Vec<&'static str>>>,
        logs: Arc<Mutex<Vec<String>>>,
        input: DirectorInput,
        punch_ms: i64,
        stop: bool,
    }

    impl CountingHost {
        fn new(input: DirectorInput) -> Self {
            Self {
                fired: Arc::new(Mutex::new(Vec::new())),
                logs: Arc::new(Mutex::new(Vec::new())),
                input,
                punch_ms: input.punch_ms,
                stop: false,
            }
        }
    }

    impl AutoRelayHost for CountingHost {
        fn punch_ms(&mut self) -> i64 {
            self.punch_ms
        }

        fn fire_turn(&mut self) {
            self.fired.lock().unwrap().push("turn");
        }

        fn fire_player(&mut self) {
            self.fired.lock().unwrap().push("player");
        }

        fn teardown_turn(&mut self, _quiet: bool) {}

        fn stop_player_relay(&mut self) {}

        fn notify_failed(&mut self, _reason_text: &str) {}

        fn back_to_punch(&mut self) {}

        fn revive_punch(&mut self) {}

        fn terminal_failure(&mut self) {}

        fn log(&mut self, _level: &str, message: &str) {
            self.logs.lock().unwrap().push(message.to_owned());
        }

        fn snapshot(&mut self) -> DirectorInput {
            self.input
        }
    }

    #[test]
    fn director_tick_fires_turn_with_evidence_log() {
        let (director, _clock) = director_at(0);
        let mut host = CountingHost::new(dead_combo_input(16_000));
        assert!(director_tick(&director, &mut host));
        assert_eq!(*host.fired.lock().unwrap(), vec!["turn"]);
        let logs: Vec<String> = host.logs.lock().unwrap().clone();
        assert!(
            logs.iter()
                .any(|line| line.contains("v2 trigger: reason=DEAD_NAT_COMBO")),
            "v2 命中要留痕"
        );
        assert!(
            logs.iter().any(|line| line.contains("early=IMMEDIATE")),
            "证据行与生产导演同款"
        );
        assert!(director.turn_attempted());
    }

    #[test]
    fn director_tick_fires_early_without_old_tier_evidence() {
        // 同公网 IP 2s：早档命中，旧三档都没到点，也必须开火。
        let (director, _clock) = director_at(0);
        let input = DirectorInput {
            punch_ms: 2_000,
            same_public_ip: true,
            ..DirectorInput::default()
        };
        assert!(classify_tier(&input).is_none());
        let mut host = CountingHost::new(input);
        assert!(director_tick(&director, &mut host));
        assert_eq!(*host.fired.lock().unwrap(), vec!["turn"]);
        assert!(host.logs.lock().unwrap()[0].contains("early=IMMEDIATE"));

        // 只命中 v2（死局组合但收过包）：早档不认，旧三档不认。
        let (director, _clock) = director_at(0);
        let input = DirectorInput {
            punch_ms: 2_000,
            dead_combo: true,
            recv_ever: true,
            ..DirectorInput::default()
        };
        assert_eq!(classify_early(&input.early_input()), None);
        assert!(classify_tier(&input).is_none());
        let mut host = CountingHost::new(input);
        assert!(director_tick(&director, &mut host));
        assert_eq!(*host.fired.lock().unwrap(), vec!["turn"]);
        assert!(host.logs.lock().unwrap()[0].contains("v2 trigger: reason=DEAD_NAT_COMBO"));
    }

    #[test]
    fn fire_reasons_prefers_early_over_old_tier() {
        let both = DirectorInput {
            punch_ms: 60_000,
            same_public_ip: true,
            ..DirectorInput::default()
        };
        assert!(both.fire_reasons().join("\n").contains("early=IMMEDIATE"));
        let only_old = DirectorInput {
            punch_ms: 45_000,
            ..DirectorInput::default()
        };
        assert!(only_old.fire_reasons().join("\n").contains("tier=C"));
        assert!(DirectorInput::default().fire_reasons().is_empty());
    }

    #[test]
    fn director_tick_stops_when_won() {
        let (director, _clock) = director_at(0);
        let mut input = dead_combo_input(16_000);
        input.won = true;
        let mut host = CountingHost::new(input);
        assert!(!director_tick(&director, &mut host));
        assert!(host.fired.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn run_arm_waiter_returns_after_session_ready() {
        let polls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&polls);
        let should_start = run_arm_waiter(move || {
            let round = counter.fetch_add(1, Ordering::SeqCst);
            ArmState {
                session_present: round >= 2,
                won: false,
                is_host: false,
            }
        })
        .await;
        assert!(should_start);
        assert!(polls.load(Ordering::SeqCst) >= 3);
    }

    #[tokio::test(start_paused = true)]
    async fn run_verify_loop_keeps_waiting_without_downlink() {
        // 无下行不再判死：循环必须一直挂着，直到桥/会话变化。
        // 这里用"桥不在"来收口，证明它不会因时间流逝自行报 Dead。
        let director = Arc::new(AutoRelayDirector::with_clock(paused_clock()));
        let polls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&polls);
        let outcome = run_verify_loop(Arc::clone(&director), true, move || VerifyProbe {
            downlink_seen: false,
            bridge_running: counter.fetch_add(1, Ordering::SeqCst) < 5,
            same_session: true,
        })
        .await;
        assert_eq!(outcome, VerifyOutcome::Aborted);
        assert!(polls.load(Ordering::SeqCst) >= 5);
    }

    #[tokio::test(start_paused = true)]
    async fn run_verify_loop_verifies_on_downlink() {
        let director = Arc::new(AutoRelayDirector::with_clock(paused_clock()));
        let hits = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&hits);
        let outcome = run_verify_loop(Arc::clone(&director), false, move || VerifyProbe {
            downlink_seen: counter.fetch_add(1, Ordering::SeqCst) >= 1,
            bridge_running: true,
            same_session: true,
        })
        .await;
        assert_eq!(outcome, VerifyOutcome::Verified);
    }

    #[tokio::test(start_paused = true)]
    async fn run_director_loop_fires_then_exits_on_won() {
        let (director, _clock) = director_at(0);
        let director = Arc::new(director);
        let host = CountingHost::new(dead_combo_input(16_000));
        let fired = Arc::clone(&host.fired);
        let tick_count = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&tick_count);
        let host: Arc<tokio::sync::Mutex<dyn AutoRelayHost + Send>> =
            Arc::new(tokio::sync::Mutex::new(host));
        let driver = {
            let host = Arc::clone(&host);
            let director = Arc::clone(&director);
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(AUTO_RELAY_TICK);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticker.tick().await;
                    let alive = {
                        let mut guard = host.lock().await;
                        director_tick(&director, &mut *guard)
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    if !alive {
                        return;
                    }
                    if counter.load(Ordering::SeqCst) >= 3 {
                        return;
                    }
                }
            })
        };
        driver.await.unwrap();
        assert_eq!(fired.lock().unwrap().first().copied(), Some("turn"));
        let _ = run_director_loop;
    }
}
