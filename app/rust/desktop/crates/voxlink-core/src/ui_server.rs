use axum::{
    extract::ws::Message,
    extract::{DefaultBodyLimit, Multipart, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use futures_util::{sink::SinkExt, stream::StreamExt};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;

use crate::contract::Envelope;
use crate::language::LanguageStore;
use crate::modsync::{ModSyncEntry, ModSyncGateRequest, ModSyncSettingsInput};
use crate::service::ServiceState;
use crate::settings::AppSettings;

#[derive(RustEmbed)]
// RustEmbed 不解析环境变量，只能用相对 CRATE 根的字面路径；
// 层级为 app/rust/desktop/crates/voxlink-core -> app/rust/desktop/frontend-mobile/dist（上 2 级）。
#[folder = "../../frontend-mobile/dist/"]
struct MobileAssets;

#[derive(Clone)]
pub struct UiServer {
    pub state: Arc<ServiceState>,
    token: Arc<String>,
    languages: Arc<LanguageStore>,
}

impl UiServer {
    pub fn new(state: Arc<ServiceState>) -> Self {
        let token = hex::encode(rand::random::<[u8; 16]>());
        Self {
            state,
            token: Arc::new(token),
            languages: Arc::new(LanguageStore::embedded()),
        }
    }

    pub fn with_token(state: Arc<ServiceState>, token: String) -> Self {
        Self {
            state,
            token: Arc::new(token),
            languages: Arc::new(LanguageStore::embedded()),
        }
    }

    fn router(&self) -> Router {
        let no_store = tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        Router::new()
            .route("/ws", get(ws_handler))
            .route(
                "/api/upload",
                post(upload_handler).layer(DefaultBodyLimit::max(200 * 1024 * 1024)),
            )
            .route("/api/lang", get(lang_handler))
            .route("/api/{method}", post(api_handler))
            .fallback(get(static_handler))
            .layer(no_store)
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .with_state(self.clone())
    }

    pub async fn serve(
        &self,
        port: u16,
        portfile: Option<PathBuf>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let actual_port = listener.local_addr()?.port();
        if let Some(path) = portfile {
            write_portfile(&path, actual_port, &self.token).await?;
        }
        axum::serve(listener, self.router())
            .with_graceful_shutdown(wait_shutdown(shutdown))
            .await?;
        self.state.logs.shutdown();
        Ok(())
    }

    fn authorize(&self, query_token: Option<&str>, header_token: Option<&str>) -> bool {
        let supplied = query_token.or(header_token).unwrap_or_default();
        subtle_equals(supplied.as_bytes(), self.token.as_bytes())
    }
}

fn subtle_equals(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

async fn write_portfile(path: &Path, port: u16, token: &str) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let data = serde_json::to_vec(&json!({"port": port, "token": token}))?;
    tokio::fs::write(&temporary, data).await?;
    tokio::fs::rename(temporary, path).await?;
    Ok(())
}

async fn wait_shutdown(mut shutdown: tokio::sync::watch::Receiver<bool>) {
    let _ = shutdown.changed().await;
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let envelope = serde_json::json!({
        "ok": false,
        "error": code,
        "code": code,
        "message": message.into()
    })
    .to_string();
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        envelope,
    )
        .into_response()
}

async fn api_handler(
    State(server): State<UiServer>,
    axum::extract::Path(method): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    body: String,
) -> Response {
    if !server.authorize(
        query.get("token").map(String::as_str),
        headers.get("X-VoxLink-Token").and_then(|v| v.to_str().ok()),
    ) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "缺少或错误的访问令牌",
        );
    }
    api_output(&server, &method, &body)
        .await
        .to_json_string()
        .into_response()
}

