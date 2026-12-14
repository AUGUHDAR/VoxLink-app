//! udp_path.rs — 传输层"路径"抽象与双路径平滑切换（make-before-break）。
//!
//! 对齐 Go `udp_path.go`（对应模组 network/UdpPath.java 与
//! ReliableUdpTransport.java 的切换段）：同一会话下 primary/secondary 两条路径
//! 并存，双路径收包喂同一个序号空间（重复包由 nextExpectedSeq 天然去重），发送
//! 永远走 primary，promote 后 10s 宽限期内新旧双发，切换瞬间在途包零丢失。
//!
//! Go 侧 sendFrame→sendOnPrimary、recvLoop 主路径 rx 记账、Close 关次路径 socket
//! 三处"接线"在 Rust 运行时里直接落地（udp_path.go 注释中的 R3/R4/R5/R6）。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::net::UdpSocket;

use super::rudp_conn::{now_ms, udp_send_to, DoneSignal, LogFn, PathCodec, RudpConn, RudpError};
use crate::protocol::rudp::{
    encode_path_probe, RUDP_MAX_PAYLOAD, RUDP_TURN_MAX_CHUNK, RUDP_TYPE_ACK, RUDP_TYPE_DATA,
    RUDP_TYPE_KEEPALIVE, RUDP_TYPE_PATH_PROBE, RUDP_TYPE_PATH_PROBE_ACK, RUDP_TYPE_PUNCH,
    RUDP_TYPE_PUNCH_ACK,
};

pub const RUDP_SWITCH_GRACE_MS: i64 = 10_000;
pub const RUDP_PATH_PROBE_INTERVAL: Duration = Duration::from_millis(500);
pub const RUDP_PROMOTE_STREAK: i32 = 6;
pub const RUDP_FAST_STREAK: i32 = 3;
pub const RUDP_ALIVE_WINDOW_MS: i64 = 2_000;
pub const RUDP_STANDBY_MS: i64 = 20_000;
pub const RUDP_STANDBY_DEAD_MS: i64 = 3_000;
pub const RUDP_STANDBY_GRACE_MS: i64 = 10_000;
pub const RUDP_SEND_WINDOW_MS: i64 = 5_000;
pub const RUDP_MAX_ROLLBACK: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandbyAction {
    None,
    Rollback,
    Release,
}

pub fn path_alive(evidence_ms: i64, now: i64) -> bool {
    evidence_ms > 0 && now - evidence_ms < RUDP_ALIVE_WINDOW_MS
}

pub fn next_streak(prev: i32, evidence_ms: i64, now: i64) -> i32 {
    if path_alive(evidence_ms, now) {
        prev + 1
    } else {
        0
    }
}

pub fn promote_ready(probe_streak: i32, fast_streak: i32) -> bool {
    probe_streak >= RUDP_PROMOTE_STREAK || fast_streak >= RUDP_FAST_STREAK
}

pub fn can_retry_switch(rollbacks: i32) -> bool {
    rollbacks < RUDP_MAX_ROLLBACK
}

pub fn standby_action(
    promote_ms: i64,
    now: i64,
    primary_last_rx_ms: i64,
    primary_last_data_rx_ms: i64,
    primary_last_probe_rx_ms: i64,
    last_send_ms: i64,
    old_data_rx_ms: i64,
) -> StandbyAction {
    let silent = if primary_last_rx_ms == 0 {
        now - promote_ms
    } else {
        now - primary_last_rx_ms
    };
    let sending = last_send_ms > 0 && now - last_send_ms < RUDP_SEND_WINDOW_MS;
    let probe_only =
        primary_last_probe_rx_ms > 0 && now - primary_last_probe_rx_ms < RUDP_STANDBY_DEAD_MS;
    if silent >= RUDP_STANDBY_DEAD_MS && sending && !probe_only {
        return StandbyAction::Rollback;
    }
    if now - promote_ms > RUDP_STANDBY_GRACE_MS
        && old_data_rx_ms > promote_ms + RUDP_STANDBY_GRACE_MS
    {
        return StandbyAction::Rollback;
    }
    if now - promote_ms >= RUDP_STANDBY_MS {
        // 健活口径必须含 keepalive/探活应答：判据是"近期任何帧都没收到"才算不健康。
        // 只看数据帧的话，纯空闲链路（只有保活帧）会被误判成不健康 →
        // 一路回退重试、TURN 永远释放不掉。
        // 窗口用 RUDP_ALIVE_WINDOW_MS(2s)：Java PathSwitchPolicy 这里用的是
        // ALIVE_WINDOW_MS，原实现误用死链窗口(3s)，导致 2~3s 内有过帧的链路被判"活",
        // TURN 释放窗口比模组端更宽松。
        let alive = |ts: i64| ts > 0 && now - ts < RUDP_ALIVE_WINDOW_MS;
        let healthy = alive(primary_last_rx_ms) || alive(primary_last_data_rx_ms);
        return if healthy {
            StandbyAction::Release
        } else {
            StandbyAction::Rollback
        };
    }
    StandbyAction::None
}

/// 次路径 socket 的读超时（模组 sock.setSoTimeout(100)）。
pub const RUDP_SECONDARY_READ_TIMEOUT: Duration = Duration::from_millis(100);
/// recvPathLoop 的读缓冲（模组 new byte[1454]）。
pub const RUDP_PATH_READ_BUF_SIZE: usize = 1454;

// ---- 单条路径 ----

