use crate::api::{APIError, ApiClient};
use reqwest::multipart::{Form, Part};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use std::time::Duration;

const MAX_RESPONSE_BYTES: usize = (4 << 20) as usize;
pub(crate) const FEEDBACK_MAX_TOTAL_BYTES: u64 = 500 << 20;
const EMPTY_MESSAGE: &str = "写点什么，或者附上日志吧";
#[cfg(not(test))]
pub(crate) const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
const FEEDBACK_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(not(test))]
const TICKET_TIMEOUT: Duration = Duration::from_secs(30 * 60);
#[cfg(test)]
const TICKET_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackSubmitRequest {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub include_logs: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackFileError {
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedbackResult {
    pub success: bool,
    pub error_code: &'static str,
    pub retry_after_sec: i64,
}

impl FeedbackResult {
    pub fn ok() -> Self {
        Self {
            success: true,
            error_code: "",
            retry_after_sec: 0,
        }
    }

    pub fn error(code: &'static str) -> Self {
        Self {
            success: false,
            error_code: code,
            retry_after_sec: 0,
        }
    }
}

pub fn parse_json_params<T: DeserializeOwned>(payload: &str) -> Result<T, serde_json::Error> {
    if payload.trim().is_empty() {
        serde_json::from_str("{}")
    } else {
        serde_json::from_str(payload)
    }
}

pub fn feedback_default_log_files(game_dir: &std::path::Path) -> Vec<String> {
    let logs = game_dir.join("logs");
    ["latest.log", "debug.log"]
        .into_iter()
        .map(|name| logs.join(name))
        .filter(|path| path.metadata().is_ok_and(|metadata| metadata.is_file()))
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

pub fn feedback_merge_files(attachments: &[String], log_files: &[String]) -> (Vec<String>, u64) {
    let mut seen = std::collections::HashSet::new();
    let mut merged = Vec::new();
    let mut total = 0u64;
    for path in attachments.iter().chain(log_files) {
        if path.is_empty() || !seen.insert(path) {
            continue;
        }
        let Ok(metadata) = std::fs::metadata(path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() == 0 {
            continue;
        }
        if std::fs::File::open(path).is_err() {
            continue;
        }
        total = total.saturating_add(metadata.len());
        merged.push(path.clone());
    }
    (merged, total)
}

pub fn feedback_build_client_info() -> String {
    serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "version": crate::APP_VERSION,
        "modVersion": crate::APP_VERSION,
    })
    .to_string()
}

pub fn feedback_normalize_url(server_url: &str) -> Option<String> {
    let mut url = server_url.trim().to_owned();
    if url.is_empty() {
        url = crate::DEFAULT_SERVER_URL.to_owned();
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{url}");
    }
    while url.ends_with('/') {
        url.pop();
    }
    let full = format!("{url}/?route=/feedback/submit");
    let parsed = reqwest::Url::parse(&full).ok()?;
    if parsed.host_str().is_none() || parsed.as_str().chars().any(char::is_whitespace) {
        return None;
    }
    Some(full)
}

pub fn retry_after_seconds(message: &str) -> Option<i64> {
    message
        .split("请 ")
        .nth(1)?
        .split(" 秒")
        .next()?
        .parse()
        .ok()
}

pub fn feedback_parse_response(value: Value) -> FeedbackResult {
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return FeedbackResult::ok();
    }
    let code = match value.get("error").and_then(Value::as_str) {
        Some("RATE_LIMITED") => "RATE_LIMITED",
        Some("FEEDBACK_TOO_LARGE") => "FEEDBACK_TOO_LARGE",
        Some("FEEDBACK_EMPTY") => "FEEDBACK_EMPTY",
        Some("NETWORK_ERROR") => "NETWORK_ERROR",
        _ => "BAD_RESPONSE",
    };
    FeedbackResult {
        success: false,
        error_code: code,
        retry_after_sec: value
            .get("details")
            .and_then(|details| details.get("retryAfter"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
    }
}

pub fn feedback_error(code: &str, message: impl Into<String>) -> crate::Envelope {
    crate::Envelope::from_api_value(serde_json::json!({
        "ok": false,
        "error": code,
        "message": message.into(),
    }))
}

pub fn ticket_error(code: &str, message: impl Into<String>) -> crate::Envelope {
    crate::Envelope::from_api_value(serde_json::json!({
        "ok": false,
        "error": code,
        "message": message.into(),
    }))
}

pub async fn submit_feedback_multipart(
    _client: &ApiClient,
    base_url: &str,
    fields: Vec<(String, String)>,
    files: &[String],
) -> Result<(), APIError> {
    let (merged, total) = feedback_merge_files(files, &[]);
    if total > FEEDBACK_MAX_TOTAL_BYTES {
        return Err(APIError::new(
            "FEEDBACK_TOO_LARGE",
            "附件合计超过 500MB 上限",
        ));
    }
    let url = crate::api::build_request_url(
        base_url,
        "/feedback/submit",
        &crate::api::QueryValues::new(),
    )?;
    let request = reqwest::Client::builder()
        .timeout(FEEDBACK_TIMEOUT)
        .build()
        .map_err(|error| APIError::new("NETWORK_ERROR", error.to_string()))?
        .post(url.as_str())
        .headers(default_headers())
        .multipart(multipart_form(fields, &merged).await?);
    let response = request
        .send()
        .await
        .map_err(|_| APIError::new("NETWORK_ERROR", "反馈网络请求失败"))?;
    finish_feedback_response(response).await
}

pub async fn submit_ticket_multipart(
    _client: &ApiClient,
    base_url: &str,
    route: &str,
    fields: Vec<(String, String)>,
    files: &[String],
) -> Result<Value, APIError> {
    let url = crate::api::build_request_url(base_url, route, &crate::api::QueryValues::new())?;
    let response = reqwest::Client::builder()
        .timeout(TICKET_TIMEOUT)
        .build()
        .map_err(|error| APIError::new("NETWORK", error.to_string()))?
        .post(url.as_str())
        .headers(default_headers())
        .multipart(multipart_form(fields, files).await?)
        .send()
        .await
        .map_err(|error| APIError::new("NETWORK", format!("上传失败: {error:?}, url={url}")))?;
    finish_api_response(response).await
}

async fn multipart_form(fields: Vec<(String, String)>, files: &[String]) -> Result<Form, APIError> {
    let mut form = Form::new();
    for (name, value) in fields {
        let mut part = Part::text(value);
        if name == "description" || name == "client" || name == "clientInfo" {
            part = part
                .mime_str("text/plain; charset=utf-8")
                .map_err(|error| APIError::new("NETWORK", error.to_string()))?;
        }
        form = form.part(name, part);
    }
    for path in files {
        let path = std::path::Path::new(path);
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|error| APIError::new("NETWORK", format!("附件读取失败: {error}")))?;
        let length = file
            .metadata()
            .await
            .map_err(|error| APIError::new("NETWORK", format!("附件读取失败: {error}")))?
            .len();
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned())
            .replace('"', "'");
        let part = Part::stream_with_length(file, length)
            .file_name(name)
            .mime_str("application/octet-stream")
            .map_err(|error| APIError::new("NETWORK", error.to_string()))?;
        form = form.part("attachments", part);
    }
    Ok(form)
}

fn default_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        crate::api::HTTP_USER_AGENT.parse().unwrap(),
    );
    headers.insert("X-VoxLink-Version", crate::APP_VERSION.parse().unwrap());
    headers
}

