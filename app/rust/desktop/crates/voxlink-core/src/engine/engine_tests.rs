// 引擎用例持回环串行锁，跨 await 属预期
#![allow(clippy::await_holding_lock)]

//! 引擎行为用例：会话生命周期、信令门控、周期代数、终局判定、超时、ICE 重启。

use super::engine::tcp_punch_connect;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use super::engine::{Engine, EngineIo, EngineKnobs, Phase, SessionBinding};
use super::peer::{ICE_RESTART_MAX_ATTEMPTS, PREDICTION_OFF_CAP, ZERO_RECV_FINAL_ROUND_LIMIT};
use crate::events::{ConnState, ConnStatus};

#[derive(Default)]
struct Sink {
    conn_states: Mutex<Vec<ConnState>>,
    logs: Mutex<Vec<(String, String)>>,
    connected: AtomicUsize,
    disconnected: AtomicUsize,
    terminal: AtomicUsize,
    room: Mutex<Option<serde_json::Value>>,
    relay_enabled: Mutex<bool>,
}

impl Sink {
    fn new() -> Arc<Self> {
        let sink = Arc::new(Self::default());
        *sink.relay_enabled.lock().unwrap() = true;
        sink
    }

    fn states(&self) -> Vec<ConnState> {
        self.conn_states.lock().unwrap().clone()
    }

    fn failures(&self) -> Vec<String> {
        self.states()
            .into_iter()
            .filter(|state| state.status == ConnStatus::Failed)
            .map(|state| state.detail)
            .collect()
    }
}

impl EngineIo for Sink {
    fn log(&self, level: &str, msg: &str) {
        self.logs
            .lock()
            .unwrap()
            .push((level.to_owned(), msg.to_owned()));
    }

    fn emit_conn_state(&self, state: ConnState) {
        self.conn_states.lock().unwrap().push(state);
    }

    fn snapshot_room(&self) -> Option<serde_json::Value> {
        self.room.lock().unwrap().clone()
    }

    fn relay_enabled(&self) -> bool {
        *self.relay_enabled.lock().unwrap()
    }

    fn on_connected(&self) {
        self.connected.fetch_add(1, SeqCst);
    }

    fn on_disconnected(&self) {
        self.disconnected.fetch_add(1, SeqCst);
    }

    fn on_terminal_failure(&self) {
        self.terminal.fetch_add(1, SeqCst);
    }
}

fn quiet_knobs() -> EngineKnobs {
    EngineKnobs {
        start_flows: false,
        http_enabled: false,
        punch_cycle_interval: Duration::from_millis(1),
        ..EngineKnobs::default()
    }
}

fn host_engine() -> (Engine, Arc<Sink>) {
    let sink = Sink::new();
    let engine = Engine::new(sink.clone(), quiet_knobs());
    engine.bind_session(
        SessionBinding::host("AB12CD", "tok", 25565).with_room(Some(json!({
            "code": "AB12CD", "hostPort": 25565, "natType": "cone",
        }))),
    );
    (engine, sink)
}

fn guest_engine() -> (Engine, Arc<Sink>) {
    let sink = Sink::new();
    let engine = Engine::new(sink.clone(), quiet_knobs());
    engine.bind_session(
        SessionBinding::guest("AB12CD", "tok", "peer-g")
            .with_room(Some(json!({"code": "AB12CD", "natType": "cone"}))),
    );
    (engine, sink)
}

// ---- 绑定与角色 ----

#[test]
fn bind_sets_role_and_emits_p2p_trying_once() {
    let (engine, sink) = guest_engine();
    assert!(!engine.role_is_host());
    assert!(!engine.is_happy_link());
    assert_eq!(engine.engine_snapshot().round, 0);
    let states = sink.states();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].phase, "p2p");
    assert_eq!(states[0].status, ConnStatus::Trying);
    assert!(states[0].address.is_empty());
    assert!(states[0].detail.is_empty());
    assert!(states[0].nat.is_some());
    assert!(states[0].progress.is_some());
}

#[test]
fn host_bind_emits_no_conn_state() {
    let (engine, sink) = host_engine();
    assert!(engine.role_is_host());
    assert_eq!(engine.current_host_port(), 25565);
    assert!(sink.states().is_empty());
}

#[test]
fn happy_link_guest_binds_but_stays_silent() {
    let sink = Sink::new();
    let engine = Engine::new(sink.clone(), quiet_knobs());
    engine.bind_session(
        SessionBinding::happy_link_guest("HL1234", "tok", "peer-h")
            .with_room(Some(json!({"code": "HL1234", "source": "happylink"}))),
    );
    assert!(engine.is_happy_link());
    assert!(!engine.role_is_host());
    // 关键：不启动 p2p，也不发 conn:state 的 p2p 阶段
    assert!(sink.states().is_empty());
    let snap = engine.engine_snapshot();
    assert!(snap.has_session);
    assert_eq!(snap.phase, "");
}

#[test]
fn happy_link_detected_from_room_without_flag() {
    let sink = Sink::new();
    let engine = Engine::new(sink.clone(), quiet_knobs());
    engine.bind_session(
        SessionBinding::guest("HL1234", "tok", "peer-h")
            .with_room(Some(json!({"code": "HL1234", "source": "happylink"}))),
    );
    assert!(engine.is_happy_link());
    assert!(sink.states().is_empty());
}

#[test]
fn happy_link_host_is_not_short_circuited() {
    let sink = Sink::new();
    let engine = Engine::new(sink.clone(), quiet_knobs());
    engine.bind_session(
        SessionBinding::host("HL1234", "tok", 25565)
            .with_room(Some(json!({"code": "HL1234", "source": "happylink"}))),
    );
    assert!(engine.role_is_host());
    // 房主侧 HL 由协调器的 fed 隧道承担，引擎照常绑身份
    assert_eq!(engine.current_host_port(), 25565);
}

#[test]
fn unbind_only_affects_matching_session() {
    let (engine, sink) = guest_engine();
    engine.unbind_session("OTHER1");
    assert!(engine.engine_snapshot().has_session);
    engine.unbind_session("AB12CD");
    assert!(!engine.engine_snapshot().has_session);
    // 解绑后引擎静默
    let before = sink.states().len();
    engine.notify_state(Phase::P2p, ConnStatus::Trying, "", "");
    assert_eq!(sink.states().len(), before);
}

