use crate::settings::mods_dir_override;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

pub const MODSYNC_DEFAULT_LOADER: &str = "fabric";
pub const MODSYNC_PROTOCOL_VERSION: &str = "modSync.v1";
pub const MODSYNC_SCOPE_REQUIRED: &str = "required";
pub const MODSYNC_SCOPE_ALL: &str = "all";
pub const MODSYNC_CAP_NAME: &str = "modSyncV1";
pub const MODSYNC_FETCH_DEADLINE_MS: u64 = 45_000;
pub const MODSYNC_FETCH_PER_TRY_MS: u64 = 8_000;
pub const MODSYNC_FETCH_ATTEMPTS: usize = 30;

/// One user-declared Minecraft instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncInstance {
    pub name: String,
    pub loader: String,
    pub game_version: String,
    pub mods_dir: String,
}

/// Settings persisted separately in modsync.json.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncSettings {
    #[serde(default)]
    pub instances: Vec<ModSyncInstance>,
    #[serde(default)]
    pub active_instance: String,
    #[serde(
        default = "default_true",
        rename = "joinRequiredModsCheck",
        deserialize_with = "deserialize_default_true"
    )]
    pub join_required_mods: bool,
    #[serde(
        default = "default_true",
        rename = "hostModSyncPublish",
        deserialize_with = "deserialize_default_true"
    )]
    pub host_mod_sync_publish: bool,
}

impl Default for ModSyncSettings {
    fn default() -> Self {
        Self {
            instances: Vec::new(),
            active_instance: String::new(),
            join_required_mods: true,
            host_mod_sync_publish: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn deserialize_default_true<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<bool>::deserialize(deserializer)?.unwrap_or(true))
}

/// Resolved ModSyncEnv tuple. CacheFile is not serialized.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModSyncEnv {
    pub loader: String,
    pub game_version: String,
    pub mods_dir: String,
    #[serde(default, skip)]
    pub cache_file: String,
}

impl ModSyncEnv {
    pub fn configured(&self) -> bool {
        !self.mods_dir.is_empty()
    }
}

/// Deterministic environment used by tests and non-desktop callers.
#[derive(Debug, Clone, Default)]
pub struct ModSyncProbeContext {
    pub config_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub ext_root: Option<PathBuf>,
    pub mods_dir_override: Option<PathBuf>,
    pub scan_other_drives: bool,
}

/// Instance, settings and resolved environment; no global process state.
#[derive(Debug, Clone)]
pub struct ModSyncEnvState {
    settings: ModSyncSettings,
    base_dir: Option<PathBuf>,
    env_override: Option<ModSyncEnv>,
    detect_default: bool,
    probe: ModSyncProbeContext,
}

impl Default for ModSyncEnvState {
    fn default() -> Self {
        Self {
            settings: ModSyncSettings::default(),
            base_dir: None,
            env_override: None,
            detect_default: true,
            probe: ModSyncProbeContext::default(),
        }
    }
}