async fn api_output(server: &UiServer, method: &str, body: &str) -> Envelope {
    match method {
        "GetSettings" => Envelope::ok(settings_value()),
        "SaveSettings" => match serde_json::from_str::<Value>(body) {
            Ok(patch) => match save_settings_patch(&patch) {
                Ok(()) => {
                    if let Some(enabled) = patch.get("logUploadEnabled").and_then(Value::as_bool) {
                        server.state.logs.set_enabled(enabled);
                    }
                    Envelope::ok(settings_value())
                }
                Err(error) => error.into_envelope(),
            },
            Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
        },
        "GetLangPack" => language_pack(server, body),
        "GetCategories" => server.state.lobby.get_categories().await,
        "ListRooms" => {
            server
                .state
                .lobby
                .list_rooms_value(serde_json::from_str(body).unwrap_or(Value::Null))
                .await
        }
        "RoomInfo" => {
            server
                .state
                .lobby
                .room_info(&field_or_raw(body, "code"))
                .await
        }
        "RelayStatus" => server.state.lobby.relay_status().await,
        "RelayList" => server.state.lobby.relay_list().await,
        "GetStun" => server.state.lobby.get_stun().await,
        "GetSessionState" => Envelope::ok(server.state.session_snapshot()),
        "GetConnState" => Envelope::ok(server.state.conn_snapshot()),
        "CreateRoom" => match serde_json::from_str::<crate::session::CreateRoomRequest>(body) {
            Ok(request) => {
                let services = server.state.session_services();
                match server.state.session.create_room(request, &services).await {
                    Ok(data) => Envelope::ok(data),
                    Err(error) => error.into(),
                }
            }
            Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
        },
        "JoinRoom" => match serde_json::from_str::<crate::session::JoinRoomRequest>(body) {
            Ok(request) => {
                let services = server.state.session_services();
                match server.state.session.join_room(request, &services).await {
                    Ok(data) => Envelope::ok(data),
                    Err(error) => error.into(),
                }
            }
            Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
        },
        "LeaveRoom" => {
            let services = server.state.session_services();
            Envelope::ok(server.state.session.leave_room(&services).await)
        }
        "SendRoomUpdate" => {
            let parsed = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
            let services = server.state.session_services();
            match server
                .state
                .session
                .send_room_update(parsed, &services)
                .await
            {
                Ok(data) => Envelope::ok(data),
                Err(error) => error.into(),
            }
        }
        "DetectMcPorts" => match crate::platform::detect_mc_ports().await {
            Ok(data) => Envelope::ok(data),
            Err(error) => error.into_envelope(),
        },
        "DetectGamePort" => match parse_port_input(body) {
            Some(port) => Envelope::ok(crate::platform::detect_game_port(port).await),
            None => Envelope::error(
                crate::ErrorCode::InvalidParams,
                "端口号无效（应为 1-65535）",
            ),
        },
        "GetRoomMods" => {
            let code = field_or_raw(body, "code");
            if code.is_empty() {
                Envelope::error(crate::ErrorCode::InvalidParams, "房间码不能为空")
            } else {
                match server
                    .state
                    .api
                    .post::<Value>(
                        &server.state.lobby.base_url,
                        "/room/mods",
                        &json!({"code": code}),
                    )
                    .await
                {
                    Ok(data) => Envelope::ok(data),
                    Err(error) => error.into(),
                }
            }
        }
        "TicketList" => crate::ticket::list(server.state.tickets_path()).await,
        "TicketPoll" => {
            crate::ticket::poll(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
            )
            .await
        }
        "TicketSubmit" => {
            crate::ticket::submit(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                body,
            )
            .await
        }
        "TicketDetail" => {
            crate::ticket::detail(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                &field_or_raw(body, "id"),
            )
            .await
        }
        "TicketReply" => {
            crate::ticket::reply(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                body,
            )
            .await
        }
        "TicketRetract" => {
            crate::ticket::retract(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                body,
            )
            .await
        }
        "TicketViewed" => {
            crate::ticket::viewed(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                &field_or_raw(body, "id"),
            )
            .await
        }
        "TicketDelete" => {
            crate::ticket::delete(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                &field_or_raw(body, "id"),
            )
            .await
        }
        "FeedbackSubmit" => {
            crate::ticket::feedback_submit(
                server.state.tickets_path(),
                &server.state.api,
                &server.state.lobby.base_url,
                body,
                std::time::Duration::from_secs(1800),
            )
            .await
        }
        "LogInfo" => Envelope::ok(log_info_payload()),
        "ClearLogs" => Envelope::ok(clear_logs_payload()),
        "SetLogDir" => {
            let dir = match parse_json_argument(body) {
                Some(Value::String(dir)) => dir,
                Some(Value::Object(object)) => object
                    .get("dir")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                _ => body.trim().to_owned(),
            };
            let path = crate::settings::default_settings_path();
            let mut settings = AppSettings::load(&path);
            settings.log_dir = dir.trim().to_owned();
            match settings.save(&path) {
                Ok(()) => Envelope::ok(json!({
                    "dir": settings.log_dir_path().to_string_lossy(),
                    "restartRequired": true
                })),
                Err(error) => error.into_envelope(),
            }
        }
        "OpenLogDir" => {
            let settings = AppSettings::load(crate::settings::default_settings_path());
            Envelope::ok(json!({
                "opened": false,
                "dir": settings.log_dir_path().to_string_lossy()
            }))
        }
        "LogUploadStatus" => {
            let status = server.state.logs.status();
            Envelope::ok(
                json!({"enabled":status.enabled,"uploaded":status.uploaded,"inRoom":status.in_room,"clientType":status.client_type}),
            )
        }
        "LogUploadSetEnabled" => {
            let Some(enabled) = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|value| value.get("enabled").and_then(Value::as_bool))
            else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "enabled 必须是布尔值");
            };
            match save_log_upload_enabled(enabled) {
                Ok(()) => {
                    server.state.logs.set_enabled(enabled);
                    Envelope::ok(json!({"enabled": enabled}))
                }
                Err(error) => error.into_envelope(),
            }
        }
        "CheckUpdate" => Envelope::ok(server.state.updates.check_update().await),
        "GetModSyncSettings" => modsync_result(server.state.modsync.get_settings().await),
        "SaveModSyncSettings" => {
            let Some(value) = parse_json_argument(body) else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "ModSync 设置参数无效");
            };
            match ModSyncSettingsInput::from_json(value) {
                Ok(settings) => modsync_result(server.state.modsync.save_settings(settings).await),
                Err(error) => error.into(),
            }
        }
        "InferInstanceFromDir" => {
            let Some(value) = parse_json_argument(body) else {
                return Envelope::error(
                    crate::ErrorCode::InvalidParams,
                    "InferInstanceFromDir 参数无效",
                );
            };
            let Some(mods_dir) = value.get("modsDir").and_then(Value::as_str) else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "modsDir 必须是字符串");
            };
            modsync_result(server.state.modsync.infer_instance_from_dir(mods_dir).await)
        }
        "ModSyncGate" => {
            let Some(value) = parse_json_argument(body) else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "ModSyncGate 参数无效");
            };
            match serde_json::from_value::<ModSyncGateRequest>(value) {
                Ok(request) => modsync_result(server.state.modsync.gate(request).await),
                Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
            }
        }
        "ModSyncBypass" => {
            let Some(code) = modsync_room_code(body) else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "ModSyncBypass 参数无效");
            };
            modsync_result(server.state.modsync.bypass(code).await)
        }
        "ModSyncClearGate" => {
            let Some(code) = modsync_room_code(body) else {
                return Envelope::error(
                    crate::ErrorCode::InvalidParams,
                    "ModSyncClearGate 参数无效",
                );
            };
            modsync_result(server.state.modsync.clear_gate(code).await)
        }
        "ModSyncMarkSkipped" => {
            let Some(value) = parse_json_argument(body) else {
                return Envelope::error(
                    crate::ErrorCode::InvalidParams,
                    "ModSyncMarkSkipped 参数无效",
                );
            };
            match serde_json::from_value::<Vec<String>>(value) {
                Ok(keys) => modsync_result(server.state.modsync.mark_skipped(keys).await),
                Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
            }
        }
        "ModSyncTakePendingNote" => modsync_result(server.state.modsync.take_pending_note().await),
        "ModSyncDownload" => {
            let Some(value) = parse_json_argument(body) else {
                return Envelope::error(
                    crate::ErrorCode::InvalidParams,
                    "ModSyncDownload 参数无效",
                );
            };
            let Some(entries) = value.get("entries") else {
                return Envelope::error(crate::ErrorCode::InvalidParams, "entries 缺失");
            };
            match serde_json::from_value::<Vec<ModSyncEntry>>(entries.clone()) {
                Ok(entries) => modsync_result(server.state.modsync.start_download(entries).await),
                Err(error) => Envelope::error(crate::ErrorCode::InvalidParams, error.to_string()),
            }
        }
        "ModSyncCancelDownload" => modsync_result(server.state.modsync.cancel_download().await),
        "ModSyncDownloadState" => modsync_result(server.state.modsync.download_state().await),
        "ModSyncHostStatus" => modsync_result(server.state.modsync.host_status().await),
        "ModSyncRebuild" => modsync_result(server.state.modsync.rebuild().await),
        "GetUpdateState" => {
            let snapshot = server.state.updates.snapshot().await;
            Envelope::ok(
                json!({"info":snapshot.info,"downloading":snapshot.downloading,"progress":snapshot.progress,"version":snapshot.version,"phase":format!("{:?}",snapshot.phase).to_lowercase(),"staged":snapshot.staged,"installError":snapshot.info.error}),
            )
        }
        "StartUpdateDownload" => match server.state.updates.start_update_download().await {
            Ok(data) => Envelope::ok(data),
            Err((code, message)) => {
                Envelope::error(crate::ErrorCode::Internal, format!("{code}: {message}"))
            }
        },
        "ApplyUpdate" => match server.state.updates.apply_update().await {
            Ok(data) => Envelope::ok(data),
            Err((code, message)) => {
                Envelope::error(crate::ErrorCode::Internal, format!("{code}: {message}"))
            }
        },
        "FsList" => fs_list(body),
        // 开机自动检查更新（移植自 Go update.go:534 / Tauri 命令）。
        // 前端启动时必调；缺失会让「自动检查更新」在桌面与移动端全部静默失效。
        "AutoUpdateOnBoot" => auto_update_on_boot(&server.state).await,
        // 玩家选择「稍后更新 / 本版本不再提醒」（移植自 Tauri commands.rs:124）。
        "RememberUpdateChoice" => remember_update_choice(body),
        _ => serde_json::from_str::<Envelope>(
            &serde_json::json!({
                "ok": false,
                "error": "NO_SUCH_METHOD",
                "code": "NO_SUCH_METHOD",
                "message": format!("未知方法 {method}")
            })
            .to_string(),
        )
        .unwrap_or_else(|_| Envelope::error(crate::ErrorCode::Other, "未知方法")),
    }
}

