use crate::api::{ApiClient, QueryValues};
use crate::contract::Envelope;
use crate::feedback::{
    feedback_build_client_info, feedback_merge_files, parse_json_params, FEEDBACK_MAX_TOTAL_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

const EMPTY_MESSAGE: &str = "写点什么，或者附上日志吧";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalTicket {
    pub id: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub time_ms: i64,
    #[serde(default)]
    pub last_time_ms: i64,
    #[serde(default)]
    pub reply_count: i64,
    #[serde(default)]
    pub has_unread: bool,
    #[serde(default)]
    pub deleted: bool,
}

impl LocalTicket {
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "timeMs": self.time_ms,
            "lastTimeMs": self.last_time_ms,
            "replyCount": self.reply_count,
            "hasUnread": self.has_unread,
            "deleted": self.deleted,
        })
    }
}

pub const TICKET_STORE_MAX: usize = 50;
pub const TICKET_MAX_TOTAL_BYTES: u64 = 500 << 20;
pub const TICKET_UPLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

pub struct TicketStore {
    settings_path: PathBuf,
}

impl TicketStore {
    pub fn new(settings_path: impl AsRef<std::path::Path>) -> Self {
        Self {
            settings_path: settings_path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.settings_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("tickets.json")
    }

    pub fn read(&self) -> Vec<LocalTicket> {
        Self::read_path(&self.path())
    }

    fn read_path(path: &std::path::Path) -> Vec<LocalTicket> {
        let Ok(bytes) = std::fs::read(path) else {
            return Vec::new();
        };
        let Ok(list) = serde_json::from_slice::<Vec<LocalTicket>>(&bytes) else {
            return Vec::new();
        };
        list.into_iter()
            .filter(|ticket| !ticket.id.trim().is_empty())
            .collect()
    }

    fn write_path(path: &std::path::Path, mut list: Vec<LocalTicket>) -> std::io::Result<()> {
        list.truncate(TICKET_STORE_MAX);
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&list)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(".tmp");
        std::fs::write(&temporary, bytes)?;
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(temporary, path)
    }

    pub fn secret_of(&self, id: &str) -> String {
        self.read()
            .into_iter()
            .find(|ticket| ticket.id == id)
            .map(|ticket| ticket.secret)
            .unwrap_or_default()
    }

    pub fn upsert(&self, id: &str, secret: &str, now_ms: i64) -> std::io::Result<()> {
        let path = self.path();
        let mut list = Self::read_path(&path);
        if let Some(ticket) = list.iter_mut().find(|ticket| ticket.id == id) {
            if !secret.is_empty() && ticket.secret.is_empty() {
                ticket.secret = secret.to_owned();
                return Self::write_path(&path, list);
            }
            return Ok(());
        }
        list.insert(
            0,
            LocalTicket {
                id: id.to_owned(),
                secret: secret.to_owned(),
                time_ms: now_ms,
                last_time_ms: now_ms,
                ..LocalTicket::default()
            },
        );
        Self::write_path(&path, list)
    }

    pub fn patch(&self, id: &str, patch: impl FnOnce(&mut LocalTicket)) -> std::io::Result<()> {
        let path = self.path();
        let mut list = Self::read_path(&path);
        if let Some(ticket) = list.iter_mut().find(|ticket| ticket.id == id) {
            patch(ticket);
            Self::write_path(&path, list)?;
        }
        Ok(())
    }

    pub fn apply_poll(&self, rows: &[PollTicket], removed: &[String]) {
        let path = self.path();
        for row in rows {
            let _ = self.patch(&row.id, |ticket| {
                ticket.has_unread = row.has_unread;
                ticket.deleted = row.deleted;
                ticket.reply_count = row.reply_count;
                if row.last_time > 0 {
                    ticket.last_time_ms = row.last_time.saturating_mul(1000);
                }
            });
        }
        if !removed.is_empty() {
            let list = Self::read_path(&path);
            let original_len = list.len();
            let kept: Vec<_> = list
                .into_iter()
                .filter(|ticket| !removed.contains(&ticket.id))
                .collect();
            if kept.len() != original_len {
                let _ = Self::write_path(&path, kept);
            }
        }
    }