/// 对应 UdpPath.java：一对 (socket, 对端地址) + 可选包封编解码器，
/// 加收包健康观测计数（BackgroundPunchMonitor 判"能否升级为主路径"的依据）。
pub struct UdpPath {
    pub(crate) sock: RwLock<Option<Arc<UdpSocket>>>,
    pub(crate) remote: Mutex<Option<SocketAddr>>,
    pub(crate) codec: Option<Arc<dyn PathCodec>>,
    rx_count: AtomicI64,
    last_rx_ms: AtomicI64,
    last_data_rx_ms: AtomicI64,
    last_probe_ack_ms: AtomicI64,
    last_probe_sent_ms: AtomicI64,
    last_probe_req_ms: AtomicI64,
    probe_nonce: AtomicI64,
    probe_nonce_prev: AtomicI64,
    probe_seq: AtomicI64,
    probe_ack_count: AtomicI64,
}

impl UdpPath {
    pub fn new(
        sock: Option<Arc<UdpSocket>>,
        remote: Option<SocketAddr>,
        codec: Option<Arc<dyn PathCodec>>,
    ) -> Arc<UdpPath> {
        Arc::new(UdpPath {
            sock: RwLock::new(sock),
            remote: Mutex::new(remote),
            codec,
            rx_count: AtomicI64::new(0),
            last_rx_ms: AtomicI64::new(0),
            last_data_rx_ms: AtomicI64::new(0),
            last_probe_ack_ms: AtomicI64::new(0),
            last_probe_sent_ms: AtomicI64::new(0),
            last_probe_req_ms: AtomicI64::new(0),
            probe_nonce: AtomicI64::new(0),
            probe_nonce_prev: AtomicI64::new(0),
            probe_seq: AtomicI64::new(0),
            probe_ack_count: AtomicI64::new(0),
        })
    }

    /// encode：无 codec 原样返回（rudp 帧裸跑）。
    pub fn encode(&self, frame: &[u8]) -> Vec<u8> {
        match &self.codec {
            Some(codec) => codec.encode(frame),
            None => frame.to_vec(),
        }
    }

    /// decode：底层 UDP 包 → rudp 帧；不属于本路径协议的包返回 None。
    /// Java 无 codec 分支是 `len > 0 ? packet : null`（空包视为无效）。
    pub fn decode(&self, packet: &[u8]) -> Option<Vec<u8>> {
        match &self.codec {
            None => {
                if packet.is_empty() {
                    None
                } else {
                    Some(packet.to_vec())
                }
            }
            Some(codec) => codec.decode(packet),
        }
    }

    /// send：encode 后单次发送到本路径当前对端地址（不套三次重试语义）。
    pub fn send(&self, frame: &[u8]) -> Result<(), RudpError> {
        let out = self.encode(frame);
        let Some(sock) = self.sock.read().unwrap().clone() else {
            return Err(RudpError::NoSocket);
        };
        let Some(addr) = *self.remote.lock().unwrap() else {
            return Err(RudpError::NoRemote);
        };
        sock.try_send_to(&out, addr)
            .map_err(|err| RudpError::Io(err.to_string()))?;
        Ok(())
    }

    /// 按当前主路径取发送分块上限（TURN 包封给信封让字节）。
    pub fn max_send_chunk(&self) -> usize {
        if self.codec.is_some() {
            RUDP_TURN_MAX_CHUNK
        } else {
            RUDP_MAX_PAYLOAD
        }
    }

    /// 记一次"有效收包"。模组只在四类帧上记账（DATA/ACK/KEEPALIVE/PUNCH 类）；
    /// FEC_XOR/RESTART/VOICE 不能证明"这条路径对端活着"，照抄模组不记。
    pub fn note_rx(&self, frame: &[u8]) {
        if frame.len() < 3 || frame[0] != 0x56 || frame[1] != 0x4C {
            return;
        }
        match frame[2] {
            RUDP_TYPE_DATA | RUDP_TYPE_ACK | RUDP_TYPE_KEEPALIVE | RUDP_TYPE_PUNCH
            | RUDP_TYPE_PUNCH_ACK => {
                self.rx_count.fetch_add(1, SeqCst);
                self.last_rx_ms.store(now_ms(), SeqCst);
                if frame[2] == RUDP_TYPE_DATA || frame[2] == RUDP_TYPE_ACK {
                    self.last_data_rx_ms.store(now_ms(), SeqCst);
                }
            }
            _ => {}
        }
    }

    /// 累计有效收包数（0=从未）。
    pub fn rx_count(&self) -> i64 {
        self.rx_count.load(SeqCst)
    }

    /// 最近一次有效收包时刻（0=从未）。
    pub fn last_rx_ms(&self) -> i64 {
        self.last_rx_ms.load(SeqCst)
    }

    pub fn last_data_rx_ms(&self) -> i64 {
        self.last_data_rx_ms.load(SeqCst)
    }

    pub fn last_probe_ack_ms(&self) -> i64 {
        self.last_probe_ack_ms.load(SeqCst)
    }

    pub fn last_probe_req_ms(&self) -> i64 {
        self.last_probe_req_ms.load(SeqCst)
    }

    pub fn probe_nonce(&self) -> i64 {
        self.probe_nonce.load(SeqCst)
    }

    pub fn probe_nonce_prev(&self) -> i64 {
        self.probe_nonce_prev.load(SeqCst)
    }

    pub fn probe_ack_count(&self) -> i64 {
        self.probe_ack_count.load(SeqCst)
    }

