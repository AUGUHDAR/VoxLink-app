use crate::modsync::env::{
    ModSyncEnv, MODSYNC_PROTOCOL_VERSION, MODSYNC_SCOPE_ALL, MODSYNC_SCOPE_REQUIRED,
};
use crate::modsync::hasher::ModSyncJarScan;
use crate::modsync::jarmeta::{self, JarMeta};
use crate::modsync::{jstr, ModSyncEntry};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// 缓存代际：算法变更即 bump，旧磁盘缓存自动作废重建。
pub const MODSYNC_CACHE_GEN: u64 = 2;
pub const MODSYNC_UNKNOWN_MODS_CAP: usize = 192;

/// One manifest scope. Missing unknownMods is distinct from an empty array.
/// 一条未识别模组：带 sha1/size，房客才能拼出节点直传地址。
/// 序列化为 JSON 对象；旧房主清单是纯字符串，房客侧双兼容。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownMod {
    pub file_name: String,
    pub sha1: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mod_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncScopeManifest {
    pub protocol_version: String,
    pub loader: String,
    pub mc_version: String,
    pub mods: Vec<ModSyncEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_mods: Option<Vec<UnknownMod>>,
}

impl ModSyncScopeManifest {
    pub fn empty(env: &ModSyncEnv) -> Self {
        Self {
            protocol_version: MODSYNC_PROTOCOL_VERSION.to_owned(),
            loader: env.loader.clone(),
            mc_version: env.game_version.clone(),
            mods: Vec::new(),
            unknown_mods: None,
        }
    }

    pub fn to_map(&self) -> Map<String, Value> {
        serde_json::to_value(self)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }
}

/// Disk cache root. jarCount is optional on early-return paths.
#[derive(Default)]
pub struct ModSyncCacheRoot {
    pub required: Option<ModSyncScopeManifest>,
    pub all: Option<ModSyncScopeManifest>,
    pub jar_count: Option<usize>,
    pub state_hash: String,
    pub built_at: i64,
}

impl std::fmt::Debug for ModSyncCacheRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModSyncCacheRoot")
            .field("required", &self.required)
            .field("all", &self.all)
            .field("jar_count", &self.jar_count)
            .field("state_hash", &self.state_hash)
            .field("built_at", &self.built_at)
            .finish()
    }
}

impl Clone for ModSyncCacheRoot {
    fn clone(&self) -> Self {
        Self {
            required: self.required.clone(),
            all: self.all.clone(),
            jar_count: self.jar_count,
            state_hash: self.state_hash.clone(),
            built_at: self.built_at,
        }
    }
}

impl PartialEq for ModSyncCacheRoot {
    fn eq(&self, other: &Self) -> bool {
        self.required == other.required
            && self.all == other.all
            && self.jar_count == other.jar_count
            && self.state_hash == other.state_hash
            && self.built_at == other.built_at
    }
}

impl Eq for ModSyncCacheRoot {}

impl Serialize for ModSyncCacheRoot {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("gen", &MODSYNC_CACHE_GEN)?;
        map.serialize_entry("required", &self.required)?;
        map.serialize_entry("all", &self.all)?;
        if let Some(count) = self.jar_count {
            map.serialize_entry("jarCount", &count)?;
        }
        if !self.state_hash.is_empty() {
            map.serialize_entry("stateHash", &self.state_hash)?;
        }
        if self.built_at != 0 {
            map.serialize_entry("builtAt", &self.built_at)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ModSyncCacheRoot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            #[serde(default)]
            required: Option<ModSyncScopeManifest>,
            #[serde(default)]
            all: Option<ModSyncScopeManifest>,
            #[serde(default)]
            jar_count: Option<usize>,
            #[serde(default)]
            state_hash: String,
            #[serde(default)]
            built_at: i64,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            required: wire.required,
            all: wire.all,
            jar_count: wire.jar_count,
            state_hash: wire.state_hash,
            built_at: wire.built_at,
        })
    }
}

impl ModSyncCacheRoot {
    pub fn scope_manifest(&self, scope: &str) -> Option<&ModSyncScopeManifest> {
        if normalize_scope(scope) == MODSYNC_SCOPE_ALL {
            self.all.as_ref()
        } else {
            self.required.as_ref()
        }
    }

    pub fn has_zero_hit(&self) -> bool {
        self.jar_count.unwrap_or(0) > 0
            && self
                .required
                .as_ref()
                .is_none_or(|manifest| manifest.mods.is_empty())
            && self
                .all
                .as_ref()
                .is_none_or(|manifest| manifest.mods.is_empty())
    }
}

