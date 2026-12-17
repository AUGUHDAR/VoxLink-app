use serde_json::{json, Value};
use tauri::{DragDropEvent, Emitter, Manager, WebviewWindow, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use voxlink_core::api::APIError;
use voxlink_core::{
    modsync::{ModSyncEntry, ModSyncGateRequest, ModSyncSettingsInput},
    session::{CreateRoomRequest, JoinRoomRequest},
    Envelope, ErrorCode,
};

use crate::business::{self, BusinessState};
use crate::desktop;
use crate::lang;
use std::path::{Path, PathBuf};

use desktop::BackendState;
use lang::LangStore;

/// Compatibility endpoint used by the generated `window.go.main.App` methods.
/// Every method returns the same JSON string envelope as the Go/Wails bridge.
#[tauri::command]
async fn bridge_call(
    app: tauri::AppHandle,
    method: String,
    args: Vec<Value>,
) -> Result<String, String> {
    Ok(dispatch(&app, &method, args).await.to_json_string())
}

async fn dispatch(app: &tauri::AppHandle, method: &str, args: Vec<Value>) -> Envelope {
    let supplied = args.first().cloned().unwrap_or(Value::Null);
    match method {
        "GetSettings" => Envelope::ok(app.state::<BackendState>().settings()),
        "GetSessionState" => Envelope::ok(app.state::<BusinessState>().session_snapshot()),
        "GetConnState" => Envelope::ok(app.state::<BusinessState>().conn_snapshot()),
        "SaveSettings" => {
            let patch = if supplied.is_string() {
                match serde_json::from_str::<Value>(supplied.as_str().unwrap_or_default()) {
                    Ok(value) => value,
                    Err(error) => {
                        return Envelope::error(ErrorCode::InvalidParams, error.to_string())
                    }
                }
            } else {
                supplied
            };
            match app.state::<BackendState>().save(&patch) {
                Ok(settings) => {
                    let log_enabled = settings
                        .get("logUploadEnabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    app.state::<BusinessState>().logs.set_enabled(log_enabled);
                    Envelope::ok(settings)
                }
                Err(error) => error.into_envelope(),
            }
        }
        "GetLangPack" => {
            let requested = supplied.as_str().unwrap_or_default();
            let settings = app.state::<BackendState>().settings();
            Envelope::ok(
                app.state::<LangStore>()
                    .resolve(settings["language"].as_str().unwrap_or("auto"), requested),
            )
        }
        "GetCategories" => app.state::<BusinessState>().lobby.get_categories().await,
        "ListRooms" => {
            // 前端 VL.api("ListRooms", JSON.stringify({...})) 传的是 JSON 字符串，
            // 这里必须与移动端 ui_server 一样先拆包；原样丢给 serde 会得到
            // "invalid type: string ... expected struct ListRoomsQuery" → 大厅列表永不加载。
            let Some(query) = parse_json_argument(&supplied) else {
                return invalid_args("ListRooms 参数不是合法 JSON");
            };
            app.state::<BusinessState>()
                .lobby
                .list_rooms_value(query)
                .await
        }
        "RoomInfo" => {
            app.state::<BusinessState>()
                .lobby
                .room_info(&value_string(&supplied))
                .await
        }
        "RelayStatus" => app.state::<BusinessState>().lobby.relay_status().await,
        "RelayList" => app.state::<BusinessState>().lobby.relay_list().await,
        "GetStun" => app.state::<BusinessState>().lobby.get_stun().await,
        "CreateRoom" => create_room(app, supplied).await,
        "JoinRoom" => join_room(app, supplied).await,
        "LeaveRoom" => Envelope::ok(
            app.state::<BusinessState>()
                .session
                .leave_room(&app.state::<BusinessState>().session_services())
                .await,
        ),
        "SendRoomUpdate" => send_room_update(app, supplied).await,
        "GetRoomMods" => get_room_mods(app, &supplied).await,
        "DetectMcPorts" => detect_mc_ports().await,
        "TicketList" => {
            voxlink_core::ticket::list(app.state::<BusinessState>().tickets_path()).await
        }
        "TicketPoll" => ticket_poll(app).await,
        "TicketSubmit" => ticket_submit(app, &supplied).await,
        "TicketDetail" => ticket_detail(app, &supplied).await,
        "TicketReply" => ticket_reply(app, &supplied).await,
        "TicketRetract" => ticket_retract(app, &supplied).await,
        "TicketViewed" => ticket_viewed(app, &supplied).await,
        "TicketDelete" => ticket_delete(app, &supplied).await,
        "FeedbackSubmit" => feedback_submit(app, &supplied).await,
        "LogUploadStatus" => {
            let status = app.state::<BusinessState>().logs.status();
            Envelope::ok(serde_json::json!({
                "enabled": status.enabled,
                "uploaded": status.uploaded,
                "inRoom": status.in_room,
                "clientType": status.client_type
            }))
        }
        "LogUploadSetEnabled" => {
            let Some(enabled) = supplied.get("enabled").and_then(Value::as_bool) else {
                return invalid_args("enabled 必须是布尔值");
            };
            match set_log_upload_enabled(app, enabled) {
                Ok(()) => Envelope::ok(json!({"enabled": enabled})),
                Err(error) => error.into_envelope(),
            }
        }
        "RememberUpdateChoice" => {
            let choice = args.get(0).and_then(Value::as_str).unwrap_or_default();
            let version = args.get(1).and_then(Value::as_str).unwrap_or_default();
            // 对齐 Go update.go RememberUpdateChoice：
            //   later → 下次启动再提醒（auto_update_on_boot 会照常弹）
            //   skip  → skip:<version>，该版本不再提醒
            let value = match choice {
                "later" => "later".to_owned(),
                "skip" => format!("skip:{}", version.trim()),
                _ => return invalid_args("更新提醒参数无效"),
            };
            let mut patch = serde_json::Map::new();
            patch.insert("updatePromptAt".to_owned(), Value::String(value));
            match app.state::<BackendState>().save(&Value::Object(patch)) {
                Ok(data) => Envelope::ok(data),
                Err(error) => error.into_envelope(),
            }
        }
        "AutoUpdateOnBoot" => {
            voxlink_core::ui_server::auto_update_on_boot(&app.state::<BusinessState>().0).await
        }
        "CheckUpdate" => Envelope::ok(app.state::<BusinessState>().updates.check_update().await),
        "GetModSyncSettings" => {
            modsync_result(app.state::<BusinessState>().modsync.get_settings().await)
        }
        "SaveModSyncSettings" => {
            let Some(value) = parse_json_argument(&supplied) else {
                return invalid_args("SaveModSyncSettings 参数无效");
            };
            match ModSyncSettingsInput::from_json(value) {
                Ok(settings) => modsync_result(
                    app.state::<BusinessState>()
                        .modsync
                        .save_settings(settings)
                        .await,
                ),
                Err(error) => modsync_error(error),
            }
        }
        "InferInstanceFromDir" => {
            let Some(value) = parse_json_argument(&supplied) else {
                return invalid_args("InferInstanceFromDir 参数无效");
            };
            let Some(mods_dir) = value.get("modsDir").and_then(Value::as_str) else {
                return invalid_args("modsDir 必须是字符串");
            };
            modsync_result(
                app.state::<BusinessState>()
                    .modsync
                    .infer_instance_from_dir(mods_dir)
                    .await,
            )
        }
        "ModSyncGate" => {
            let Some(value) = parse_json_argument(&supplied) else {
                return invalid_args("ModSyncGate 参数无效");
            };
            match serde_json::from_value::<ModSyncGateRequest>(value) {
                Ok(request) => {
                    modsync_result(app.state::<BusinessState>().modsync.gate(request).await)
                }
                Err(error) => invalid_args(error.to_string()),
            }
        }
        "ModSyncBypass" => {
            let Some(code) = modsync_room_code(&supplied) else {
                return invalid_args("ModSyncBypass 参数无效");
            };
            modsync_result(app.state::<BusinessState>().modsync.bypass(code).await)
        }
        "ModSyncClearGate" => {
            let Some(code) = modsync_room_code(&supplied) else {
                return invalid_args("ModSyncClearGate 参数无效");
            };
            modsync_result(app.state::<BusinessState>().modsync.clear_gate(code).await)
        }
        "ModSyncMarkSkipped" => {
            let Some(value) = parse_json_argument(&supplied) else {
                return invalid_args("ModSyncMarkSkipped 参数无效");
            };
            match serde_json::from_value::<Vec<String>>(value) {
                Ok(keys) => modsync_result(
                    app.state::<BusinessState>()
                        .modsync
                        .mark_skipped(keys)
                        .await,
                ),
                Err(error) => invalid_args(error.to_string()),
            }
        }
        "ModSyncTakePendingNote" => modsync_result(
            app.state::<BusinessState>()
                .modsync
                .take_pending_note()
                .await,
        ),
        "ModSyncDownload" => {
            let Some(value) = parse_json_argument(&supplied) else {
                return invalid_args("ModSyncDownload 参数无效");
            };
            let Some(entries) = value.get("entries") else {
                return invalid_args("entries 缺失");
            };
            match serde_json::from_value::<Vec<ModSyncEntry>>(entries.clone()) {
                Ok(entries) => modsync_result(
                    app.state::<BusinessState>()
                        .modsync
                        .start_download(entries)
                        .await,
                ),
                Err(error) => invalid_args(error.to_string()),
            }
        }
        "ModSyncCancelDownload" => {
            modsync_result(app.state::<BusinessState>().modsync.cancel_download().await)
        }
        "ModSyncDownloadState" => {
            modsync_result(app.state::<BusinessState>().modsync.download_state().await)
        }
        "ModSyncHostStatus" => {
            modsync_result(app.state::<BusinessState>().modsync.host_status().await)
        }
        "ModSyncRebuild" => modsync_result(app.state::<BusinessState>().modsync.rebuild().await),
        "GetUpdateState" => {
            let snapshot = app.state::<BusinessState>().updates.snapshot().await;
            Envelope::ok(serde_json::json!({
                "info": snapshot.info,
                "downloading": snapshot.downloading,
                "progress": snapshot.progress,
                "version": snapshot.version,
                "phase": format!("{:?}", snapshot.phase).to_lowercase(),
                "staged": snapshot.staged,
                "installError": snapshot.info.error
            }))
        }
        "StartUpdateDownload" => match app
            .state::<BusinessState>()
            .updates
            .start_update_download()
            .await
        {
            Ok(data) => Envelope::ok(data),
            Err((code, message)) => {
                Envelope::error(ErrorCode::Internal, format!("{code}: {message}"))
            }
        },
        "ApplyUpdate" => match app.state::<BusinessState>().updates.apply_update().await {
            Ok(data) => Envelope::ok(data),
            Err((code, message)) => {
                Envelope::error(ErrorCode::Internal, format!("{code}: {message}"))
            }
        },
        "ResolveFileDropTarget" => resolve_drop_target(app, supplied),
        "SelectModsDir" => select_directory(app, "选择 mods 目录").await,
        "SelectDirectory" => select_directory(app, "选择目录").await,
        "TicketPickFiles" => select_files(app, "选择工单附件", usize::MAX).await,
        "FsList" => resolve_fs_list(&supplied),
        "OpenInBrowser" => open_browser(app, &supplied),
        "MinimizeWindow" => window_action(app, WindowAction::Minimize),
        "ToggleMaximizeWindow" => window_action(app, WindowAction::ToggleMaximize),
        "CloseWindow" | "QuitApp" | "Shutdown" => shutdown_app(app).await,
        "Ready" | "RuntimeReady" | "FrontendReady" => Envelope::ok(json!({ "ready": true })),
        _ => not_implemented(method),
    }
}

fn set_log_upload_enabled(
    app: &tauri::AppHandle,
    enabled: bool,
) -> Result<(), voxlink_core::CoreError> {
    // 先持久化，失败时保留内存开关，避免界面显示成功但重启后回退。
    app.state::<BackendState>()
        .set_log_upload_enabled(enabled)?;
    app.state::<BusinessState>().logs.set_enabled(enabled);
    Ok(())
}

async fn shutdown(state: &voxlink_core::service::ServiceState) {
    static CLEANUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = CLEANUP.lock().await;
    let _ = state.session.leave_room(&state.session_services()).await;
    state.modsync.clear_manifest_publisher();
    state.logs.shutdown();
}

async fn shutdown_app(app: &tauri::AppHandle) -> Envelope {
    shutdown(&app.state::<BusinessState>()).await;
    window_action(app, WindowAction::Close)
}

fn value_string(value: &Value) -> String {
    value.as_str().unwrap_or_default().trim().to_owned()
}

async fn create_room(app: &tauri::AppHandle, supplied: Value) -> Envelope {
    let Some(value) = parse_json_argument(&supplied) else {
        return invalid_args("CreateRoom 参数无效");
    };
    let request = match serde_json::from_value::<CreateRoomRequest>(value) {
        Ok(request) => request,
        Err(error) => return invalid_args(error.to_string()),
    };
    let state = app.state::<BusinessState>();
    match state
        .session
        .create_room(request, &state.session_services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => error.into(),
    }
}

async fn join_room(app: &tauri::AppHandle, supplied: Value) -> Envelope {
    let Some(value) = parse_json_argument(&supplied) else {
        return invalid_args("JoinRoom 参数无效");
    };
    let request = match serde_json::from_value::<JoinRoomRequest>(value) {
        Ok(request) => request,
        Err(error) => return invalid_args(error.to_string()),
    };
    let state = app.state::<BusinessState>();
    match state
        .session
        .join_room(request, &state.session_services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => error.into(),
    }
}

async fn send_room_update(app: &tauri::AppHandle, supplied: Value) -> Envelope {
    let Some(value) = parse_json_argument(&supplied) else {
        return invalid_args("SendRoomUpdate 参数无效");
    };
    let state = app.state::<BusinessState>();
    match state
        .session
        .send_room_update(value, &state.session_services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => error.into(),
    }
}

async fn get_room_mods(app: &tauri::AppHandle, supplied: &Value) -> Envelope {
    let code = value_string(supplied);
    if code.is_empty() {
        return invalid_args("房间码不能为空");
    }
    let state = app.state::<BusinessState>();
    let body = json!({"code":code});
    match state
        .api
        .post::<Value>(&state.lobby.base_url, "/room/mods", &body)
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => error.into(),
    }
}

async fn detect_mc_ports() -> Envelope {
    match voxlink_core::platform::detect_mc_ports().await {
        Ok(data) => Envelope::ok(data),
        Err(error) => error.into_envelope(),
    }
}

fn request_json(value: &Value) -> String {
    if value.is_string() {
        value.as_str().unwrap_or_default().to_owned()
    } else {
        value.to_string()
    }
}

fn parse_json_argument(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => Some(value.clone()),
    }
}

