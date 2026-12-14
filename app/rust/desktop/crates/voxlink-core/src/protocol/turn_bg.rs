//! TURN 建立后后台升直连 + 玩家中继热备（Go turn_bg.go 逐函数迁移）
//! 30s 拍/10min 窗；奇数拍请求热备；直连打中后 1s 拍连续 20s 稳定再切

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::net::UdpSocket;

use super::turn_flow::{StopHandle, TurnOrchestrator, PHASE_PRELAY_HINT, STATUS_TRYING};
use crate::transport::rudp_conn::RudpConn;
use crate::transport::udp_path::{
    can_retry_switch, next_streak, promote_ready, standby_action, StandbyAction,
};

// ---- 常量（逐条抄录）----

/// 监视器拍 30s
pub const TURN_BG_MONITOR_PERIOD: Duration = Duration::from_secs(30);
/// 首轮后台打洞 2s
pub const TURN_BG_FIRST_PUNCH: Duration = Duration::from_secs(2);
/// 后台升直连窗口 6min（对齐 Java GoldenPunchPlan.STOP_AT_MS=360s）。
/// 之前是 600s：TURN 建桥后多打 4 分钟无用直连，白耗 PPD/电量和日志，
/// 还会推迟 p2p_given_up。Java 的 10min 只存在于已退役的 legacy 监视器。
pub const TURN_BG_WINDOW: Duration = Duration::from_secs(360);
/// 稳定观察拍 1s
pub const TURN_SWITCH_WATCH_PERIOD: Duration = Duration::from_secs(1);
/// promote 后 11s 收尾
pub const TURN_SWITCH_DROP_DELAY: Duration = Duration::from_secs(11);
/// 连续 6 拍稳定
pub const TURN_SWITCH_STREAK_NEEDED: i32 = 6;
/// 次路径 2s 内有收包记一次活
pub const TURN_SECONDARY_ALIVE_WINDOW: Duration = Duration::from_millis(2000);
/// 后台直连打洞预算 5s
pub const TURN_BG_PUNCH_TIMEOUT: Duration = Duration::from_secs(5);
/// 热备打洞预算 10s
pub const TURN_STANDBY_PUNCH_TIMEOUT: Duration = Duration::from_secs(10);
/// 热备 keepalive 15s
pub const HOTSTANDBY_KEEPALIVE_EVERY: Duration = Duration::from_secs(15);

impl TurnOrchestrator {
    /// TURN 传输是否在承载（等价 turnActive）
    pub fn turn_carrying_active(&self) -> bool {
        self.turn_active()
    }

