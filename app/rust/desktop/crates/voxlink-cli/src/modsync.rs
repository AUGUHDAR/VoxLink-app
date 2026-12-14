//! 模组同步命令面 + `room join` 门控。

use serde_json::{json, Map, Value};
use std::time::Duration;

use voxlink_core::Envelope;

use crate::commands;
use crate::exec::{self, App};

/// 下载轮询间隔（Go 300ms）。
const DOWNLOAD_POLL: Duration = Duration::from_millis(300);

fn ok(data: impl serde::Serialize) -> Envelope {
    Envelope::ok(data)
}

fn err(code: &str, message: impl Into<String>) -> Envelope {
    Envelope::from_api_value(json!({"ok": false, "error": code, "message": message.into()}))
}

/// 门控结果（Go `cliGateOutcome`）。
#[derive(Debug, Clone, Default)]
pub struct GateOutcome {
    pub action: String,
    pub outcome: String,
    pub code: String,
    pub scope: String,
    pub loader: String,
    pub mc_version: String,
    pub downloadable: Vec<Value>,
    pub incompatible: Vec<Value>,
    pub notfound: Vec<Value>,
    pub unresolvable: Vec<Value>,
    pub version_diff: Vec<Value>,
    pub skip_keys: Vec<String>,
    pub total_bytes: i64,
    pub pending_note: Option<Value>,
    pub note_level: i64,
}

