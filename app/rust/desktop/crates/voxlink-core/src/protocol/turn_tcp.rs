//! TURN TCP 兜底承载（Go turn_tcp.go 逐函数迁移）：
//! 本地回环 UDP shim ↔ 节点 TCP 长连接；帧 = 2 字节大端长度 + 与 UDP 同构报文。
//! 对上层透明：TurnSession 的 socket 指向 shim 回环口。

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

use crate::transport::rudp_conn::DoneSignal;

/// 单帧上限（对齐 turnTcpFrameMax）。
pub const TURN_TCP_FRAME_MAX: usize = 2048;
/// 连接节点 TCP 的超时（turnTcpConnectTimeout）。
pub const TURN_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// shim 轮询/读超时（turnTcpShimPoll）。
pub const TURN_TCP_SHIM_POLL: Duration = Duration::from_millis(100);

/// 本地回环 UDP shim 与节点 TCP 通道。
pub struct TurnTcpChannel {
    stream: Mutex<Option<Arc<TcpStream>>>,
    client: Arc<UdpSocket>,
    shim: Arc<UdpSocket>,
    client_addr: SocketAddr,
    closed: AtomicBool,
    done: Arc<DoneSignal>,
}

impl TurnTcpChannel {
    /// 上层用的回环口（TurnSession.socket）。
    pub fn client_socket(&self) -> Arc<UdpSocket> {
        self.client.clone()
    }

    /// shim 回环口端口（TurnSession.host/port 改写到它）。
    pub fn shim_port(&self) -> i32 {
        self.shim
            .local_addr()
            .map(|addr| i32::from(addr.port()))
            .unwrap_or(0)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(SeqCst)
    }

    fn stream_slot(&self) -> Option<Arc<TcpStream>> {
        self.stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// 幂等关闭：标记 + 唤醒泵 + 释放 TCP 句柄（rudp 收包循环随会话关闭退出）。
    pub fn close(&self) {
        if self.closed.swap(true, SeqCst) {
            return;
        }
        self.done.close();
        *self.stream.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// shim 收包 → TCP 帧；任一方向断开即整体关闭。
    async fn pump_udp_to_tcp(self: Arc<Self>) {
        let mut buf = vec![0u8; TURN_TCP_FRAME_MAX];
        loop {
            if self.closed.load(SeqCst) {
                return;
            }
            let received = tokio::select! {
                _ = self.done.wait() => return,
                res = self.shim.recv_from(&mut buf) => res,
            };
            let n = match received {
                Ok((n, _)) => n,
                Err(_) => {
                    if self.closed.load(SeqCst) {
                        return;
                    }
                    continue;
                }
            };
            if n == 0 {
                continue;
            }
            let Some(stream) = self.stream_slot() else {
                return;
            };
            let head = (n as u16).to_be_bytes();
            let written = write_frame(&stream, &head, &buf[..n]).await;
            if written.is_err() {
                if !self.closed.load(SeqCst) {
                    self.close();
                }
                return;
            }
        }
    }

    /// TCP 帧 → shim；非法长度（0 / 超上限）整链关闭。
    async fn pump_tcp_to_udp(self: Arc<Self>) {
        let mut head = [0u8; 2];
        loop {
            if self.closed.load(SeqCst) {
                return;
            }
            let Some(stream) = self.stream_slot() else {
                return;
            };
            let read_head = tokio::select! {
                _ = self.done.wait() => return,
                res = read_full(&stream, &mut head) => res,
            };
            if read_head.is_err() {
                if !self.closed.load(SeqCst) {
                    self.close();
                }
                return;
            }
            let length = usize::from(u16::from_be_bytes(head));
            if length == 0 || length > TURN_TCP_FRAME_MAX {
                self.close();
                return;
            }
            let mut pkt = vec![0u8; length];
            let read_body = tokio::select! {
                _ = self.done.wait() => return,
                res = read_full(&stream, &mut pkt) => res,
            };
            if read_body.is_err() {
                if !self.closed.load(SeqCst) {
                    self.close();
                }
                return;
            }
            let _ = self.shim.send_to(&pkt, self.client_addr).await;
        }
    }
}

/// 建立到节点的 TCP 通道；prefer_local_port>0 时 client 口复用原 UDP 端口。
pub async fn turn_tcp_open(
    node_host: &str,
    node_port: i32,
    prefer_local_port: i32,
) -> io::Result<Arc<TurnTcpChannel>> {
    if !(1..=65535).contains(&node_port) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "TCP 端口越界"));
    }
    let stream = match timeout(
        TURN_TCP_CONNECT_TIMEOUT,
        TcpStream::connect((node_host, node_port as u16)),
    )
    .await
    {
        Err(_) => {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "TCP 连接超时"));
        }
        Ok(Err(err)) => return Err(err),
        Ok(Ok(stream)) => stream,
    };
    stream.set_nodelay(true)?;

    let mut client = None;
    if (1..=65535).contains(&prefer_local_port) {
        if let Ok(socket) = UdpSocket::bind(("127.0.0.1", prefer_local_port as u16)).await {
            client = Some(socket);
        }
    }
    let client = match client {
        Some(socket) => socket,
        None => UdpSocket::bind(("127.0.0.1", 0)).await?,
    };
    let shim = match UdpSocket::bind(("127.0.0.1", 0)).await {
        Ok(socket) => socket,
        Err(err) => return Err(err),
    };
    let client_addr = client.local_addr()?;

    let channel = Arc::new(TurnTcpChannel {
        stream: Mutex::new(Some(Arc::new(stream))),
        client: Arc::new(client),
        shim: Arc::new(shim),
        client_addr,
        closed: AtomicBool::new(false),
        done: Arc::new(DoneSignal::new()),
    });
    let up = channel.clone();
    tokio::spawn(async move { up.pump_udp_to_tcp().await });
    let down = channel.clone();
    tokio::spawn(async move { down.pump_tcp_to_udp().await });
    Ok(channel)
}

/// 写一个长度前缀帧（2 字节大端长度 + 载荷）。
async fn write_frame(stream: &TcpStream, head: &[u8; 2], body: &[u8]) -> io::Result<()> {
    write_all(stream, head).await?;
    write_all(stream, body).await
}

/// 读满缓冲（Go turnTcpReadFull）。
pub async fn turn_tcp_read_full(stream: &TcpStream, buf: &mut [u8]) -> io::Result<usize> {
    read_full(stream, buf).await?;
    Ok(buf.len())
}

/// 读满（readable + try_read：TcpStream 只有 &self，需靠就绪通知并发读写）。
async fn read_full(stream: &TcpStream, buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        stream.readable().await?;
        match stream.try_read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "提前 EOF"));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// 写满（writable + try_write，语义同 Go 的阻塞 Write）。
async fn write_all(stream: &TcpStream, buf: &[u8]) -> io::Result<()> {
    let mut written = 0;
    while written < buf.len() {
        stream.writable().await?;
        match stream.try_write(&buf[written..]) {
            Ok(0) => {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "对端已关闭"));
            }
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}
