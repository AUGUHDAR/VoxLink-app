use crate::modsync::env::{
    ModSyncEnv, MODSYNC_PROTOCOL_VERSION, MODSYNC_SCOPE_ALL, MODSYNC_SCOPE_REQUIRED,
};
use crate::modsync::hasher::ModSyncJarScan;
use crate::modsync::{jarr, jstr, ModSyncEntry};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub const MODSYNC_MAX_DEP_DEPTH: usize = 8;
pub const MODSYNC_UNKNOWN_MODS_CAP: usize = 192;
pub const MODSYNC_ANSWER_TIMEOUT_MS: u64 = 20_000;
pub const MODSYNC_PUSH_TIMEOUT_MS: u64 = 20_000;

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

fn is_zero(value: &i64) -> bool {
    *value == 0
}

impl Serialize for ModSyncCacheRoot {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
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

pub struct NullModrinthClient;

impl ModSyncModrinthClient for NullModrinthClient {
    fn versions_from_sha1<'a>(
        &'a self,
        _sha1_list: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async move { BTreeMap::new() })
    }

    fn projects_by_ids<'a>(
        &'a self,
        _ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = BTreeMap<String, Value>> + Send + 'a>>
    {
        Box::pin(async move { BTreeMap::new() })
    }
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
    pub fn invalidate(&mut self) {
        self.cached_state_hash.clear();
        self.cached_root = None;
    }

    pub fn cached_root(&self) -> Option<&ModSyncCacheRoot> {
        self.cached_root.as_ref()
    }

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

/// Memory hit, disk hit, or a fresh build; scans and hashes each jar once.
pub async fn ensure_cache(
    env: &ModSyncEnv,
    state_hash: &str,
    scan: ModSyncLocalScan,
    client: &dyn ModSyncModrinthClient,
) -> ModSyncCacheRoot {
    ModSyncManifestCache::default()
        .ensure_cache_with_scan(env, state_hash, scan, client)
        .await
}

