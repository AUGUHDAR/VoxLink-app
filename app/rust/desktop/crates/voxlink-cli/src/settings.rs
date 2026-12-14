//! `settings get` / `settings save` 与语言清单。

use serde_json::{json, Value};

use voxlink_core::language::LanguageStore;
use voxlink_core::settings::AppSettings;
use voxlink_core::{Envelope, ErrorCode};

/// 与 Go `GetSettings` 同形的视图。
pub fn view() -> Value {
    let settings = AppSettings::load(voxlink_core::settings::default_settings_path());
    let languages = LanguageStore::embedded();
    json!({
        "serverUrl": voxlink_core::DEFAULT_SERVER_URL,
        "theme": settings.theme,
        "language": settings.language,
        "languages": languages.codes(),
        "version": voxlink_core::APP_VERSION,
        "clientTag": settings.client_tag,
        "relayEnabled": settings.relay_enabled(),
        "autoUPnP": settings.auto_upnp(),
        "autoUpdate": settings.auto_update(),
        "logUploadEnabled": settings.log_upload_enabled(),
    })
}

/// `settings save`：先校验再落盘，返回同 `settings get`。
pub fn save(payload: &str) -> Envelope {
    let patch = if payload.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str::<Value>(payload) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => {
                return Envelope::error(ErrorCode::InvalidParams, "参数解析失败: 需要 JSON 对象")
            }
            Err(error) => {
                return Envelope::error(ErrorCode::InvalidParams, format!("参数解析失败: {error}"))
            }
        }
    };
    let path = voxlink_core::settings::default_settings_path();
    let mut settings = AppSettings::load(&path);
    let languages = LanguageStore::embedded();
    if let Err(error) = settings.apply_patch(&patch, |code| languages.pack(code).is_some()) {
        return Envelope::error(ErrorCode::InvalidParams, error.message());
    }
    if let Err(error) = settings.save(&path) {
        return Envelope::error(ErrorCode::Io, error.message());
    }
    // 落盘后按盘上值回读，确保返回的就是持久化结果。
    Envelope::ok(view())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_declares_go_fields() {
        let value = view();
        for key in [
            "serverUrl",
            "theme",
            "language",
            "languages",
            "version",
            "clientTag",
            "relayEnabled",
            "autoUPnP",
            "autoUpdate",
            "logUploadEnabled",
        ] {
            assert!(value.get(key).is_some(), "settings 缺 {key}");
        }
        assert_eq!(value["serverUrl"], voxlink_core::DEFAULT_SERVER_URL);
        assert_eq!(value["version"], voxlink_core::APP_VERSION);
        let languages = value["languages"].as_array().unwrap();
        assert_eq!(languages.len(), 13, "13 份语言包");
        assert!(languages.iter().any(|code| code == "zh_cn"));
    }

    #[test]
    fn save_rejects_bad_theme_and_bad_client_tag() {
        let error = save(r#"{"theme":"rainbow"}"#);
        assert!(!error.is_ok());
        let text = error.to_json_string();
        assert!(text.contains("INVALID_PARAMS"), "{text}");
        assert!(text.contains("light|dark"), "{text}");

        let error = save(r#"{"clientTag":"12345678901"}"#);
        let text = error.to_json_string();
        assert!(text.contains("INVALID_PARAMS"), "{text}");
        assert!(text.contains("clientTag"), "{text}");
    }

    #[test]
    fn save_rejects_non_object_payload() {
        let text = save("[1,2]").to_json_string();
        assert!(text.contains("INVALID_PARAMS"), "{text}");
    }
}