pub fn normalize_scope(scope: &str) -> &'static str {
    if scope == MODSYNC_SCOPE_ALL {
        MODSYNC_SCOPE_ALL
    } else {
        MODSYNC_SCOPE_REQUIRED
    }
}

pub fn mods_len(manifest: Option<&ModSyncScopeManifest>) -> usize {
    manifest.map_or(0, |manifest| manifest.mods.len())
}

/// Modrinth operations needed by manifest construction, injectable in tests.
pub trait ModSyncModrinthClient: Send + Sync {
    fn versions_from_sha1<'a>(
        &'a self,
        sha1_list: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>;

    fn projects_by_ids<'a>(
        &'a self,
        ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>;
}

pub struct ApiModrinthClient;

impl ModSyncModrinthClient for ApiModrinthClient {
    fn versions_from_sha1<'a>(
        &'a self,
        sha1_list: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async move {
            crate::modsync::modrinth::modrinth_versions_from_sha1(sha1_list)
                .await
                .into_iter()
                .collect()
        })
    }

    fn projects_by_ids<'a>(
        &'a self,
        ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async move {
            crate::modsync::modrinth::modrinth_projects_by_ids(ids)
                .await
                .into_iter()
                .collect()
        })
    }
}

/// Hashes are carried from the state-hash pass into the manifest build.
#[derive(Debug, Clone)]
pub struct ModSyncLocalScan {
    pub jars: Vec<String>,
    pub hashes_by_jar: BTreeMap<String, String>,
}

impl ModSyncLocalScan {
    pub fn new(jars: Vec<String>) -> Self {
        Self {
            jars,
            hashes_by_jar: BTreeMap::new(),
        }
    }
}

/// Filesystem cache plus in-memory cache, keyed by the mods state hash.
#[derive(Debug, Clone, Default)]
pub struct ModSyncManifestCache {
    cached_state_hash: String,
    cached_root: Option<ModSyncCacheRoot>,
}

impl ModSyncManifestCache {
    /// Memory hit, disk hit, or a fresh build using the supplied scan.
    pub async fn ensure_cache_with_scan(
        &mut self,
        env: &ModSyncEnv,
        state_hash: &str,
        scan: ModSyncLocalScan,
        client: &dyn ModSyncModrinthClient,
    ) -> ModSyncCacheRoot {
        if let Some(root) = &self.cached_root {
            if self.cached_state_hash == state_hash {
                info!(state = %state_hash, "manifest cache hit (memory)");
                return root.clone();
            }
        }
        if let Some(disk) = read_disk_cache(&env.cache_file, state_hash) {
            self.cached_state_hash = state_hash.to_owned();
            self.cached_root = Some(disk.clone());
            info!(state = %state_hash, "manifest cache hit (state)");
            return disk;
        }
        let built = build_both_manifests_with_client(env, state_hash, scan, client).await;
        if built.has_zero_hit() {
            warn!(
                jars = built.jar_count.unwrap_or(0),
                "MR zero-hit, skip caching and rebuild on next request"
            );
            return built;
        }
        self.cached_state_hash = state_hash.to_owned();
        self.cached_root = Some(built.clone());
        write_disk_cache(&env.cache_file, &built, state_hash);
        built
    }
}

/// State hash hashes sorted jar SHA-1 values joined with LF.
pub fn compute_state_hash_from_hashes(mut hashes: Vec<String>) -> String {
    hashes.sort();
    crate::modsync::sha1_of_bytes(hashes.join("\n").as_bytes())
}

/// Scan active jars and reuse their SHA-1 values from the state-hash pass.
pub fn compute_state_hash(env: &ModSyncEnv) -> (String, ModSyncLocalScan) {
    let jars = ModSyncJarScan::list_jars(&env.mods_dir);
    let mut hashes_by_jar = BTreeMap::new();
    let mut hashes = Vec::new();
    for jar in &jars {
        match crate::modsync::sha1_file(jar) {
            Ok(hash) => {
                hashes.push(hash.clone());
                hashes_by_jar.insert(jar.clone(), hash);
            }
            Err(error) => warn!(%error, file = %jar, "hash failed"),
        }
    }
    let state_hash = compute_state_hash_from_hashes(hashes);
    (
        state_hash,
        ModSyncLocalScan {
            jars,
            hashes_by_jar,
        },
    )
}

