use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const CLIENT_TAG_MAX_RUNES: usize = 10;
pub const ROOM_CODE_CHARSET: &str = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default = "default_server_url")]
    pub server_url: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub client_tag: String,
    #[serde(default)]
    pub relay_enabled: Option<bool>,
    #[serde(default)]
    pub auto_upnp: Option<bool>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub auto_update: Option<bool>,
    #[serde(default)]
    pub log_upload_enabled: Option<bool>,
    #[serde(default)]
    pub update_prompt_at: String,
    /// 日志目录覆盖：空 = 默认（home/logs）。玩家可在设置里改，重启后生效。
    #[serde(default)]
    pub log_dir: String,
}

fn default_server_url() -> String {
    crate::DEFAULT_SERVER_URL.to_owned()
}

fn default_theme() -> String {
    "light".to_owned()
}

fn default_language() -> String {
    "auto".to_owned()
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            server_url: default_server_url(),
            theme: default_theme(),
            client_tag: String::new(),
            relay_enabled: Some(true),
            auto_upnp: None,
            language: default_language(),
            auto_update: Some(true),
            log_upload_enabled: Some(true),
            update_prompt_at: String::new(),
            log_dir: String::new(),
        }
    }
}

impl AppSettings {
    pub fn normalized(mut self) -> Self {
        self.server_url = crate::DEFAULT_SERVER_URL.to_owned();
        if self.theme.is_empty() {
            self.theme = "light".to_owned();
        }
        self.client_tag = normalize_client_tag(&self.client_tag);
        self
    }

    pub fn apply_patch(
        &mut self,
        patch: &serde_json::Value,
        valid_language: impl Fn(&str) -> bool,
    ) -> Result<(), crate::CoreError> {
        if let Some(theme) = patch.get("theme").and_then(serde_json::Value::as_str) {
            if !theme.is_empty() && theme != "light" && theme != "dark" {
                return Err(crate::CoreError::Json {
                    message: format!("theme 只接受 light|dark，收到 {theme}"),
                });
            }
        }
        let clean_tag = patch
            .get("clientTag")
            .and_then(serde_json::Value::as_str)
            .map(sanitize_client_tag)
            .transpose()?;
        if let Some(theme) = patch.get("theme").and_then(serde_json::Value::as_str) {
            if !theme.is_empty() {
                self.theme = theme.to_owned();
            }
        }
        if let Some(language) = patch.get("language").and_then(serde_json::Value::as_str) {
            if !language.is_empty() && (language == "auto" || valid_language(language)) {
                self.language = language.to_owned();
            }
        }
        if let Some(tag) = clean_tag {
            self.client_tag = tag;
        }
        for (field, target) in [
            ("relayEnabled", &mut self.relay_enabled),
            ("autoUPnP", &mut self.auto_upnp),
            ("autoUpdate", &mut self.auto_update),
            ("logUploadEnabled", &mut self.log_upload_enabled),
        ] {
            if let Some(value) = patch.get(field).and_then(serde_json::Value::as_bool) {
                *target = Some(value);
            }
        }
        if let Some(value) = patch
            .get("updatePromptAt")
            .and_then(serde_json::Value::as_str)
        {
            self.update_prompt_at = value.trim().to_owned();
        }
        if let Some(value) = patch.get("logDir").and_then(serde_json::Value::as_str) {
            self.log_dir = value.trim().to_owned();
        }
        self.server_url = crate::DEFAULT_SERVER_URL.to_owned();
        Ok(())
    }

    pub fn relay_enabled(&self) -> bool {
        self.relay_enabled.unwrap_or(true)
    }

    pub fn auto_upnp(&self) -> bool {
        self.auto_upnp.unwrap_or(true)
    }

    pub fn auto_update(&self) -> bool {
        self.auto_update.unwrap_or(true)
    }

    pub fn log_upload_enabled(&self) -> bool {
        self.log_upload_enabled.unwrap_or(true)
    }

    /// 实际日志目录：设置了自定义目录就用它，否则 home/logs。
    pub fn log_dir_path(&self) -> PathBuf {
        let custom = self.log_dir.trim();
        if custom.is_empty() {
            home_dir().join("logs")
        } else {
            PathBuf::from(custom)
        }
    }

    pub fn load(path: impl AsRef<Path>) -> Self {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .unwrap_or_default()
                .normalized(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), crate::CoreError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(self)?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, bytes)?;
        fs::rename(&temporary, path)?;
        Ok(())
    }
}

pub fn clean_client_tag(tag: &str) -> String {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| Regex::new(r"[^0-9a-z_\-\p{Han} ]").unwrap());
    let lower = tag.trim().to_lowercase();
    let cleaned = pattern.replace_all(&lower, "").into_owned();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn normalize_client_tag(tag: &str) -> String {
    clean_client_tag(tag)
        .chars()
        .take(CLIENT_TAG_MAX_RUNES)
        .collect()
}

pub fn sanitize_client_tag(tag: &str) -> Result<String, crate::CoreError> {
    let cleaned = clean_client_tag(tag);
    if cleaned.chars().count() > CLIENT_TAG_MAX_RUNES {
        return Err(crate::CoreError::Json {
            message: format!("clientTag 最多 {CLIENT_TAG_MAX_RUNES} 个字"),
        });
    }
    Ok(cleaned)
}

pub fn validate_room_code(code: &str) -> bool {
    code.len() == 6
        && code
            .chars()
            .all(|character| ROOM_CODE_CHARSET.contains(character))
}