/// Read a same-state disk cache, rejecting malformed and legacy zero-hit files.
pub fn read_disk_cache(cache_file: &str, state_hash: &str) -> Option<ModSyncCacheRoot> {
    if cache_file.is_empty() {
        return None;
    }
    let data = fs::read(cache_file).ok()?;
    let probe: Value = serde_json::from_slice(&data).ok()?;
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
    let mut sha1_list = Vec::new();
    for jar in &scan.jars {
        let Some(hash) = scan.hashes_by_jar.get(jar) else {
            continue;
        };
        if !jar_name_by_sha1.contains_key(hash) {
            order.push(hash.clone());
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
    let mut unknown_mods: Vec<UnknownMod> = Vec::new();
    for hash in &order {
        if !versions_by_sha1.contains_key(hash) {
            if let Some(name) = jar_name_by_sha1.get(hash) {
                // 读 jar 内元数据：带上 modId/真名，房客检索时一次即中（PCL/HMCL 同款）
                let path = scan
                    .hashes_by_jar
                    .iter()
                    .find(|(_, h)| *h == hash)
                    .map(|(p, _)| p.clone());
                let meta = path
                    .as_deref()
                    .map(|p| crate::modsync::jarmeta::read(Path::new(p)))
                    .unwrap_or_default();
                let size = path
                    .as_deref()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len() as i64)
                    .unwrap_or(0);
                let title = if meta.name.is_empty() {
                    crate::modsync::guess_title_from_file_name(name)
                } else {
                    meta.name.clone()
                };
                unknown_mods.push(UnknownMod {
                    file_name: name.clone(),
                    sha1: hash.clone(),
                    size,
                    title,
                    mod_id: meta.mod_id,
                });
            }
        }
    }

    let mut versions: Vec<Value> = versions_by_sha1.values().cloned().collect();
    versions.sort_by_key(|version| jstr(version, "project_id"));
    let mut version_by_project: BTreeMap<String, Value> = BTreeMap::new();
    let mut version_order = Vec::new();
    let mut dep_refs = HashSet::new();
    let mut dep_refs_order = Vec::new();
    for version in &versions {
        let project_id = jstr(version, "project_id");
        if project_id.is_empty() {
            continue;
        }
        if !version_by_project.contains_key(&project_id) {
            version_by_project.insert(project_id.clone(), version.clone());
            version_order.push(project_id);
        }
        for dependency in required_dep_ids(version) {
            if dep_refs.insert(dependency.clone()) {
                dep_refs_order.push(dependency);
            }
        }
    }

    let mut project_ids = version_order.clone();
    let mut seen_ids: HashSet<_> = project_ids.iter().cloned().collect();
    for id in dep_refs_order {
        if seen_ids.insert(id.clone()) {
            project_ids.push(id);
        }
    }
    let projects = client.projects_by_ids(&project_ids).await;

    let mut host_dependencies = HashSet::new();
    for version in versions_by_sha1.values() {
        host_dependencies.extend(required_dep_ids(version));
    }
    let mut queue: VecDeque<String> = version_order
        .iter()
        .filter(|project_id| {
            !host_dependencies.contains(*project_id)
                && is_client_required_root(projects.get(*project_id), project_id)
        })
        .cloned()
        .collect();
    let mut visited = HashSet::new();
    let mut selected_versions = Vec::new();
    let mut depth = 0;
    let limit = MODSYNC_MAX_DEP_DEPTH * version_by_project.len();
    while !queue.is_empty() && depth <= limit {
        depth += 1;
        let Some(project_id) = queue.pop_front() else {
            break;
        };
        if project_id.is_empty() || !visited.insert(project_id.clone()) {
            continue;
        }
        if is_server_only(projects.get(&project_id)) {
            continue;
        }
        if let Some(version) = version_by_project.get(&project_id) {
            selected_versions.push(version.clone());
            for dependency in required_dep_ids(version) {
                if !visited.contains(&dependency) {
                    queue.push_back(dependency);
                }
            }
        }
    }

    let required = root
        .required
        .as_mut()
        .expect("required manifest initialized");
    let mut required_count = 0;
    for version in selected_versions {
        let project_id = jstr(&version, "project_id");
        let entry = ModSyncEntry::from_version(Some(&version), projects.get(&project_id));
        if entry.download_url.is_empty() {
            continue;
        }
        required.mods.push(entry);
        required_count += 1;
    }
    let all = root.all.as_mut().expect("all manifest initialized");
    let mut all_count = 0;
    for project_id in version_order {
        let Some(version) = version_by_project.get(&project_id) else {
            continue;
        };
        if is_server_only(projects.get(&project_id)) {
            continue;
        }
        let entry = ModSyncEntry::from_version(Some(version), projects.get(&project_id));
        if entry.download_url.is_empty() {
            continue;
        }
        all.mods.push(entry);
        all_count += 1;
    }

    let unknown_mods = unknown_mods
        .into_iter()
        .take(MODSYNC_UNKNOWN_MODS_CAP)
        .collect::<Vec<_>>();
    if let Some(required) = &mut root.required {
        required.unknown_mods = Some(unknown_mods.clone());
    }
    if let Some(all) = &mut root.all {
        all.unknown_mods = Some(unknown_mods.clone());
    }
    root.jar_count = Some(scan.jars.len());
    let short = state_hash.chars().take(8).collect::<String>();
    info!(
        jars = scan.jars.len(),
        required = required_count,
        all = all_count,
        unknown = unknown_mods.len(),
        state = %short,
        elapsed_ms = started.elapsed().as_millis(),
        "manifests ready"
    );
    root
}

/// Build both manifests, retaining the Go-style entry point.
pub async fn build_both_manifests(
    env: &ModSyncEnv,
    state_hash: &str,
    client: &dyn ModSyncModrinthClient,
) -> ModSyncCacheRoot {
    let (_, scan) = compute_state_hash(env);
    build_both_manifests_with_client(env, state_hash, scan, client).await
}

/// Required dependencies only; malformed elements are ignored.
pub fn required_dep_ids(version: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(dependencies) = jarr(version, "dependencies") else {
        return out;
    };
    for dependency in dependencies {
        if !dependency.is_object() {
            continue;
        }
        let kind = jstr(dependency, "dependency_type");
        let project_id = jstr(dependency, "project_id");
        if kind.eq_ignore_ascii_case("required") && !project_id.is_empty() {
            out.push(project_id);
        }
    }
    out
}

/// Missing metadata fails open by excluding the project from required roots.
pub fn is_client_required_root(project: Option<&Value>, project_id: &str) -> bool {
    let Some(project) = project else {
        warn!(project = %project_id, "project metadata missing, fail-open root excluded");
        return false;
    };
    let client_side = jstr(project, "client_side");
    !client_side.eq_ignore_ascii_case("optional")
        && !client_side.eq_ignore_ascii_case("unsupported")
}

/// Explicit client_side takes precedence over the legacy environment list.
pub fn is_server_only(project: Option<&Value>) -> bool {
    let Some(project) = project else {
        return false;
    };
    if project
        .get("client_side")
        .is_some_and(|value| !value.is_null())
    {
        return jstr(project, "client_side").eq_ignore_ascii_case("unsupported");
    }
    jarr(project, "environment").is_some_and(|values| {
        values
            .iter()
            .filter_map(Value::as_str)
            .any(|value| value.eq_ignore_ascii_case("server_only"))
    })
}

/// Minimal JSON shape test for the scope constructor.
pub fn empty_scope_manifest_shape(env: &ModSyncEnv) -> Value {
    Value::Object(ModSyncScopeManifest::empty(env).to_map())
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