async fn finish_feedback_response(response: reqwest::Response) -> Result<(), APIError> {
    let status = response.status().as_u16();
    let bytes = read_response(response).await?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| APIError::new("BAD_RESPONSE", "响应解析失败"))?;
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("BAD_RESPONSE")
        .to_owned();
    let retry_after = value
        .get("details")
        .and_then(|details| details.get("retryAfter"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if code == "RATE_LIMITED" {
        return Err(APIError::new(
            code,
            format!("提交太频繁，请 {retry_after} 秒后再试"),
        ));
    }
    Err(APIError::new(
        code,
        format!("反馈提交失败（HTTP {status}）"),
    ))
}

async fn finish_api_response(response: reqwest::Response) -> Result<Value, APIError> {
    let status = response.status().as_u16();
    let bytes = read_response(response).await?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| APIError::new(format!("HTTP_{status}"), "响应解析失败"))?;
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(value.get("data").cloned().unwrap_or(Value::Null));
    }
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("NETWORK")
        .to_owned();
    Err(APIError::new(code, "服务器返回错误"))
}

async fn read_response(mut response: reqwest::Response) -> Result<Vec<u8>, APIError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| APIError::new("NETWORK_ERROR", error.to_string()))?
    {
        let remaining = MAX_RESPONSE_BYTES + 1 - bytes.len();
        let take = remaining.min(chunk.len());
        bytes.extend_from_slice(&chunk[..take]);
        if bytes.len() > MAX_RESPONSE_BYTES {
            bytes.truncate(MAX_RESPONSE_BYTES);
            break;
        }
    }
    Ok(bytes)
}

pub fn empty_message() -> &'static str {
    EMPTY_MESSAGE
}

#[cfg(test)]
mod tests;
