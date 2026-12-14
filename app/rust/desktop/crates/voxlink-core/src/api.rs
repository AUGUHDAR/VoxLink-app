//! HTTP API 传输，对齐 Go api.go。

use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::error::Error as StdError;
use std::time::Duration;
use thiserror::Error;

pub const HTTP_USER_AGENT: &str = "VoxLink-App/1.0.3";
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_RESPONSE_LEN: u64 = 4 << 20;

/// 字符串错误码可原样保留任意服务端状态。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{code}: {message}")]
pub struct APIError {
    pub code: String,
    pub message: String,
    pub status: u16,
    /// 服务端 Retry-After 秒数；0 表示未提供。重试退避必须尊重它：
    /// 限流窗口内按固定短退避重试只会再撞同一堵墙。
    pub retry_after_secs: u64,
}

impl APIError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            status: 0,
            retry_after_secs: 0,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn with_retry_after(mut self, secs: u64) -> Self {
        self.retry_after_secs = secs;
        self
    }
}

impl From<APIError> for crate::Envelope {
    fn from(error: APIError) -> Self {
        Self::Err {
            ok: false,
            error: error.code.clone(),
            code: error.code,
            message: error.message,
        }
    }
}

/// 服务器统一响应信封。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiEnvelope {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub message: String,
    /// 排队位置（服务端 503 QUEUED 下发；Java 侧读同名字段）。
    #[serde(default)]
    pub position: i64,
    /// 服务端要求的重试等待秒数（Java 侧读 `retryAfter`）。
    #[serde(default, rename = "retryAfter")]
    pub retry_after: i64,
}

/// 保留重复值的查询参数映射。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryValues(pub HashMap<String, Vec<String>>);

impl QueryValues {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.0.insert(key.into(), vec![value.into()]);
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)
            .and_then(|values| values.first())
            .map(String::as_str)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ApiClient {
    http: Client,
}

impl ApiClient {
    pub fn new() -> Self {
        Self {
            http: Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .expect("默认 TLS 客户端必须可创建"),
        }
    }

    pub fn with_client(http: Client) -> Self {
        Self { http }
    }

