//! 统一信封、NDJSON 与退出码。

use serde_json::{Map, Value};
use std::io::Write;
use tokio::sync::broadcast;

/// 成功。
pub const EXIT_OK: i32 = 0;
/// 业务失败。
pub const EXIT_BUSINESS: i32 = 1;
/// 用法错误。
pub const EXIT_USAGE: i32 = 2;

/// 静态能力表（与 Go `currentCapabilities` 同序；modSyncV1 走配置门控另加）。
pub fn capabilities() -> Value {
    Value::Array(
        [
            "relay",
            "ice_restart",
            "continuous_retry",
            "punchAuthV1",
            "overlayAuthV1",
            "stdTurnV1",
            "relayMuxV1",
        ]
        .iter()
        .map(|item| Value::String((*item).to_owned()))
        .collect(),
    )
}

pub fn app_version() -> &'static str {
    voxlink_core::APP_VERSION
}

pub fn protocol_version() -> u32 {
    voxlink_core::CLIENT_PROTOCOL_VERSION
}

/// 架构名按 Go `runtime.GOARCH` 口径（启动器多半拿它比对）。
pub fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "arm",
        "powerpc64" => "ppc64",
        "s390x" => "s390x",
        "riscv64" => "riscv64",
        "loongarch64" => "loong64",
        other => other,
    }
}

/// 操作系统名按 Go `runtime.GOOS` 口径。
pub fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

/// 事件名清单（Go `knownEvents` 四行）。
pub fn known_events() -> Value {
    serde_json::json!([
        {"event": "session:state", "fields": ["state", "room"]},
        {"event": "conn:state", "fields": ["phase", "status", "address", "detail", "nat", "progress"]},
        {"event": "signal", "fields": ["type", "from", "data", "timestamp"]},
        {"event": "net:log", "fields": ["level", "msg", "ts"]}
    ])
}

/// 版本信封 data 段。
pub fn version_data() -> Value {
    serde_json::json!({
        "version": app_version(),
        "protocolVersion": protocol_version(),
        "capabilities": capabilities(),
        "build": "cli",
        "os": go_os(),
        "arch": go_arch()
    })
}

/// 一条命令一行 JSON（键序与 Go 的 map 序列化一致：字典序）。
pub fn emit_line(line: &str) {
    let text = sorted_line(line);
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(text.as_bytes());
    let _ = lock.write_all(b"\n");
    let _ = lock.flush();
}

/// 递归按字典序重排所有对象键，并套用 Go 的 HTML 转义。
///
/// Go 的 `encoding/json` 对 map 输出按键排序，并把 `<`、`>`、`&` 转成 `\uXXXX`；
/// serde_json 两者都不做。这里显式统一，保证逐字节可比。
pub fn sorted_line(line: &str) -> String {
    match serde_json::from_str::<Value>(line) {
        Ok(value) => go_escape(&sort_value(value).to_string()),
        Err(_) => line.to_owned(),
    }
}

/// Go `json.Marshal` 的默认 HTML 转义（只影响字符串内的字符）。
pub fn go_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

fn sort_value(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .into_iter()
                .map(|(key, item)| (key, sort_value(item)))
                .collect();
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut sorted = Map::new();
            for (key, item) in entries {
                sorted.insert(key, item);
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_value).collect()),
        other => other,
    }
}

/// NDJSON 事件出口；`live=false` 时全部丢弃。
#[derive(Debug, Clone)]
pub struct NdjsonSink {
    live: bool,
}

impl NdjsonSink {
    pub fn new(live: bool) -> Self {
        Self { live }
    }

    /// 事件行：`{event, ts, ...字段}`，与 Go `ndjsonSink.Emit` 同形。
    #[cfg(test)]
    pub fn emit(&self, event: &str, data: &Value) {
        if !self.live {
            return;
        }
        let mut fields = Map::new();
        fields.insert("event".to_owned(), Value::String(event.to_owned()));
        fields.insert("ts".to_owned(), Value::Number(chrono_ms().into()));
        match data {
            Value::Object(object) => {
                for (key, value) in object {
                    fields.insert(key.clone(), value.clone());
                }
            }
            other => {
                fields.insert("data".to_owned(), other.clone());
            }
        }
        emit_line(&Value::Object(fields).to_string());
    }