#[test]
fn teardown_resets_all_state() {
    let (engine, _sink) = guest_engine();
    engine.st().guest.retry_round = 5;
    engine.st().guest.prediction_off = 9;
    engine.teardown();
    let snap = engine.engine_snapshot();
    assert!(!snap.has_session);
    assert_eq!(snap.round, 0);
    assert_eq!(snap.pred_off, 0);
}

#[test]
fn rebind_same_room_with_new_token_is_not_ignored() {
    let (engine, _sink) = guest_engine();
    engine.bind_session(
        SessionBinding::guest("AB12CD", "tok2", "peer-g")
            .with_room(Some(json!({"code": "AB12CD", "natType": "cone"}))),
    );
    {
        let state = engine.st();
        assert!(state.bound);
        assert_eq!(state.code, "AB12CD");
        assert_eq!(state.token, "tok2");
    }
    // 完全相同的绑定仍然忽略
    engine.bind_session(SessionBinding::guest("AB12CD", "tok2", "peer-g"));
    assert_eq!(engine.st().token, "tok2");
}

#[test]
fn rebind_other_session_tears_down_previous_state() {
    let (engine, _sink) = guest_engine();
    engine.st().guest.retry_round = 5;
    engine.st().guest.prediction_off = 9;
    engine.bind_session(SessionBinding::guest("CD34EF", "tok-b", "peer-g2"));
    let state = engine.st();
    assert!(state.bound);
    assert_eq!(state.code, "CD34EF");
    assert_eq!(state.token, "tok-b");
    assert_eq!(state.guest.retry_round, 0);
    assert_eq!(state.guest.prediction_off, 0);
}

// ---- 信令门控 ----

#[test]
fn guest_ignores_non_host_source() {
    let (engine, sink) = guest_engine();
    assert!(engine.signal_from_allowed("holepunch_offer", "host"));
    assert!(!engine.signal_from_allowed("holepunch_offer", "peer-a"));
    engine.on_signal("holepunch_offer", "peer-a", json!({}));
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(level, msg)| level == "warn" && msg.contains("unexpected source")));
    // 被门挡掉：没有开始周期
    assert_eq!(engine.st().guest.cycle, 0);
}

#[test]
fn host_accepts_join_request_and_known_peers_only() {
    let (engine, _sink) = host_engine();
    assert!(engine.signal_from_allowed("join_request", "new-peer"));
    assert!(engine.signal_from_allowed("punch_info", "host"));
    assert!(!engine.signal_from_allowed("punch_info", "stranger"));
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    assert!(engine.has_peer("peer-a"));
    assert!(engine.signal_from_allowed("punch_info", "peer-a"));
}

#[test]
fn unknown_signal_type_is_ignored() {
    let (engine, sink) = guest_engine();
    let before = sink.states().len();
    engine.on_signal("room_evicted", "host", json!({}));
    engine.on_signal("totally_unknown", "host", json!({}));
    assert_eq!(sink.states().len(), before);
}

#[test]
fn role_gated_signals_do_not_cross() {
    let (guest, _) = guest_engine();
    // 房客收到 join_request：角色不符，不登记
    guest.on_signal("join_request", "host", json!({"clientProtocolVersion": 7}));
    assert!(guest.peer_ids().is_empty());

    let (host, _) = host_engine();
    // 房主收到 holepunch_offer：角色不符
    host.on_signal("holepunch_offer", "host", json!({"hostPort": 1}));
    assert_eq!(host.st().guest.cycle, 0);
}

#[test]
fn engine_signal_table_covers_22_types() {
    let (engine, _) = guest_engine();
    for typ in super::signals::ENGINE_SIGNALS {
        // 全部类型都被识别（不 panic、不落到 unknown 分支）
        engine.on_signal(typ, "host", json!({}));
    }
}

// ---- 周期代数 ----

#[test]
fn cycle_cas_rejects_double_begin_and_advances_generation() {
    let (engine, _) = guest_engine();
    let (gen1, ok1) = engine.begin_guest_cycle();
    assert!(ok1);
    assert_eq!(gen1, 1);
    let (gen2, ok2) = engine.begin_guest_cycle();
    assert!(!ok2);
    assert_eq!(gen2, 1);
    assert!(engine.gen_valid(gen1));

    engine.end_guest_cycle();
    let (gen3, ok3) = engine.begin_guest_cycle();
    assert!(ok3);
    assert_eq!(gen3, 2);
    assert!(!engine.gen_valid(gen1));
    assert!(engine.gen_valid(gen3));
}

#[test]
fn cycle_cas_blocked_after_p2p_done() {
    let (engine, _) = guest_engine();
    engine.st().punch.p2p_done = true;
    let (_, ok) = engine.begin_guest_cycle();
    assert!(!ok);
}

#[test]
fn cancelled_retry_blocks_new_rounds_but_not_first() {
    let (engine, _) = guest_engine();
    engine.st().guest.retry_cancelled = true;
    engine.st().guest.retry_round = 0;
    let (_, ok) = engine.begin_guest_cycle();
    assert!(ok, "首轮不受『对方已取消』约束");
    engine.end_guest_cycle();

    engine.st().guest.retry_round = 3;
    let (_, ok) = engine.begin_guest_cycle();
    assert!(!ok, "已进持续重试轮且取消过，不得再开新一轮");
}

// ---- 终局判定常量 ----

#[test]
fn finality_constants_match_go() {
    assert_eq!(ZERO_RECV_FINAL_ROUND_LIMIT, 20);
    assert_eq!(PREDICTION_OFF_CAP, 50);
    assert_eq!(ICE_RESTART_MAX_ATTEMPTS, 3);
}

// ---- 取消连接 ----

#[test]
fn cancel_connection_marks_peer_cancelled_and_clears() {
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    assert!(engine.has_peer("peer-a"));
    engine.on_signal("cancel_connection", "peer-a", json!({}));
    assert!(engine.st().guest.retry_cancelled);
    assert!(!engine.has_peer("peer-a"));
}