/// Read a same-state disk cache, rejecting malformed and legacy zero-hit files.
pub fn read_disk_cache(cache_file: &str, state_hash: &str) -> Option<ModSyncCacheRoot> {
    if cache_file.is_empty() {
        return None;
    }
    let data = fs::read(cache_file).ok()?;
    let probe: Value = serde_json::from_slice(&data).ok()?;
    if probe.get("gen").and_then(Value::as_u64) != Some(MODSYNC_CACHE_GEN) {
        return None;
    }
    if jstr(&probe, "stateHash") != state_hash
        || !probe.get("required").is_some_and(Value::is_object)
        || !probe.get("all").is_some_and(Value::is_object)
    {
        return None;
    }
    let root: ModSyncCacheRoot = serde_json::from_slice(&data).ok()?;
    if root.required.is_none() || root.all.is_none() {
        return None;
    }
    if mods_len(root.required.as_ref()) == 0 && mods_len(root.all.as_ref()) == 0 {
        warn!("disk cache has empty mods, discard and rebuild");
        return None;
    }
    Some(root)
}

/// Write a compact cache with seconds timestamp and tmp-file replacement.
pub fn write_disk_cache(cache_file: &str, root: &ModSyncCacheRoot, state_hash: &str) {
    if cache_file.is_empty() {
        return;
    }
    let mut root = root.clone();
    root.state_hash = state_hash.to_owned();
    root.built_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if let Some(parent) = Path::new(cache_file)
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        if let Err(error) = fs::create_dir_all(parent) {
            warn!(%error, "manifest cache write failed");
            return;
        }
    }
    let Ok(data) = serde_json::to_vec(&root) else {
        warn!("manifest cache encode failed");
        return;
    };
    let temporary = format!("{cache_file}.tmp");
    if let Err(error) = fs::write(&temporary, data) {
        warn!(%error, "manifest cache write failed");
        return;
    }
    if let Err(error) = replace_file(Path::new(&temporary), Path::new(cache_file)) {
        let _ = fs::remove_file(&temporary);
        warn!(%error, "manifest cache write failed");
    }
}

fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if to.exists() {
            fs::remove_file(to)?;
        }
    }
    fs::rename(from, to)
}