    /// 执行请求并返回信封中的数据。
    pub async fn do_request(
        &self,
        base_url: &str,
        method: reqwest::Method,
        route: &str,
        query: &QueryValues,
        body: Option<&impl Serialize>,
    ) -> Result<Value, APIError> {
        let request_url = build_request_url(base_url, route, query)?;
        let mut request = self.http.request(method, request_url);
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, HTTP_USER_AGENT)
            .header("X-VoxLink-Version", crate::APP_VERSION);
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request
            .send()
            .await
            .map_err(|error| APIError::new("NETWORK", format!("网络请求失败: {error}")))?;
        self.finish(response).await
    }

    async fn finish(&self, response: reqwest::Response) -> Result<Value, APIError> {
        let status_code = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();

        // 多读一字节并丢弃，保持 Go 的截断行为。
        let mut bytes = Vec::with_capacity((MAX_RESPONSE_LEN + 1).min(64 * 1024) as usize);
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| APIError::new("NETWORK", format!("读取响应失败: {error}")))?
        {
            let remaining = (MAX_RESPONSE_LEN + 1) as usize - bytes.len();
            let take = remaining.min(chunk.len());
            bytes.extend_from_slice(&chunk[..take]);
            if bytes.len() > MAX_RESPONSE_LEN as usize {
                bytes.truncate(MAX_RESPONSE_LEN as usize);
                break;
            }
        }

        let mut envelope: ApiEnvelope = serde_json::from_slice(&bytes).map_err(|_| {
            APIError::new(
                format!("HTTP_{status_code}"),
                format!("响应解析失败（HTTP {status_code}）"),
            )
            .with_status(status_code)
        })?;

        if status_code == reqwest::StatusCode::TOO_MANY_REQUESTS.as_u16() {
            let code = if envelope.error.is_empty() {
                "RATE_LIMITED".to_owned()
            } else {
                envelope.error
            };
            let mut message = if envelope.message.is_empty() {
                "请求过于频繁，请稍后重试".to_owned()
            } else {
                envelope.message
            };
            if !retry_after.is_empty() {
                message.push_str(&format!("（请 {retry_after} 秒后重试）"));
            }
            return Err(APIError::new(code, message)
                .with_status(status_code)
                .with_retry_after(retry_after.parse::<u64>().unwrap_or(0)));
        }

        if !envelope.success {
            let code = if envelope.error.is_empty() {
                format!("HTTP_{status_code}")
            } else {
                envelope.error.clone()
            };
            let mut message = if envelope.message.is_empty() {
                format!("服务器返回错误（HTTP {status_code}）")
            } else {
                envelope.message.clone()
            };
            // 排队中：服务端 503 + QUEUED 附带 position，明确告诉玩家"在等第几位"。
            if envelope.position > 0 {
                message.push_str(&format!("（排队第 {} 位）", envelope.position));
            }
            let retry = if envelope.retry_after > 0 {
                envelope.retry_after as u64
            } else {
                retry_after.parse::<u64>().unwrap_or(0)
            };
            return Err(APIError::new(code, message)
                .with_status(status_code)
                .with_retry_after(retry));
        }

        Ok(envelope.data.take().unwrap_or(Value::Null))
    }

    pub async fn get<T: DeserializeOwned>(
        &self,
        base_url: &str,
        route: &str,
        query: &QueryValues,
    ) -> Result<T, APIError> {
        let raw = self
            .do_request(base_url, reqwest::Method::GET, route, query, None::<&Value>)
            .await?;
        serde_json::from_value(raw)
            .map_err(|error| APIError::new("INTERNAL", format!("响应数据解析失败: {error}")))
    }

    pub async fn post<T: DeserializeOwned>(
        &self,
        base_url: &str,
        route: &str,
        body: &impl Serialize,
    ) -> Result<T, APIError> {
        let raw = self
            .do_request(
                base_url,
                reqwest::Method::POST,
                route,
                &QueryValues::new(),
                Some(body),
            )
            .await?;
        serde_json::from_value(raw)
            .map_err(|error| APIError::new("INTERNAL", format!("响应数据解析失败: {error}")))
    }
}

/// 仅用于校验和拼接请求地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    raw: String,
    query_start: Option<usize>,
}

impl Url {
    pub fn parse(raw: &str) -> Result<Self, APIError> {
        let raw = raw.to_owned();
        let Some(scheme_end) = raw.find("://") else {
            return Err(APIError::new(
                "NETWORK",
                "服务器地址必须以 http:// 或 https:// 开头",
            ));
        };
        let scheme = &raw[..scheme_end];
        if scheme != "http" && scheme != "https" {
            return Err(APIError::new(
                "NETWORK",
                "服务器地址必须以 http:// 或 https:// 开头",
            ));
        }
        let authority_start = scheme_end + 3;
        let authority_and_path = &raw[authority_start..];
        let authority_end = authority_and_path
            .find(['/', '?', '#'])
            .map_or(raw.len(), |offset| authority_start + offset);
        let authority = &raw[authority_start..authority_end];
        let host_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let host = if host_port.starts_with('[') {
            host_port
                .strip_prefix('[')
                .and_then(|rest| rest.split_once(']').map(|(host, _)| host))
                .unwrap_or_default()
        } else {
            host_port.split(':').next().unwrap_or_default()
        };
        if host.is_empty() {
            return Err(APIError::new("NETWORK", "服务器地址缺少主机名"));
        }
        if authority.contains(char::is_whitespace) {
            return Err(APIError::new("NETWORK", "服务器地址无效: 地址包含空白字符"));
        }
        let query_start = raw[authority_end..]
            .find('?')
            .map(|offset| authority_end + offset);
        Ok(Self { raw, query_start })
    }

    pub(crate) fn set_query(&mut self, query: Option<&str>) {
        self.set_query_from_url_encoded(query.unwrap_or_default());
    }