fn modsync_room_code(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.trim().to_owned()),
        Value::Object(object) => object
            .get("code")
            .and_then(Value::as_str)
            .map(|code| code.trim().to_owned()),
        _ => None,
    }
}

fn modsync_error(error: APIError) -> Envelope {
    error.into()
}

fn modsync_result(result: Result<Value, APIError>) -> Envelope {
    match result {
        Ok(value) => Envelope::from_api_value(value),
        Err(error) => modsync_error(error),
    }
}

async fn ticket_poll(app: &tauri::AppHandle) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::poll(state.tickets_path(), &state.api, &state.lobby.base_url).await
}

async fn ticket_submit(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::submit(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &request_json(value),
    )
    .await
}

async fn ticket_detail(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::detail(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &value_string(value),
    )
    .await
}

async fn ticket_reply(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::reply(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &request_json(value),
    )
    .await
}

async fn ticket_retract(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::retract(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &request_json(value),
    )
    .await
}

async fn ticket_viewed(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::viewed(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &value_string(value),
    )
    .await
}

async fn ticket_delete(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::delete(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &value_string(value),
    )
    .await
}

async fn feedback_submit(app: &tauri::AppHandle, value: &Value) -> Envelope {
    let state = app.state::<BusinessState>();
    voxlink_core::ticket::feedback_submit(
        state.tickets_path(),
        &state.api,
        &state.lobby.base_url,
        &request_json(value),
        std::time::Duration::from_secs(1800),
    )
    .await
}