fn parse_json_argument(body: &str) -> Option<Value> {
    serde_json::from_str::<Value>(body).ok()
}

fn modsync_room_code(body: &str) -> Option<String> {
    if let Some(code) = parse_json_argument(body).and_then(|value| match value {
        Value::String(code) => Some(code),
        Value::Object(object) => object
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }) {
        return Some(code.trim().to_owned());
    }
    Some(body.trim().to_owned())
}

fn modsync_result(result: Result<Value, crate::api::APIError>) -> Envelope {
    match result {
        Ok(value) => Envelope::from_api_value(value),
        Err(error) => error.into(),
    }
}

fn language_pack(server: &UiServer, body: &str) -> Envelope {
    let requested = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let settings = AppSettings::load(crate::settings::default_settings_path());
    let code = server.languages.resolve(&settings.language, &[&requested]);
    let strings = server.languages.pack(&code).cloned().unwrap_or_default();
    Envelope::ok(json!({"code":code,"strings":strings}))
}

fn save_settings_patch(patch: &Value) -> Result<(), crate::CoreError> {
    let path = crate::settings::default_settings_path();
    let mut settings = AppSettings::load(&path);
    settings.apply_patch(patch, |code| LanguageStore::embedded().pack(code).is_some())?;
    settings.save(&path)
}