    pub(crate) fn next_probe_nonce(&self) -> u64 {
        let nonce = self.probe_seq.fetch_add(1, SeqCst);
        self.probe_nonce_prev
            .store(self.probe_nonce.swap(nonce, SeqCst), SeqCst);
        self.last_probe_sent_ms.store(now_ms(), SeqCst);
        nonce as u64
    }

    pub(crate) fn record_probe_req(&self) {
        self.last_probe_req_ms.store(now_ms(), SeqCst);
    }

    pub(crate) fn record_probe_ack(&self, nonce: u64) -> bool {
        let nonce = nonce as i64;
        if nonce != self.probe_nonce() && nonce != self.probe_nonce_prev() {
            return false;
        }
        self.last_probe_ack_ms.store(now_ms(), SeqCst);
        self.probe_ack_count.fetch_add(1, SeqCst);
        true
    }

    /// 探活应答原路返回：裸路用来源地址，TURN 路走包封。
    pub(crate) fn send_probe_ack(&self, frame: &[u8], from: Option<SocketAddr>) -> bool {
        if self.codec.is_none() {
            if let Some(addr) = from {
                let Some(sock) = self.sock_slot() else {
                    return false;
                };
                return sock.try_send_to(frame, addr).is_ok();
            }
        }
        self.send(frame).is_ok()
    }

    pub(crate) fn probe_evidence_ms(&self) -> i64 {
        self.last_data_rx_ms().max(self.last_probe_ack_ms())
    }

    pub(crate) fn sock_slot(&self) -> Option<Arc<UdpSocket>> {
        self.sock.read().unwrap().clone()
    }

    /// 关闭并释放本路径 socket（其接收线程随关闭退出）。
    pub fn close_socket(&self) {
        *self.sock.write().unwrap() = None;
    }

    /// 是否与给定 socket 槽位同源（Go pri.conn == c.conn 的指针等价判断）。
    pub(crate) fn same_socket(&self, conn_sock: &RwLock<Option<Arc<UdpSocket>>>) -> bool {
        let path_sock = self.sock.read().unwrap().clone();
        let conn_sock = conn_sock.read().unwrap().clone();
        match (path_sock, conn_sock) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
            _ => false,
        }
    }

    pub(crate) fn remote_string(&self) -> String {
        match *self.remote.lock().unwrap() {
            Some(addr) => addr.to_string(),
            None => "<nil>".to_string(),
        }
    }
}

// ---- 会话的路径集 ----

pub(crate) struct PathSetInner {
    pub(crate) primary: Option<Arc<UdpPath>>,
    pub(crate) secondary: Option<Arc<UdpPath>>,
    pub(crate) recv_loop_done: Option<Arc<DoneSignal>>,
}

/// 会话的路径集（模组 primaryPath/secondaryPath/switchGraceUntilMs 三字段）。
pub struct RudpPathSet {
    pub(crate) inner: Mutex<PathSetInner>,
    pub(crate) grace_until_ms: AtomicI64,
    pub(crate) probe_gen: AtomicI64,
    pub(crate) logf: RwLock<Option<LogFn>>,
}

impl RudpPathSet {
    pub(crate) fn rlog(&self, level: &str, msg: &str) {
        if let Some(logf) = self.logf.read().unwrap().as_ref() {
            logf(level, &format!("[ReliableUdp] {}", msg));
        }
    }

    /// 关闭主路径 socket（模组 close() 关 this.socket 的等价出口）。
    pub(crate) fn primary_close_socket(&self) {
        if let Some(primary) = self.inner.lock().unwrap().primary.clone() {
            primary.close_socket();
        }
    }
}

fn path_codec_name(codec: &Option<Arc<dyn PathCodec>>) -> &'static str {
    if codec.is_some() {
        "turn"
    } else {
        "raw"
    }
}

fn remote_or_unknown(path: Option<&Arc<UdpPath>>) -> String {
    match path {
        None => "<nil>".to_string(),
        Some(p) => p.remote_string(),
    }
}

impl RudpConn {
    /// 取（必要时建）本会话的路径集。首建时 primary 直接采用会话现有的
    /// socket/remote/codec（模组 primaryPath = new UdpPath(socket, ...) 同构）。
    pub(crate) fn paths(&self) -> Arc<RudpPathSet> {
        self.paths_once
            .get_or_init(|| {
                let primary = UdpPath::new(self.sock_slot(), self.remote_addr(), self.codec_slot());
                Arc::new(RudpPathSet {
                    inner: Mutex::new(PathSetInner {
                        primary: Some(primary),
                        secondary: None,
                        recv_loop_done: None,
                    }),
                    grace_until_ms: AtomicI64::new(0),
                    probe_gen: AtomicI64::new(0),
                    logf: RwLock::new(None),
                })
            })
            .clone()
    }

    /// 主路径的当前发送目标（漂移后的真值）。
    pub fn primary_remote(&self) -> Option<SocketAddr> {
        self.remote_addr()
    }

    /// 把路径日志接到网络日志（不绑则静默）。
    pub fn bind_path_log(&self, logf: Option<LogFn>) {
        *self.paths().logf.write().unwrap() = logf;
    }

    /// 主路径 rx 记账入口（recvLoop R4 接线）。
    pub(crate) fn note_primary_rx(&self, frame: &[u8]) {
        let primary = self.paths().inner.lock().unwrap().primary.clone();
        if let Some(primary) = primary {
            primary.note_rx(frame);
        }
    }