pub fn validate_server_url(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    url.starts_with("http://") || url.starts_with("https://")
}

/// Test-only server override. Production builds do not read this variable.
#[cfg(feature = "lab-server-url")]
pub fn lab_server_url() -> Option<String> {
    std::env::var("VOXLINK_LAB_SERVER_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| validate_server_url(value))
}

/// Test-only relay forcing. Production builds never read this variable.
///
/// 中继成功率"看脸"必须能在不稳定的真实网络里重复测量，而直连一旦成功就
/// 遮住中继路径。置 1 时打洞计时立即满足触发条件，使每次连接都走中继；
/// 这只是让验证可重复，不改变任何生产语义。
#[cfg(feature = "lab-server-url")]
pub fn lab_force_relay() -> bool {
    std::env::var("VOXLINK_LAB_FORCE_RELAY")
        .map(|value| {
            let value = value.trim();
            value == "1" || value.eq_ignore_ascii_case("true")
        })
        .unwrap_or(false)
}

pub fn home_override() -> String {
    std::env::var("VOXLINK_HOME")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn ext_root() -> String {
    std::env::var("VOXLINK_EXT_ROOT")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn mods_dir_override() -> String {
    std::env::var("VOXLINK_MODS_DIR")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub fn home_dir() -> PathBuf {
    if !home_override().is_empty() {
        return PathBuf::from(home_override());
    }
    if let Some(config_dir) = dirs::config_dir() {
        return config_dir.join("VoxLinkApp");
    }
    if let Some(home_dir) = dirs::home_dir() {
        return home_dir.join("VoxLinkApp");
    }
    PathBuf::from(".")
}

pub fn default_settings_path() -> PathBuf {
    home_dir().join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_tag_matches_go_cases() {
        let cases = [
            ("", ""),
            ("   ", ""),
            ("PCL2", "pcl2"),
            ("My Launch", "my launch"),
            ("a   b", "a b"),
            ("星光启动器", "星光启动器"),
            ("pcl2_beta", "pcl2_beta"),
            ("bad<script>\"'", "badscript"),
            ("\u{1b}[31mred\u{1b}[0m", "31mred0m"),
            ("❤️love", "love"),
            ("  KamuCL  ", "kamucl"),
        ];
        for (input, expected) in cases {
            assert_eq!(clean_client_tag(input), expected, "输入 {input:?}");
        }
    }

    #[test]
    fn sanitize_rejects_and_normalize_truncates() {
        assert!(sanitize_client_tag("12345678901").is_err());
        assert_eq!(
            normalize_client_tag("一二三四五六七八九十点"),
            "一二三四五六七八九十"
        );
    }

    #[test]
    fn settings_roundtrip_preserves_go_field_names() {
        let directory =
            std::env::temp_dir().join(format!("voxlink-settings-{}", uuid::Uuid::new_v4()));
        let path = directory.join("settings.json");
        let settings = AppSettings::default();
        settings.save(&path).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"serverUrl\""));
        assert!(raw.contains("\"logUploadEnabled\""));
        assert_eq!(AppSettings::load(&path), settings);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn old_settings_missing_optional_flags_use_true() {
        let settings: AppSettings = serde_json::from_str::<AppSettings>(r#"{"theme":"dark"}"#)
            .unwrap()
            .normalized();
        assert!(settings.relay_enabled());
        assert!(settings.auto_upnp());
        assert!(settings.auto_update());
        assert!(settings.log_upload_enabled());
        assert_eq!(settings.server_url, crate::DEFAULT_SERVER_URL);
    }

    #[test]
    fn patch_validates_before_mutating_and_ignores_server_url() {
        let mut settings = AppSettings::default();
        let before = settings.clone();
        let error = settings
            .apply_patch(
                &serde_json::json!({"theme": "rainbow", "clientTag": "pcl2"}),
                |_| false,
            )
            .unwrap_err();
        assert_eq!(error.code(), crate::ErrorCode::InvalidParams);
        assert_eq!(settings, before);

        settings
            .apply_patch(
                &serde_json::json!({
                    "theme": "dark",
                    "language": "missing",
                    "clientTag": "星光启动器",
                    "relayEnabled": false,
                    "serverUrl": "https://attacker.invalid"
                }),
                |code| code == "zh_cn",
            )
            .unwrap();
        assert_eq!(settings.theme, "dark");
        assert_eq!(settings.language, "auto");
        assert_eq!(settings.client_tag, "星光启动器");
        assert!(!settings.relay_enabled());
        assert_eq!(settings.server_url, crate::DEFAULT_SERVER_URL);
    }

    #[test]
    fn patch_persists_update_prompt_choice() {
        let mut settings = AppSettings::default();
        settings
            .apply_patch(&serde_json::json!({"updatePromptAt": "later"}), |_| true)
            .unwrap();
        assert_eq!(settings.update_prompt_at, "later");
        settings
            .apply_patch(&serde_json::json!({"updatePromptAt": "skip:1.0.4"}), |_| {
                true
            })
            .unwrap();
        assert_eq!(settings.update_prompt_at, "skip:1.0.4");
    }

    #[test]
    fn room_code_is_uppercase_and_unambiguous() {
        assert!(validate_room_code("ABC234"));
        assert!(!validate_room_code("ABC2345"));
        assert!(!validate_room_code("abc234"));
        assert!(!validate_room_code("ABC230"));
        assert!(!validate_room_code("ABC23I"));
    }
}