fn save_log_upload_enabled(enabled: bool) -> Result<(), crate::CoreError> {
    let path = crate::settings::default_settings_path();
    let mut settings = AppSettings::load(&path);
    settings.log_upload_enabled = Some(enabled);
    settings.save(&path)
}

fn log_info_payload() -> Value {
    let settings = AppSettings::load(crate::settings::default_settings_path());
    let dir = settings.log_dir_path();
    let mut size_bytes = 0_u64;
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            size_bytes += size;
            files.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "size": size
            }));
        }
    }
    files.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or_default())
    });
    json!({
        "dir": dir.to_string_lossy(),
        "exists": dir.exists(),
        "sizeBytes": size_bytes,
        "files": files,
        "uploadEnabled": settings.log_upload_enabled(),
        "custom": !settings.log_dir.trim().is_empty()
    })
}

fn clear_logs_payload() -> Value {
    let settings = AppSettings::load(crate::settings::default_settings_path());
    let dir = settings.log_dir_path();
    let mut removed = 0_u32;
    let mut freed_bytes = 0_u64;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
                freed_bytes += size;
            }
        }
    }
    json!({"removed": removed, "freedBytes": freed_bytes})
}

fn settings_value() -> Value {
    let settings = AppSettings::load(crate::settings::default_settings_path());
    json!({
        "serverUrl": crate::DEFAULT_SERVER_URL,
        "theme": settings.theme,
        "language": settings.language,
        "languages": ["ar_sa","de_de","en_us","es_es","fr_fr","ja_jp","ko_kr","lzh","pt_br","ru_ru","zh_cn","zh_hk","zh_tw"],
        "version": crate::APP_VERSION,
        "clientTag": settings.client_tag,
        "relayEnabled": settings.relay_enabled(),
        "autoUPnP": settings.auto_upnp(),
        "autoUpdate": settings.auto_update(),
        "logUploadEnabled": settings.log_upload_enabled()
    })
}

fn parse_port_input(body: &str) -> Option<u16> {
    let raw = match serde_json::from_str::<Value>(body) {
        Ok(Value::Number(number)) => number.as_u64().map(|port| port.to_string()),
        Ok(Value::String(text)) => Some(text),
        Ok(Value::Object(object)) => object.get("port").and_then(|value| match value {
            Value::Number(number) => number.as_u64().map(|port| port.to_string()),
            Value::String(text) => Some(text.clone()),
            _ => None,
        }),
        _ => None,
    }
    .unwrap_or_else(|| field_or_raw(body, "port"));
    let port = raw.trim().parse::<u32>().ok()?;
    (1..=65535).contains(&port).then_some(port as u16)
}

fn field_or_raw(body: &str, field: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(text) = value.get(field).and_then(Value::as_str) {
            return text.trim().to_owned();
        }
        if value.is_string() {
            return value.as_str().unwrap_or_default().trim().to_owned();
        }
    }
    body.trim().to_owned()
}

async fn lang_handler(
    State(server): State<UiServer>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !server.authorize(query.get("token").map(String::as_str), None) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "缺少或错误的访问令牌",
        );
    }
    let settings = AppSettings::load(crate::settings::default_settings_path());
    let code = server.languages.resolve(
        &settings.language,
        &[query.get("code").map(String::as_str).unwrap_or_default()],
    );
    let strings = server.languages.pack(&code).cloned().unwrap_or_default();
    Envelope::ok(json!({"code":code,"strings":strings}))
        .to_json_string()
        .into_response()
}

async fn static_handler(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match MobileAssets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            ([(header::CONTENT_TYPE, mime.as_ref())], content.data).into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn upload_handler(
    State(server): State<UiServer>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    multipart: Multipart,
) -> Response {
    if !server.authorize(
        query.get("token").map(String::as_str),
        headers.get("X-VoxLink-Token").and_then(|v| v.to_str().ok()),
    ) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "缺少或错误的访问令牌",
        );
    }
    let mut multipart = multipart;
    let Some(field) = multipart.next_field().await.ok().flatten() else {
        return error_response(StatusCode::BAD_REQUEST, "INVALID_PARAMS", "缺少 file 字段");
    };
    if field.name() != Some("file") {
        return error_response(StatusCode::BAD_REQUEST, "INVALID_PARAMS", "缺少 file 字段");
    }
    let original = field.file_name().unwrap_or("attachment.bin").to_owned();
    let safe = sanitize_file_name(&original);
    let directory = crate::settings::home_dir().join("attachments");
    if let Err(error) = tokio::fs::create_dir_all(&directory).await {
        return Envelope::error(crate::ErrorCode::Io, error.to_string())
            .to_json_string()
            .into_response();
    }
    let name = format!("{}_{safe}", now_ms());
    let path = directory.join(name);
    let bytes = match field.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Envelope::error(crate::ErrorCode::InvalidParams, error.to_string())
                .to_json_string()
                .into_response()
        }
    };
    if let Err(error) = tokio::fs::write(&path, bytes).await {
        return Envelope::error(crate::ErrorCode::Io, error.to_string())
            .to_json_string()
            .into_response();
    }
    Envelope::ok(json!({"path":path,"name":original}))
        .to_json_string()
        .into_response()
}