    pub fn get_primary_path(&self) -> Option<Arc<UdpPath>> {
        self.paths().inner.lock().unwrap().primary.clone()
    }

    pub fn get_secondary_path(&self) -> Option<Arc<UdpPath>> {
        self.paths().inner.lock().unwrap().secondary.clone()
    }

    /// 次路径累计有效收包数（0=没有次路径）。
    pub fn get_secondary_rx_count(&self) -> i64 {
        self.get_secondary_path().map(|p| p.rx_count()).unwrap_or(0)
    }

    /// 次路径最近一次有效收包时刻（0=从未）。
    pub fn get_secondary_last_rx_ms(&self) -> i64 {
        self.get_secondary_path()
            .map(|p| p.last_rx_ms())
            .unwrap_or(0)
    }

    /// 挂载第二条路径作为切换候选，即刻启动其接收线程（双收）。
    /// 会话已关或已有次路径 → 直接返回（同模组的守卫）。
    pub fn add_secondary_path(
        self: &Arc<Self>,
        sock: Arc<UdpSocket>,
        addr: SocketAddr,
        codec: Option<Arc<dyn PathCodec>>,
    ) {
        let path_set = self.paths();
        let (path, done) = {
            let mut inner = path_set.inner.lock().unwrap();
            if self.closed.is_closed() || inner.secondary.is_some() {
                return;
            }
            let path = UdpPath::new(Some(sock), Some(addr), codec);
            let done = Arc::new(DoneSignal::new());
            inner.secondary = Some(path.clone());
            inner.recv_loop_done = Some(done.clone());
            path_set.rlog(
                "info",
                &format!(
                    "secondary path added: {} (codec={})",
                    addr,
                    path_codec_name(&path.codec)
                ),
            );
            (path, done)
        };
        // 即刻启动次路径接收线程
        let me = self.clone();
        self.spawn_tracked(async move {
            me.recv_path_loop(path, done).await;
        });
        self.start_path_probe(path_set.inner.lock().unwrap().secondary.clone());
    }

    /// 每 500ms 在次路径探活，promote/回退即换代停表。
    pub(crate) fn start_path_probe(self: &Arc<Self>, path: Option<Arc<UdpPath>>) {
        let Some(path) = path else {
            return;
        };
        let path_set = self.paths();
        let generation = path_set.probe_gen.fetch_add(1, SeqCst) + 1;
        let me = self.clone();
        self.spawn_tracked(async move {
            let mut ticker = tokio::time::interval(RUDP_PATH_PROBE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if me.closed.is_closed() || path_set.probe_gen.load(SeqCst) != generation {
                    return;
                }
                let current = path_set.inner.lock().unwrap().secondary.clone();
                if !current.is_some_and(|current| Arc::ptr_eq(&current, &path)) {
                    return;
                }
                let nonce = path.next_probe_nonce();
                let framed = me.sign_probe(RUDP_TYPE_PATH_PROBE, nonce);
                let _ = path.send(&framed);
            }
        });
    }

    fn sign_probe(&self, frame_type: u8, nonce: u64) -> Vec<u8> {
        let frame = encode_path_probe(frame_type, nonce);
        match self.armed_auth_key() {
            Some(key) => crate::protocol::punch_auth::append_trailer_4(&key, &frame),
            None => frame,
        }
    }

    /// 12/13 帧：MAC 已在调用方校验；12 原路回 13，13 记探活应答。
    pub(crate) fn handle_probe_frame(
        &self,
        path: &Arc<UdpPath>,
        raw: &[u8],
        from: Option<SocketAddr>,
    ) -> bool {
        let Some((frame_type, nonce)) = crate::protocol::rudp::decode_path_probe(raw) else {
            return false;
        };
        match frame_type {
            RUDP_TYPE_PATH_PROBE => {
                path.record_probe_req();
                let framed = self.sign_probe(RUDP_TYPE_PATH_PROBE_ACK, nonce);
                path.send_probe_ack(&framed, from);
            }
            RUDP_TYPE_PATH_PROBE_ACK => {
                path.record_probe_ack(nonce);
            }
            _ => {}
        }
        true
    }

    pub fn get_secondary_evidence_ms(&self) -> i64 {
        self.get_secondary_path()
            .map(|path| path.probe_evidence_ms())
            .unwrap_or(0)
    }

    pub fn get_secondary_last_data_rx_ms(&self) -> i64 {
        self.get_secondary_path()
            .map(|path| path.last_data_rx_ms())
            .unwrap_or(0)
    }

    pub fn get_primary_last_rx_ms(&self) -> i64 {
        self.get_primary_path()
            .map(|path| path.last_rx_ms())
            .unwrap_or(0)
    }

    pub fn get_primary_last_data_rx_ms(&self) -> i64 {
        self.get_primary_path()
            .map(|path| path.last_data_rx_ms())
            .unwrap_or(0)
    }

    pub fn get_primary_last_probe_rx_ms(&self) -> i64 {
        self.get_primary_path()
            .map(|path| path.last_probe_req_ms())
            .unwrap_or(0)
    }

    pub fn get_last_send_ms(&self) -> i64 {
        self.last_send_ms.load(SeqCst)
    }