    pub fn view(&self) -> Envelope {
        let tickets: Vec<_> = self
            .read()
            .into_iter()
            .filter(|ticket| !ticket.deleted)
            .map(|ticket| ticket.view())
            .collect();
        let unread = tickets
            .iter()
            .filter(|ticket| ticket.get("hasUnread").and_then(Value::as_bool) == Some(true))
            .count();
        Envelope::ok(json!({ "tickets": tickets, "unread": unread }))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitTicketRequest {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplyTicketRequest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetractTicketRequest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Debug, Deserialize)]
pub struct SubmitTicketResponse {
    pub id: String,
    #[serde(rename = "ticketSecret", default)]
    pub ticket_secret: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollTicket {
    pub id: String,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub has_unread: bool,
    #[serde(default)]
    pub reply_count: i64,
    #[serde(default)]
    pub last_time: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PollTicketsResponse {
    #[serde(default)]
    pub tickets: Vec<PollTicket>,
    #[serde(default)]
    pub removed: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum TicketFileError {
    Invalid(String),
    TooLarge,
}

pub fn check_ticket_files(files: &[String]) -> Result<(), TicketFileError> {
    let total = check_files(files).map_err(|(_, name)| TicketFileError::Invalid(name))?;
    if total > TICKET_MAX_TOTAL_BYTES {
        return Err(TicketFileError::TooLarge);
    }
    Ok(())
}

pub fn ticket_client_info() -> String {
    json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "version": crate::APP_VERSION,
        "modVersion": crate::APP_VERSION,
    })
    .to_string()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn check_files(files: &[String]) -> Result<u64, (String, String)> {
    let mut total = 0u64;
    for path in files {
        let metadata = std::fs::metadata(path).map_err(|_| {
            (
                "INVALID_FILE".to_owned(),
                format!("附件读不到：{}", file_name(path)),
            )
        })?;
        if !metadata.is_file() {
            return Err((
                "INVALID_FILE".to_owned(),
                format!("附件读不到：{}", file_name(path)),
            ));
        }
        total = total.saturating_add(metadata.len());
    }
    Ok(total)
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

fn error(code: &str, message: impl Into<String>) -> Envelope {
    Envelope::from_api_value(json!({
        "ok": false,
        "error": code,
        "message": message.into(),
    }))
}

fn invalid_params(message: impl Into<String>) -> Envelope {
    error("INVALID_PARAMS", message)
}

fn bad_response() -> Envelope {
    error("BAD_RESPONSE", "服务器响应格式错误")
}

fn file_error(code: &str, message: impl Into<String>) -> Envelope {
    error(code, message)
}

pub async fn list(store_path: &std::path::Path) -> Envelope {
    let store = TicketStore::new(store_path);
    store.view()
}

pub async fn poll(store_path: &std::path::Path, client: &ApiClient, base_url: &str) -> Envelope {
    let store = TicketStore::new(store_path);
    let ids: Vec<_> = store
        .read()
        .into_iter()
        .filter(|ticket| !ticket.id.is_empty())
        .map(|ticket| ticket.id)
        .collect();
    if ids.is_empty() {
        return store.view();
    }
    match client
        .post::<Value>(base_url, "/ticket/poll", &json!({ "ids": ids }))
        .await
    {
        Ok(data) => match serde_json::from_value::<PollTicketsResponse>(data) {
            Ok(response) => {
                store.apply_poll(&response.tickets, &response.removed);
                store.view()
            }
            Err(_) => bad_response(),
        },
        Err(failure) => failure.into(),
    }
}

pub async fn submit(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    request_json: &str,
) -> Envelope {
    submit_with_timeout(
        store_path,
        client,
        base_url,
        request_json,
        TICKET_UPLOAD_TIMEOUT,
    )
    .await
}

async fn submit_with_timeout(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    request_json: &str,
    _timeout: std::time::Duration,
) -> Envelope {
    let request: crate::ticket::SubmitTicketRequest = match parse_json_params(request_json) {
        Ok(request) => request,
        Err(error) => return invalid_params(error.to_string()),
    };
    let description = request.description.trim().to_owned();
    if description.is_empty() && request.files.is_empty() {
        return file_error("TICKET_EMPTY", EMPTY_MESSAGE);
    }
    if let Err(failure) = check_ticket_files(&request.files) {
        return match failure {
            crate::ticket::TicketFileError::Invalid(name) => {
                error("INVALID_FILE", format!("附件读不到：{name}"))
            }
            crate::ticket::TicketFileError::TooLarge => {
                let total: u64 = request
                    .files
                    .iter()
                    .filter_map(|path| std::fs::metadata(path).ok())
                    .map(|metadata| metadata.len())
                    .sum();
                error(
                    "TICKET_TOO_LARGE",
                    format!(
                        "附件合计 {:.1} MB，超过 500MB 上限",
                        total as f64 / (1 << 20) as f64
                    ),
                )
            }
        };
    }
    let fields = vec![
        ("description".to_owned(), description),
        ("client".to_owned(), "app".to_owned()),
        ("clientInfo".to_owned(), crate::ticket::ticket_client_info()),
    ];
    let data = match crate::feedback::submit_ticket_multipart(
        client,
        base_url,
        "/ticket/submit",
        fields,
        &request.files,
    )
    .await
    {
        Ok(data) => data,
        Err(error) => return error.into(),
    };
    let response: crate::ticket::SubmitTicketResponse = match serde_json::from_value(data) {
        Ok(response) => response,
        Err(_) => return bad_response(),
    };
    if response.id.is_empty() {
        return error("BAD_RESPONSE", "服务器没有返回工单号");
    }
    let store = TicketStore::new(store_path);
    if let Err(failure) = store.upsert(&response.id, &response.ticket_secret, now_ms()) {
        return error("IO", format!("工单已提交，但本地保存失败: {failure}"));
    }
    Envelope::ok(json!({ "id": response.id }))
}

pub async fn detail(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    id: &str,
) -> Envelope {
    let id = id.trim();
    if id.is_empty() {
        return invalid_params("缺少工单号");
    }
    let store = TicketStore::new(store_path);
    let secret = store.secret_of(id);
    let mut query = vec![("id".to_owned(), id.to_owned())];
    if !secret.is_empty() {
        query.push(("secret".to_owned(), secret));
    }
    let mut query_values = QueryValues::new();
    for (key, value) in query {
        query_values.set(key, value);
    }
    let mut data = match client
        .get::<Value>(base_url, "/ticket/detail", &query_values)
        .await
    {
        Ok(data) => data,
        Err(error) => return error.into(),
    };
    let _ = client
        .post::<Value>(
            base_url,
            "/ticket/viewed",
            &json!({ "id": id, "secret": store.secret_of(id) }),
        )
        .await;
    let _ = store.patch(id, |ticket| ticket.has_unread = false);
    if !data.is_object() {
        data = json!({});
    }
    if let Some(object) = data.as_object_mut() {
        object.insert("id".to_owned(), json!(id));
    }
    Envelope::ok(data)
}

pub async fn reply(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    request_json: &str,
) -> Envelope {
    let request: crate::ticket::ReplyTicketRequest = match parse_json_params(request_json) {
        Ok(request) => request,
        Err(error) => return invalid_params(error.to_string()),
    };
    let id = request.id.trim().to_owned();
    if id.is_empty() {
        return invalid_params("缺少工单号");
    }
    let text = request.text.trim().to_owned();
    if text.is_empty() && request.files.is_empty() {
        return file_error("TICKET_EMPTY", EMPTY_MESSAGE);
    }
    if let Err(failure) = check_ticket_files(&request.files) {
        return match failure {
            crate::ticket::TicketFileError::Invalid(name) => {
                error("INVALID_FILE", format!("附件读不到：{name}"))
            }
            crate::ticket::TicketFileError::TooLarge => {
                let total: u64 = request
                    .files
                    .iter()
                    .filter_map(|path| std::fs::metadata(path).ok())
                    .map(|metadata| metadata.len())
                    .sum();
                error(
                    "TICKET_TOO_LARGE",
                    format!(
                        "附件合计 {:.1} MB，超过 500MB 上限",
                        total as f64 / (1 << 20) as f64
                    ),
                )
            }
        };
    }
    let store = TicketStore::new(store_path);
    let fields = vec![
        ("id".to_owned(), id.clone()),
        ("text".to_owned(), text),
        ("secret".to_owned(), store.secret_of(&id)),
    ];
    if let Err(error) = crate::feedback::submit_ticket_multipart(
        client,
        base_url,
        "/ticket/reply",
        fields,
        &request.files,
    )
    .await
    {
        return error.into();
    }
    let now = now_ms();
    let _ = store.patch(&id, |ticket| ticket.last_time_ms = now);
    Envelope::ok(json!({ "id": id }))
}

pub async fn retract(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    request_json: &str,
) -> Envelope {
    let request: crate::ticket::RetractTicketRequest = match parse_json_params(request_json) {
        Ok(request) => request,
        Err(error) => return invalid_params(error.to_string()),
    };
    let id = request.id.trim().to_owned();
    let msg = request.msg.trim().to_owned();
    if id.is_empty() || msg.is_empty() {
        return invalid_params("缺少工单号或消息号");
    }
    let store = TicketStore::new(store_path);
    if let Err(error) = client
        .post::<Value>(
            base_url,
            "/ticket/retract",
            &json!({ "id": id, "msg": msg, "secret": store.secret_of(&id) }),
        )
        .await
    {
        return error.into();
    }
    Envelope::ok(json!({ "id": id, "msg": msg }))
}

pub async fn viewed(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    id: &str,
) -> Envelope {
    let id = id.trim();
    if id.is_empty() {
        return invalid_params("缺少工单号");
    }
    let store = TicketStore::new(store_path);
    let result = client
        .post::<Value>(
            base_url,
            "/ticket/viewed",
            &json!({ "id": id, "secret": store.secret_of(id) }),
        )
        .await;
    let _ = store.patch(id, |ticket| ticket.has_unread = false);
    if let Err(error) = result {
        return error.into();
    }
    Envelope::ok(json!({ "ok": true }))
}

pub async fn delete(
    store_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    id: &str,
) -> Envelope {
    let id = id.trim();
    if id.is_empty() {
        return invalid_params("缺少工单号");
    }
    let store = TicketStore::new(store_path);
    if let Err(error) = client
        .post::<Value>(
            base_url,
            "/ticket/delete",
            &json!({ "id": id, "secret": store.secret_of(id) }),
        )
        .await
    {
        return error.into();
    }
    let _ = store.patch(id, |ticket| {
        ticket.deleted = true;
        ticket.has_unread = false;
    });
    Envelope::ok(json!({ "id": id }))
}

pub async fn feedback_submit(
    settings_path: &std::path::Path,
    client: &ApiClient,
    base_url: &str,
    request_json: &str,
    _timeout: std::time::Duration,
) -> Envelope {
    let request: crate::feedback::FeedbackSubmitRequest = match parse_json_params(request_json) {
        Ok(request) => request,
        Err(error) => return invalid_params(error.to_string()),
    };
    let description = request.description.trim().to_owned();
    let logs = if request.include_logs.unwrap_or(true) {
        crate::feedback::feedback_default_log_files(
            settings_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new(".")),
        )
    } else {
        Vec::new()
    };
    let (merged, total) = feedback_merge_files(&request.files, &logs);
    if total > FEEDBACK_MAX_TOTAL_BYTES {
        return error(
            "FEEDBACK_TOO_LARGE",
            format!(
                "附件合计 {:.1} MB，超过 500MB 上限",
                total as f64 / (1 << 20) as f64
            ),
        );
    }
    if description.is_empty() && merged.is_empty() {
        return error("FEEDBACK_EMPTY", EMPTY_MESSAGE);
    }
    let fields = vec![
        ("description".to_owned(), description),
        ("client".to_owned(), "mod".to_owned()),
        ("clientInfo".to_owned(), feedback_build_client_info()),
    ];
    let result =
        crate::feedback::submit_feedback_multipart(client, base_url, fields, &merged).await;
    match result {
        Ok(()) => Envelope::ok(json!({ "ok": true })),
        Err(failure) if failure.code == "RATE_LIMITED" => {
            let wait = crate::feedback::retry_after_seconds(&failure.message).unwrap_or(600);
            error("RATE_LIMITED", format!("提交太频繁，请 {wait} 秒后再试"))
        }
        Err(failure) => error(&failure.code, format!("反馈提交失败（{}）", failure.code)),
    }
}

#[cfg(test)]
mod tests;
