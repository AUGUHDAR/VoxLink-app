//! WebSocket 信令传输，单次请求与 HTTP 回退。

use super::http::signals_from_data;
use super::{
    cancelled, ensure_running, websocket_url, CancelSignal, PollResult, SignalingTransport,
    TransportError, TransportFuture, TransportOptions, WS_BACKOFF_STEPS, WS_DIAL_TIMEOUT,
    WS_MAX_FRAME_BYTES, WS_REQUEST_TIMEOUT,
};
use crate::api::{APIError, ApiClient, QueryValues, HTTP_USER_AGENT};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio_tungstenite::{
    connect_async_with_config, tungstenite::client::IntoClientRequest, MaybeTlsStream,
    WebSocketStream,
};

static NEXT_FRAME_ID: AtomicI64 = AtomicI64::new(1);

/// 服务端经 WS 实时推送、尚未被 poll 取走的信令缓冲。
///
/// 为什么需要它：WS 的 `id==0` 帧是服务端主动推的（新信令到达即推），
/// 但传输层拿不到上层的 SignalDispatcher。写成进程级缓冲后，
/// `poll_signals` 直接从这里取，避免"服务端推了但我们扔了、还要等下一轮轮询"。
static PUSHED_SIGNALS: std::sync::LazyLock<Mutex<Vec<(i64, Value)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

/// 单次缓冲上限：防止对端狂推把内存打满（超限丢最旧的）。
const PUSHED_SIGNALS_CAP: usize = 512;

fn push_incoming_signals(data: &Value) {
    let Some(items) = data.get("s").and_then(Value::as_array) else {
        return;
    };
    let ts = data.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let mut buffer = match PUSHED_SIGNALS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    for item in items {
        if !item.is_object() {
            continue;
        }
        buffer.push((ts, item.clone()));
    }
    if buffer.len() > PUSHED_SIGNALS_CAP {
        let overflow = buffer.len() - PUSHED_SIGNALS_CAP;
        buffer.drain(0..overflow);
    }
}

