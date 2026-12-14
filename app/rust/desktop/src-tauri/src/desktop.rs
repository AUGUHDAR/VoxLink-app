use serde_json::{json, Value};
use std::sync::Mutex;

use crate::lang;
use voxlink_core::settings::{default_settings_path, AppSettings};
use voxlink_core::{APP_VERSION, DEFAULT_SERVER_URL};

pub struct BackendState {
    settings: Mutex<AppSettings>,
    path: std::path::PathBuf,
}

impl BackendState {
    pub fn load() -> Self {
        Self::with_path(default_settings_path())
    }

    fn with_path(path: std::path::PathBuf) -> Self {
        let settings = AppSettings::load(&path);
        Self {
            settings: Mutex::new(settings),
            path,
        }
    }

    pub fn settings(&self) -> Value {
        let settings = self.settings.lock().expect("settings mutex poisoned");
        Self::settings_value(&settings)
    }

    pub fn save(&self, patch: &Value) -> Result<Value, voxlink_core::CoreError> {
        let mut settings = self.settings.lock().expect("settings mutex poisoned");
        let path = self.path.clone();
        settings.apply_patch(patch, |code| lang::LangStore::pack(code).is_some())?;
        settings.save(&path)?;
        Ok(Self::settings_value(&settings))
    }

    pub fn set_log_upload_enabled(&self, enabled: bool) -> Result<(), voxlink_core::CoreError> {
        let mut settings = self.settings.lock().expect("settings mutex poisoned");
        settings.log_upload_enabled = Some(enabled);
        settings.save(&self.path)?;
        Ok(())
    }

    fn settings_value(settings: &AppSettings) -> Value {
        json!({
            "serverUrl": DEFAULT_SERVER_URL,
            "theme": settings.theme,
            "language": settings.language,
            "languages": lang::LangStore::available_codes(),
            "version": APP_VERSION,
            "clientTag": settings.client_tag,
            "relayEnabled": settings.relay_enabled(),
            "autoUPnP": settings.auto_upnp(),
            "autoUpdate": settings.auto_update(),
            "logUploadEnabled": settings.log_upload_enabled()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_match_go_bridge() {
        let settings = AppSettings::default();
        let response = json!({
            "serverUrl": DEFAULT_SERVER_URL,
            "theme": settings.theme,
            "language": settings.language,
            "languages": lang::LangStore::available_codes(),
            "version": APP_VERSION,
            "clientTag": settings.client_tag,
            "relayEnabled": settings.relay_enabled(),
            "autoUPnP": settings.auto_upnp(),
            "autoUpdate": settings.auto_update(),
            "logUploadEnabled": settings.log_upload_enabled()
        });
        assert_eq!(response["serverUrl"], json!(DEFAULT_SERVER_URL));
        assert_eq!(response["theme"], json!("light"));
        assert_eq!(response["language"], json!("auto"));
        assert_eq!(response["version"], json!(APP_VERSION));
        assert_eq!(response["autoUPnP"], json!(true));
    }

    #[test]
    fn log_upload_switch_roundtrips_to_disk() {
        let directory =
            std::env::temp_dir().join(format!("voxlink-desktop-{}", uuid::Uuid::new_v4()));
        let state = BackendState::with_path(directory.join("settings.json"));
        state.set_log_upload_enabled(false).unwrap();
        assert_eq!(state.settings()["logUploadEnabled"], false);
        assert!(!AppSettings::load(directory.join("settings.json")).log_upload_enabled());
        state.set_log_upload_enabled(true).unwrap();
        assert!(AppSettings::load(directory.join("settings.json")).log_upload_enabled());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn settings_path_supports_portable_home_override() {
        let previous = std::env::var_os("VOXLINK_HOME");
        std::env::set_var("VOXLINK_HOME", "portable-test-home");
        assert_eq!(
            default_settings_path(),
            PathBuf::from("portable-test-home").join("settings.json")
        );
        match previous {
            Some(value) => std::env::set_var("VOXLINK_HOME", value),
            None => std::env::remove_var("VOXLINK_HOME"),
        }
    }
}