#[test]
fn unknown_sender_cannot_cancel() {
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal("cancel_connection", "stranger", json!({}));
    assert!(!engine.st().guest.retry_cancelled);
    assert!(engine.has_peer("peer-a"));
}

// ---- ICE 重启限次与冷却 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ice_restart_respects_cooldown_and_max_attempts() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    engine.st().guest.last_offer = Some(json!({"hostPort": 25565}));

    // 冷却期内被挡
    engine.st().guest.last_ice_restart_ms = engine.now_ms();
    engine.guest_ice_restart();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(engine.st().guest.ice_restart_attempts, 0);

    // 冷却外：计数 +1
    engine.st().guest.last_ice_restart_ms = 0;
    engine.guest_ice_restart();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(engine.st().guest.ice_restart_attempts, 1);

    // 直接顶到上限：不再增加
    engine.st().guest.ice_restart_attempts = ICE_RESTART_MAX_ATTEMPTS;
    engine.st().guest.last_ice_restart_ms = 0;
    engine.guest_ice_restart();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        engine.st().guest.ice_restart_attempts,
        ICE_RESTART_MAX_ATTEMPTS + 1
    );
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(level, msg)| level == "warn" && msg.contains("max_attempts")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ice_restart_resets_round_state() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, _) = guest_engine();
    engine.st().guest.last_offer = Some(json!({"hostPort": 25565}));
    engine.st().guest.recv_ever = true;
    engine.st().guest.prediction_off = 12;
    engine.st().guest.retry_round = 4;
    engine.st().guest.last_ice_restart_ms = 0;
    engine.guest_ice_restart();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let state = engine.st();
    assert!(!state.guest.recv_ever);
    assert_eq!(state.guest.prediction_off, 0);
    assert_eq!(state.guest.retry_round, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ice_restart_clears_stale_fake_direct() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, _) = guest_engine();
    engine.st().guest.last_offer = Some(json!({"hostPort": 25565}));
    // 假直连：p2p_done 置位但载具已判死（关闭）
    let sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let rc = crate::transport::RudpConn::new(sock, None);
    rc.close().unwrap();
    {
        let mut state = engine.st();
        state.punch.rudp = Some(rc);
        state.punch.p2p_done = true;
        state.guest.last_ice_restart_ms = 0;
    }
    engine.guest_ice_restart();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let state = engine.st();
    assert!(!state.punch.p2p_done, "假直连必须被清掉");
    assert!(state.guest.active, "拆掉旧载具后必须能开新周期");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_relay_director_waits_for_direct_confirmation() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, _) = guest_engine();
    let sa = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let sb = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr_b = sb.local_addr().unwrap();
    let rc = crate::transport::RudpConn::new(sa.clone(), Some(addr_b));
    {
        let mut state = engine.st();
        state.punch.rudp = Some(rc.clone());
        state.punch.p2p_done = true;
    }
    let director = Arc::new(crate::relay::auto::AutoRelayDirector::new());
    // 打洞判胜但未收到对端帧：不得当「已赢」停导演
    assert!(
        engine.auto_relay_tick_once(&director).await,
        "未证实的直连不得停导演"
    );

    // 对端发来任意合法帧 → 已证实 → 正常停导演
    rc.start();
    let other = crate::transport::RudpConn::new(sb.clone(), Some(sa.local_addr().unwrap()));
    other.start();
    other.write(b"hi").await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !rc.peer_confirmed() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(rc.peer_confirmed(), "收到对端帧后应已证实");
    assert!(
        !engine.auto_relay_tick_once(&director).await,
        "已证实的直连应停导演"
    );
    let _ = other.close();
    let _ = rc.close();
}