/// Build required and all manifests from one local scan.
/// required 档由本地 jar 元数据闭包决定（environment + depends），MR 只补下载信息。
pub async fn build_both_manifests_with_client(
    env: &ModSyncEnv,
    state_hash: &str,
    scan: ModSyncLocalScan,
    client: &dyn ModSyncModrinthClient,
) -> ModSyncCacheRoot {
    let started = std::time::Instant::now();
    let mut root = ModSyncCacheRoot {
        required: Some(ModSyncScopeManifest::empty(env)),
        all: Some(ModSyncScopeManifest::empty(env)),
        ..ModSyncCacheRoot::default()
    };
    if scan.jars.is_empty() {
        info!(
            elapsed_ms = started.elapsed().as_millis(),
            "no local mods, manifests built"
        );
        return root;
    }

    let mut order = Vec::new();
    let mut jar_name_by_sha1 = HashMap::new();
    let mut jar_path_by_sha1 = HashMap::new();
    let mut sha1_list = Vec::new();
    for jar in &scan.jars {
        let Some(hash) = scan.hashes_by_jar.get(jar) else {
            continue;
        };
        if !jar_name_by_sha1.contains_key(hash) {
            order.push(hash.clone());
            jar_path_by_sha1.insert(hash.clone(), jar.clone());
        }
        jar_name_by_sha1.insert(
            hash.clone(),
            Path::new(jar)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        );
        // Keep duplicates: Go submits every active jar hash to Modrinth.
        sha1_list.push(hash.clone());
    }
    if sha1_list.is_empty() {
        return root;
    }

    let versions_by_sha1 = client.versions_from_sha1(&sha1_list).await;

    let mut versions: Vec<Value> = versions_by_sha1.values().cloned().collect();
    versions.sort_by_key(|version| jstr(version, "project_id"));
    let mut version_by_project: BTreeMap<String, Value> = BTreeMap::new();
    let mut version_order = Vec::new();
    for version in &versions {
        let project_id = jstr(version, "project_id");
        if project_id.is_empty() {
            continue;
        }
        if !version_by_project.contains_key(&project_id) {
            version_by_project.insert(project_id.clone(), version.clone());
            version_order.push(project_id);
        }
    }
    let projects = client.projects_by_ids(&version_order).await;

    // 必装集合：jar 内元数据优先（environment 非 server 即入根），
    // jar 没写环境（Forge/NeoForge TOML、无元数据）才回退 MR client_side
    // （required/未知入根，optional/unsupported 不进）；再沿 jar 内 depends 走本地传递闭包
    let mut metas_by_sha1: HashMap<String, JarMeta> = HashMap::new();
    for hash in &order {
        if let Some(path) = jar_path_by_sha1.get(hash) {
            metas_by_sha1.insert(hash.clone(), jarmeta::read(Path::new(path)));
        }
    }
    let mut client_side_by_sha1: HashMap<String, String> = HashMap::new();
    let mut project_slug_by_sha1: HashMap<String, String> = HashMap::new();
    for (hash, version) in &versions_by_sha1 {
        let project_id = jstr(version, "project_id");
        let project = projects.get(&project_id);
        let client_side = project.map(|p| jstr(p, "client_side")).unwrap_or_default();
        if !client_side.is_empty() {
            client_side_by_sha1.insert(hash.clone(), client_side);
        }
        let slug = project.map(|p| jstr(p, "slug")).unwrap_or_default();
        if !slug.is_empty() {
            project_slug_by_sha1.insert(hash.clone(), slug);
        }
    }
    let required_sha1s = jarmeta::required_closure_with_host(
        &metas_by_sha1,
        &client_side_by_sha1,
        &env.loader,
        &project_slug_by_sha1,
    );

    let unknown_all = collect_unknown_mods(
        &order,
        &versions_by_sha1,
        &jar_name_by_sha1,
        &jar_path_by_sha1,
        &metas_by_sha1,
        None,
    );
    let unknown_required = collect_unknown_mods(
        &order,
        &versions_by_sha1,
        &jar_name_by_sha1,
        &jar_path_by_sha1,
        &metas_by_sha1,
        Some(&required_sha1s),
    );

    let required = root
        .required
        .as_mut()
        .expect("required manifest initialized");
    let mut required_count = 0;
    for hash in &order {
        if !required_sha1s.contains(hash) {
            continue;
        }
        let Some(version) = versions_by_sha1.get(hash) else {
            continue;
        };
        let project_id = jstr(version, "project_id");
        let entry = ModSyncEntry::from_version(Some(version), projects.get(&project_id));
        if entry.download_url.is_empty() {
            continue;
        }
        required.mods.push(entry);
        required_count += 1;
    }

    let all = root.all.as_mut().expect("all manifest initialized");
    let mut all_count = 0;
    for project_id in &version_order {
        let Some(version) = version_by_project.get(project_id) else {
            continue;
        };
        if super::modrinth::modrinth_is_server_only(projects.get(project_id)) {
            continue;
        }
        let entry = ModSyncEntry::from_version(Some(version), projects.get(project_id));
        if entry.download_url.is_empty() {
            continue;
        }
        all.mods.push(entry);
        all_count += 1;
    }

    let unknown_all = unknown_all
        .into_iter()
        .take(MODSYNC_UNKNOWN_MODS_CAP)
        .collect::<Vec<_>>();
    let unknown_required = unknown_required
        .into_iter()
        .take(MODSYNC_UNKNOWN_MODS_CAP)
        .collect::<Vec<_>>();
    if let Some(required) = &mut root.required {
        required.unknown_mods = Some(unknown_required.clone());
    }
    if let Some(all) = &mut root.all {
        all.unknown_mods = Some(unknown_all.clone());
    }
    root.jar_count = Some(scan.jars.len());
    let short = state_hash.chars().take(8).collect::<String>();
    info!(
        jars = scan.jars.len(),
        required = required_count,
        all = all_count,
        unknown = unknown_all.len(),
        required_unknown = unknown_required.len(),
        state = %short,
        elapsed_ms = started.elapsed().as_millis(),
        "manifests ready"
    );
    root
}

/// MR 查不到的 jar（带 sha1/size/modId）；filter 存在时只留闭包内的。
fn collect_unknown_mods(
    order: &[String],
    versions_by_sha1: &BTreeMap<String, Value>,
    jar_name_by_sha1: &HashMap<String, String>,
    jar_path_by_sha1: &HashMap<String, String>,
    metas_by_sha1: &HashMap<String, JarMeta>,
    filter: Option<&HashSet<String>>,
) -> Vec<UnknownMod> {
    let mut out = Vec::new();
    for hash in order {
        if versions_by_sha1.contains_key(hash) {
            continue;
        }
        if filter.is_some_and(|set| !set.contains(hash)) {
            continue;
        }
        let Some(name) = jar_name_by_sha1.get(hash) else {
            continue;
        };
        let meta = metas_by_sha1.get(hash);
        let size = jar_path_by_sha1
            .get(hash)
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let title = match meta {
            Some(meta) if !meta.name.is_empty() => meta.name.clone(),
            _ => crate::modsync::guess_title_from_file_name(name),
        };
        out.push(UnknownMod {
            file_name: name.clone(),
            sha1: hash.clone(),
            size,
            title,
            mod_id: meta.map(|m| m.mod_id.clone()).unwrap_or_default(),
        });
    }
    out
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