    /// 持续把事件总线的消息按行推到 stdout。
    pub async fn pump(&self, receiver: &mut broadcast::Receiver<voxlink_core::events::Event>) {
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    if self.live {
                        emit_line(&event.to_ndjson());
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

#[cfg(test)]
fn chrono_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default()
}

fn internal_envelope(message: &str) -> String {
    let mut object = Map::new();
    object.insert("code".to_owned(), Value::String("INTERNAL".to_owned()));
    object.insert("error".to_owned(), Value::String("INTERNAL".to_owned()));
    object.insert("message".to_owned(), Value::String(message.to_owned()));
    object.insert("ok".to_owned(), Value::Bool(false));
    Value::Object(object).to_string()
}

/// 给错误补机器可读 code，并压成单行。
pub fn normalize_envelope(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return internal_envelope("结果解析失败");
    };
    let Value::Object(mut object) = value else {
        return internal_envelope("结果解析失败");
    };
    if let Some(code) = object.get("error").and_then(Value::as_str) {
        if !code.is_empty() {
            object.insert("code".to_owned(), Value::String(code.to_owned()));
        }
    }
    let text = go_escape(&sort_value(Value::Object(object)).to_string());
    if serde_json::from_str::<Value>(&text).is_err() {
        return internal_envelope("结果序列化失败");
    }
    text
}

/// 信封是否为成功。
pub fn is_ok_envelope(raw: &str) -> bool {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| value.get("ok").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// 一次性命令的退出码。
#[cfg(test)]
pub fn exit_code_for(raw: &str) -> i32 {
    if is_ok_envelope(raw) {
        EXIT_OK
    } else {
        EXIT_BUSINESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_preserves_server_error_code() {
        let raw = r#"{"ok":false,"error":"BUSY","message":"下载正在进行中"}"#;
        let line = normalize_envelope(raw);
        assert_eq!(
            line,
            r#"{"code":"BUSY","error":"BUSY","message":"下载正在进行中","ok":false}"#
        );
        assert!(!is_ok_envelope(&line));
        assert_eq!(exit_code_for(&line), EXIT_BUSINESS);
    }

    #[test]
    fn ok_envelope_matches_go_key_order() {
        let line = normalize_envelope(r#"{"ok":true,"data":{"state":"idle","room":null}}"#);
        assert_eq!(line, r#"{"data":{"room":null,"state":"idle"},"ok":true}"#);
        assert_eq!(exit_code_for(&line), EXIT_OK);
    }

    #[test]
    fn broken_output_becomes_internal_error() {
        let line = normalize_envelope("not json");
        assert_eq!(
            line,
            r#"{"code":"INTERNAL","error":"INTERNAL","message":"结果解析失败","ok":false}"#
        );
        assert_eq!(exit_code_for(&line), EXIT_BUSINESS);
    }

    #[test]
    fn nested_keys_are_sorted_like_go_maps() {
        // Go 的 encoding/json 对 map 递归排序；这里逐层比对。
        let line =
            normalize_envelope(r#"{"data":{"z":1,"a":{"y":true,"b":[{"n":2,"m":1}]}},"ok":true}"#);
        assert_eq!(
            line,
            r#"{"data":{"a":{"b":[{"m":1,"n":2}],"y":true},"z":1},"ok":true}"#
        );
    }

    #[test]
    fn html_characters_are_escaped_like_go() {
        let line = normalize_envelope(r#"{"ok":true,"data":{"name":"a<b>c&d"}}"#);
        assert_eq!(
            line,
            r#"{"data":{"name":"a\u003cb\u003ec\u0026d"},"ok":true}"#
        );
    }

    #[test]
    fn go_os_and_arch_use_go_names() {
        assert_ne!(go_os(), "macos");
        assert_ne!(go_arch(), "x86_64");
        assert_eq!(
            go_arch(),
            match std::env::consts::ARCH {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                "x86" => "386",
                other => other,
            }
        );
    }

    #[test]
    fn version_data_matches_go_fields() {
        let data = version_data();
        for key in [
            "version",
            "protocolVersion",
            "capabilities",
            "build",
            "os",
            "arch",
        ] {
            assert!(data.get(key).is_some(), "--version 缺 {key}");
        }
        assert_eq!(data["build"], "cli");
        assert_eq!(
            data["protocolVersion"],
            voxlink_core::CLIENT_PROTOCOL_VERSION
        );
        assert_eq!(data.as_object().unwrap().len(), 6, "不多不少 6 个字段");
    }
}