fn sanitize_file_name(name: &str) -> String {
    let normalized = name.replace('\\', "/");
    let base = Path::new(&normalized)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("attachment.bin");
    let clean = base
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect::<String>();
    if clean.is_empty() || clean == "." {
        "attachment.bin".to_owned()
    } else {
        clean
    }
}

/// 开机自动检查更新（移植 Go `App.AutoUpdateOnBoot`）。
///
/// 语义：只有 `autoUpdate` 开着、且上一轮不是"本版本不再提醒"时才真正请求；
/// 否则直接返回 `prompt:false`，不打扰玩家也不消耗一次网络往返。
pub async fn auto_update_on_boot(state: &Arc<ServiceState>) -> Envelope {
    let settings = crate::settings::AppSettings::load(crate::settings::default_settings_path());
    if !settings.auto_update() {
        return Envelope::ok(json!({"prompt": false, "version": crate::APP_VERSION}));
    }
    let info = state.updates.check_update().await;
    let skip_for = settings
        .update_prompt_at
        .strip_prefix("skip:")
        .unwrap_or_default()
        .to_owned();
    if !skip_for.is_empty() && skip_for == info.version {
        return Envelope::ok(json!({
            "prompt": false,
            "version": crate::APP_VERSION,
            "info": info,
        }));
    }
    let prompt = info.available && !info.download_url.is_empty();
    Envelope::ok(json!({
        "prompt": prompt,
        "version": crate::APP_VERSION,
        "info": info,
    }))
}

/// 记住玩家的更新选择（移植 Go `App.RememberUpdateChoice`）。
/// body 形如 `{"choice":"later","version":"1.0.4"}`、`["later","1.0.4"]` 或单独的 `"later"`。
fn remember_update_choice(body: &str) -> Envelope {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let (choice, version) = match &parsed {
        Value::Array(items) => (
            items.first().and_then(Value::as_str).unwrap_or_default(),
            items.get(1).and_then(Value::as_str).unwrap_or_default(),
        ),
        Value::String(choice) => (choice.as_str(), ""),
        _ => (
            parsed
                .get("choice")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            parsed
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
    };
    // 对齐 Go update.go：later=下次启动再提醒；skip=skip:<version> 该版本不再提醒。
    let value = match choice {
        "later" => "later".to_owned(),
        "skip" => format!("skip:{}", version.trim()),
        _ => return Envelope::error(crate::ErrorCode::InvalidParams, "更新提醒参数无效"),
    };
    let mut patch = serde_json::Map::new();
    patch.insert("updatePromptAt".to_owned(), Value::String(value));
    match save_settings_patch(&Value::Object(patch)) {
        Ok(()) => Envelope::ok(settings_value()),
        Err(error) => error.into_envelope(),
    }
}

fn fs_list(body: &str) -> Envelope {
    let requested = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            if let Some(path) = value.get("path").and_then(Value::as_str) {
                return Some(path.to_owned());
            }
            value.as_str().map(str::to_owned)
        })
        .unwrap_or_default();
    let roots = allowed_roots();
    if requested.trim().is_empty() {
        return Envelope::ok(json!({"path":"","parent":"","roots":roots,"entries":[]}));
    }
    let target = PathBuf::from(requested);
    if !target.is_dir() || !path_under_roots(&target, &roots) {
        return Envelope::error(crate::ErrorCode::Io, "目录不存在或不在允许访问的范围内");
    }
    let Ok(read) = std::fs::read_dir(&target) else {
        return Envelope::error(crate::ErrorCode::Io, "读取目录失败");
    };
    let mut directories = Vec::new();
    let mut files = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path().to_string_lossy().into_owned();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => directories.push(json!({
                "name": name,
                "path": path,
                "isDir": true
            })),
            Ok(kind) if kind.is_file() => files.push(json!({
                "name": name,
                "path": path,
                "isDir": false,
                "size": entry.metadata().map(|metadata| metadata.len()).unwrap_or(0)
            })),
            _ => {}
        }
    }
    directories.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    files.sort_by(|left, right| left["name"].as_str().cmp(&right["name"].as_str()));
    directories.extend(files);
    let parent = target
        .parent()
        .filter(|parent| path_under_roots(parent, &roots))
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    Envelope::ok(json!({
        "path": target.to_string_lossy(),
        "parent": parent,
        "entries": directories
    }))
}

fn allowed_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(ext) = std::env::var_os("VOXLINK_EXT_ROOT") {
        roots.push(PathBuf::from(ext));
    }
    roots.push(crate::settings::home_dir());
    if let Some(root) = dirs::home_dir() {
        roots.push(root);
    }
    roots
        .into_iter()
        .filter(|root| !root.as_os_str().is_empty())
        .map(|root| root.canonicalize().unwrap_or(root))
        .collect()
}