// ---- 会话总超时 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_timeout_fires_once_on_first_round() {
    let _guard = crate::loopback_test_lock().await;
    let sink = Sink::new();
    let mut knobs = quiet_knobs();
    knobs.now_ms = Arc::new(|| 1_000_000);
    let engine = Engine::new(sink.clone(), knobs);
    engine.bind_session(SessionBinding::guest("AB12CD", "tok", "peer-g"));

    // 先验生产路径取档位值（45s，非对称）
    engine.arm_connection_timeout_for_test(&crate::punch_profile::PUNCH_DEFAULT, false, false, 0);
    assert_eq!(engine.st().conn_timeout_sec, 45);
    // 再缩到 1s 只验"挂表 + 到点上报"的接线
    engine.arm_connection_timeout_for_test(&crate::punch_profile::PUNCH_DEFAULT, false, false, 1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let failures = sink.failures();
    assert_eq!(failures.len(), 1, "到点必须只报一次: {failures:?}");
    assert_eq!(failures[0], "voxlink.connection.global_timeout");
    assert_eq!(sink.disconnected.load(SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_timeout_not_armed_on_retry_round() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    engine.st().guest.retry_round = 1;
    engine.arm_connection_timeout_for_test(&crate::punch_profile::PUNCH_DEFAULT, false, false, 1);
    assert!(engine.st().conn_timeout_deadline_ms == 0, "非首轮不挂表");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(sink.failures().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn global_timeout_silent_after_win() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    engine.arm_connection_timeout_for_test(&crate::punch_profile::PUNCH_DEFAULT, false, false, 1);
    engine.st().punch.p2p_done = true;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(sink.failures().is_empty());
}

// ---- 档位推荐与升级 ----

#[test]
fn recommend_profile_matrix_and_escalation() {
    use crate::punch::{recommend_profile, NatClass};
    assert_eq!(
        recommend_profile(NatClass::Cone, NatClass::Cone).name,
        "FAST_LANE"
    );
    assert_eq!(
        recommend_profile(NatClass::HardSym, NatClass::HardSym).name,
        "HARDSYM"
    );
    assert_eq!(
        recommend_profile(NatClass::EasySym, NatClass::EasySym).name,
        "EASY_SYM_DUAL"
    );
    assert_eq!(
        recommend_profile(NatClass::Cone, NatClass::Unknown).name,
        "AGGRESSIVE"
    );

    use super::engine::escalate_profile_for_round;
    assert_eq!(
        escalate_profile_for_round(&crate::punch_profile::PUNCH_DEFAULT).name,
        "AGGRESSIVE"
    );
    assert_eq!(
        escalate_profile_for_round(&crate::punch_profile::PUNCH_AGGRESSIVE).name,
        "HARDSYM"
    );
    assert_eq!(
        escalate_profile_for_round(&crate::punch_profile::PUNCH_HARD_SYM).name,
        "HARDSYM"
    );
}

#[test]
fn effective_max_cycles_uses_probe_when_available() {
    use crate::punch_profile::{effective_max_cycles, PUNCH_DEFAULT};
    assert_eq!(
        effective_max_cycles(&PUNCH_DEFAULT, None),
        PUNCH_DEFAULT.fallback_cycles
    );
    assert_eq!(effective_max_cycles(&PUNCH_DEFAULT, Some((false, 5))), 5);
    // 对称场：max(2, min(reachable, maxSymCycles))
    assert_eq!(effective_max_cycles(&PUNCH_DEFAULT, Some((true, 1))), 2);
}

// ---- 能力判定 ----

#[test]
fn host_caps_respect_legacy_rooms() {
    use super::engine::host_supports_cap;
    let legacy = json!({"hostProtocolVersion": 0, "hostCapabilities": ["punchAuthV1"]});
    assert!(!host_supports_cap(Some(&legacy), "punchAuthV1"));
    let modern = json!({"hostProtocolVersion": 7, "hostCapabilities": ["punchAuthV1"]});
    assert!(host_supports_cap(Some(&modern), "punchAuthV1"));
    assert!(!host_supports_cap(Some(&modern), "stdTurnV1"));
    let empty_caps = json!({"hostProtocolVersion": 7, "hostCapabilities": []});
    assert!(!host_supports_cap(Some(&empty_caps), "punchAuthV1"));
}

// ---- 地址族过滤与本机地址 ----

#[test]
fn address_family_filter_drops_loopback_and_ipv6_without_gua() {
    let (engine, _) = guest_engine();
    assert_eq!(
        engine.filter_address_family_for_test("127.0.0.1", 25565),
        ""
    );
    assert_eq!(engine.filter_address_family_for_test("0.0.0.0", 1), "");
    assert_eq!(engine.filter_address_family_for_test("localhost", 1), "");
    assert_eq!(
        engine.filter_address_family_for_test("2001:db8::1", 25565),
        ""
    );
    // 公网 IPv4 放行
    assert_eq!(
        engine.filter_address_family_for_test("203.0.113.7", 25565),
        "203.0.113.7"
    );
    assert_eq!(engine.filter_address_family_for_test("", 0), "");
}

#[test]
fn local_ip_score_prefers_rfc1918() {
    use super::engine::local_ip_score;
    assert_eq!(local_ip_score("192.168.1.10"), 40);
    assert_eq!(local_ip_score("10.1.2.3"), 40);
    assert_eq!(local_ip_score("172.16.5.5"), 40);
    assert_eq!(local_ip_score("172.32.5.5"), 10);
    assert_eq!(local_ip_score("100.64.1.1"), 20);
    assert_eq!(local_ip_score("26.1.2.3"), 20);
    // VBox Host-Only 垫底
    assert_eq!(local_ip_score("192.168.56.5"), -60);
}

#[test]
fn same_lan_requires_three_matching_octets() {
    use super::engine::is_same_lan;
    assert!(!is_same_lan(""));
    assert!(!is_same_lan("not-an-ip"));
    for local in super::engine::local_ipv4_candidates() {
        let prefix = local.rsplit_once('.').map(|(prefix, _)| prefix).unwrap();
        assert!(
            super::engine::is_same_lan_among(
                &format!("{prefix}.254"),
                std::slice::from_ref(&local),
            ),
            "任一本机网段都应命中: {local}"
        );
    }
    assert!(super::engine::is_same_lan_among(
        "192.168.31.26",
        &["10.0.0.2".to_owned(), "192.168.31.26".to_owned()],
    ));
}

// ---- 快照字段 ----

#[test]
fn conn_state_carries_all_go_fields() {
    let (engine, sink) = guest_engine();
    engine.st().guest.retry_round = 2;
    engine.st().guest.prediction_off = 7;
    engine.notify_state(Phase::Prelay, ConnStatus::Success, "127.0.0.1:51234", "");
    let states = sink.states();
    let last = states.last().unwrap();
    let value = serde_json::to_value(last).unwrap();
    for key in ["phase", "status", "address", "detail"] {
        assert!(value.get(key).is_some(), "缺字段 {key}");
    }
    // nat / progress 是可选字段（Go 侧 nil 时不出现）
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.phase, "prelay");
    assert_eq!(snapshot.status, ConnStatus::Success);
    assert_eq!(snapshot.address, "127.0.0.1:51234");
}

#[test]
fn snapshot_returns_idle_when_no_connection() {
    let sink = Sink::new();
    let engine = Engine::new(sink, quiet_knobs());
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.phase, "");
    assert_eq!(snapshot.status, ConnStatus::Idle);
    assert!(snapshot.address.is_empty());
}

// ---- 房主 punch_info 登记 ----

#[test]
fn host_punch_info_registers_mapping_and_nat() {
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal(
        "punch_info",
        "peer-a",
        json!({
            "joinerMappedIp": "203.0.113.9",
            "joinerMappedPort": 40000,
            "joinerSymmetric": true,
            "joinerMappedPortDelta": 300,
        }),
    );
    let peer = engine.peer_of_for_test("peer-a").expect("peer 应在册");
    let peer = peer.lock().unwrap();
    assert_eq!(
        peer.mapped.as_ref().map(|m| m.ip.as_str()),
        Some("203.0.113.9")
    );
    assert_eq!(peer.mapped.as_ref().map(|m| m.port), Some(40000));
    assert!(peer.joiner_sym);
    // delta >= 100 → HARD_SYM
    assert_eq!(peer.nat_class, crate::punch::NatClass::HardSym);
}

#[test]
fn host_trickle_cap_is_advertised_and_parsed() {
    // 本端能力表必须含 hostTrickleV1，否则房客永远不会带上 caps。
    let services = crate::service::ServiceState::new().session_services();
    assert!(
        services
            .capabilities
            .iter()
            .any(|cap| cap == crate::relay::trickle::CAP_HOST_TRICKLE_V1),
        "capabilities 必须包含 hostTrickleV1"
    );
    // 房客发来的 caps 里带 hostTrickleV1 时能被识别
    assert!(crate::relay::trickle::supports("relayMuxV1,hostTrickleV1"));
    assert!(!crate::relay::trickle::supports("relayMuxV1"));
}

#[test]
fn host_punch_info_with_caps_keeps_peer_registered() {
    // 带 caps 的 punch_info 不能影响既有的映射登记与 NAT 判定
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1", "hostTrickleV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal(
        "punch_info",
        "peer-a",
        json!({
            "joinerMappedIp": "203.0.113.9",
            "joinerMappedPort": 40000,
            "caps": "hostTrickleV1",
        }),
    );
    let peer = engine.peer_of_for_test("peer-a").expect("peer 应在册");
    let peer = peer.lock().unwrap();
    assert_eq!(peer.mapped.as_ref().map(|m| m.port), Some(40000));
}

#[test]
fn host_punch_info_easy_sym_when_small_delta() {
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal(
        "punch_info",
        "peer-a",
        json!({
            "joinerMappedIp": "203.0.113.9",
            "joinerMappedPort": 40000,
            "joinerSymmetric": true,
            "joinerMappedPortDelta": 12,
        }),
    );
    let peer = engine.peer_of_for_test("peer-a").expect("peer 应在册");
    assert_eq!(
        peer.lock().unwrap().nat_class,
        crate::punch::NatClass::EasySym
    );
}

#[test]
fn host_punch_info_drops_loopback_candidate() {
    let (engine, _) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal(
        "punch_info",
        "peer-a",
        json!({"joinerMappedIp": "127.0.0.1", "joinerMappedPort": 40000}),
    );
    let peer = engine.peer_of_for_test("peer-a").expect("peer 应在册");
    assert!(peer.lock().unwrap().mapped.is_none());
}

// ---- 房主 relay_request 门控 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_relay_request_declines_when_disabled() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = host_engine();
    *sink.relay_enabled.lock().unwrap() = false;
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.host_on_relay_request("peer-a", &json!({})).await;
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, msg)| msg.contains("relay disabled")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_relay_request_declines_without_candidates() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = host_engine();
    engine.host_on_join_request(
        "peer-a",
        &json!({"clientCapabilities": ["relayMuxV1"], "clientProtocolVersion": 7}),
    );
    engine.on_signal(
        "punch_info",
        "peer-a",
        json!({"joinerMappedIp": "203.0.113.9", "joinerMappedPort": 40000}),
    );
    // 只有一个房客（请求者本人）→ 房内无候选
    engine.host_on_relay_request("peer-a", &json!({})).await;
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, msg)| msg.contains("no in-room relay candidates")));
}