fn not_implemented(method: &str) -> Envelope {
    Envelope::error(
        ErrorCode::Internal,
        format!("{method} 尚未实现（Tauri 阶段2骨架）"),
    )
}

fn invalid_args(message: impl Into<String>) -> Envelope {
    Envelope::error(ErrorCode::InvalidParams, message)
}

async fn select_directory(app: &tauri::AppHandle, title: &str) -> Envelope {
    let Some(window) = main_window(app) else {
        return Envelope::error(ErrorCode::NoBackend, "主窗口尚未就绪");
    };
    // Keep the UI thread responsive while the native picker is open.
    let (tx, rx) = tokio::sync::oneshot::channel();
    window
        .dialog()
        .file()
        .set_title(title)
        .set_parent(&window)
        .pick_folder(move |path| {
            let _ = tx.send(path.map(|path| path.to_string()));
        });
    match rx.await {
        Ok(Some(path)) => Envelope::ok(json!({ "path": path })),
        Ok(None) => Envelope::ok(json!({ "path": "" })),
        Err(_) => Envelope::error(ErrorCode::Internal, "目录对话框已关闭"),
    }
}

async fn select_files(app: &tauri::AppHandle, title: &str, max_files: usize) -> Envelope {
    let Some(window) = main_window(app) else {
        return Envelope::error(ErrorCode::NoBackend, "主窗口尚未就绪");
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    window
        .dialog()
        .file()
        .set_title(title)
        .set_parent(&window)
        .add_filter("所有文件", &["*"])
        .pick_files(move |paths| {
            let _ = tx.send(paths.map(|paths| {
                paths
                    .into_iter()
                    .map(|path| path.to_string())
                    .collect::<Vec<_>>()
            }));
        });
    let paths = match rx.await {
        Ok(paths) => paths.unwrap_or_default(),
        Err(_) => return Envelope::error(ErrorCode::Internal, "文件对话框已关闭"),
    };
    let paths = paths
        .into_iter()
        .filter(|path| !path.trim().is_empty())
        .collect::<Vec<_>>();
    if max_files != usize::MAX && paths.len() > max_files {
        return invalid_args(format!("最多只能选择 {max_files} 个文件"));
    }
    Envelope::ok(json!({"files": paths}))
}

fn open_browser(app: &tauri::AppHandle, url: &Value) -> Envelope {
    let Some(url) = url.as_str().map(str::trim).filter(|url| !url.is_empty()) else {
        return invalid_args("OpenInBrowser 需要非空 URL 字符串");
    };
    let parsed = match tauri::Url::parse(url) {
        Ok(url) => url,
        Err(error) => return invalid_args(format!("URL 无效: {error}")),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return invalid_args("只允许打开 http/https URL");
    }
    match app.opener().open_url(url, None::<&str>) {
        Ok(()) => Envelope::ok(json!({ "opened": true })),
        Err(error) => Envelope::error(ErrorCode::Internal, error.to_string()),
    }
}

enum WindowAction {
    Minimize,
    ToggleMaximize,
    Close,
}

fn fs_list(supplied: &Value) -> Envelope {
    let requested = supplied
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let roots = allowed_fs_roots();
    if requested.is_empty() {
        return Envelope::ok(json!({
            "path": "",
            "parent": "",
            "roots": roots,
            "entries": []
        }));
    }
    let target = std::path::PathBuf::from(requested);
    if !target.is_dir() || !path_under_roots(&target, &roots) {
        return Envelope::error(ErrorCode::Io, "目录不存在或不在允许访问的范围内");
    }
    let Ok(read) = std::fs::read_dir(&target) else {
        return Envelope::error(ErrorCode::Io, "读取目录失败");
    };
    let mut directories = Vec::new();
    let mut files = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => directories.push(json!({
                "name": name,
                "path": entry.path().to_string_lossy(),
                "isDir": true
            })),
            Ok(kind) if kind.is_file() => files.push(json!({
                "name": name,
                "path": entry.path().to_string_lossy(),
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

fn resolve_fs_list(supplied: &Value) -> Envelope {
    fs_list(&supplied)
}

fn allowed_fs_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(root) = std::env::var_os("VOXLINK_EXT_ROOT") {
        roots.push(PathBuf::from(root));
    }
    roots.push(voxlink_core::settings::home_dir());
    roots.push(dirs::home_dir().unwrap_or_default());
    roots.push(dirs::audio_dir().unwrap_or_default());
    roots.push(dirs::desktop_dir().unwrap_or_default());
    roots.push(dirs::document_dir().unwrap_or_default());
    roots.push(dirs::download_dir().unwrap_or_default());
    roots
        .into_iter()
        .filter(|root| !root.as_os_str().is_empty())
        .map(|root| root.canonicalize().unwrap_or(root))
        .collect()
}

fn path_under_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let normalized = path.canonicalize().unwrap_or_else(|_| normalize_path(path));
    roots
        .iter()
        .any(|root| normalized.starts_with(normalize_path(root)))
}

fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    path.components()
        .fold(std::path::PathBuf::new(), |mut result, component| {
            match component {
                std::path::Component::ParentDir => {
                    result.pop();
                }
                std::path::Component::CurDir => {}
                other => result.push(other.as_os_str()),
            }
            result
        })
}

fn window_action(app: &tauri::AppHandle, action: WindowAction) -> Envelope {
    let Some(window) = main_window(app) else {
        return Envelope::error(ErrorCode::NoBackend, "主窗口尚未就绪");
    };
    let result = match action {
        WindowAction::Minimize => window.minimize(),
        WindowAction::ToggleMaximize => {
            if window.is_maximized().unwrap_or(false) {
                window.unmaximize()
            } else {
                window.maximize()
            }
        }
        WindowAction::Close => window.close(),
    };
    match result {
        Ok(()) => Envelope::ok(json!({ "done": true })),
        Err(error) => Envelope::error(ErrorCode::Internal, error.to_string()),
    }
}

fn main_window(app: &tauri::AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("main")
}

fn resolve_drop_target(app: &tauri::AppHandle, payload: Value) -> Envelope {
    if payload.get("accepted").and_then(Value::as_bool) != Some(true) {
        return Envelope::ok(json!({ "pending": false, "accepted": false }));
    }
    let request_id = payload
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if request_id.is_empty() {
        return invalid_args("requestId 不能为空");
    }
    let Ok(paths) =
        serde_json::from_value::<Vec<String>>(payload.get("paths").cloned().unwrap_or_default())
    else {
        return invalid_args("paths 必须是字符串数组");
    };
    if payload
        .get("paths")
        .and_then(Value::as_array)
        .map_or(true, |values| values.len() != paths.len())
    {
        return invalid_args("paths 必须是字符串数组");
    }
    let position = payload.get("position").cloned().unwrap_or_default();
    let response = json!({
        "requestId": request_id,
        "paths": paths,
        "position": position,
        "accepted": true
    });
    match app.emit("voxlink:file-drop-target", response) {
        Ok(()) => Envelope::ok(json!({ "pending": false, "accepted": true })),
        Err(error) => Envelope::error(ErrorCode::Internal, error.to_string()),
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let state = BackendState::load();
    let languages = LangStore::load()?;

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .manage(languages)
        .manage(business::shared_state())
        .invoke_handler(tauri::generate_handler![bridge_call])
        .setup(|app| {
            let window = main_window(app.handle()).ok_or("主窗口创建失败")?;
            let drag_window = window.clone();
            let app_handle = app.handle().clone();
            let event_app = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                event_app.state::<BusinessState>().start_event_bridges();
                let mut events = event_app.state::<BusinessState>().events.subscribe();
                while let Ok(event) = events.recv().await {
                    let _ = event_app.emit(&event.event, event.data);
                }
            });
            window.on_window_event(move |event| match event {
                WindowEvent::DragDrop(DragDropEvent::Drop { paths, position }) => {
                    let paths = paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>();
                    let payload = json!({
                        "paths": paths,
                        "position": { "x": position.x, "y": position.y }
                    });
                    let _ = drag_window.emit("voxlink:file-drop", payload);
                }
                WindowEvent::CloseRequested { .. } => {
                    let _ = app_handle.emit("voxlink:window-close", json!({ "window": "main" }));
                    let state = app_handle.state::<BusinessState>();
                    let business = BusinessState(state.0.clone());
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    tauri::async_runtime::spawn(async move {
                        shutdown(&business).await;
                        let _ = tx.send(());
                    });
                    let _ = tauri::async_runtime::block_on(rx);
                }
                _ => {}
            });
            Ok(())
        })
        .build(tauri::generate_context!())?
        .run(|app, event| {
            if let tauri::RunEvent::Ready = event {
                let _ = app.emit(
                    "voxlink:ready",
                    json!({ "version": env!("CARGO_PKG_VERSION") }),
                );
            }
        });
    Ok(())
}