impl ModSyncEnvState {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: Some(base_dir.into()),
            ..Self::default()
        }
    }

    pub fn with_env_override(mut self, env: ModSyncEnv) -> Self {
        self.env_override = Some(env);
        self
    }

    pub fn with_default_detection(mut self, enabled: bool) -> Self {
        self.detect_default = enabled;
        self
    }

    pub fn with_probe_context(mut self, probe: ModSyncProbeContext) -> Self {
        self.probe = probe;
        self
    }

    pub fn probe_context(&self) -> &ModSyncProbeContext {
        &self.probe
    }

    pub fn settings(&self) -> &ModSyncSettings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut ModSyncSettings {
        &mut self.settings
    }

    pub fn base_dir(&self) -> Option<&Path> {
        self.base_dir.as_deref()
    }

    pub fn settings_file(&self) -> PathBuf {
        modsync_base_dir_of(self.base_dir.as_deref()).join("modsync.json")
    }

    pub fn load(&mut self) -> std::io::Result<()> {
        self.settings = Self::read_settings(self.settings_file());
        Ok(())
    }

    pub fn save(&self) -> std::io::Result<()> {
        save_settings(&self.settings_file(), &self.settings)
    }

    pub fn read_settings(path: impl AsRef<Path>) -> ModSyncSettings {
        let Ok(data) = fs::read(path) else {
            return ModSyncSettings::default();
        };
        serde_json::from_slice(&data).unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn read_settings_str(raw: &str) -> ModSyncSettings {
        serde_json::from_str(raw).unwrap_or_default()
    }

    pub fn active_instance(&self) -> Option<ModSyncInstance> {
        let settings = &self.settings;
        if settings.instances.is_empty() {
            return self
                .detect_default
                .then(|| detect_default_instance_with_context(&self.probe))
                .flatten();
        }
        settings
            .instances
            .iter()
            .find(|instance| instance.name == settings.active_instance)
            .cloned()
            .or_else(|| settings.instances.first().cloned())
    }

    pub fn env(&self) -> ModSyncEnv {
        if let Some(env) = &self.env_override {
            let mut env = env.clone();
            if env.cache_file.is_empty() {
                env.cache_file = modsync_cache_file_for_dir(
                    self.base_dir.as_deref(),
                    &env.mods_dir,
                    &self.settings.active_instance,
                );
            }
            return env;
        }
        let Some(instance) = self.active_instance() else {
            return ModSyncEnv::default();
        };
        let mods_dir = instance.mods_dir.trim().to_owned();
        let loader = if instance.loader.trim().is_empty() {
            MODSYNC_DEFAULT_LOADER.to_owned()
        } else {
            instance.loader.trim().to_owned()
        };
        ModSyncEnv {
            cache_file: modsync_cache_file_for_dir(
                self.base_dir.as_deref(),
                &mods_dir,
                &instance.name,
            ),
            loader,
            game_version: instance.game_version.trim().to_owned(),
            mods_dir,
        }
    }

    pub fn capabilities(&self, base: &[String]) -> Vec<String> {
        let mut capabilities = base.to_vec();
        if self.settings.host_mod_sync_publish
            && !capabilities.iter().any(|cap| cap == MODSYNC_CAP_NAME)
        {
            capabilities.push(MODSYNC_CAP_NAME.to_owned());
        }
        capabilities
    }

    /// Normalize a settings view while preserving the Go empty-instance semantics.
    pub fn apply_settings_view(&mut self, mut settings: ModSyncSettings) {
        settings.instances.retain(|instance| {
            !instance.name.trim().is_empty() && !instance.mods_dir.trim().is_empty()
        });
        for instance in &mut settings.instances {
            instance.name = instance.name.trim().to_owned();
            instance.mods_dir = instance.mods_dir.trim().to_owned();
            instance.loader = instance.loader.trim().to_owned();
            instance.game_version = instance.game_version.trim().to_owned();
        }
        settings.active_instance = settings.active_instance.trim().to_owned();
        if !settings.active_instance.is_empty()
            && !has_instance_named(&settings.instances, &settings.active_instance)
        {
            settings.active_instance.clear();
        }
        self.settings = settings;
    }
}

pub fn has_instance_named(instances: &[ModSyncInstance], name: &str) -> bool {
    instances.iter().any(|instance| instance.name == name)
}

pub fn modsync_base_dir_of(dir: Option<&Path>) -> PathBuf {
    dir.map(Path::to_path_buf).unwrap_or_else(|| {
        crate::settings::default_settings_path()
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf()
    })
}

pub fn modsync_settings_path() -> PathBuf {
    modsync_base_dir_of(None).join("modsync.json")
}

pub fn modsync_cache_file_for(mods_dir: &str, instance_name: &str) -> String {
    modsync_cache_file_for_dir(None, mods_dir, instance_name)
}

pub fn modsync_cache_file_for_dir(
    base_dir: Option<&Path>,
    mods_dir: &str,
    instance_name: &str,
) -> String {
    let path = Path::new(mods_dir);
    if !mods_dir.is_empty()
        && path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("mods"))
    {
        return path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("voxlink")
            .join("modsync_cache.json")
            .to_string_lossy()
            .into_owned();
    }
    let name = if instance_name.is_empty() {
        "modsync_cache.json".to_owned()
    } else {
        format!("modsync_cache_{}.json", modsync_safe_name(instance_name))
    };
    modsync_base_dir_of(base_dir)
        .join(name)
        .to_string_lossy()
        .into_owned()
}

pub fn modsync_safe_name(value: &str) -> String {
    let mut name: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    if name.is_empty() {
        name = "instance".to_owned();
    }
    name
}

