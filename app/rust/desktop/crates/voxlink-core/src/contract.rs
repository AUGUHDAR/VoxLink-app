use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("{message}")]
    Api { code: ErrorCode, message: String },
    #[error("{message}")]
    Io { message: String },
    #[error("{message}")]
    Json { message: String },
    #[error("{message}")]
    Network { message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    Network,
    Internal,
    Usage,
    InvalidParams,
    Unauthorized,
    BindFailed,
    Io,
    RoomNotFound,
    SessionActive,
    PortNotListening,
    BridgeError,
    NoBackend,
    NetworkError,
    NotImplemented,
    #[serde(other)]
    Other,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "NETWORK",
            Self::Internal => "INTERNAL",
            Self::Usage => "USAGE",
            Self::InvalidParams => "INVALID_PARAMS",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::BindFailed => "BIND_FAILED",
            Self::Io => "IO",
            Self::RoomNotFound => "ROOM_NOT_FOUND",
            Self::SessionActive => "SESSION_ACTIVE",
            Self::PortNotListening => "PORT_NOT_LISTENING",
            Self::BridgeError => "BRIDGE_ERROR",
            Self::NoBackend => "NO_BACKEND",
            Self::NetworkError => "NETWORK_ERROR",
            Self::NotImplemented => "NOT_IMPLEMENTED",
            Self::Other => "NETWORK",
        }
    }
}

impl CoreError {
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::Api { code, .. } => *code,
            Self::Io { .. } => ErrorCode::Io,
            Self::Json { .. } => ErrorCode::InvalidParams,
            Self::Network { .. } => ErrorCode::Network,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Api { message, .. }
            | Self::Io { message }
            | Self::Json { message }
            | Self::Network { message } => message.clone(),
        }
    }

    pub fn into_envelope(self) -> Envelope {
        Envelope::error(self.code(), self.message())
    }
}

impl From<std::io::Error> for CoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io {
            message: value.to_string(),
        }
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json {
            message: value.to_string(),
        }
    }
}

impl From<reqwest::Error> for CoreError {
    fn from(value: reqwest::Error) -> Self {
        Self::Network {
            message: value.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Envelope {
    Ok {
        ok: bool,
        data: Value,
    },
    Err {
        ok: bool,
        error: String,
        code: String,
        message: String,
    },
}

impl Envelope {
    pub fn ok(data: impl Serialize) -> Self {
        Self::Ok {
            ok: true,
            data: serde_json::to_value(data).unwrap_or(Value::Null),
        }
    }

    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        let code = code.as_str().to_owned();
        Self::Err {
            ok: false,
            error: code.clone(),
            code,
            message: message.into(),
        }
    }

    pub fn from_api_value(value: Value) -> Self {
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            return Self::Ok {
                ok: true,
                data: value.get("data").cloned().unwrap_or(Value::Null),
            };
        }
        let raw_code = value
            .get("error")
            .or_else(|| value.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("NETWORK");
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(raw_code)
            .to_owned();
        Self::Err {
            ok: false,
            error: raw_code.to_owned(),
            code: raw_code.to_owned(),
            message,
        }
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).expect("信封必须可序列化")
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }
}

pub fn parse_object_payload(payload: &str) -> Result<BTreeMap<String, Value>, CoreError> {
    if payload.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let value: Value = serde_json::from_str(payload)?;
    match value {
        Value::Object(map) => Ok(map.into_iter().collect()),
        _ => Err(CoreError::Json {
            message: "参数必须是 JSON 对象".to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn envelope_matches_go_shape() {
        let success = Envelope::ok(json!({"version": "1.0.3"})).to_json_string();
        assert_eq!(success, r#"{"ok":true,"data":{"version":"1.0.3"}}"#);

        let failure = Envelope::error(ErrorCode::RoomNotFound, "找不到房间").to_json_string();
        assert_eq!(
            failure,
            r#"{"ok":false,"error":"ROOM_NOT_FOUND","code":"ROOM_NOT_FOUND","message":"找不到房间"}"#
        );
    }

    #[test]
    fn api_envelope_preserves_arbitrary_error_code() {
        let parsed = Envelope::from_api_value(json!({
            "ok": false,
            "error": "TEST_STOP",
            "message": "测试停止"
        }));
        assert_eq!(
            parsed.to_json_string(),
            r#"{"ok":false,"error":"TEST_STOP","code":"TEST_STOP","message":"测试停止"}"#
        );
    }
}