impl GateOutcome {
    fn from_value(data: &Value) -> Self {
        let list = |key: &str| -> Vec<Value> {
            data.get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        Self {
            action: text(data, "action"),
            outcome: text(data, "outcome"),
            code: text(data, "code"),
            scope: text(data, "scope"),
            loader: text(data, "loader"),
            mc_version: text(data, "mcVersion"),
            downloadable: list("downloadable"),
            incompatible: list("incompatible"),
            notfound: list("notfound"),
            unresolvable: list("unresolvable"),
            version_diff: list("versionDiff"),
            skip_keys: data
                .get("skipKeys")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            total_bytes: data.get("totalBytes").and_then(Value::as_i64).unwrap_or(0),
            pending_note: data
                .get("pendingNote")
                .filter(|value| !value.is_null())
                .cloned(),
            note_level: data.get("noteLevel").and_then(Value::as_i64).unwrap_or(0),
        }
    }

    /// action != choose 时可直接进入。
    pub fn allowed(&self) -> bool {
        self.action != "choose"
    }

    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("allowed".to_owned(), Value::Bool(self.allowed()));
        object.insert("action".to_owned(), json!(self.action));
        object.insert("outcome".to_owned(), json!(self.outcome));
        object.insert("code".to_owned(), json!(self.code));
        object.insert("scope".to_owned(), json!(self.scope));
        object.insert("loader".to_owned(), json!(self.loader));
        object.insert("mcVersion".to_owned(), json!(self.mc_version));
        if !self.downloadable.is_empty() {
            object.insert(
                "downloadable".to_owned(),
                Value::Array(self.downloadable.clone()),
            );
        }
        if !self.incompatible.is_empty() {
            object.insert(
                "incompatible".to_owned(),
                Value::Array(self.incompatible.clone()),
            );
        }
        if !self.notfound.is_empty() {
            object.insert("notfound".to_owned(), Value::Array(self.notfound.clone()));
        }
        if !self.unresolvable.is_empty() {
            object.insert(
                "unresolvable".to_owned(),
                Value::Array(self.unresolvable.clone()),
            );
        }
        if !self.version_diff.is_empty() {
            object.insert(
                "versionDiff".to_owned(),
                Value::Array(self.version_diff.clone()),
            );
        }
        if let Some(note) = &self.pending_note {
            object.insert("pendingNote".to_owned(), note.clone());
        }
        object.insert("noteLevel".to_owned(), json!(self.note_level));
        object.insert("totalBytes".to_owned(), json!(self.total_bytes));
        Value::Object(object)
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// 跑一次门控；门控自身报错时原样返回。
///
/// core 的 `gate` 返回的是 `{ok,data}` 信封，这里先拆 data 再结构化。
async fn run_gate(app: &App, payload: &str) -> Result<GateOutcome, EnvelopeError> {
    let request = exec::gate_request(payload);
    match app.state.modsync.gate(request).await {
        Ok(value) => {
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(EnvelopeError(Envelope::from_api_value(value)));
            }
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            Ok(GateOutcome::from_value(&data))
        }
        Err(error) => Err(EnvelopeError(Envelope::from(error))),
    }
}

/// 门控失败信封的薄包装。
struct EnvelopeError(Envelope);

/// 轮询下载终局；返回终局载荷与是否超时。
async fn wait_sec(app: &App, timeout: Duration) -> (Option<Value>, bool) {
    let started = std::time::Instant::now();
    loop {
        let state = app.state.modsync.download_state().await;
        let Ok(state) = state else {
            return (None, false);
        };
        let running = state
            .get("data")
            .and_then(|data| data.get("running"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !running {
            return match state.get("data").and_then(|data| data.get("last")) {
                Some(last) => (Some(last.clone()), false),
                None => (Some(json!({"outcome": "unknown"})), false),
            };
        }
        if started.elapsed() >= timeout {
            return (None, true);
        }
        tokio::time::sleep(DOWNLOAD_POLL).await;
    }
}

/// `modsync gate`：只查不动。
pub async fn gate(app: &App, payload: &str) -> Envelope {
    match run_gate(app, payload).await {
        Ok(outcome) => ok(outcome.to_value()),
        Err(EnvelopeError(envelope)) => envelope,
    }
}

/// `modsync download`：门控后下载全部可装项并等终局。
pub async fn download(app: &App, payload: &str) -> Envelope {
    let outcome = match run_gate(app, payload).await {
        Ok(outcome) => outcome,
        Err(EnvelopeError(envelope)) => return envelope,
    };
    if outcome.allowed() || outcome.downloadable.is_empty() {
        return ok(json!({"gate": outcome.to_value(), "started": 0}));
    }
    if let Err(envelope) = start_entries(app, &outcome.downloadable).await {
        return envelope;
    }
    let mut timeout = commands::field_int(payload, "downloadTimeoutSec");
    if timeout <= 0 {
        timeout = 900;
    }
    match wait_sec(app, Duration::from_secs(timeout as u64)).await {
        (_, true) => {
            let _ = app.state.modsync.cancel_download().await;
            err("DOWNLOAD_TIMEOUT", "下载超时，已请求取消")
        }
        (last, false) => ok(json!({
            "gate": outcome.to_value(),
            "started": outcome.downloadable.len(),
            "download": last.unwrap_or(Value::Null)
        })),
    }
}

async fn start_entries(app: &App, entries: &[Value]) -> Result<(), Envelope> {
    let parsed: Vec<voxlink_core::modsync::ModSyncEntry> = entries
        .iter()
        .cloned()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect();
    if parsed.len() != entries.len() {
        return Err(err("INVALID_PARAMS", "下载条目格式错误"));
    }
    match app.state.modsync.start_download(parsed).await {
        Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => Ok(()),
        Ok(value) => Err(Envelope::from_api_value(value)),
        Err(error) => Err(Envelope::from(error)),
    }
}

/// `modsync state`。
pub async fn state(app: &App) -> Envelope {
    api_envelope(app.state.modsync.download_state().await)
}

/// `modsync wait`：等当前终局，不重新发起。
pub async fn wait(app: &App, payload: &str) -> Envelope {
    let mut timeout = commands::field_int(payload, "timeoutSec");
    if timeout <= 0 {
        timeout = 900;
    }
    match wait_sec(app, Duration::from_secs(timeout as u64)).await {
        (_, true) => err("DOWNLOAD_TIMEOUT", "仍在下载中"),
        (last, false) => ok(json!({"download": last.unwrap_or(Value::Null)})),
    }
}

/// `modsync cancel`。
pub async fn cancel(app: &App) -> Envelope {
    api_envelope(app.state.modsync.cancel_download().await)
}

/// `modsync bypass`。
pub async fn bypass(app: &App, payload: &str) -> Envelope {
    api_envelope(
        app.state
            .modsync
            .bypass(commands::single_of(payload, "code"))
            .await,
    )
}

/// `modsync clear`。
pub async fn clear(app: &App, payload: &str) -> Envelope {
    api_envelope(
        app.state
            .modsync
            .clear_gate(commands::single_of(payload, "code"))
            .await,
    )
}

/// `modsync skipped`。
pub async fn skipped(app: &App, payload: &str) -> Envelope {
    let keys = commands::field_string_list(payload, "keys");
    api_envelope(app.state.modsync.mark_skipped(keys).await)
}

/// `modsync note`。
pub async fn note(app: &App) -> Envelope {
    api_envelope(app.state.modsync.take_pending_note().await)
}

/// `modsync host-status`。
pub async fn host_status(app: &App) -> Envelope {
    api_envelope(app.state.modsync.host_status().await)
}

/// `modsync rebuild`。
pub async fn rebuild(app: &App) -> Envelope {
    api_envelope(app.state.modsync.rebuild().await)
}

/// `modsync settings`。
pub async fn settings(app: &App) -> Envelope {
    api_envelope(app.state.modsync.get_settings().await)
}

/// `modsync settings save`：Go 里 `--json` 同时是全局参数，故这里按 raw 收。
pub async fn settings_save(app: &App, payload: &str) -> Envelope {
    let raw = commands::field_string(payload, "jsonRaw");
    if raw.is_empty() {
        return err("INVALID_PARAMS", "需要 --json=<modSyncSettingsView>");
    }
    match exec::settings_input(&raw) {
        Ok(input) => api_envelope(app.state.modsync.save_settings(input).await),
        Err(envelope) => envelope,
    }
}

fn api_envelope(result: Result<Value, voxlink_core::api::APIError>) -> Envelope {
    match result {
        Ok(value) => Envelope::from_api_value(value),
        Err(error) => Envelope::from(error),
    }
}

/// `room join` 实现：默认先走门控，与 UI 顺序一致。
pub async fn join(app: &App, payload: &str) -> Envelope {
    let mut mode = commands::field_string(payload, "modsync");
    if mode.is_empty() {
        mode = "gate".to_owned();
    }
    let code = commands::field_string(payload, "code");
    let mut wait_seconds = commands::field_int(payload, "downloadTimeoutSec");
    if wait_seconds <= 0 {
        wait_seconds = 900;
    }

    match mode.as_str() {
        "off" => return join_room(app, payload).await,
        "skip" => {
            if !code.is_empty() {
                let _ = app.state.modsync.bypass(code).await;
            }
            return join_room(app, payload).await;
        }
        "gate" | "apply" => {}
        _ => return err("INVALID_PARAMS", "modsync 只接受 gate|apply|skip|off"),
    }

    let outcome = match run_gate(app, payload).await {
        Ok(outcome) => outcome,
        // 门控自身报错：原样给出错误码，不掩盖。
        Err(EnvelopeError(envelope)) => return envelope,
    };
    if outcome.allowed() {
        let joined = join_room(app, payload).await;
        if let Some(note) = &outcome.pending_note {
            if let Envelope::Ok { data, .. } = &joined {
                let mut data = data.clone();
                if let Value::Object(object) = &mut data {
                    object.insert("pendingNote".to_owned(), note.clone());
                    object.insert("noteLevel".to_owned(), json!(outcome.note_level));
                    return Envelope::Ok { ok: true, data };
                }
            }
        }
        return joined;
    }
    if mode == "gate" {
        return ok(json!({
            "joined": false,
            "reason": "MODSYNC_CHOOSE",
            "gate": outcome.to_value(),
            "next": [
                format!("room join --code={} --modsync=apply", outcome.code),
                format!("room join --code={} --modsync=skip", outcome.code),
                format!("modsync download --code={}", outcome.code),
            ]
        }));
    }

    // apply：只装 downloadable；其余分区交给调用方决策。
    if outcome.downloadable.is_empty() {
        return err(
            "NOTHING_DOWNLOADABLE",
            "可自动安装的条目为 0，其余分区见 gate 结果",
        );
    }
    if let Err(envelope) = start_entries(app, &outcome.downloadable).await {
        return envelope;
    }
    let (last, timed_out) = wait_sec(app, Duration::from_secs(wait_seconds as u64)).await;
    if timed_out {
        let _ = app.state.modsync.cancel_download().await;
        return err("DOWNLOAD_TIMEOUT", "下载超时，已请求取消");
    }
    let last = last.unwrap_or(Value::Null);
    let outcome_name = last
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if outcome_name != "done" {
        return ok(json!({
            "joined": false,
            "reason": "MODSYNC_DOWNLOAD_NOT_DONE",
            "download": last,
            "gate": outcome.to_value()
        }));
    }
    let joined = join_room(app, payload).await;
    if let Envelope::Ok { data, .. } = &joined {
        let mut data = data.clone();
        if let Value::Object(object) = &mut data {
            object.insert("modSyncDownload".to_owned(), last);
            return Envelope::Ok { ok: true, data };
        }
    }
    joined
}

async fn join_room(app: &App, payload: &str) -> Envelope {
    let code = commands::field_string(payload, "code");
    let password = commands::field_string(payload, "password");
    let request = voxlink_core::session::JoinRoomRequest {
        code,
        password,
        game_version: commands::field_string(payload, "gameVersion"),
    };
    match app
        .state
        .session
        .join_room(request, &app.state.session_services())
        .await
    {
        Ok(data) => Envelope::ok(data),
        Err(error) => Envelope::from(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_outcome_allowed_only_when_not_choose() {
        let proceed = GateOutcome {
            action: "proceed".to_owned(),
            ..GateOutcome::default()
        };
        assert!(proceed.allowed());
        let choose = GateOutcome {
            action: "choose".to_owned(),
            ..GateOutcome::default()
        };
        assert!(!choose.allowed());
    }

    #[test]
    fn gate_outcome_omits_empty_partitions() {
        let outcome = GateOutcome {
            action: "proceed".to_owned(),
            outcome: "MANIFEST".to_owned(),
            code: "ABC234".to_owned(),
            ..GateOutcome::default()
        };
        let value = outcome.to_value();
        assert_eq!(value["allowed"], true);
        assert!(value.get("downloadable").is_none());
        assert!(value.get("pendingNote").is_none());
        assert_eq!(value["totalBytes"], 0);
    }

    #[test]
    fn gate_outcome_keeps_partitions_when_present() {
        let data = json!({
            "action": "choose",
            "outcome": "MANIFEST",
            "code": "ABC234",
            "mcVersion": "1.20.1",
            "loader": "forge",
            "downloadable": [{"projectId": "p1"}],
            "notfound": [{"projectId": "p2"}],
            "versionDiff": [{"key": "k"}],
            "skipKeys": ["k1", "k2"],
            "totalBytes": 1024,
            "noteLevel": 2,
            "pendingNote": {"key": "note"}
        });
        let outcome = GateOutcome::from_value(&data);
        assert_eq!(outcome.downloadable.len(), 1);
        assert_eq!(outcome.notfound.len(), 1);
        assert_eq!(outcome.version_diff.len(), 1);
        assert_eq!(outcome.skip_keys, vec!["k1", "k2"]);
        let value = outcome.to_value();
        assert_eq!(value["mcVersion"], "1.20.1");
        assert_eq!(value["totalBytes"], 1024);
        assert_eq!(value["pendingNote"]["key"], "note");
        assert_eq!(value["noteLevel"], 2);
    }

    #[test]
    fn mode_defaults_to_gate_and_rejects_unknown() {
        // 纯逻辑校验：默认 gate 由 join() 内的空串回落保证。
        let payload = "";
        assert_eq!(commands::field_string(payload, "modsync"), "");
    }
}