fn save_settings(path: &Path, settings: &ModSyncSettings) -> std::io::Result<()> {
    let data = serde_json::to_vec_pretty(settings)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModSyncDirectoryContext {
    user_config_dir: Option<PathBuf>,
    user_home_dir: Option<PathBuf>,
    ext_root: Option<PathBuf>,
    system_drive: Option<String>,
    scan_other_drives: bool,
}

impl From<&ModSyncProbeContext> for ModSyncDirectoryContext {
    fn from(probe: &ModSyncProbeContext) -> Self {
        Self {
            user_config_dir: probe.config_dir.clone(),
            user_home_dir: probe.home_dir.clone(),
            ext_root: probe.ext_root.clone(),
            system_drive: None,
            scan_other_drives: probe.scan_other_drives,
        }
    }
}

/// Candidate roots, highest priority first; callers supply paths in tests.
pub fn modsync_default_mods_dir_candidates_with(
    os: &str,
    context: ModSyncDirectoryContext,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let config = context.user_config_dir.clone();
    let home = context.user_home_dir.clone();
    match os {
        "windows" => {
            if let Some(config) = config {
                out.push(config.join(".minecraft/mods"));
                for launcher in ["PCL", "HMCL", "BakaXL", "MultiMC", "PrismLauncher"] {
                    out.push(config.join(launcher).join(".minecraft/mods"));
                    out.push(config.join(launcher).join("minecraft/mods"));
                }
            }
        }
        "darwin" => {
            if let Some(home) = home.as_ref() {
                out.push(home.join("Library/Application Support/minecraft/mods"));
                out.push(home.join(".minecraft/mods"));
            }
        }
        "android" => {
            if let Some(ext) = context.ext_root {
                out.push(ext.join(".minecraft/mods"));
                for package in [
                    "net.kdt.pojavlaunch",
                    "com.tungsten.fcl",
                    "com.movtery.zalithlauncher",
                ] {
                    out.push(
                        ext.join("Android/data")
                            .join(package)
                            .join("files/.minecraft/mods"),
                    );
                }
                out.push(ext.join("games/PojavLauncher/.minecraft/mods"));
            }
        }
        _ => {
            if let Some(home) = home.as_ref() {
                out.push(home.join(".minecraft/mods"));
            }
        }
    }
    if let Some(home) = home.as_ref() {
        let candidate = home.join(".minecraft/mods");
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    if os == "windows" && context.scan_other_drives {
        out.extend(modsync_scan_other_drives(
            context.user_config_dir.as_deref(),
            context.system_drive.as_deref(),
        ));
    }
    deduplicate_paths(out)
}

fn current_os() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

pub fn modsync_default_mods_dir_candidates() -> Vec<PathBuf> {
    let mut context = ModSyncDirectoryContext {
        scan_other_drives: cfg!(target_os = "windows"),
        ..ModSyncDirectoryContext::default()
    };
    if let Some(config) = dirs::config_dir() {
        context.user_config_dir = Some(config);
    }
    if let Some(home) = dirs::home_dir() {
        context.user_home_dir = Some(home);
    }
    let ext = crate::settings::ext_root();
    if !ext.is_empty() {
        context.ext_root = Some(ext.into());
    }
    modsync_default_mods_dir_candidates_with(current_os(), context)
}

fn leak_path(path: &Path) -> &'static Path {
    Box::leak(path.to_path_buf().into_boxed_path())
}

fn deduplicate_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    paths
        .into_iter()
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

pub fn modsync_scan_other_drives(
    appdata: Option<&Path>,
    system_drive: Option<&str>,
) -> Vec<PathBuf> {
    let (Some(appdata), Some(system_drive)) =
        (appdata, system_drive.filter(|drive| !drive.is_empty()))
    else {
        return Vec::new();
    };
    if !appdata.has_root() {
        return Vec::new();
    }
    let system_drive = system_drive.to_ascii_uppercase();
    let mut out = Vec::new();
    for letter in ['D', 'E', 'F', 'G'] {
        let drive = format!("{letter}:");
        if drive == system_drive {
            continue;
        }
        let root = PathBuf::from(format!("{drive}\\"));
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let mods_dir = root.join(entry.file_name()).join(".minecraft/mods");
            if mods_dir.is_dir() {
                out.push(mods_dir);
                break;
            }
        }
    }
    out
}

/// Detect a host override, isolated instance, or the first existing root mods dir.
pub fn detect_default_instance_with(
    candidates: &[PathBuf],
    mods_override: Option<&str>,
) -> Option<ModSyncInstance> {
    if let Some(dir) = mods_override.filter(|dir| !dir.trim().is_empty()) {
        let dir = dir.trim();
        if Path::new(dir).is_dir() {
            return Some(fill_inferred_instance("env", dir));
        }
    }
    if let Some(mods_dir) = detect_isolated_instance_with(candidates) {
        return Some(fill_inferred_instance("default", &mods_dir));
    }
    for dir in candidates {
        if dir.is_dir() {
            return Some(fill_inferred_instance("default", dir));
        }
    }
    None
}

