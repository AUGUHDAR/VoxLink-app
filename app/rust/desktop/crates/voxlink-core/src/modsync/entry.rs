use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::OnceLock;

/// Manifest entry. Field declaration order is the cross-client wire contract.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncEntry {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub version_number: String,
    pub file_name: String,
    #[serde(rename = "url")]
    pub download_url: String,
    pub sha1: String,
    pub sha512: String,
    pub icon_url: String,
    pub size: i64,
    pub loaders: Vec<String>,
    pub game_versions: Vec<String>,
    /// mr / cf / host。房客检索后填写；空表示未标记（兼容老房主清单）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_kind: String,
}

impl ModSyncEntry {
    pub fn new() -> Self {
        Self::default()
    }

    /// ModSyncEntry.java:30-69 — MR version plus project JSON.
    pub fn from_version(version: Option<&Value>, project: Option<&Value>) -> Self {
        let mut entry = Self::new();
        let Some(version) = version else {
            return entry;
        };

        entry.project_id = jstr(version, "project_id");
        entry.version_number = jstr(version, "version_number");
        entry.loaders = jstr_list(version, "loaders");
        entry.game_versions = jstr_list(version, "game_versions");
        if let Some(project) = project {
            entry.slug = jstr(project, "slug");
            entry.title = jstr(project, "title");
            entry.icon_url = jstr(project, "icon_url");
        }
        if let Some(file) = modrinth_primary_file(version) {
            entry.apply_file(file);
        }
        entry.fill_title_from_filename();
        entry
    }

    /// ModSyncEntry.java:90-106 — manually installed unknown mod.
    pub fn from_file_name(file_name: impl Into<String>) -> Self {
        let mut entry = Self::new();
        entry.file_name = file_name.into();
        let guess = guess_title_from_file_name(&entry.file_name);
        entry.title = if guess.is_empty() {
            strip_jar_suffix(&entry.file_name).to_owned()
        } else {
            guess
        };
        entry
    }

    /// ModSyncEntry.java:112-129 — unknownMods object entry (has sha1/size, may be host-relayed).
    pub fn from_unknown_object(object: &Value) -> Self {
        let mut entry = Self::new();
        entry.file_name = jstr(object, "fileName");
        entry.sha1 = jstr(object, "sha1");
        entry.size = jnum64(object, "size");
        entry.title = jstr(object, "title");
        if entry.title.trim().is_empty() {
            entry.title = guess_title_from_file_name(&entry.file_name);
        }
        if entry.title.trim().is_empty() {
            entry.title = entry.file_name.clone();
        }
        // MR/CF 都认不到：来源标记为房主直传，界面据此做风险提示
        entry.source_kind = "host".to_owned();
        entry
    }

    /// ModSyncEntry.java:109-146 — MR project metadata plus optional version.
    pub fn from_meta_and_version(meta: Option<&Value>, version: Option<&Value>) -> Self {
        let mut entry = Self::new();
        let Some(meta) = meta else {
            return entry;
        };

        entry.project_id = jstr(meta, "project_id");
        if entry.project_id.is_empty() {
            entry.project_id = jstr(meta, "id");
        }
        entry.slug = jstr(meta, "slug");
        entry.title = jstr(meta, "title");
        entry.icon_url = jstr(meta, "icon_url");
        if let Some(version) = version {
            entry.version_number = jstr(version, "version_number");
            entry.loaders = jstr_list(version, "loaders");
            entry.game_versions = jstr_list(version, "game_versions");
            if let Some(file) = modrinth_primary_file(version) {
                entry.apply_file(file);
            }
        }
        entry
    }

    /// ModSyncEntry.java:169-188 — server manifest entry.
    pub fn from_wire(object: &Value) -> Self {
        let mut entry = Self::new();
        entry.project_id = jstr(object, "projectId");
        entry.slug = jstr(object, "slug");
        entry.title = jstr(object, "title");
        if entry.title.trim().is_empty() {
            entry.title = if entry.slug.is_empty() {
                entry.project_id.clone()
            } else {
                entry.slug.clone()
            };
        }
        entry.version_number = jstr(object, "versionNumber");
        entry.file_name = jstr(object, "fileName");
        entry.download_url = jstr(object, "url");
        entry.sha1 = jstr(object, "sha1");
        entry.sha512 = jstr(object, "sha512");
        entry.icon_url = jstr(object, "iconUrl");
        entry.size = jnum64(object, "size");
        entry.loaders = jstr_list(object, "loaders");
        entry.game_versions = jstr_list(object, "gameVersions");
        entry.source_kind = jstr(object, "sourceKind");
        entry
    }

    pub fn entries_from_wire(raw: &[Value]) -> Vec<Self> {
        raw.iter()
            .filter(|value| value.is_object())
            .map(Self::from_wire)
            .collect()
    }