    /// 起后台监视器（重复调用被首道守卫挡掉）
    pub fn start_turn_bg_monitor(&self) {
        let stop = StopHandle::new();
        {
            let mut core = self.lock();
            if core.bg_monitor.is_some() || core.p2p_given_up {
                return;
            }
            core.bg_deadline_ms = self.now_ms() + self.bg_window_ms();
            core.bg_monitor = Some(stop.clone());
            core.switch_rollbacks = 0;
        }
        let me = self.clone();
        let period = me.knobs.bg_monitor_period;
        let first_stop = stop.clone();
        let first = me.clone();
        tokio::spawn(async move {
            tokio::time::sleep(TURN_BG_FIRST_PUNCH).await;
            if !first_stop.is_stopped() {
                first.attempt_bg_direct_punch();
            }
        });
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if stop.is_stopped() {
                    return;
                }
                me.turn_bg_tick();
            }
        });
        self.host.net_log("info", "voxlink.turn.bg_monitor_armed");
    }

    fn bg_window_ms(&self) -> i64 {
        self.knobs.bg_window.as_millis() as i64
    }

    /// 只撤监视器定时器
    pub(crate) fn stop_turn_bg_monitor_internal(&self) {
        if let Some(handle) = self.lock().bg_monitor.take() {
            handle.stop();
        }
    }

    /// 监视器 tick（六道判断顺序照抄）
    pub(crate) fn turn_bg_tick(&self) {
        let (carrying, deadline) = {
            let mut core = self.lock();
            if core.switched_to_p2p {
                drop(core);
                self.stop_turn_bg_monitor_internal();
                return;
            }
            if self.now_ms() > core.bg_deadline_ms {
                core.p2p_given_up = true;
                drop(core);
                self.stop_turn_bg_monitor_internal();
                self.host
                    .net_log("info", "voxlink.turn.bg_window_exhausted");
                return;
            }
            let carrying = core.transport.as_ref().is_some_and(|tr| tr.is_connected());
            if !carrying {
                drop(core);
                self.stop_turn_bg_monitor_internal();
                self.teardown_turn(false);
                self.host
                    .net_log("warn", "voxlink.turn.transport_lost_in_bg_monitor");
                return;
            }
            core.bg_ticks += 1;
            (carrying, core.bg_deadline_ms)
        };
        let _ = (carrying, deadline);

        // 热备链路本端未接通，请求只会白派候选者
        self.attempt_bg_direct_punch();
    }

    /// 一拍一次后台直连打洞：房客发地址并本端打洞，房主仅被动
    pub fn attempt_bg_direct_punch(&self) {
        let (is_host, my_mapped, peer_mapped) = {
            let core = self.lock();
            let _ = &core;
            (
                self.host.is_host(),
                self.host.my_mapped(),
                self.host.peer_mapped(),
            )
        };
        if is_host {
            return;
        }
        let Some(peer) = peer_mapped else {
            return;
        };
        if peer.port() == 0 {
            return;
        }
        if let Some(mapped) = my_mapped {
            if mapped.port() > 0 {
                self.host.send_signal(
                    "turn_bg_punch",
                    "host",
                    json!({ "ip": mapped.ip().to_string(), "port": mapped.port() }),
                );
            }
        }
        self.start_bg_direct_puncher(peer);
    }

    /// 房主收 turn_bg_punch：三道守卫照抄
    pub fn handle_turn_bg_punch(&self, data: &serde_json::Value) {
        let (armed, given_up, switched) = {
            let core = self.lock();
            (
                core.bg_monitor.is_some(),
                core.p2p_given_up,
                core.switched_to_p2p,
            )
        };
        if !self.host.session_present() || !self.host.is_host() || !armed || given_up || switched {
            return;
        }
        let ip = super::turn_flow::turn_sig_str(data, "ip");
        let port = super::turn_flow::turn_sig_int(data, "port");
        if ip.is_empty() || port <= 0 {
            return;
        }
        let Some(addr) = super::turn_client::turn_udp_addr_host_port(&ip, port) else {
            return;
        };
        self.start_bg_direct_puncher(addr);
    }

    /// 单 socket、无端口预测、5s 预算
    fn start_bg_direct_puncher(&self, addr: SocketAddr) {
        self.lock().bg_attempts += 1;
        let Some(punch) = self.host.punch() else {
            self.host
                .net_log("warn", "voxlink.turn.bg_punch_socket_failed");
            return;
        };
        let me = self.clone();
        let budget = self.knobs.bg_punch_timeout;
        tokio::spawn(async move {
            let outcome = tokio::select! {
                result = punch(addr, budget) => result,
                _ = tokio::time::sleep(budget) => None,
            };
            if let Some(outcome) = outcome {
                me.on_bg_direct_path(outcome.socket, outcome.peer)
            }
        });
    }

    /// CAS 只允许一次；TURN 已塌就关 socket
    pub fn on_bg_direct_path(&self, socket: Arc<UdpSocket>, addr: SocketAddr) {
        {
            let mut core = self.lock();
            if core.bg_punch_won {
                drop(core);
                drop(socket);
                return;
            }
            core.bg_punch_won = true;
        }
        let transport = self.lock().transport.clone();
        let Some(transport) = transport else {
            self.lock().bg_punch_won = false;
            drop(socket);
            return;
        };
        if !transport.is_connected() {
            self.lock().bg_punch_won = false;
            drop(socket);
            return;
        }
        self.host
            .net_log("info", "voxlink.turn.bg_direct_established_observing");
        // codec=None 即裸直连路径
        transport.add_secondary_path(socket, addr, None);

        let stop = StopHandle::new();
        {
            let mut core = self.lock();
            core.switch_streak = 0;
            core.switch_watch = Some(stop.clone());
        }
        self.spawn_switch_watch(transport, stop);
    }

    fn spawn_switch_watch(&self, transport: Arc<RudpConn>, stop: StopHandle) {
        let me = self.clone();
        let period = me.knobs.switch_watch_period;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            let mut probe_streak = 0i32;
            let mut fast_streak = 0i32;
            loop {
                ticker.tick().await;
                if stop.is_stopped() {
                    return;
                }
                let now = me.now_ms();
                probe_streak =
                    next_streak(probe_streak, transport.get_secondary_evidence_ms(), now);
                fast_streak =
                    next_streak(fast_streak, transport.get_secondary_last_data_rx_ms(), now);
                {
                    let mut core = me.lock();
                    core.switch_streak = probe_streak.max(fast_streak);
                }
                if promote_ready(probe_streak, fast_streak) {
                    me.stop_turn_switch_watch();
                    transport.promote_secondary_path();
                    me.host.net_log("info", "voxlink.turn.p2p_promoted_standby");
                    me.start_standby_watch(transport, now);
                    return;
                }
            }
        });
    }

    fn start_standby_watch(&self, transport: Arc<RudpConn>, promote_ms: i64) {
        let stop = StopHandle::new();
        self.lock().switch_watch = Some(stop.clone());
        let me = self.clone();
        let period = me.knobs.switch_watch_period;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if stop.is_stopped() || !transport.is_connected() {
                    return;
                }
                let now = me.now_ms();
                let action = standby_action(
                    promote_ms,
                    now,
                    transport.get_primary_last_rx_ms(),
                    transport.get_primary_last_data_rx_ms(),
                    transport.get_primary_last_probe_rx_ms(),
                    transport.get_last_send_ms(),
                    transport.get_secondary_last_data_rx_ms(),
                );
                match action {
                    StandbyAction::Rollback => {
                        me.stop_turn_switch_watch();
                        if transport.rollback_primary_path() {
                            let rollbacks = {
                                let mut core = me.lock();
                                core.switch_rollbacks += 1;
                                core.switch_rollbacks
                            };
                            me.host.net_log("warn", "voxlink.turn.p2p_standby_rollback");
                            if can_retry_switch(rollbacks)
                                && transport.get_secondary_path().is_some()
                            {
                                let watch = StopHandle::new();
                                me.lock().switch_watch = Some(watch.clone());
                                me.lock().switch_streak = 0;
                                me.spawn_switch_watch(transport, watch);
                            }
                        }
                        return;
                    }
                    StandbyAction::Release => {
                        me.stop_turn_switch_watch();
                        // 必须先发 Refresh(0) 再关 socket, 否则分配泄漏
                        if let Some(std_session) = me.lock().std_session.take() {
                            super::std_turn::std_turn_close(&std_session);
                        }
                        transport.drop_inactive_path();
                        me.finish_turn_release();
                        return;
                    }
                    StandbyAction::None => {}
                }
            }
        });
    }

    /// 停稳定观察
    pub(crate) fn stop_turn_switch_watch(&self) {
        if let Some(handle) = self.lock().switch_watch.take() {
            handle.stop();
        }
    }

    /// 切回直连后的静默释放
    pub fn finish_turn_release(&self) {
        let (session, std_session, standby, code, client_id, token) = {
            let mut core = self.lock();
            // 纪元先自增
            self.bump_epoch();
            core.switched_to_p2p = true;
            let session = core.session.take();
            let std_session = core.std_session.take();
            let standby = core.hotstandby.take();
            core.ready_applied = false;
            core.peer_id.clear();
            core.in_flight = false;
            (
                session,
                std_session,
                standby,
                self.host.room_code(),
                self.host.client_id(),
                self.host.session_token(),
            )
        };
        self.stop_turn_bg_monitor_internal();
        self.stop_turn_switch_watch();
        self.stop_hotstandby_keepalive();
        self.stop_keepalive_public();

        if let Some(session) = session {
            session.unbind();
            let me = self.clone();
            let hex = session.session_id_hex().to_owned();
            tokio::spawn(async move {
                if let Some(api) = me.host.api() {
                    let base = me.host.base_url();
                    super::turn_client::turn_release(&api, &base, &code, &client_id, &token, &hex)
                        .await;
                }
            });
        }
        if let Some(std_session) = std_session {
            super::std_turn::std_turn_close(&std_session);
        }
        if let Some(standby) = standby {
            let _ = standby.close();
        }
        self.host.net_log("info", "voxlink.turn.switched_p2p");
    }

    fn bump_epoch(&self) {
        // 走同一个共享纪元计数器
        let shared = self.shared();
        shared.bump();
    }

    /// 向房主要一条玩家中继
    pub fn attempt_bg_player_relay(&self) {
        let client_id = self.host.client_id();
        if self.host.is_host() || client_id.is_empty() {
            return;
        }
        self.host.send_signal(
            "relay_request",
            "host",
            json!({ "clientId": client_id, "standby": true }),
        );
        self.host
            .net_log("info", "voxlink.turn.hotstandby_requested");
    }

    /// 建立热备：打洞 10s → 二次确认 → 起传输 → 15s keepalive → 发 turn_stby
    pub fn establish_hotstandby(&self, addr: SocketAddr) {
        self.lock().standby_attempts += 1;
        let Some(punch) = self.host.punch() else {
            self.host
                .net_log("warn", "voxlink.turn.hotstandby_socket_failed");
            return;
        };
        let me = self.clone();
        let budget = self.knobs.standby_punch_timeout;
        tokio::spawn(async move {
            let outcome = tokio::select! {
                result = punch(addr, budget) => result,
                _ = tokio::time::sleep(budget) => None,
            };
            let Some(outcome) = outcome else {
                return;
            };
            let transport = RudpConn::new(outcome.socket.clone(), Some(outcome.peer));
            {
                let mut core = me.lock();
                // 打洞期间状态可能已变（持锁判定，不得重复加锁）
                if !TurnOrchestrator::turn_active_core(&core) || core.hotstandby.is_some() {
                    drop(core);
                    drop(outcome.socket);
                    return;
                }
                core.hotstandby = Some(transport.clone());
            }
            transport.start();
            me.start_hotstandby_keepalive(transport);
            me.host
                .net_log("info", "voxlink.turn.hotstandby_established");
            let client_id = me.host.client_id();
            if !client_id.is_empty() {
                me.host
                    .send_signal("turn_stby", "host", json!({ "clientId": client_id }));
            }
        });
    }

    /// 房主收 turn_stby：零状态变更，只提示
    pub fn handle_turn_stby(&self) {
        if !self.host.is_host() || !self.host.session_present() {
            return;
        }
        self.host.net_log("info", "voxlink.turn.standby");
    }

    /// 热备转正：TURN 塌但热备活着 → 提升为现役中继
    pub fn promote_hotstandby_on_turn_death(&self) -> bool {
        let standby = {
            let mut core = self.lock();
            if self.host.is_host() {
                return false;
            }
            let Some(standby) = core.hotstandby.clone() else {
                return false;
            };
            if !standby.is_connected() {
                return false;
            }
            core.hotstandby = None;
            // 转正后允许下一轮后台升级
            core.bg_punch_won = false;
            core.switched_to_p2p = false;
            core.p2p_given_up = false;
            core.peer_id.clear();
            standby
        };
        match self.host.start_guest_bridge(
            standby.clone(),
            Arc::new({
                let me = self.clone();
                move || me.host.relay_bridge_down()
            }),
        ) {
            Err(_) => {
                self.host
                    .net_log("warn", "voxlink.turn.hotstandby_bridge_failed");
                self.host.on_hotstandby_bridge_failed();
                let _ = standby.close();
                false
            }
            Ok(bridge) => {
                self.host.set_relay_bridge(bridge.handle);
                self.host.on_hotstandby_promote(&standby);
                self.host
                    .net_log("info", "voxlink.turn.hotstandby_promoted");
                let attempt = self.host.relay_attempt_current();
                self.host.relay_success(attempt, &bridge.address);
                true
            }
        }
    }

    /// 热备 keepalive 15s
    pub fn start_hotstandby_keepalive(&self, transport: Arc<RudpConn>) {
        self.stop_hotstandby_keepalive();
        let handle = StopHandle::new();
        self.lock().hotstandby_kb = Some(handle.clone());
        let every = self.knobs.hotstandby_keepalive_every;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if handle.is_stopped() {
                    return;
                }
                transport.send_keepalive_frame();
            }
        });
    }

    /// 停热备 keepalive
    pub(crate) fn stop_hotstandby_keepalive(&self) {
        if let Some(handle) = self.lock().hotstandby_kb.take() {
            handle.stop();
        }
    }

    /// 复位全部后台升级标志（会话终结处）
    pub fn reset_turn_bg_flags(&self) {
        let standby = {
            let mut core = self.lock();
            let standby = core.hotstandby.take();
            core.bg_punch_won = false;
            core.p2p_given_up = false;
            core.switched_to_p2p = false;
            core.bg_ticks = 0;
            core.switch_streak = 0;
            core.switch_rollbacks = 0;
            core.bg_deadline_ms = 0;
            standby
        };
        self.stop_turn_bg_monitor_internal();
        self.stop_turn_switch_watch();
        self.stop_hotstandby_keepalive();
        if let Some(standby) = standby {
            let _ = standby.close();
        }
    }

    /// 观测量：后台直连 puncher 起过几次
    pub fn bg_attempts(&self) -> i64 {
        self.lock().bg_attempts
    }

    /// 观测量：热备建立被驱动过几次
    pub fn standby_attempts(&self) -> i64 {
        self.lock().standby_attempts
    }

    /// 后台监视器是否已装配
    pub fn bg_monitor_armed(&self) -> bool {
        self.lock().bg_monitor.is_some()
    }

    /// 是否已放弃后台升直连
    pub fn bg_p2p_given_up(&self) -> bool {
        self.lock().p2p_given_up
    }

    /// 当前热备传输（用例判守卫用）
    pub fn hotstandby_transport(&self) -> Option<Arc<RudpConn>> {
        self.lock().hotstandby.clone()
    }

    /// 直接装入热备（用例注入活传输）
    pub fn install_hotstandby(&self, transport: Arc<RudpConn>) {
        self.lock().hotstandby = Some(transport);
    }

    /// 后台窗口终点（用例拨表）
    pub fn bg_deadline_ms(&self) -> i64 {
        self.lock().bg_deadline_ms
    }
}

/// 与 Go 对齐的阶段常量（供桥接层使用）
pub const PHASE_TURN_BG: &str = PHASE_PRELAY_HINT;
pub const BG_STATUS_TRYING: &str = STATUS_TRYING;