pub fn detect_default_instance() -> Option<ModSyncInstance> {
    detect_default_instance_with_context(&ModSyncProbeContext::default())
}

fn detect_default_instance_with_context(probe: &ModSyncProbeContext) -> Option<ModSyncInstance> {
    let candidates = modsync_default_mods_dir_candidates_with(
        current_os(),
        ModSyncDirectoryContext::from(probe),
    );
    let override_dir = probe.mods_dir_override.clone().or_else(|| {
        let override_dir = mods_dir_override();
        (!override_dir.trim().is_empty()).then(|| PathBuf::from(override_dir))
    });
    detect_default_instance_with(
        &candidates,
        override_dir.as_deref().and_then(|path| path.to_str()),
    )
}

fn fill_inferred_instance(name: &str, mods_dir: impl AsRef<Path>) -> ModSyncInstance {
    let mods_dir = mods_dir.as_ref();
    let (mut loader, game_version) = infer_from_mods_dir(mods_dir);
    if loader.is_empty() {
        loader = MODSYNC_DEFAULT_LOADER.to_owned();
    }
    ModSyncInstance {
        name: name.to_owned(),
        loader,
        game_version,
        mods_dir: mods_dir.to_string_lossy().into_owned(),
    }
}

pub fn detect_isolated_instance_with(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut best_dir = None;
    let mut best_count = 0;
    for mods_dir in candidates {
        let Some(game_dir) = mods_dir.parent() else {
            continue;
        };
        let versions_dir = game_dir.join("versions");
        let Ok(entries) = fs::read_dir(&versions_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let isolated_mods = versions_dir.join(entry.file_name()).join("mods");
            if !isolated_mods.is_dir() {
                continue;
            }
            let count = count_jars(&isolated_mods);
            if count > best_count {
                best_count = count;
                best_dir = Some(isolated_mods);
            }
        }
    }
    best_dir
}

pub fn count_jars(dir: impl AsRef<Path>) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| !kind.is_dir())
                && entry
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .ends_with(".jar")
        })
        .count()
}

/// Infer loader and MC version without opening jar archives.
pub fn infer_from_mods_dir(mods_dir: impl AsRef<Path>) -> (String, String) {
    let mods_dir = mods_dir.as_ref();
    let game_dir = mods_dir.parent().unwrap_or_else(|| Path::new(""));
    let instance_name = game_dir.file_name().unwrap_or_default().to_string_lossy();
    let isolated = game_dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "versions");
    let versions_dir = if isolated {
        game_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(game_dir)
            .join("versions")
    } else {
        game_dir.join("versions")
    };

    if isolated {
        let (loader, version) =
            infer_from_version_json(game_dir.join(format!("{instance_name}.json")));
        if !version.is_empty() {
            return (loader, version);
        }
    }

    let mut loader = String::new();
    let mut game_version = String::new();
    if let Ok(entries) = fs::read_dir(versions_dir) {
        let entries: Vec<_> = entries.flatten().collect();
        for entry in &entries {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_mc_version(&name) && version_better(&name, &game_version) {
                game_version = name;
            }
        }
        if loader.is_empty() {
            for entry in &entries {
                if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                loader =
                    loader_from_version_dir_name(&entry.file_name().to_string_lossy()).to_owned();
                if !loader.is_empty() {
                    break;
                }
            }
        }
    }

    let mut jar_version = String::new();
    let mut entries: Vec<_> = match fs::read_dir(mods_dir) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) => {
            warn!(%error, "modSync infer read failed");
            return (loader, game_version);
        }
    };
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.ends_with(".jar") {
            continue;
        }
        if loader.is_empty() {
            loader = loader_from_jar_name(&name).to_owned();
        }
        if game_version.is_empty() && jar_version.is_empty() {
            jar_version = version_from_jar_name(&name).to_owned();
        }
    }
    if game_version.is_empty() {
        game_version = jar_version;
    }
    (loader, game_version)
}