/// 取走缓冲里 `since` 之后的推送信号。
fn drain_pushed_signals(since: i64) -> (Vec<Value>, i64) {
    let mut buffer = match PUSHED_SIGNALS.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if buffer.is_empty() {
        return (Vec::new(), since);
    }
    let mut next = since;
    let mut out = Vec::new();
    buffer.retain(|(ts, item)| {
        if *ts > since {
            next = next.max(*ts);
            out.push(item.clone());
            false
        } else {
            true
        }
    });
    (out, next)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsRequest {
    pub id: i64,
    pub route: String,
    pub method: String,
    pub body: Value,
}

impl WsRequest {
    pub fn new(route: &str, body: Value) -> Self {
        Self {
            id: NEXT_FRAME_ID.fetch_add(1, Ordering::Relaxed),
            route: route.to_owned(),
            method: "POST".to_owned(),
            body,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WsFrame {
    pub id: Option<i64>,
    #[serde(default)]
    pub push: String,
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Value,
}

impl WsFrame {
    fn response(&self, id: i64) -> Result<Value, TransportError> {
        if self.id != Some(id) {
            return Err(TransportError::InvalidFrame("响应帧号不匹配"));
        }
        if !self.success {
            let code = if self.error.is_empty() {
                "WEBSOCKET_ERROR".to_owned()
            } else {
                self.error.clone()
            };
            let message = if self.message.is_empty() {
                "WebSocket 服务端错误".to_owned()
            } else {
                self.message.clone()
            };
            return Err(TransportError::Api(APIError::new(code, message)));
        }
        Ok(self.data.clone())
    }
}

type WsSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

enum WsCommand {
    Request { frame: WsRequest },
}

struct Connection {
    writer: mpsc::Sender<WsCommand>,
    reader: tokio::task::JoinHandle<()>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, TransportError>>>>>,
}

struct Inner {
    connection: AsyncMutex<Option<Arc<Connection>>>,
    base_url: String,
    retry_at: AsyncMutex<Option<Instant>>,
    failures: AtomicI64,
    stop: watch::Sender<bool>,
    oversized: Arc<std::sync::atomic::AtomicBool>,
    oversized_notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub struct WebSocketSignalingTransport {
    http: ApiClient,
    inner: Arc<Inner>,
}

impl WebSocketSignalingTransport {
    pub fn new(base_url: impl Into<String>, api: ApiClient) -> Self {
        let (stop, _) = watch::channel(false);
        Self {
            http: api,
            inner: Arc::new(Inner {
                connection: AsyncMutex::new(None),
                base_url: base_url.into(),
                retry_at: AsyncMutex::new(None),
                failures: AtomicI64::new(0),
                stop,
                oversized: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                oversized_notify: Arc::new(tokio::sync::Notify::new()),
            }),
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner
            .connection
            .try_lock()
            .is_ok_and(|guard| guard.is_some())
    }

    pub fn retry_delay(&self) -> Duration {
        let failures = self.inner.failures.load(Ordering::Relaxed);
        let step = failures.saturating_sub(1).clamp(0, 2) as usize;
        WS_BACKOFF_STEPS[step]
    }

    pub async fn wait_for_retry(&self, done: &mut CancelSignal) -> Result<(), TransportError> {
        ensure_running(done)?;
        let deadline = *self.inner.retry_at.lock().await;
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                _ = cancelled(done) => Err(TransportError::Cancelled),
                _ = tokio::time::sleep(remaining) => Ok(()),
            }
        } else {
            Ok(())
        }
    }

    pub async fn shutdown(&self) {
        let _ = self.inner.stop.send(true);
        let connection = self.inner.connection.lock().await.take();
        if let Some(connection) = connection {
            connection.reader.abort();
            connection.pending.lock().unwrap().clear();
        }
        *self.inner.retry_at.lock().await = None;
        self.inner.failures.store(0, Ordering::Relaxed);
        self.inner
            .oversized
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = self.inner.stop.send(false);
    }

    async fn connect(&self, mut done: CancelSignal) -> Result<Arc<Connection>, TransportError> {
        ensure_running(&done)?;
        if *self.inner.stop.borrow() {
            return Err(TransportError::Unavailable);
        }
        let url = websocket_url(&self.inner.base_url)?;
        let mut request = url
            .into_client_request()
            .map_err(|error| TransportError::WebSocket(format!("构造握手失败: {error}")))?;
        let headers = request.headers_mut();
        headers.insert("User-Agent", HTTP_USER_AGENT.parse().unwrap());
        headers.insert("X-VoxLink-Version", crate::APP_VERSION.parse().unwrap());
        let mut stopped = self.inner.stop.subscribe();
        let connect = connect_async_with_config(request, None, false);
        tokio::pin!(connect);
        tokio::select! {
            biased;
            _ = cancelled(&mut done) => Err(TransportError::Cancelled),
            _ = stopped.changed() => Err(TransportError::Unavailable),
            result = tokio::time::timeout(WS_DIAL_TIMEOUT, connect.as_mut()) => {
                let (socket, _) = result
                    .map_err(|_| TransportError::WebSocket("连接超时".to_owned()))?
                    .map_err(|error| TransportError::WebSocket(format!("连接失败: {error}")))?;
                let (writer, mut receiver) = mpsc::channel::<WsCommand>(32);
                let pending = Arc::clone(&self.inner);
                let connection_pending = Arc::new(Mutex::new(HashMap::new()));
                let reader_pending = Arc::clone(&connection_pending);
                let reader = tokio::spawn(async move {
                    run_reader(socket, &mut receiver, pending, reader_pending).await;
                });
                Ok(Arc::new(Connection {
                    writer,
                    reader,
                    pending: connection_pending,
                }))
            }
        }
    }

    async fn connection(&self, done: CancelSignal) -> Result<Arc<Connection>, TransportError> {
        ensure_running(&done)?;
        if let Some(connection) = self.inner.connection.lock().await.clone() {
            return Ok(connection);
        }
        let result = self.connect(done).await;
        match result {
            Ok(connection) => {
                *self.inner.connection.lock().await = Some(Arc::clone(&connection));
                *self.inner.retry_at.lock().await = None;
                self.inner.failures.store(0, Ordering::Relaxed);
                Ok(connection)
            }
            Err(error) => {
                if !error.is_cancelled() {
                    let delay = self.retry_delay();
                    self.inner.failures.fetch_add(1, Ordering::Relaxed);
                    *self.inner.retry_at.lock().await = Some(Instant::now() + delay);
                }
                Err(error)
            }
        }
    }

    async fn request(
        &self,
        route: &str,
        body: Value,
        mut done: CancelSignal,
    ) -> Result<Value, TransportError> {
        if self
            .inner
            .oversized
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(TransportError::FrameTooLarge);
        }
        if let Some(deadline) = *self.inner.retry_at.lock().await {
            if Instant::now() < deadline {
                return Err(TransportError::Unavailable);
            }
        }
        let connection = match self.connection(done.clone()).await {
            Ok(connection) => connection,
            Err(TransportError::Cancelled) => return Err(TransportError::Cancelled),
            Err(_) => return Err(TransportError::Unavailable),
        };
        let request = WsRequest::new(route, body);
        let (response, receive) = oneshot::channel();
        connection
            .pending
            .lock()
            .unwrap()
            .insert(request.id, response);
        let command = WsCommand::Request {
            frame: request.clone(),
        };
        let mut wait_done = done.clone();
        let oversized_notify = self.inner.oversized_notify.clone();
        let oversized = self.inner.oversized.clone();
        let wait = async move {
            let mut result = tokio::select! {
                biased;
                result = receive => result.unwrap_or(Err(TransportError::Unavailable)),
                _ = tokio::time::sleep(WS_REQUEST_TIMEOUT) => Err(TransportError::Unavailable),
                _ = oversized_notify.notified() => Err(TransportError::FrameTooLarge),
                _ = cancelled(&mut wait_done) => Err(TransportError::Cancelled),
            };
            if oversized.load(std::sync::atomic::Ordering::SeqCst) {
                result = Err(TransportError::FrameTooLarge);
            }
            result
        };
        let result = tokio::select! {
            biased;
            _ = cancelled(&mut done) => Err(TransportError::Cancelled),
            sent = connection.writer.send(command) => {
                if sent.is_err() {
                    Err(TransportError::Unavailable)
                } else {
                    wait.await
                }
            }
        };
        if let Some(connection) = self.inner.connection.lock().await.as_ref() {
            connection.pending.lock().unwrap().remove(&request.id);
        }
        if matches!(result, Err(TransportError::Unavailable)) {
            self.mark_unavailable().await;
        }
        result
    }

    async fn mark_unavailable(&self) {
        let delay = self.retry_delay();
        self.inner.failures.fetch_add(1, Ordering::Relaxed);
        *self.inner.retry_at.lock().await = Some(Instant::now() + delay);
        let connection = self.inner.connection.try_lock();
        if let Ok(mut guard) = connection {
            if let Some(connection) = guard.take() {
                connection.reader.abort();
                connection.pending.lock().unwrap().clear();
            }
        }
    }

    async fn http_request(
        &self,
        options: &TransportOptions,
        route: &str,
        body: &Value,
        mut done: CancelSignal,
    ) -> Result<Value, TransportError> {
        ensure_running(&done)?;
        let query = QueryValues::new();
        let request = self.http.do_request(
            &options.base_url,
            reqwest::Method::POST,
            route,
            &query,
            Some(body),
        );
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = cancelled(&mut done) => Err(TransportError::Cancelled),
            result = request.as_mut() => result.map_err(TransportError::from),
        }
    }
}

async fn run_reader(
    mut socket: WsSocket,
    commands: &mut mpsc::Receiver<WsCommand>,
    inner: Arc<Inner>,
    connection_pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, TransportError>>>>>,
) {
    let mut next_ping = tokio::time::interval(WS_REQUEST_TIMEOUT);
    next_ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stopped = inner.stop.subscribe();
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                let WsCommand::Request { frame } = command;
                let payload = match serde_json::to_vec(&frame) {
                    Ok(payload) => payload,
                    Err(_) => continue,
                };
                let text = match String::from_utf8(payload) {
                    Ok(text) => text,
                    Err(_) => continue,
                };
                if socket
                    .send(tokio_tungstenite::tungstenite::Message::Text(text.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            frame = socket.next() => {
                match frame {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        if text.len() > WS_MAX_FRAME_BYTES {
                            connection_pending.lock().unwrap().clear();
                            inner
                                .oversized
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            inner.oversized_notify.notify_waiters();
                            let _ = inner.stop.send(true);
                            tokio::task::yield_now().await;
                            break;
                        }
                        let parsed = serde_json::from_slice::<WsFrame>(text.as_bytes());
                        match parsed {
                            Ok(frame) => {
                                if let Some(id) = frame.id {
                                    if id > 0 {
                                        if let Some(response) = connection_pending
                                            .lock()
                                            .unwrap()
                                            .remove(&id)
                                        {
                                            let _ = response.send(frame.response(id));
                                        }
                                    } else if id == 0 && !frame.push.is_empty() && frame.data.get("s").is_some_and(Value::is_array) {
                                        // 服务端推送的实时信令（id==0）：写进待取缓冲，
                                        // 下一次 poll 立刻取走，不必等 HTTP 轮询往返。
                                        // 之前这里只有一句注释、内容直接丢弃，等于把
                                        // "推送"通道废掉，退化成 1s 轮询。
                                        push_incoming_signals(&frame.data);
                                    }
                                }
                            }
                            Err(_) => continue,
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(data))) => {
                        if socket.send(tokio_tungstenite::tungstenite::Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            _ = next_ping.tick() => {
                if socket.send(tokio_tungstenite::tungstenite::Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
        }
    }
    connection_pending.lock().unwrap().clear();
}

impl SignalingTransport for WebSocketSignalingTransport {
    fn heartbeat(
        &mut self,
        base_url: &str,
        body: Value,
        done: CancelSignal,
    ) -> TransportFuture<Value> {
        let this = self.clone();
        let base_url = base_url.to_owned();
        Box::pin(async move {
            match this
                .request("/room/heartbeat", body.clone(), done.clone())
                .await
            {
                Ok(data) => Ok(data),
                Err(TransportError::Cancelled) => Err(TransportError::Cancelled),
                Err(TransportError::FrameTooLarge) => Err(TransportError::FrameTooLarge),
                Err(_) => {
                    let options = TransportOptions::new(base_url, "", "", false);
                    this.http_request(&options, "/room/heartbeat", &body, done)
                        .await
                }
            }
        })
    }

    fn poll_signals(
        &mut self,
        options: &TransportOptions,
        done: CancelSignal,
    ) -> TransportFuture<PollResult> {
        let this = self.clone();
        let options = options.clone();
        Box::pin(async move {
            // 先看服务端有没有经 WS 实时推过来的：有就直接返回，
            // 省掉一次 HTTP 往返（这正是 WS 推送存在的意义）。
            let (pushed, pushed_since) = drain_pushed_signals(options.since);
            if !pushed.is_empty() {
                return Ok(PollResult {
                    signals: pushed,
                    since: pushed_since,
                });
            }
            let body = json!({
                "code": options.code,
                "token": options.token,
                "isHost": options.is_host,
                "since": options.since,
            });
            let data = match this
                .request("/signal/poll", body.clone(), done.clone())
                .await
            {
                Ok(data) => data,
                Err(TransportError::Cancelled) => return Err(TransportError::Cancelled),
                Err(TransportError::FrameTooLarge) => return Err(TransportError::Unavailable),
                Err(_) => {
                    this.http_request(&options, "/signal/poll", &body, done)
                        .await?
                }
            };
            Ok(PollResult {
                signals: signals_from_data(&data),
                since: data
                    .get("ts")
                    .and_then(Value::as_i64)
                    .unwrap_or(options.since)
                    .max(options.since),
            })
        })
    }

    fn send_signal(
        &mut self,
        signal_type: &str,
        data: Value,
        to: &str,
        options: &TransportOptions,
        done: CancelSignal,
    ) -> TransportFuture<Value> {
        let this = self.clone();
        let options = options.clone();
        let signal_type = signal_type.to_owned();
        let to = to.to_owned();
        Box::pin(async move {
            let body = json!({
                "code": options.code,
                "token": options.token,
                "isHost": options.is_host,
                "type": signal_type,
                "data": data,
                "to": to,
            });
            match this
                .request("/signal/send", body.clone(), done.clone())
                .await
            {
                Ok(data) => Ok(data),
                Err(TransportError::Cancelled) => Err(TransportError::Cancelled),
                Err(TransportError::FrameTooLarge) => Err(TransportError::FrameTooLarge),
                Err(_) => {
                    this.http_request(&options, "/signal/send", &body, done)
                        .await
                }
            }
        })
    }
}