    /// 次路径单路径接收循环：解码 → 剥认证尾 → 喂同一会话的帧处理 → 记 rx。
    /// 致命错误只允许主路径线程关整条连接，次路径线程退出即可。
    async fn recv_path_loop(self: Arc<Self>, path: Arc<UdpPath>, done: Arc<DoneSignal>) {
        let mut buf = vec![0u8; RUDP_PATH_READ_BUF_SIZE];
        loop {
            if done.is_closed() || self.closed.is_closed() {
                return;
            }
            let Some(sock) = path.sock_slot() else {
                return;
            };
            // Go 侧 100ms 读超时只为轮询 done/doneCh；tokio select 直接取消即可，
            // 避免 Windows IOCP 下反复取消 recv_from 丢包的竞态
            tokio::select! {
                _ = done.wait() => return,
                _ = self.closed.wait() => return,
                res = sock.recv_from(&mut buf) => match res {
                    Err(_) => {
                        if done.is_closed() || self.closed.is_closed() {
                            return;
                        }
                        continue;
                    }
                    Ok((n, from)) => self.handle_path_packet(&path, &buf[..n], from),
                },
            }
        }
    }

    fn handle_path_packet(&self, path: &Arc<UdpPath>, pkt: &[u8], from: SocketAddr) {
        let Some(frame) = path.decode(pkt) else {
            return;
        };
        // 次路径同样必须校验截断 MAC（模组 processDatagram 与路径无关）
        if let Some(key) = self.armed_auth_key() {
            if frame.len() < 9 || !crate::protocol::punch_auth::verify_trailer_4(&key, &frame) {
                self.auth_drop();
                return;
            }
            self.auth_ok();
        }
        if frame.len() >= 3 && frame[0] == 0x56 && frame[1] == 0x4C {
            self.maybe_rebind_path_remote(path, from);
        }
        if self.handle_probe_frame(path, &frame, Some(from)) {
            return;
        }
        let Some(decoded) = crate::protocol::rudp::decode_frame(&frame) else {
            return;
        };
        path.note_rx(&frame);
        self.process_frame(&decoded);
    }

    /// 次路径的地址漂移重绑：只对该路径自身的 remoteAddress 生效，
    /// 不碰会话 remote（那是主路径的发送目标）。有包封的路径不漂移。
    fn maybe_rebind_path_remote(&self, path: &Arc<UdpPath>, from: SocketAddr) {
        if path.codec.is_some() {
            return;
        }
        let mut remote = path.remote.lock().unwrap();
        let Some(current) = *remote else {
            *remote = Some(from);
            return;
        };
        if current == from || current.ip() != from.ip() {
            return;
        }
        // 以本路径自己的最近收包时刻判活（对齐主路径的存活判据形态）
        let last = path.last_rx_ms.load(SeqCst);
        if last > 0 && now_ms() - last < super::rudp_conn::RUDP_CURRENT_PORT_ALIVE_MS {
            return;
        }
        let old = current.port();
        *remote = Some(from);
        drop(remote);
        self.rlog(
            "info",
            &format!(
                "Remote port drifted {} -> {}, rebind to actual peer socket (symmetric NAT)",
                old,
                from.port()
            ),
        );
    }

    /// 走主路径发送；切换后 10s 宽限内新旧路径双发。
    /// 入参是"已完成 rudp 编码 + 认证尾"的帧，包封由路径自己的 codec 负责。
    pub(crate) fn send_on_primary(&self, framed: &[u8]) {
        let path_set = self.paths();
        let (primary, secondary) = {
            let inner = path_set.inner.lock().unwrap();
            (inner.primary.clone(), inner.secondary.clone())
        };

        if let Some(primary) = &primary {
            if primary.same_socket(&self.sock) {
                // 主路径就是会话自带 socket：保持 udpSendTo 三次重试语义
                if let Some(addr) = self.remote_addr() {
                    let pkt = primary.encode(framed);
                    udp_send_to(self.sock_slot().as_ref(), &pkt, addr);
                    self.last_send_ms.store(now_ms(), SeqCst);
                }
            } else {
                self.last_send_ms.store(now_ms(), SeqCst);
                if let Err(err) = primary.send(framed) {
                    self.rlog("debug", &format!("send failed: {}", err));
                }
            }
        }

        if let Some(secondary) = &secondary {
            let same = primary
                .as_ref()
                .map(|p| Arc::ptr_eq(p, secondary))
                .unwrap_or(false);
            if !same && now_ms() < path_set.grace_until_ms.load(SeqCst) {
                let _ = secondary.send(framed); // 宽限双发，失败静默
            }
        }
    }

    /// 次路径升为主路径（只影响本端发送方向），旧主路径降为宽限期备胎。
    pub fn promote_secondary_path(&self) {
        let path_set = self.paths();
        let (from_addr, to_addr) = {
            let mut inner = path_set.inner.lock().unwrap();
            let (Some(secondary), Some(primary)) = (inner.secondary.clone(), inner.primary.clone())
            else {
                return;
            };
            if Arc::ptr_eq(&secondary, &primary) {
                return;
            }
            inner.primary = Some(secondary.clone());
            inner.secondary = Some(primary.clone());
            path_set
                .grace_until_ms
                .store(now_ms() + RUDP_SWITCH_GRACE_MS, SeqCst);
            path_set.probe_gen.fetch_add(1, SeqCst);
            (
                remote_or_unknown(Some(&primary)),
                remote_or_unknown(Some(&secondary)),
            )
        };
        path_set.rlog(
            "info",
            &format!(
                "path promoted: {} -> {} (grace dual-send 10s)",
                from_addr, to_addr
            ),
        );
    }