// ---- 房客 relay_notify 迟到 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guest_ignores_late_relay_notify() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    engine
        .guest_on_relay_notify(
            "host",
            &json!({"relayIp": "203.0.113.9", "relayPort": 40000}),
        )
        .await;
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, msg)| msg.contains("late relay_notify")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guest_ignores_late_relay_declined() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    engine.guest_on_relay_declined().await;
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, msg)| msg.contains("late relay_declined")));
    // 未在途时不得改状态
    assert!(!engine.st().r_done);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guest_rejects_foreign_relay_notify_source() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    let before = sink.logs.lock().unwrap().len();
    engine
        .guest_on_relay_notify("peer-x", &json!({"relayIp": "203.0.113.9", "relayPort": 1}))
        .await;
    assert_eq!(sink.logs.lock().unwrap().len(), before);
}

// ---- 中继开关 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn use_player_relay_rejects_when_disabled_or_host() {
    let _guard = crate::loopback_test_lock().await;
    let (host, _) = host_engine();
    assert!(host.use_player_relay().await.is_err());

    let (guest, sink) = guest_engine();
    *sink.relay_enabled.lock().unwrap() = false;
    let error = guest.use_player_relay().await.unwrap_err();
    assert!(error.contains("disabled"));
}

// ---- 自动中继导演 ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn director_arms_only_for_guest() {
    let _guard = crate::loopback_test_lock().await;
    let (host, _) = host_engine();
    host.start_auto_relay_director();
    assert!(host.director_for_test().is_none(), "房主不挂导演");

    let (guest, _) = guest_engine();
    guest.start_auto_relay_director();
    assert!(guest.director_for_test().is_some());
    guest.stop_auto_relay_all();
    assert!(guest.director_for_test().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn director_not_armed_for_happy_link() {
    let _guard = crate::loopback_test_lock().await;
    let sink = Sink::new();
    let engine = Engine::new(sink, quiet_knobs());
    engine.bind_session(SessionBinding::happy_link_guest("HL1234", "tok", "peer-h"));
    engine.start_auto_relay_director();
    assert!(engine.director_for_test().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_without_relay_paths_reports_terminal() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();
    // 自动模式已在位、两条道都试过 → 无 offer 时落终局
    engine.st().auto_relay_mode = true;
    engine.start_auto_relay_director();
    if let Some(director) = engine.director_for_test() {
        director.mark_turn_fired();
        director.mark_player_fired();
    }
    engine
        .auto_relay_failover_or_end("voxlink.relay.failed", "boom")
        .await;
    assert_eq!(sink.terminal.load(SeqCst), 1);
    assert!(sink.failures().iter().any(|detail| detail == "boom"));
    assert!(!engine.st().auto_relay_mode);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failover_clears_retry_cancelled_before_revive() {
    let _guard = crate::loopback_test_lock().await;
    let (engine, _sink) = guest_engine();
    engine.st().auto_relay_mode = true;
    engine.st().guest.retry_cancelled = true;
    engine.st().punch.p2p_done = true;
    engine.st().guest.last_offer = Some(json!({"hostPort": 25565}));
    engine.start_auto_relay_director();
    if let Some(director) = engine.director_for_test() {
        director.mark_turn_fired();
        director.mark_player_fired();
    }
    engine
        .auto_relay_failover_or_end("voxlink.relay.failed_timeout", "")
        .await;
    // 复活前必须清掉取消位（CM:12894）
    assert!(!engine.st().guest.retry_cancelled);
}

// ---- 房客 mapped 处理 ----

#[test]
fn guest_mapped_stores_ports_and_drift() {
    let (engine, _) = guest_engine();
    engine.on_signal(
        "holepunch_mapped",
        "host",
        json!({
            "hostMappedIp": "203.0.113.9",
            "hostMappedPort": 40000,
            "hostMappedPortDelta": 3,
            "hostMappedPortRange": 50,
            "hostMappedPorts": [40000, 40001, 40002],
            "hostSymmetric": true,
        }),
    );
    let state = engine.st();
    assert_eq!(state.guest.mapped.as_ref().map(|m| m.port), Some(40000));
    assert_eq!(state.guest.mapped_delta, 3);
    assert_eq!(state.guest.host_port_range, 50);
    assert_eq!(state.guest.host_mapped_ports, vec![40000, 40001, 40002]);
    assert_eq!(state.guest.remote_nat, crate::punch::NatClass::HardSym);
}

#[test]
fn guest_mapped_ignores_loopback_host() {
    let (engine, _) = guest_engine();
    engine.on_signal(
        "holepunch_mapped",
        "host",
        json!({"hostMappedIp": "127.0.0.1", "hostMappedPort": 40000}),
    );
    assert!(engine.st().guest.mapped.is_none());
}

#[test]
fn guest_offer_records_offer_and_nat() {
    let (engine, _) = guest_engine();
    engine.on_signal(
        "holepunch_offer",
        "host",
        json!({
            "hostPort": 25565,
            "hostIp": "198.51.100.7",
            "hostLocalIp": "192.168.1.20",
            "hostMappedIp": "203.0.113.9",
            "hostMappedPort": 40000,
            "hostSymmetric": true,
            "hostEasySym": true,
        }),
    );
    let state = engine.st();
    assert_eq!(state.host_port, 25565);
    assert_eq!(state.host_ip, "198.51.100.7");
    assert_eq!(state.guest.host_local_ip, "192.168.1.20");
    assert_eq!(state.guest.remote_nat, crate::punch::NatClass::EasySym);
    assert!(state.guest.offer.is_some());
    assert!(state.guest.last_offer.is_some());
}

#[test]
fn duplicate_offer_is_rejected_while_cycle_active() {
    let (engine, sink) = guest_engine();
    let (_, ok) = engine.begin_guest_cycle();
    assert!(ok);
    engine.on_signal("holepunch_offer", "host", json!({"hostPort": 25565}));
    assert!(sink
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|(_, msg)| msg.contains("duplicate/late")));
}

// ---- 辅助扩展（供用例读内部状态；不改变生产行为） ----

impl Engine {
    fn arm_connection_timeout_for_test(
        &self,
        profile: &'static crate::punch_profile::PunchProfile,
        joiner_sym: bool,
        host_sym: bool,
        seconds: u64,
    ) {
        self.arm_connection_timeout_scaled(profile, joiner_sym, host_sym, seconds);
    }

    fn filter_address_family_for_test(&self, ip: &str, port: i32) -> String {
        self.filter_address_family(ip, port, "test")
    }

    fn peer_of_for_test(&self, id: &str) -> Option<Arc<Mutex<super::peer::HostPeer>>> {
        self.peer_of(id)
    }

    fn director_for_test(&self) -> Option<Arc<crate::relay::auto::AutoRelayDirector>> {
        self.director_handle()
    }
}

// ---- TCP SimOpen（tcp_punch.go 等价）----

/// SimOpen 测试拓扑能否在**本机**构造。
///
/// 生产语义是「同端口、不同 IP」两端同时打洞（ModSync/TCP 直连路径）。
/// 同机复现需要第二个环回地址：Windows 的 lo 是 /8（127.0.0.2 可用）；
/// Linux 的 loopback 路由/绑定规则不允许同机做「同端口不同 IP」的 connect
/// （实测 connect 阶段的源端口冲突被内核拒绝），该拓扑在 Linux CI 上构造不出来。
/// 生产环境是不同机器，不受单机环回限制。
#[cfg(windows)]
fn simopen_topology_available() -> bool {
    std::net::TcpListener::bind(("127.0.0.2", 0)).is_ok()
}

#[cfg(not(windows))]
fn simopen_topology_available() -> bool {
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tcp_simopen_both_sides_bind_same_port_and_meet() {
    let _lock = crate::loopback_test_lock().await;
    // 远端绑定 127.0.0.2，本端绑定 127.0.0.1，避免同机同端口冲突。
    if !simopen_topology_available() {
        eprintln!("跳过：本网卡配置不支持「同端口不同 IP」的环回拓扑（Linux 常见）");
        return;
    }
    let remote = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = remote.local_addr().unwrap().port();
    let accept = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), remote.accept())
            .await
            .expect("远端监听应收到连接")
            .unwrap()
            .0
    });
    let local = tokio::time::timeout(
        Duration::from_secs(5),
        super::engine::tcp_punch_connect_from(
            "127.0.0.2",
            "127.0.0.1".parse().unwrap(),
            port as i32,
            3,
            || false,
        ),
    )
    .await
    .expect("SimOpen 不应卡住");
    assert!(local.is_some(), "本端应连通");
    assert!(accept.await.is_ok(), "远端必须 accept 成功");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_simopen_keeps_listener_ready_while_connect_retries() {
    let _lock = crate::loopback_test_lock().await;
    if !simopen_topology_available() {
        eprintln!("跳过：本网卡配置不支持「同端口不同 IP」的环回拓扑（Linux 常见）");
        return;
    }
    let remote = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let port = remote.local_addr().unwrap().port();
    let accept = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), remote.accept())
            .await
            .expect("远端监听应收到连接")
            .unwrap()
            .0
    });
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        super::engine::tcp_punch_connect_from(
            "127.0.0.2",
            "127.0.0.1".parse().unwrap(),
            port as i32,
            1,
            || false,
        ),
    )
    .await
    .expect("SimOpen 不应等待 connect 窗口耗尽");
    assert!(client.is_some(), "监听侧应收到 SimOpen 连接");
    assert!(accept.await.is_ok(), "监听不能早退");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_punch_connect_rejects_bad_port() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    assert!(tcp_punch_connect("127.0.0.1", 0, 1, || false)
        .await
        .is_none());
    assert!(tcp_punch_connect("", 25565, 1, || false).await.is_none());
    assert!(tcp_punch_connect("127.0.0.1", 70000, 1, || false)
        .await
        .is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_punch_connect_aborts_when_won() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let started = std::time::Instant::now();
    let got = tcp_punch_connect("127.0.0.1", 1, 5, || true).await;
    assert!(got.is_none());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "won 后应立即放弃"
    );
}