    fn set_query_from_url_encoded(&mut self, query: &str) {
        let fragment = self
            .raw
            .find('#')
            .map(|position| self.raw[position..].to_owned());
        let before_fragment = fragment.as_ref().map_or_else(
            || self.raw.clone(),
            |fragment| self.raw[..self.raw.len() - fragment.len()].to_owned(),
        );
        let base = before_fragment
            .split('?')
            .next()
            .unwrap_or(&before_fragment)
            .to_owned();
        self.raw = format!("{base}?{query}");
        if let Some(fragment) = fragment {
            self.raw.push_str(&fragment);
        }
        self.query_start = Some(self.raw.find('?').expect("已插入查询串"));
    }

    fn query(&self) -> QueryValues {
        let mut values = QueryValues::new();
        if let Some(start) = self.query_start {
            let end = self.raw[start + 1..]
                .find('#')
                .map_or(self.raw.len(), |offset| start + 1 + offset);
            for pair in self.raw[start + 1..end].split('&') {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                values
                    .0
                    .entry(percent_decode(key))
                    .or_default()
                    .push(percent_decode(value));
            }
        }
        values
    }

    pub(crate) fn set_path(&mut self, path: &str) {
        let query_start = self
            .query_start
            .unwrap_or_else(|| self.raw.find('#').unwrap_or(self.raw.len()));
        let query = self.query_start.map(|start| {
            let end = self.raw[start + 1..]
                .find('#')
                .map_or(self.raw.len(), |offset| start + 1 + offset);
            self.raw[start + 1..end].to_owned()
        });
        let suffix = self.raw[query_start..].to_owned();
        let fragment = suffix.find('#').map(|offset| suffix[offset..].to_owned());
        let prefix_end = self
            .raw
            .find("://")
            .map(|scheme| {
                let authority_start = scheme + 3;
                self.raw[authority_start..query_start]
                    .find(['/', '?', '#'])
                    .map_or(query_start, |path| authority_start + path)
            })
            .unwrap_or(0);
        self.raw = format!("{}{path}", &self.raw[..prefix_end]);
        self.query_start = None;
        if let Some(query) = query {
            self.set_query(Some(&query));
        }
        if let Some(fragment) = fragment {
            self.raw.push_str(&fragment);
            self.query_start = self.raw[..self.raw.len() - fragment.len()].find('?');
        }
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                decoded.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        decoded.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn encode_query(values: &QueryValues) -> String {
    let mut pairs: Vec<_> = values.0.iter().collect();
    pairs.sort_unstable_by_key(|(key, _)| *key);
    let mut output = String::new();
    for (key, values) in pairs {
        for value in values {
            if !output.is_empty() {
                output.push('&');
            }
            percent_encode_into(key, &mut output);
            output.push('=');
            percent_encode_into(value, &mut output);
        }
    }
    output
}

fn percent_encode_into(value: &str, output: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b' ') {
            output.push(if byte == b' ' { '+' } else { byte as char });
        } else {
            output.push('%');
            output.push(HEX[(byte >> 4) as usize] as char);
            output.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
}

/// 按 Go 规则拼接 route 查询地址。
pub fn build_request_url(
    base_url: &str,
    route: &str,
    query: &QueryValues,
) -> Result<String, APIError> {
    let mut url = Url::parse(base_url)?;
    url.set_path("/");
    let mut values = url.query();
    for (key, new_values) in &query.0 {
        if let Some(value) = new_values.last() {
            values.set(key, value);
        }
    }
    values.0.remove("route");
    let mut encoded = encode_query(&values);
    if !encoded.is_empty() {
        encoded.push('&');
    }
    encoded.push_str("route=");
    percent_encode_into(route, &mut encoded);
    url.set_query(Some(&encoded));
    Ok(url.raw)
}

/// 普通错误按 Go wrapCallErr 映射。
pub fn call_error_envelope(error: &(dyn StdError + 'static)) -> crate::Envelope {
    if let Some(error) = error.downcast_ref::<APIError>() {
        return error.clone().into();
    }
    crate::Envelope::Err {
        ok: false,
        error: "NETWORK".to_owned(),
        code: "NETWORK".to_owned(),
        message: error.to_string(),
    }
}

#[cfg(test)]
#[path = "api_tests.rs"]
mod tests;