    /// 热备回退：换回旧路径并重启探活观察。
    pub fn rollback_primary_path(self: &Arc<Self>) -> bool {
        let path_set = self.paths();
        let (from_addr, to_addr, secondary) = {
            let mut inner = path_set.inner.lock().unwrap();
            let (Some(secondary), Some(primary)) = (inner.secondary.clone(), inner.primary.clone())
            else {
                return false;
            };
            if Arc::ptr_eq(&secondary, &primary) {
                return false;
            }
            inner.primary = Some(secondary.clone());
            inner.secondary = Some(primary.clone());
            path_set.grace_until_ms.store(now_ms() + 3_000, SeqCst);
            (
                remote_or_unknown(Some(&primary)),
                remote_or_unknown(Some(&secondary)),
                primary,
            )
        };
        path_set.rlog(
            "warn",
            &format!("path rolled back to {} (old {})", to_addr, from_addr),
        );
        self.start_path_probe(Some(secondary));
        true
    }

    /// 宽限期结束收尾：关闭并移除非主路径的 socket（其接收线程随关闭退出）。
    pub fn drop_inactive_path(&self) {
        let path_set = self.paths();
        path_set.probe_gen.fetch_add(1, SeqCst);
        let (secondary, done) = {
            let mut inner = path_set.inner.lock().unwrap();
            let Some(secondary) = inner.secondary.clone() else {
                return;
            };
            inner.secondary = None;
            path_set.grace_until_ms.store(0, SeqCst);
            (secondary, inner.recv_loop_done.take())
        };
        // 唤醒可能阻塞在读等待里的接收线程
        if let Some(done) = done {
            done.close();
        }
        secondary.close_socket();
        path_set.rlog("info", "inactive path dropped");
    }

    /// 会话关闭时连带关掉次路径 socket。
    pub(crate) fn close_secondary_path(&self) {
        let path_set = self.paths();
        path_set.probe_gen.fetch_add(1, SeqCst);
        let (secondary, done) = {
            let mut inner = path_set.inner.lock().unwrap();
            (inner.secondary.take(), inner.recv_loop_done.take())
        };
        if let Some(done) = done {
            done.close();
        }
        if let Some(secondary) = secondary {
            secondary.close_socket();
        }
    }

    /// 主路径视角的分块上限（promote 成直连后必须跟着变，R6 接线）。
    pub(crate) fn primary_max_send_chunk(&self) -> usize {
        let primary = self.paths().inner.lock().unwrap().primary.clone();
        primary
            .as_ref()
            .map(|p| p.max_send_chunk())
            .unwrap_or(RUDP_MAX_PAYLOAD)
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::rudp::{encode_frame, RudpFrame};
    use crate::protocol::turn::ChannelDataCodec;
    use crate::transport::rudp_conn::ChannelDataPathCodec;
    use std::time::Instant;

    fn frame_bytes(frame_type: u8) -> Vec<u8> {
        encode_frame(&RudpFrame {
            frame_type,
            seq: 1,
            ack: 2,
            ..RudpFrame::new(frame_type)
        })
    }

    #[test]
    fn path_decode_passthrough_and_empty_rejection() {
        let path = UdpPath::new(None, None, None);
        assert_eq!(path.decode(b"abc"), Some(b"abc".to_vec()));
        assert_eq!(path.decode(&[]), None);
        // encode 无 codec 原样返回
        assert_eq!(path.encode(b"frame"), b"frame".to_vec());
    }

    #[test]
    fn path_codec_filters_foreign_channel() {
        let path = UdpPath::new(
            None,
            None,
            Some(Arc::new(ChannelDataPathCodec(ChannelDataCodec::new(
                0x4001,
            )))),
        );
        let wrapped = path.encode(b"inner");
        assert_eq!(path.decode(&wrapped), Some(b"inner".to_vec()));
        // 异通道 / 短包 / 越界值拒绝
        assert_eq!(path.decode(&[0x40, 0x00, 0, 1, 9]), None);
        assert_eq!(path.decode(&[0x40, 0x01]), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn path_send_requires_socket_and_remote() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let path = UdpPath::new(None, None, None);
        assert_eq!(path.send(b"x"), Err(RudpError::NoSocket));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let path = UdpPath::new(Some(sock), None, None);
        assert_eq!(path.send(b"x"), Err(RudpError::NoRemote));
    }

    #[test]
    fn note_rx_counts_only_four_frame_types() {
        let path = UdpPath::new(None, None, None);
        for frame_type in [
            RUDP_TYPE_DATA,
            RUDP_TYPE_ACK,
            RUDP_TYPE_KEEPALIVE,
            RUDP_TYPE_PUNCH,
            RUDP_TYPE_PUNCH_ACK,
        ] {
            path.note_rx(&frame_bytes(frame_type));
        }
        assert_eq!(path.rx_count(), 5, "四类帧必须记账");
        assert!(path.last_rx_ms() > 0);
        // FEC_XOR / RESTART / VOICE 不记
        for frame_type in [9, 10, 11] {
            path.note_rx(&frame_bytes(frame_type));
        }
        assert_eq!(path.rx_count(), 5, "非四类帧不得记账");
        // 非法帧不记
        path.note_rx(&[]);
        path.note_rx(&[0x57, 0x4C, RUDP_TYPE_DATA]);
        path.note_rx(&[0x56, 0x4C]);
        assert_eq!(path.rx_count(), 5);
    }

    #[test]
    fn path_codec_name_and_remote_or_unknown() {
        let raw = UdpPath::new(None, None, None);
        let turn = UdpPath::new(
            None,
            None,
            Some(Arc::new(ChannelDataPathCodec(ChannelDataCodec::new(
                0x4001,
            )))),
        );
        assert_eq!(path_codec_name(&raw.codec), "raw");
        assert_eq!(path_codec_name(&turn.codec), "turn");
        assert_eq!(remote_or_unknown(Some(&raw)), "<nil>");
        assert_eq!(remote_or_unknown(None), "<nil>");
        assert_eq!(raw.max_send_chunk(), RUDP_MAX_PAYLOAD);
        assert_eq!(turn.max_send_chunk(), RUDP_TURN_MAX_CHUNK);
    }

    // ---- 双路径（全部走本机回环）----

    async fn bind_local() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("绑定回环"))
    }