    /// Equivalent to marshal followed by unmarshal into map[string]any.
    pub fn to_map(&self) -> Map<String, Value> {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    fn apply_file(&mut self, file: &Value) {
        self.file_name = jstr(file, "filename");
        self.download_url = jstr(file, "url");
        self.size = jnum64(file, "size");
        let (sha1, sha512) = jhashes(file);
        self.sha1 = sha1;
        self.sha512 = sha512;
    }

    fn fill_title_from_filename(&mut self) {
        if !self.title.trim().is_empty() {
            return;
        }
        let guess = guess_title_from_file_name(&self.file_name);
        if !guess.is_empty() {
            self.title = guess;
        } else if !self.slug.is_empty() {
            self.title = self.slug.clone();
        } else {
            self.title = self.project_id.clone();
        }
    }
}

/// ModSyncEntry.java:72-87.
pub fn guess_title_from_file_name(file_name: &str) -> String {
    if file_name.is_empty() {
        return String::new();
    }
    let mut value = strip_jar_suffix(file_name).to_owned();
    value = version_tail_re().replace_all(&value, "").into_owned();
    value = loader_tail_re().replace_all(&value, "").into_owned();
    value.replace(['-', '_'], " ").trim().to_owned()
}

fn strip_jar_suffix(value: &str) -> &str {
    match value.to_lowercase().rfind(".jar") {
        Some(index) if index > 0 => &value[..index],
        _ => value,
    }
}

fn version_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)[-_. ](mc)?[0-9]+([._-][0-9]+)+.*$").unwrap())
}

fn loader_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-_. ]?(fabric|forge|neoforge|fml|quilt)([-_. ].*)?$").unwrap()
    })
}

/// ModrinthClient.java:589-612: first primary file, otherwise first object.
pub fn modrinth_primary_file(version: &Value) -> Option<&Value> {
    let files = jarr(version, "files")?;
    let mut first = None;
    for value in files {
        if !value.is_object() {
            continue;
        }
        if jbool(value, "primary") {
            return Some(value);
        }
        if first.is_none() {
            first = Some(value);
        }
    }
    first
}

// Gson-style accessors. Missing/null values produce zero values without panic.

/// Format like Go's strconv.FormatFloat(value, 'f', -1, 64).
fn format_go_float(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    // -1 precision is not supported by Rust's fixed formatter, so round-trip
    // through the shortest decimal representation and expand any exponent.
    let shortest = value.to_string();
    let Some((mantissa, exponent)) = shortest.split_once(['e', 'E']) else {
        return shortest;
    };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let unsigned = mantissa.trim_start_matches(['-', '+']);
    let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = format!("{integer}{fraction}");
    let decimal = integer.len() as i32 + exponent;
    if decimal <= 0 {
        format!(
            "{}0.{}{}",
            if negative { "-" } else { "" },
            "0".repeat((-decimal) as usize),
            digits
        )
    } else if decimal as usize >= digits.len() {
        format!(
            "{}{}{}",
            if negative { "-" } else { "" },
            digits,
            "0".repeat(decimal as usize - digits.len())
        )
    } else {
        let (integer, fraction) = digits.split_at(decimal as usize);
        format!("{}{integer}.{fraction}", if negative { "-" } else { "" })
    }
}

pub fn jstr(object: &Value, key: &str) -> String {
    let Some(value) = object.get(key) else {
        return String::new();
    };
    match value {
        Value::Null => String::new(),
        Value::String(string) => string.clone(),
        Value::Bool(boolean) => boolean.to_string(),
        // Go's FormatFloat('f', -1, 64) emits fixed notation, unlike serde_json's
        // default number spelling for exponents.
        Value::Number(number) => number.as_f64().map(format_go_float).unwrap_or_default(),
        _ => String::new(),
    }
}

pub fn jstr_list(object: &Value, key: &str) -> Vec<String> {
    let Some(values) = object.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    values
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub fn jbool(object: &Value, key: &str) -> bool {
    object.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn jnum64(object: &Value, key: &str) -> i64 {
    let Some(value) = object.get(key).filter(|value| !value.is_null()) else {
        return 0;
    };
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_u64().map(|n| n as i64))
            .unwrap_or_else(|| number.as_f64().map(|n| n as i64).unwrap_or(0)),
        Value::String(string) => string
            .parse::<f64>()
            .map(|number| number as i64)
            .unwrap_or(0),
        _ => 0,
    }
}

pub fn jobj<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| value.is_object())
}

pub fn jarr<'a>(object: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    object.get(key).and_then(Value::as_array)
}

pub fn jhashes(file: &Value) -> (String, String) {
    let Some(hashes) = jobj(file, "hashes") else {
        return (String::new(), String::new());
    };
    (jstr(hashes, "sha1"), jstr(hashes, "sha512"))
}