fn path_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let normalized = path.canonicalize().unwrap_or_else(|_| normalize_path(path));
    roots.iter().any(|root| {
        normalized.starts_with(root.canonicalize().unwrap_or_else(|_| normalize_path(root)))
    })
}

fn normalize_path(path: &Path) -> PathBuf {
    path.components().fold(PathBuf::new(), |mut acc, part| {
        match part {
            std::path::Component::ParentDir => {
                acc.pop();
            }
            std::path::Component::CurDir => {}
            other => acc.push(other.as_os_str()),
        }
        acc
    })
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

async fn ws_handler(
    State(server): State<UiServer>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
    ws: axum::extract::WebSocketUpgrade,
) -> Response {
    if !server.authorize(
        query.get("token").map(String::as_str),
        headers.get("X-VoxLink-Token").and_then(|v| v.to_str().ok()),
    ) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "缺少或错误的访问令牌",
        );
    }
    ws.on_upgrade(move |socket| async move {
        let (mut sender, mut receiver) = socket.split();
        let mut events = server.state.events.subscribe();
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Ok(event) = event else { break };
                    let frame = json!({"event":event.event,"data":event.data,"ts":event.ts}).to_string();
                    if sender.send(Message::Text(frame.into())).await.is_err() { break; }
                }
                message = receiver.next() => {
                    let Some(Ok(message)) = message else { break };
                    if matches!(message, Message::Close(_)) { break; }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logupload::{LogUploadConfig, LogUploadManager};
    use crate::modsync::{ModSyncModrinthClient, ModSyncService};
    use std::collections::BTreeMap;
    use std::fs;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    static HOME_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

    struct HomeOverride {
        previous: Option<std::ffi::OsString>,
        _guard: MutexGuard<'static, ()>,
    }

    impl HomeOverride {
        fn enter() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let lock = HOME_LOCK.get_or_init(|| Mutex::new(()));
            let guard = lock.lock().unwrap_or_else(|error| error.into_inner());
            let previous = std::env::var_os("VOXLINK_HOME");
            let slot = std::env::temp_dir().join(format!(
                "voxlink-ui-home-{}-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&slot).unwrap();
            std::env::set_var("VOXLINK_HOME", &slot);
            Self {
                previous,
                _guard: guard,
            }
        }
    }

    impl Drop for HomeOverride {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var("VOXLINK_HOME", value),
                None => std::env::remove_var("VOXLINK_HOME"),
            }
        }
    }

    fn test_server() -> UiServer {
        let _home_override = HomeOverride::enter();
        let state = Arc::new(ServiceState::new());
        state.start_event_bridges();
        UiServer::with_token(state, "test-token".to_owned())
    }

    struct UiModrinthClient;

    impl ModSyncModrinthClient for UiModrinthClient {
        fn versions_from_sha1<'a>(
            &'a self,
            _sha1_list: &'a [String],
        ) -> Pin<Box<dyn Future<Output = BTreeMap<String, Value>> + Send + 'a>> {
            Box::pin(async { BTreeMap::new() })
        }

        fn projects_by_ids<'a>(
            &'a self,
            _ids: &'a [String],
        ) -> Pin<Box<dyn Future<Output = BTreeMap<String, Value>> + Send + 'a>> {
            Box::pin(async { BTreeMap::new() })
        }
    }

    fn isolated_modsync_state() -> ServiceState {
        let home =
            std::env::temp_dir().join(format!("voxlink-ui-modsync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let service =
            ModSyncService::with_modrinth(home, "http://127.0.0.1:1", Arc::new(UiModrinthClient))
                .unwrap();
        ServiceState {
            lobby: crate::lobby::Lobby::default_url(),
            api: crate::api::ApiClient::new(),
            tickets_path: PathBuf::new(),
            logs: LogUploadManager::new(LogUploadConfig::new(
                std::env::temp_dir().join(format!("voxlink-ui-logs-{}", uuid::Uuid::new_v4())),
            )),
            updates: crate::update::UpdateManager::new(crate::update::UpdateConfig::default()),
            modsync: service,
            events: crate::events::EventBus::default(),
            session: crate::session::SessionCoordinator::new(),
            conn_state: Arc::new(std::sync::RwLock::new(crate::events::ConnState::default())),
        }
    }

    #[test]
    fn token_comparison_is_constant_time_shape() {
        assert!(subtle_equals(b"abc", b"abc"));
        assert!(!subtle_equals(b"abc", b"abd"));
        assert!(!subtle_equals(b"abc", b"ab"));
    }

    #[test]
    fn filename_sanitization_blocks_paths() {
        assert_eq!(sanitize_file_name("../../secret.txt"), "secret.txt");
        // Windows 的 Path::file_name 把 ':' 当驱动器分隔符（"a:b*.jar" → "b*.jar"），
        // Unix 上 ':' 只是普通字符 → 断言按平台走。
        #[cfg(windows)]
        assert_eq!(sanitize_file_name("a:b*.jar"), "b_.jar");
        #[cfg(unix)]
        assert_eq!(sanitize_file_name("a:b*.jar"), "a_b_.jar");
    }

    #[tokio::test]
    async fn log_info_clear_logs_and_set_dir_routes_work() {
        let _home = HomeOverride::enter();
        let server = UiServer::with_token(Arc::new(ServiceState::new()), "test-token".to_owned());
        let dir = crate::settings::home_dir().join("logs");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.log"), b"hello").unwrap();
        fs::write(dir.join("b.log"), b"world!").unwrap();

        let info = api_output(&server, "LogInfo", "{}").await;
        let info: Value = serde_json::from_str(&info.to_json_string()).unwrap();
        assert_eq!(info["ok"], true);
        assert_eq!(info["data"]["files"].as_array().unwrap().len(), 2);
        assert_eq!(info["data"]["sizeBytes"], 11);
        assert_eq!(info["data"]["custom"], false);

        let cleared = api_output(&server, "ClearLogs", "{}").await;
        let cleared: Value = serde_json::from_str(&cleared.to_json_string()).unwrap();
        assert_eq!(cleared["ok"], true);
        assert_eq!(cleared["data"]["removed"], 2);
        assert_eq!(cleared["data"]["freedBytes"], 11);
        assert!(!dir.join("a.log").exists());

        let custom = dir.join("custom-logs");
        let changed = api_output(
            &server,
            "SetLogDir",
            &serde_json::json!({"dir": custom.to_string_lossy()}).to_string(),
        )
        .await;
        let changed: Value = serde_json::from_str(&changed.to_json_string()).unwrap();
        assert_eq!(changed["ok"], true);
        assert_eq!(changed["data"]["dir"], custom.to_string_lossy().as_ref());
        let info = api_output(&server, "LogInfo", "{}").await;
        let info: Value = serde_json::from_str(&info.to_json_string()).unwrap();
        assert_eq!(info["data"]["custom"], true);
        assert_eq!(info["data"]["dir"], custom.to_string_lossy().as_ref());
    }

    #[test]
    fn parse_port_input_accepts_number_string_and_object() {
        assert_eq!(parse_port_input("25565"), Some(25565));
        assert_eq!(parse_port_input("\"65239\""), Some(65239));
        assert_eq!(parse_port_input(r#"{"port":19132}"#), Some(19132));
        assert_eq!(parse_port_input(r#"{"port":"25565"}"#), Some(25565));
        assert_eq!(parse_port_input("0"), None);
        assert_eq!(parse_port_input("70000"), None);
        assert_eq!(parse_port_input("abc"), None);
    }

    #[test]
    fn field_or_raw_matches_go() {
        assert_eq!(field_or_raw(r#"{"code":"ABC234"}"#, "code"), "ABC234");
        assert_eq!(field_or_raw(" ABC234 ", "code"), "ABC234");
    }

    #[test]
    fn fs_list_returns_path_parent_and_sorted_entries() {
        let _home = HomeOverride::enter();
        let root = crate::settings::home_dir();
        let directory = root.join("mods");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("z.jar"), b"1234").unwrap();
        fs::write(directory.join("a.log"), b"12").unwrap();
        fs::create_dir(directory.join("folder")).unwrap();

        let envelope =
            fs_list(&serde_json::json!({"path": directory.to_string_lossy()}).to_string());
        let value = serde_json::to_value(envelope).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["data"]["path"], directory.to_string_lossy().as_ref());
        assert_eq!(value["data"]["parent"], root.to_string_lossy().as_ref());
        let entries = value["data"]["entries"].as_array().unwrap();
        assert_eq!(entries[0]["name"], "folder");
        assert_eq!(entries[0]["isDir"], true);
        assert_eq!(entries[1]["name"], "a.log");
        assert_eq!(entries[1]["size"], 2);
        assert_eq!(entries[2]["name"], "z.jar");
        assert!(entries.iter().all(|entry| entry.get("path").is_some()));

        // 不存在的路径必须被拒。用 home 下的不存在子目录：它一定在允许根内
        // （走 is_dir 短路），不依赖 temp_dir 在各平台的差异。
        let denied = serde_json::to_value(fs_list(
            &serde_json::json!({"path": root.join("mods-missing").to_string_lossy()}).to_string(),
        ))
        .unwrap();
        assert_eq!(denied["ok"], false, "不存在的目录应被拒：{denied}");
        // 前缀陷阱：字符串 startsWith 会让 mods-evil 误匹配 mods，
        // 按路径组件比较则必须不匹配（根这里是 mods 目录，不是 home）。
        let mods_root = std::slice::from_ref(&directory);
        assert!(!path_under_roots(&root.join("mods-evil"), mods_root));
        assert!(path_under_roots(&directory, mods_root));
    }

    #[tokio::test]
    async fn log_upload_switch_persists_and_updates_runtime() {
        let home = HomeOverride::enter();
        let state = Arc::new(ServiceState::new());
        state.logs.restore_enabled(
            AppSettings::load(crate::settings::default_settings_path()).log_upload_enabled,
        );
        let server = UiServer::with_token(state.clone(), "test-token".to_owned());

        let response = api_output(&server, "LogUploadSetEnabled", r#"{"enabled":false}"#).await;
        let response: Value = serde_json::from_str(&response.to_json_string()).unwrap();
        assert_eq!(response, json!({"ok":true,"data":{"enabled":false}}));
        assert!(!server.state.logs.is_enabled());
        let settings = AppSettings::load(crate::settings::default_settings_path());
        assert!(!settings.log_upload_enabled());
        assert_eq!(settings_value()["logUploadEnabled"], false);

        let invalid = api_output(&server, "LogUploadSetEnabled", "{}").await;
        let invalid: Value = serde_json::from_str(&invalid.to_json_string()).unwrap();
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["code"], "INVALID_PARAMS");
        assert!(!server.state.logs.is_enabled());
        drop(home);
    }

    #[tokio::test]
    async fn modsync_dispatch_parses_strings_and_preserves_errors() {
        let state = Arc::new(isolated_modsync_state());
        state.start_event_bridges();
        let server = UiServer::with_token(state, "test-token".to_owned());

        let saved = api_output(
            &server,
            "SaveModSyncSettings",
            r#"{"instances":[],"activeInstance":"","joinRequiredModsCheck":false,"hostModSyncPublish":false}"#,
        )
        .await
        .to_json_string();
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved["ok"], true);
        assert_eq!(saved["data"]["configured"], false);

        let bypass = api_output(&server, "ModSyncBypass", r#""ABC234""#)
            .await
            .to_json_string();
        assert_eq!(
            serde_json::from_str::<Value>(&bypass).unwrap(),
            json!({"ok":true,"data":{"bypassed":true}})
        );
        let raw_bypass = api_output(&server, "ModSyncBypass", "ABC234")
            .await
            .to_json_string();
        assert_eq!(
            serde_json::from_str::<Value>(&raw_bypass).unwrap(),
            json!({"ok":true,"data":{"bypassed":true}})
        );
        let raw_cleared = api_output(&server, "ModSyncClearGate", "ABC234")
            .await
            .to_json_string();
        assert_eq!(
            serde_json::from_str::<Value>(&raw_cleared).unwrap(),
            json!({"ok":true,"data":{"cleared":true}})
        );
        let cleared = api_output(&server, "ModSyncClearGate", r#"{"code":"ABC234"}"#)
            .await
            .to_json_string();
        assert_eq!(
            serde_json::from_str::<Value>(&cleared).unwrap(),
            json!({"ok":true,"data":{"cleared":true}})
        );
        let skipped = api_output(&server, "ModSyncMarkSkipped", r#"["mod.jar"]"#)
            .await
            .to_json_string();
        assert_eq!(
            serde_json::from_str::<Value>(&skipped).unwrap(),
            json!({"ok":true,"data":{"skipped":1}})
        );

        let invalid = api_output(&server, "ModSyncMarkSkipped", "{}")
            .await
            .to_json_string();
        let invalid: Value = serde_json::from_str(&invalid).unwrap();
        assert_eq!(invalid["ok"], false);
        assert_eq!(invalid["code"], "INVALID_PARAMS");

        let gate_error =
            modsync_result(Err(crate::api::APIError::new("NOT_CONFIGURED", "尚未配置")))
                .to_json_string();
        let gate_error: Value = serde_json::from_str(&gate_error).unwrap();
        assert_eq!(gate_error["code"], "NOT_CONFIGURED");
    }

    #[tokio::test]
    async fn loopback_server_matches_android_handshake() {
        let directory = std::env::temp_dir().join(format!("voxlink-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let server = test_server();
        let portfile = directory.join("voxlink.port");
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let task_server = server.clone();
        let task_portfile = portfile.clone();
        let task =
            tokio::spawn(
                async move { task_server.serve(0, Some(task_portfile), shutdown_rx).await },
            );

        let handshake = loop {
            if let Ok(raw) = tokio::fs::read_to_string(&portfile).await {
                if let Ok(value) = serde_json::from_str::<Value>(&raw) {
                    break value;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let port = handshake["port"].as_u64().unwrap() as u16;
        let base = format!("http://127.0.0.1:{port}");

        let unauthorized = reqwest::Client::new()
            .post(format!("{base}/api/GetSettings"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = reqwest::Client::new()
            .post(format!("{base}/api/GetSettings?token=test-token"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let envelope: Value = response.json().await.unwrap();
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"]["version"], crate::APP_VERSION);

        let index = reqwest::Client::new()
            .get(format!("{base}/?token=test-token"))
            .send()
            .await
            .unwrap();
        assert_eq!(index.status(), StatusCode::OK);
        assert!(index.text().await.unwrap().contains("VoxLink"));

        let unauthorized = reqwest::Client::new()
            .post(format!("{base}/api/ModSyncTakePendingNote"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let response = reqwest::Client::new()
            .post(format!(
                "{base}/api/ModSyncTakePendingNote?token=test-token"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let envelope: Value = response.json().await.unwrap();
        assert_eq!(envelope, json!({"ok":true,"data":{"note":null}}));

        let mut socket =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws?token=test-token"))
                .await
                .unwrap()
                .0;
        server
            .state
            .events
            .emit("session:state", json!({"state":"idle"}));
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = frame.into_text().unwrap();
        assert!(text.contains("session:state"));
        assert!(text.contains("idle"));

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(directory);
    }
}