    async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool, msg: &str) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(cond(), "条件未按时满足: {}", msg);
    }

    async fn read_exact_bytes(conn: &Arc<RudpConn>, want: &[u8]) {
        let mut got: Vec<u8> = Vec::new();
        let mut buf = [0u8; 2048];
        let deadline = Instant::now() + Duration::from_secs(5);
        while got.len() < want.len() && Instant::now() < deadline {
            let n = tokio::time::timeout(deadline - Instant::now(), conn.read(&mut buf))
                .await
                .expect("读超时")
                .expect("读失败");
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, want);
    }

    /// 热切：升主 + 双发宽限 + 零丢失 + 记账。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dual_path_promote_hot_switch_zero_loss() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let a_sock = bind_local().await;
        let b_sock = bind_local().await;
        let a2_sock = bind_local().await;
        let b2_sock = bind_local().await;
        let (a_addr, b_addr, a2_addr, b2_addr) = (
            a_sock.local_addr().unwrap(),
            b_sock.local_addr().unwrap(),
            a2_sock.local_addr().unwrap(),
            b2_sock.local_addr().unwrap(),
        );
        let a = RudpConn::new(a_sock, Some(b_addr));
        let b = RudpConn::new(b_sock, Some(a_addr));
        // 双方各挂次路径：A:a2→b2 / B:b2→a2，即刻双收
        a.add_secondary_path(a2_sock, b2_addr, None);
        b.add_secondary_path(b2_sock, a2_addr, None);
        assert!(a.get_secondary_path().is_some());
        assert_eq!(b.get_secondary_rx_count(), 0, "次路径尚未收包");
        a.start();
        b.start();

        // 4 块 × 600B，避开小包复制路径
        let payload = vec![0x5Au8; 2400];
        // 提升前：主路径（carrier）交付
        a.write(&payload[..600]).await.unwrap();
        read_exact_bytes(&b, &payload[..600]).await;

        // A 热切：次升主，旧主降为宽限备胎
        a.promote_secondary_path();
        assert_eq!(
            a.get_primary_path().unwrap().remote_string(),
            b2_addr.to_string(),
            "提升后主路径应指向 b2"
        );
        assert_eq!(
            a.get_secondary_path().unwrap().remote_string(),
            b_addr.to_string(),
            "旧主应降为宽限备胎"
        );
        assert!(
            a.paths().grace_until_ms.load(SeqCst) >= now_ms() + 9_000,
            "双发宽限须约 10s"
        );

        // 宽限内双发：B 未切仍按序收全
        a.write(&payload[600..1800]).await.unwrap();
        read_exact_bytes(&b, &payload[600..1800]).await;
        // 双发副本必达 B 次路径（b2）→ 四类帧 rx 记账
        wait_until(
            Duration::from_secs(5),
            || b.get_secondary_rx_count() > 0,
            "双发副本应被次路径记账",
        )
        .await;
        assert!(b.get_secondary_last_rx_ms() > 0);

        // B 也热切：此后双端都走新路径
        b.promote_secondary_path();
        a.write(&payload[1800..2400]).await.unwrap();
        read_exact_bytes(&b, &payload[1800..2400]).await;
        // 全程零丢失：出口无积压
        wait_until(
            Duration::from_secs(5),
            || !a.has_pending_outbound(),
            "全部数据应已被 ACK",
        )
        .await;
        a.close().unwrap();
        b.close().unwrap();
    }

    #[test]
    fn standby_policy_rolls_back_on_silence_but_not_while_peer_probes() {
        // 主路径 3s 无包、本端 5s 内发过、对端 3s 无探活 → 回退。
        assert_eq!(
            standby_action(10_000, 13_000, 10_000, 10_000, 0, 12_000, 0),
            StandbyAction::Rollback
        );
        // 对端仍在主路径探活（3s 内）→ 不回退。
        assert_eq!(
            standby_action(10_000, 13_000, 10_000, 10_000, 12_500, 12_000, 0),
            StandbyAction::None
        );
        // 本端 5s 未发 → 不回退。
        assert_eq!(
            standby_action(10_000, 13_000, 10_000, 10_000, 0, 6_000, 0),
            StandbyAction::None
        );
        // 20s 到点且主路径有数据 → 释放。
        assert_eq!(
            standby_action(0, 20_000, 19_000, 19_000, 0, 19_500, 0),
            StandbyAction::Release
        );
        // 20s 到点、主路径 1s 前还有非数据帧（保活/探活）→ 仍算健康，释放。
        // 口径对齐 Java PathSwitchPolicy：healthy = alive(lastRx) || alive(lastDataRx)。
        // 只看数据帧会把纯空闲链路判成不健康，导致一直回退、TURN 释放不掉。
        assert_eq!(
            standby_action(0, 20_000, 19_000, 0, 0, 19_500, 0),
            StandbyAction::Release
        );
        // 20s 到点且主路径任何帧都没有 3s 以上 → 真不健康，回退。
        assert_eq!(
            standby_action(0, 20_000, 10_000, 0, 0, 19_500, 0),
            StandbyAction::Rollback
        );
        // 19s 仍在观察。
        assert_eq!(
            standby_action(0, 19_000, 18_500, 18_500, 0, 18_500, 0),
            StandbyAction::None
        );
        assert!(can_retry_switch(1));
        assert!(!can_retry_switch(2));
    }

    #[test]
    fn promote_policy_slow_and_fast_channels_match_java() {
        assert!(!promote_ready(5, 2));
        assert!(promote_ready(6, 0));
        assert!(promote_ready(0, 3));
        assert_eq!(next_streak(5, 1_000, 2_999), 6);
        assert_eq!(next_streak(5, 1_000, 3_000), 0);
        assert_eq!(next_streak(5, 0, 10), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_promote_rollback_loopback() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let a_sock = bind_local().await;
        let b_sock = bind_local().await;
        let a2_sock = bind_local().await;
        let b2_sock = bind_local().await;
        let (a_addr, b_addr, a2_addr, b2_addr) = (
            a_sock.local_addr().unwrap(),
            b_sock.local_addr().unwrap(),
            a2_sock.local_addr().unwrap(),
            b2_sock.local_addr().unwrap(),
        );
        let a = RudpConn::new(a_sock, Some(b_addr));
        let b = RudpConn::new(b_sock, Some(a_addr));
        a.add_secondary_path(a2_sock, b2_addr, None);
        b.add_secondary_path(b2_sock, a2_addr, None);
        a.start();
        b.start();

        wait_until(
            Duration::from_secs(5),
            || a.get_secondary_evidence_ms() > 0 && b.get_secondary_evidence_ms() > 0,
            "双方探活应答",
        )
        .await;
        assert!(a.get_secondary_path().unwrap().probe_ack_count() > 0);
        let mut slow = 0;
        for _ in 0..100 {
            slow = next_streak(slow, a.get_secondary_evidence_ms(), now_ms());
            if promote_ready(slow, 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(promote_ready(slow, 0), "探活慢通道应 6 拍升级");

        // 数据快通道：对端双发副本落在次路径，连续 3 拍升级。
        a.promote_secondary_path();
        a.write(b"dual").await.unwrap();
        read_exact_bytes(&b, b"dual").await;
        let mut fast = 0;
        for _ in 0..40 {
            fast = next_streak(fast, b.get_secondary_last_data_rx_ms(), now_ms());
            if promote_ready(0, fast) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(promote_ready(0, fast), "数据快通道应 3 拍升级");
        b.promote_secondary_path();

        a.write(b"after").await.unwrap();
        read_exact_bytes(&b, b"after").await;

        // 回退后连接不断，并可再次升级。
        assert!(b.rollback_primary_path());
        a.write(b"back").await.unwrap();
        read_exact_bytes(&b, b"back").await;
        b.promote_secondary_path();
        a.write(b"again").await.unwrap();
        read_exact_bytes(&b, b"again").await;

        a.close().unwrap();
        b.close().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_frame_type_does_not_disconnect() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let a_sock = bind_local().await;
        let b_sock = bind_local().await;
        let (a_addr, b_addr) = (a_sock.local_addr().unwrap(), b_sock.local_addr().unwrap());
        let a = RudpConn::new(a_sock, Some(b_addr));
        let b = RudpConn::new(b_sock, Some(a_addr));
        a.start();
        b.start();

        let noise = bind_local().await;
        noise
            .send_to(&[0x56, 0x4C, 0x7F, 0, 0, 0, 0, 0, 0, 0, 0], a_addr)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        a.write(b"alive").await.unwrap();
        read_exact_bytes(&b, b"alive").await;
        assert!(a.is_connected());
        a.close().unwrap();
        b.close().unwrap();
    }

    /// 收尾只掉次路径，主路径不动。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_inactive_path_keeps_primary_alive() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let a_sock = bind_local().await;
        let b_sock = bind_local().await;
        let a2_sock = bind_local().await;
        let b2_sock = bind_local().await;
        let (a_addr, b_addr, b2_addr) = (
            a_sock.local_addr().unwrap(),
            b_sock.local_addr().unwrap(),
            b2_sock.local_addr().unwrap(),
        );
        let a = RudpConn::new(a_sock, Some(b_addr));
        let b = RudpConn::new(b_sock, Some(a_addr));
        a.add_secondary_path(a2_sock, b2_addr, None);
        b.add_secondary_path(b2_sock, a_addr, None);
        a.start();
        b.start();

        a.write(b"before-drop").await.unwrap();
        read_exact_bytes(&b, b"before-drop").await;

        a.drop_inactive_path();
        assert!(a.get_secondary_path().is_none(), "次路径应被移除");
        assert!(a.get_primary_path().is_some(), "主路径不动");
        assert_eq!(
            a.paths().grace_until_ms.load(SeqCst),
            0,
            "收尾应复位宽限终点"
        );
        a.write(b"after-drop").await.unwrap();
        read_exact_bytes(&b, b"after-drop").await;
        a.close().unwrap();
        b.close().unwrap();
    }
}