// ---- TCP 直连泵半关闭 ----

/// TCP 直连泵半关闭回归：泵两端不得与测试共用 socket。
/// 拓扑：app_client ↔ L1 ↔ pump ↔ L2 ↔ app_server。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_pair_keeps_reverse_direction_after_forward_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;

    let left = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let right = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_client = tokio::net::TcpStream::connect(left.local_addr().unwrap())
        .await
        .unwrap();
    let mut app_server = tokio::net::TcpStream::connect(right.local_addr().unwrap())
        .await
        .unwrap();
    let (pump_left, _) = left.accept().await.unwrap();
    let (pump_right, _) = right.accept().await.unwrap();

    let pump = tokio::spawn(super::engine::pump_tcp_pair(
        Arc::new(pump_left),
        Arc::new(pump_right),
    ));

    let (mut client_read, mut client_write) = app_client.into_split();
    // 4MB 必须边写边读：全量 write_all 会塞满内核缓冲而死锁
    let request = vec![0x5a_u8; 4 * 1024 * 1024];
    let writer = tokio::spawn({
        let request = request.clone();
        async move {
            client_write.write_all(&request).await.unwrap();
            client_write.shutdown().await.unwrap();
        }
    });
    let mut received = vec![0_u8; request.len()];
    app_server.read_exact(&mut received).await.unwrap();
    assert_eq!(received, request, "4MB 分批写入必须完整到达");
    writer.await.unwrap();

    // 反向半关闭：客户端已 shutdown 写方向，服务端仍必须能把响应送回去
    app_server.write_all(b"response").await.unwrap();
    app_server.shutdown().await.unwrap();
    let mut buf = [0_u8; 8];
    tokio::time::timeout(Duration::from_secs(5), client_read.read_exact(&mut buf))
        .await
        .expect("半关闭后反向数据必须送达")
        .unwrap();
    assert_eq!(&buf, b"response");

    tokio::time::timeout(Duration::from_secs(5), pump)
        .await
        .expect("双向泵必须结束")
        .unwrap();
}

