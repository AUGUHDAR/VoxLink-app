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

    /// 日志目录（已按设置解析成绝对路径）。
    pub fn log_dir(&self) -> std::path::PathBuf {
        let settings = self.settings.lock().expect("settings mutex poisoned");
        settings.log_dir_path()
    }

    pub fn set_log_dir(&self, dir: &str) -> Result<std::path::PathBuf, voxlink_core::CoreError> {
        let mut settings = self.settings.lock().expect("settings mutex poisoned");
        settings.log_dir = dir.trim().to_owned();
        settings.save(&self.path)?;
        Ok(settings.log_dir_path())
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
            "logUploadEnabled": settings.log_upload_enabled(),
            "logDir": settings.log_dir,
            "logDirResolved": settings.log_dir_path().to_string_lossy()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_directory(tag: &str) -> PathBuf {
        let serial = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "voxlink-desktop-{tag}-{}-{serial}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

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
        let directory = temp_directory("log-upload");
        let state = BackendState::with_path(directory.join("settings.json"));
        state.set_log_upload_enabled(false).unwrap();
        assert_eq!(state.settings()["logUploadEnabled"], false);
        assert!(!AppSettings::load(directory.join("settings.json")).log_upload_enabled());
        state.set_log_upload_enabled(true).unwrap();
        assert!(AppSettings::load(directory.join("settings.json")).log_upload_enabled());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn settings_save_persists_theme_and_rejects_unknown_language() {
        let directory = temp_directory("save");
        let path = directory.join("settings.json");
        let state = BackendState::with_path(path.clone());
        let saved = state
            .save(&json!({"theme": "dark", "language": "zh_cn", "relayEnabled": false}))
            .unwrap();
        assert_eq!(saved["theme"], json!("dark"));
        assert_eq!(saved["language"], json!("zh_cn"));
        assert_eq!(saved["relayEnabled"], json!(false));
        assert_eq!(AppSettings::load(&path).theme, "dark");

        let unchanged = state.save(&json!({"language": "not-a-language"})).unwrap();
        assert_eq!(unchanged["language"], json!("zh_cn"));
        assert_eq!(AppSettings::load(&path).language, "zh_cn");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn log_dir_roundtrips_and_trims_whitespace() {
        let directory = temp_directory("log-dir");
        let custom = directory.join("logs").to_string_lossy().into_owned();
        let state = BackendState::with_path(directory.join("settings.json"));
        let resolved = state.set_log_dir(&format!("  {custom}  ")).unwrap();
        assert_eq!(resolved, PathBuf::from(&custom));
        assert_eq!(state.log_dir(), PathBuf::from(&custom));
        assert_eq!(state.settings()["logDir"], json!(custom));

        state.set_log_dir("   ").unwrap();
        assert_eq!(state.settings()["logDir"], json!(""));
        assert_eq!(state.log_dir(), AppSettings::default().log_dir_path());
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
