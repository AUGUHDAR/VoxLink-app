//! 命令执行：把命令表落到 voxlink-core 的流程层。

use serde_json::{json, Value};
use std::sync::Arc;

use voxlink_core::api::APIError;
use voxlink_core::modsync::{ModSyncGateRequest, ModSyncSettingsInput};
use voxlink_core::service::ServiceState;
use voxlink_core::session::CreateRoomRequest;
use voxlink_core::{Envelope, ErrorCode};

use crate::commands::{self, Command};
use crate::modsync;
use crate::output;

/// 一次命令调用所需的应用态。
pub struct App {
    pub state: Arc<ServiceState>,
}

impl App {
    pub fn new() -> Self {
        let state = Arc::new(ServiceState::new());
        state.start_event_bridges();
        Self { state }
    }

    fn services(&self) -> voxlink_core::session::SessionServices {
        self.state.session_services()
    }

    fn base_url(&self) -> &str {
        &self.state.lobby.base_url
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

/// 服务端错误码原样保留；其余错误归为 NETWORK（Go `wrapCallErr`）。
fn call_error(error: APIError) -> Envelope {
    error.into()
}

fn invalid(message: impl Into<String>) -> Envelope {
    Envelope::error(ErrorCode::InvalidParams, message)
}

fn parse_object(payload: &str) -> Result<Value, Envelope> {
    if payload.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    match serde_json::from_str::<Value>(payload) {
        Ok(Value::Object(map)) => Ok(Value::Object(map)),
        Ok(_) => Err(invalid("参数解析失败: 需要 JSON 对象")),
        Err(error) => Err(invalid(format!("参数解析失败: {error}"))),
    }
}

/// 执行一条命令，返回单行信封字符串。
pub async fn run(app: &App, command: &'static Command, payload: &str) -> String {
    let envelope = dispatch(app, command, payload).await;
    envelope.to_json_string()
}

async fn dispatch(app: &App, command: &'static Command, payload: &str) -> Envelope {
    match command.path {
        "room create" => create_room(app, payload).await,
        "room join" => modsync::join(app, payload).await,
        "room leave" => {
            let data = app.state.session.leave_room(&app.services()).await;
            Envelope::ok(data)
        }
        "room status" => Envelope::ok(app.state.session_snapshot()),
        "room info" => {
            app.state
                .lobby
                .room_info(&commands::single_of(payload, "code"))
                .await
        }
        "room update" => update_room(app, payload).await,
        "room mods" => room_mods(app, payload).await,
        "lobby list" => {
            let query = serde_json::from_str::<Value>(payload).unwrap_or(Value::Null);
            app.state.lobby.list_rooms_value(query).await
        }
        "lobby categories" => app.state.lobby.get_categories().await,
        "settings get" => Envelope::ok(crate::settings::view()),
        "settings save" => crate::settings::save(payload),
        "relay status" => app.state.lobby.relay_status().await,
        "relay list" => app.state.lobby.relay_list().await,
        "net stun" => app.state.lobby.get_stun().await,
        "net ports" => detect_ports().await,
        "ticket list" => voxlink_core::ticket::list(app.state.tickets_path()).await,
        "ticket poll" => {
            voxlink_core::ticket::poll(app.state.tickets_path(), &app.state.api, app.base_url())
                .await
        }
        "ticket submit" => {
            voxlink_core::ticket::submit(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                payload,
            )
            .await
        }
        "ticket detail" => {
            voxlink_core::ticket::detail(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                &commands::single_of(payload, "id"),
            )
            .await
        }
        "ticket reply" => {
            voxlink_core::ticket::reply(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                payload,
            )
            .await
        }
        "ticket retract" => {
            voxlink_core::ticket::retract(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                payload,
            )
            .await
        }
        "ticket viewed" => {
            voxlink_core::ticket::viewed(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                &commands::single_of(payload, "id"),
            )
            .await
        }
        "ticket delete" => {
            voxlink_core::ticket::delete(
                app.state.tickets_path(),
                &app.state.api,
                app.base_url(),
                &commands::single_of(payload, "id"),
            )
            .await
        }
        "modsync gate" => modsync::gate(app, payload).await,
        "modsync download" => modsync::download(app, payload).await,
        "modsync state" => modsync::state(app).await,
        "modsync wait" => modsync::wait(app, payload).await,
        "modsync cancel" => modsync::cancel(app).await,
        "modsync bypass" => modsync::bypass(app, payload).await,
        "modsync clear" => modsync::clear(app, payload).await,
        "modsync skipped" => modsync::skipped(app, payload).await,
        "modsync note" => modsync::note(app).await,
        "modsync host-status" => modsync::host_status(app).await,
        "modsync rebuild" => modsync::rebuild(app).await,
        "modsync settings" => modsync::settings(app).await,
        "modsync settings save" => modsync::settings_save(app, payload).await,
        "ui serve" => crate::ui::serve(app, payload).await,
        other => Envelope::error(
            ErrorCode::Usage,
            format!("未知命令 \"{other}\"，用 --help 或 describe --json 看可用命令"),
        ),
    }
}

async fn create_room(app: &App, payload: &str) -> Envelope {
    let Ok(value) = parse_object(payload) else {
        return invalid("参数解析失败: 需要 JSON 对象");
    };
    // 手工装配 + 先校验再转换：Go 的 hostPort 是 int，越界报 INVALID_PARAMS 而非解析失败。
    let name = string_field(&value, "name");
    if name.trim().is_empty() {
        return invalid("房间名不能为空");
    }
    let host_port = value.get("hostPort").and_then(Value::as_i64).unwrap_or(0);
    if !(1024..=65535).contains(&host_port) {
        return invalid("hostPort 必须在 1024-65535 之间");
    }
    let request = CreateRoomRequest {
        name,
        password: string_field(&value, "password"),
        category: string_field(&value, "category"),
        visible: value.get("visible").and_then(Value::as_bool),
        host_port: host_port as u16,
        loader: string_field(&value, "loader"),
        game_version: string_field(&value, "gameVersion"),
        client_tag: string_field(&value, "clientTag"),
        max_players: value
            .get("maxPlayers")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        auth_type: string_field(&value, "authType"),
        protocol_version: value
            .get("protocolVersion")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        peer_port: value
            .get("peerPort")
            .and_then(Value::as_i64)
            .map(|v| v as u16),
    };
    match app
        .state
        .session
        .create_room(request, &app.services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => call_error(error),
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

async fn update_room(app: &App, payload: &str) -> Envelope {
    let Ok(value) = parse_object(payload) else {
        return invalid("参数解析失败: 需要 JSON 对象");
    };
    match app
        .state
        .session
        .send_room_update(value, &app.services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => call_error(error),
    }
}

async fn room_mods(app: &App, payload: &str) -> Envelope {
    let code = commands::single_of(payload, "code");
    if code.is_empty() {
        return invalid("房间码不能为空");
    }
    match app
        .state
        .api
        .post::<Value>(app.base_url(), "/room/mods", &json!({"code": code}))
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => call_error(error),
    }
}

async fn detect_ports() -> Envelope {
    match voxlink_core::platform::detect_mc_ports().await {
        // Go 用 DETECT_FAILED，core 只给 BRIDGE_ERROR：保持 Go 码。
        Ok(data) => Envelope::ok(data),
        Err(error) => Envelope::error(ErrorCode::Other, error.message()).with_code("DETECT_FAILED"),
    }
}

/// 构造带自定义 code 的错误信封。
trait WithCode {
    fn with_code(self, code: &str) -> Self;
}

impl WithCode for Envelope {
    fn with_code(self, code: &str) -> Self {
        match self {
            Envelope::Err { message, .. } => Envelope::Err {
                ok: false,
                error: code.to_owned(),
                code: code.to_owned(),
                message,
            },
            ok => ok,
        }
    }
}

/// gate 结果的结构化视图（字段全部可选）。
pub fn gate_request(payload: &str) -> ModSyncGateRequest {
    ModSyncGateRequest {
        code: commands::field_string(payload, "code"),
        scope: commands::field_string(payload, "scope"),
    }
}

/// `modsync settings save` 的入参。
pub fn settings_input(raw: &str) -> Result<ModSyncSettingsInput, Envelope> {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Err(invalid("参数解析失败: 非法 JSON".to_string()));
    };
    ModSyncSettingsInput::from_json(value).map_err(call_error)
}

/// NDJSON 事件出口。
pub fn sink(live: bool) -> output::NdjsonSink {
    output::NdjsonSink::new(live)
}