// ---- IPv6 连通性（ipv6_direct.go 等价）----

#[test]
fn ipv6_candidates_exclude_loopback_and_link_local() {
    for ip in super::engine::local_ipv6_candidates() {
        let text = ip.to_ascii_lowercase();
        assert_ne!(text, "::1", "不得含回环");
        assert!(!text.starts_with("fe80"), "不得含链路本地");
    }
}

#[test]
fn usable_ipv6_requires_non_ula_global_address() {
    // 本机没有 GUA 时必须为 false（ULA fc/fd 不算）
    let candidates = super::engine::local_ipv6_candidates();
    let has_gua = candidates.iter().any(|ip| {
        let t = ip.to_ascii_lowercase();
        !t.starts_with("fc") && !t.starts_with("fd")
    });
    assert_eq!(super::engine::has_usable_ipv6_address(), has_gua);
}

// ---- 跨房中继（relay_global.go v3 等价）----

#[test]
fn parse_ip_port_accepts_literals() {
    assert!(super::engine::parse_ip_port("1.2.3.4", 25565).is_some());
    assert!(super::engine::parse_ip_port("2001:db8::1", 443).is_some());
    assert!(super::engine::parse_ip_port("[2001:db8::1]", 443).is_some());
    assert!(super::engine::parse_ip_port("", 25565).is_none());
    assert!(super::engine::parse_ip_port("1.2.3.4", 0).is_none());
    assert!(super::engine::parse_ip_port("1.2.3.4", 70000).is_none());
    assert!(super::engine::parse_ip_port("not-an-ip", 80).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_room_relay_declines_when_relay_disabled() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let sink = Sink::new();
    *sink.relay_enabled.lock().unwrap() = false;
    let engine = Engine::with_io(sink.clone());
    engine.bind_session(SessionBinding::guest("ABC234", "tok", "cid-1"));
    engine
        .guest_cross_room_relay_setup(&json!({
            "crossRoom": true,
            "replyHostId": "host-ABCDEF",
            "hostIp": "1.2.3.4",
            "hostPort": 25565,
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
            "targetClientId": "peer-9",
        }))
        .await;
    let logs = sink.logs.lock().unwrap().clone();
    assert!(
        logs.iter().any(|(_, msg)| msg.contains("relay disabled")),
        "中继关闭时必须走婉拒分支"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_room_relay_declines_on_bad_addresses() {
    #[allow(clippy::await_holding_lock)]
    let _serial = crate::loopback_test_lock().await;
    let sink = Sink::new();
    let engine = Engine::with_io(sink.clone());
    engine.bind_session(SessionBinding::guest("ABC234", "tok", "cid-1"));
    engine
        .guest_cross_room_relay_setup(&json!({
            "crossRoom": true,
            "replyHostId": "host-ABCDEF",
            "hostIp": "",
            "hostPort": 0,
            "targetIp": "5.6.7.8",
            "targetPort": 25565,
        }))
        .await;
    let logs = sink.logs.lock().unwrap().clone();
    assert!(
        logs.iter()
            .any(|(_, msg)| msg.contains("host address invalid")),
        "地址非法必须婉拒并留痕"
    );
}

#[test]
fn standby_relay_request_dispatches_single_candidate() {
    // 热备请求只派一人；正式请求才三人并行（对齐模组端 dispatchRelaySetup）
    assert_eq!(super::engine::relay_dispatch_fanout(true), 1);
    assert_eq!(super::engine::relay_dispatch_fanout(false), 3);
}

#[test]
fn host_dispatcher_gate_follows_engine_peer_table() {
    // 分发器与引擎按生产同款接线：在册判据取引擎房客表
    let (engine, _sink) = host_engine();
    let dispatcher = crate::session::SignalDispatcher::new(crate::session::Role::Host, 0);
    crate::session::wire_dispatcher_to_engine(&dispatcher, &engine);
    let punch_infos = Arc::new(AtomicUsize::new(0));
    let counter = punch_infos.clone();
    let conn_engine = engine.clone();
    dispatcher.set_handlers(crate::session::SignalHandlers {
        event: Some(Arc::new(move |message: &crate::session::SignalMessage| {
            if message.signal_type == "punch_info" {
                counter.fetch_add(1, SeqCst);
            }
        })),
        conn: Some(Arc::new(move |message| {
            conn_engine.on_signal(&message.signal_type, &message.from, message.data.clone());
        })),
        ..Default::default()
    });
    let signal = |signal_type: &str, from: &str, timestamp: i64| crate::session::SignalMessage {
        signal_type: signal_type.to_owned(),
        from: from.to_owned(),
        data: json!({"joinerMappedIp": "203.0.113.9", "joinerMappedPort": 40000}),
        timestamp,
    };

    // 未入册：拦在分发器
    assert!(!dispatcher.dispatch_message(signal("punch_info", "peer-a", 1)));
    assert_eq!(punch_infos.load(SeqCst), 0);

    // join_request 是唯一放行的陌生来源，引擎据此登记房客
    assert!(dispatcher.dispatch_message(signal("join_request", "peer-a", 2)));
    assert!(dispatcher.dispatch_message(signal("punch_info", "peer-a", 3)));
    assert_eq!(punch_infos.load(SeqCst), 1);
    let peer = engine.peer_of_for_test("peer-a").expect("peer 应在册");
    assert_eq!(
        peer.lock()
            .unwrap()
            .mapped
            .as_ref()
            .map(|mapped| mapped.port),
        Some(40000),
        "引擎必须真的收到房客映射"
    );
}

// ---- 直连 TCP 桥（guest_connect_via_bridge）：对齐模组 TCP 桥行为 ----

/// 直连桥必须把本地 MC 的登录连接首包补发给房主 TCP 桥，并把房主回包送回 MC；
/// 且不能因为状态 ping（本地应答）或池化的房主连接陈旧而丢掉登录会话。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_tcp_bridge_forwards_login_after_local_status_ping() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn login_handshake() -> Vec<u8> {
        let mut hs = vec![0x10, 0x00, 0xfe, 0x05, 9];
        hs.extend_from_slice(b"127.0.0.1");
        hs.extend_from_slice(&25565u16.to_be_bytes());
        hs.push(2);
        hs
    }

    let _serial = crate::loopback_test_lock().await;
    let (engine, sink) = guest_engine();

    // 假房主 TCP 桥（等价模组 acceptHostConnections：每个 TCP 连接直通 MC）
    let host = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host_addr = host.local_addr().unwrap();
    let host_task = tokio::spawn(async move {
        let mut handled = 0usize;
        while handled < 2 {
            let Ok((mut conn, _)) = host.accept().await else {
                return;
            };
            handled += 1;
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                let mut seen = Vec::new();
                loop {
                    // 模拟 MC 握手闲置超时：房主 TCP 桥 accept 后直连本地 MC，
                    // 太久的空连接会被 MC 侧掐掉。
                    let read = if seen.is_empty() {
                        match tokio::time::timeout(Duration::from_millis(120), conn.read(&mut buf))
                            .await
                        {
                            Ok(result) => result,
                            Err(_) => return,
                        }
                    } else {
                        conn.read(&mut buf).await
                    };
                    match read {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            seen.extend_from_slice(&buf[..n]);
                            // 收到完整登录握手 + LOGIN 标记后回一句
                            if seen.windows(5).any(|w| w == b"LOGIN") {
                                let _ = conn.write_all(b"WELCOME").await;
                                let _ = conn.flush().await;
                                seen.clear();
                            }
                        }
                    }
                }
            });
        }
    });

    engine
        .guest_connect_via_bridge("127.0.0.1", host_addr.port() as i32)
        .await;
    let address = sink
        .states()
        .into_iter()
        .rev()
        .find_map(|state| {
            if state.status == ConnStatus::Success && state.address.starts_with("127.0.0.1:") {
                Some(state.address)
            } else {
                None
            }
        })
        .expect("直连桥必须上报本地地址");

    // 1) 列表 ping（本地应答，不消耗房主连接）
    let mut ping = TcpStream::connect(&address).await.unwrap();
    let mut hs_status = vec![0x10, 0x00, 0xfe, 0x05, 9];
    hs_status.extend_from_slice(b"127.0.0.1");
    hs_status.extend_from_slice(&host_addr.port().to_be_bytes());
    hs_status.push(1);
    ping.write_all(&hs_status).await.unwrap();
    ping.write_all(&[0x01, 0x00]).await.unwrap();
    ping.flush().await.unwrap();
    let mut resp = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(3), ping.read(&mut resp))
        .await
        .expect("本地 status ping 必须及时应答")
        .unwrap();
    assert!(n > 0, "status ping 应有应答");
    drop(ping);

    // 模拟玩家在服务器列表停留一会儿才点「加入」：旧的池化房主连接此时已被闲置超时掐死，
    // 直连桥必须为登录会话现拨一条新房主连接，而不是拿死连接硬灌。
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 2) 真正的登录连接：首包必须送到房主，房主回包必须回到 MC
    let mut login = TcpStream::connect(&address).await.unwrap();
    login.write_all(&login_handshake()).await.unwrap();
    login.write_all(b"LOGIN").await.unwrap();
    login.flush().await.unwrap();
    let mut got = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(3), login.read(&mut got))
        .await
        .expect("登录连接必须收到房主回包")
        .unwrap();
    assert_eq!(&got[..n], b"WELCOME", "登录回包必须原样送到本地 MC");
    drop(login);

    engine.teardown();
    host_task.abort();
}