pub fn infer_from_version_json(path: impl AsRef<Path>) -> (String, String) {
    let Ok(raw) = fs::read(path) else {
        return (String::new(), String::new());
    };
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return (String::new(), String::new());
    };
    let Some(libraries) = document
        .get("libraries")
        .and_then(serde_json::Value::as_array)
    else {
        return (String::new(), String::new());
    };
    for library in libraries {
        let Some(coordinate) = library.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let lower = coordinate.to_ascii_lowercase();
        let (loader, version) = if lower.starts_with("net.minecraftforge:fmlloader:") {
            ("forge", leading_version(coordinate))
        } else if lower.starts_with("net.neoforged:neoforge:") {
            ("neoforge", leading_version(coordinate))
        } else if lower.starts_with("net.fabricmc:intermediary:")
            || lower.starts_with("net.fabricmc:yarn:")
        {
            ("fabric", leading_version(coordinate))
        } else {
            continue;
        };
        if version.is_empty() {
            continue;
        }
        let version = if loader == "neoforge" {
            neoforge_version_to_mc(&version)
        } else {
            version
        };
        if !version.is_empty() {
            return (loader.to_owned(), version);
        }
    }
    (String::new(), String::new())
}

pub fn leading_version(coordinate: &str) -> String {
    let mut parts = coordinate.split(':');
    let _ = parts.next();
    let _ = parts.next();
    let Some(segment) = parts.next() else {
        return String::new();
    };
    let end = segment
        .bytes()
        .position(|byte| !(byte.is_ascii_digit() || byte == b'.'))
        .unwrap_or(segment.len());
    let version = segment[..end].trim_matches('.');
    if is_mc_version(version) {
        version.to_owned()
    } else {
        String::new()
    }
}

pub fn neoforge_version_to_mc(version: &str) -> String {
    let parts: Vec<_> = version.split('.').collect();
    if parts.len() < 2 {
        return String::new();
    }
    let major = parts[0];
    let minor = parts[1];
    if major.len() == 2 && major.starts_with('2') {
        format!("1.{major}.{minor}")
    } else {
        version.to_owned()
    }
}

pub fn loader_from_jar_name(name: &str) -> &'static str {
    if name.contains("neoforge") {
        "neoforge"
    } else if name.contains("fabric") {
        "fabric"
    } else if name.contains("forge") {
        "forge"
    } else {
        ""
    }
}

pub fn loader_from_version_dir_name(name: &str) -> &'static str {
    loader_from_jar_name(&name.to_ascii_lowercase())
}

pub fn is_mc_version(name: &str) -> bool {
    let parts: Vec<_> = name.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub fn version_better(left: &str, right: &str) -> bool {
    if right.is_empty() {
        return true;
    }
    let left: Vec<_> = left.split('.').collect();
    let right: Vec<_> = right.split('.').collect();
    for (left, right) in left.iter().zip(&right) {
        let left = left.parse::<u64>().unwrap_or(0);
        let right = right.parse::<u64>().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    left.len() > right.len()
}

pub fn version_from_jar_name(name: &str) -> String {
    let name = name.strip_suffix(".jar").unwrap_or(name);
    if let Some(index) = name.rfind('+') {
        let version = &name[index + 1..];
        if is_mc_version(version) {
            return version.to_owned();
        }
    }
    if let Some(index) = name.find("mc") {
        let tail = &name[index + 2..];
        if let Some(end) = tail.find(['-', '_']) {
            let version = &tail[..end];
            if is_mc_version(version) {
                return version.to_owned();
            }
        } else if is_mc_version(tail) {
            return tail.to_owned();
        }
    }
    for segment in name.split(['-', '_']) {
        if !is_mc_version(segment) || !segment.contains('.') {
            continue;
        }
        if looks_like_loader_version(name, segment) {
            continue;
        }
        return segment.to_owned();
    }
    String::new()
}

fn looks_like_loader_version(name: &str, segment: &str) -> bool {
    let Some(index) = name.find(segment) else {
        return false;
    };
    let head = name[..index].to_ascii_lowercase();
    [
        "neoforge-",
        "neoforge_",
        "forge-",
        "forge_",
        "fabric-",
        "fabric_",
        "fabric-api-",
    ]
    .iter()
    .any(|prefix| head.ends_with(prefix))
}

/// Infer a selected path, accepting either a mods dir or its game root.
pub fn infer_instance_from_path(dir: &str) -> Option<(String, String, String)> {
    let dir = dir.trim();
    if dir.is_empty() || !Path::new(dir).is_dir() {
        return None;
    }
    let mods_dir = Path::new(dir).join("mods");
    let selected = if mods_dir.is_dir() {
        mods_dir
    } else {
        PathBuf::from(dir)
    };
    let (loader, game_version) = infer_from_mods_dir(&selected);
    Some((
        loader,
        game_version,
        selected.to_string_lossy().into_owned(),
    ))
}

#[cfg(test)]
#[path = "env_tests.rs"]
mod tests;
