//! 会话信令传输，不包含循环或业务状态。

mod http;
mod websocket;

pub use http::HttpSignalingTransport;
pub use websocket::{WebSocketSignalingTransport, WsFrame};

#[cfg(test)]
mod tests;

use crate::api::APIError;
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::watch;

pub const WS_DIAL_TIMEOUT: Duration = Duration::from_secs(3);
pub const WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const WS_MAX_FRAME_BYTES: usize = 1 << 20;
pub const WS_BACKOFF_STEPS: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

pub type CancelSignal = watch::Receiver<bool>;
pub type TransportFuture<T> = Pin<Box<dyn Future<Output = Result<T, TransportError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportOptions {
    pub base_url: String,
    pub code: String,
    pub token: String,
    pub is_host: bool,
    pub since: i64,
    pub retry_at: Option<std::time::Instant>,
}

impl TransportOptions {
    pub fn new(
        base_url: impl Into<String>,
        code: impl Into<String>,
        token: impl Into<String>,
        is_host: bool,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            code: code.into(),
            token: token.into(),
            is_host,
            since: 0,
            retry_at: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollResult {
    pub signals: Vec<Value>,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("信令传输已取消")]
    Cancelled,
    #[error("WebSocket 不可用，应回退 HTTP")]
    Unavailable,
    #[error("WebSocket 帧超过 1 MiB")]
    FrameTooLarge,
    #[error("WebSocket 响应格式无效")]
    InvalidFrame(&'static str),
    #[error("WebSocket 连接或传输失败: {0}")]
    WebSocket(String),
    #[error("{0}")]
    Api(#[from] APIError),
}

impl TransportError {
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Cancelled | Self::Unavailable | Self::FrameTooLarge | Self::WebSocket(_)
        )
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

pub trait SignalingTransport: Send + Sync {
    fn heartbeat(
        &mut self,
        base_url: &str,
        body: Value,
        done: CancelSignal,
    ) -> TransportFuture<Value>;

    fn poll_signals(
        &mut self,
        options: &TransportOptions,
        done: CancelSignal,
    ) -> TransportFuture<PollResult>;

    fn send_signal(
        &mut self,
        signal_type: &str,
        data: Value,
        to: &str,
        options: &TransportOptions,
        done: CancelSignal,
    ) -> TransportFuture<Value>;
}

pub(crate) fn ensure_running(done: &CancelSignal) -> Result<(), TransportError> {
    if *done.borrow() {
        Err(TransportError::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) async fn cancelled(done: &mut CancelSignal) -> TransportError {
    loop {
        if *done.borrow_and_update() {
            return TransportError::Cancelled;
        }
        if done.changed().await.is_err() {
            return TransportError::Cancelled;
        }
    }
}

pub(crate) fn websocket_url(base_url: &str) -> Result<String, TransportError> {
    let base = base_url.trim_end_matches('/');
    let (scheme, authority_and_path) = base
        .split_once("://")
        .ok_or_else(|| TransportError::WebSocket("服务器地址缺少协议".to_owned()))?;
    let ws_scheme = match scheme {
        "http" => "ws",
        "https" => "wss",
        "ws" => "ws",
        "wss" => "wss",
        _ => return Err(TransportError::WebSocket("不支持的服务器协议".to_owned())),
    };
    let authority = authority_and_path
        .split(['/', '?', '#'])
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| TransportError::WebSocket("服务器地址缺少主机".to_owned()))?;
    Ok(format!("{ws_scheme}://{authority}/ws"))
}
