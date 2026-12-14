//! HTTP 信令传输，保留现有 API 信封。

use super::{
    cancelled, ensure_running, CancelSignal, PollResult, SignalingTransport, TransportError,
    TransportFuture, TransportOptions,
};
use crate::api::{ApiClient, QueryValues};
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct HttpSignalingTransport {
    api: ApiClient,
}

impl HttpSignalingTransport {
    pub fn new() -> Self {
        Self {
            api: ApiClient::new(),
        }
    }

    pub fn with_client(api: ApiClient) -> Self {
        Self { api }
    }

    async fn request(
        &self,
        options: &TransportOptions,
        route: &str,
        body: &Value,
        mut done: CancelSignal,
    ) -> Result<Value, TransportError> {
        ensure_running(&done)?;
        let query = QueryValues::new();
        let request = self.api.do_request(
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

impl Default for HttpSignalingTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalingTransport for HttpSignalingTransport {
    fn heartbeat(
        &mut self,
        base_url: &str,
        body: Value,
        done: CancelSignal,
    ) -> TransportFuture<Value> {
        let options = TransportOptions::new(base_url, "", "", false);
        let this = self.clone();
        Box::pin(async move { this.request(&options, "/room/heartbeat", &body, done).await })
    }

    fn poll_signals(
        &mut self,
        options: &TransportOptions,
        done: CancelSignal,
    ) -> TransportFuture<PollResult> {
        let this = self.clone();
        let options = options.clone();
        Box::pin(async move {
            let body = json!({
                "code": options.code,
                "token": options.token,
                "isHost": options.is_host,
                "since": options.since,
            });
            let data = this.request(&options, "/signal/poll", &body, done).await?;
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
            this.request(&options, "/signal/send", &body, done).await
        })
    }
}

pub(crate) fn signals_from_data(data: &Value) -> Vec<Value> {
    data.get("s")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}
