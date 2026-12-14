use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use crate::modsync::curseforge::{
    cf_cdn_url, cf_dep_ids_of, cf_file_id, cf_fill_hash, cf_icon_url, cf_mod_id,
    cf_pick_file_index, CurseForgeClient,
};
use crate::modsync::entry::{
    guess_title_from_file_name, jarr, jhashes, jnum64, jstr, modrinth_primary_file, ModSyncEntry,
};
use crate::modsync::modrinth::{modrinth_api_urls, ModrinthClient};

pub const MODSYNC_BUCKET_NOT_FOUND: u8 = 0;
pub const MODSYNC_BUCKET_INCOMPATIBLE: u8 = 1;
pub const MODSYNC_BUCKET_DOWNLOADABLE: u8 = 2;
pub const MODSYNC_RESOLVE_POOL_SIZE: usize = 6;
pub const MODSYNC_MAX_PER_MINUTE: usize = 240;
pub const MODSYNC_RESOLVE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
pub const MODSYNC_MAX_NET_FAILURES: usize = 16;
pub const MODSYNC_MAX_DEP_ADD: usize = 24;
pub const MODSYNC_MAX_RESOLVE_DEP_DEPTH: usize = 2;

#[derive(Debug, Clone)]
pub struct ModSyncEnv {
    pub loader: String,
    pub game_version: String,
    pub mods_dir: String,
    pub modrinth_api_urls: Vec<String>,
    pub curseforge_base_url: String,
}

impl Default for ModSyncEnv {
    fn default() -> Self {
        Self {
            loader: String::new(),
            game_version: String::new(),
            mods_dir: String::new(),
            modrinth_api_urls: modrinth_api_urls(""),
            curseforge_base_url: crate::modsync::curseforge::CF_MIRROR.to_owned(),
        }
    }
}

impl ModSyncEnv {
    pub fn new(loader: impl Into<String>, game_version: impl Into<String>) -> Self {
        Self {
            loader: loader.into(),
            game_version: game_version.into(),
            ..Self::default()
        }
    }

    pub fn with_mods_dir(mut self, mods_dir: impl Into<String>) -> Self {
        self.mods_dir = mods_dir.into();
        self
    }

    pub fn with_modrinth_api_urls(mut self, urls: Vec<String>) -> Self {
        self.modrinth_api_urls = urls;
        self
    }

    pub fn with_curseforge_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.curseforge_base_url = base_url.into();
        self
    }

    fn modrinth(&self) -> ModrinthClient {
        ModrinthClient::with_api_urls(self.modrinth_api_urls.clone())
    }

    fn curseforge(&self) -> CurseForgeClient {
        CurseForgeClient::with_base_url(self.curseforge_base_url.clone())
    }
}

/// 解析结果，内部依赖字段不进入清单 DTO。
#[derive(Debug, Clone)]
pub struct ResolvedMod {
    pub entry: ModSyncEntry,
    pub bucket: u8,
    pub found_on: String,
    pub dep_project_ids: Vec<String>,
    pub cf_dep_ids: Vec<String>,
}

impl ResolvedMod {
    fn mr(entry: ModSyncEntry, dep_project_ids: Vec<String>, cf_dep_ids: Vec<String>) -> Self {
        let found_on = if entry.download_url.is_empty() {
            "mr"
        } else {
            "cf"
        };
        let bucket = bucket_of_entry(&entry, found_on);
        Self {
            entry,
            bucket,
            found_on: found_on.into(),
            dep_project_ids,
            cf_dep_ids,
        }
    }

    fn cf(entry: ModSyncEntry, cf_dep_ids: Vec<String>) -> Self {
        let bucket = bucket_of_entry(&entry, "cf");
        Self {
            entry,
            bucket,
            found_on: "cf".into(),
            dep_project_ids: Vec::new(),
            cf_dep_ids,
        }
    }
}

#[derive(Debug, Default)]
pub struct ResolveOutcome {
    pub resolved: Vec<ResolvedMod>,
    pub dependencies: Vec<ResolvedMod>,
    pub network_failures: usize,
}

#[derive(Debug, Default)]
struct ResolveContext {
    seen: HashSet<String>,
    norms: HashSet<String>,
    added: usize,
    net_failures: usize,
    dependencies: Vec<ResolvedMod>,
}

impl ResolveContext {
    fn new(known_downloadable: &[ModSyncEntry], entries: &[ModSyncEntry]) -> Self {
        let mut context = Self::default();
        for entry in known_downloadable.iter().chain(entries) {
            mark_seen(&mut context, entry);
        }
        context
    }
}

struct RateGuard {
    state: Mutex<(std::time::Instant, usize)>,
}

impl Default for RateGuard {
    fn default() -> Self {
        Self {
            state: Mutex::new((std::time::Instant::now(), 0)),
        }
    }
}

impl RateGuard {
    fn wait(&self) {
        loop {
            let delay = {
                let mut state = self.state.lock().unwrap();
                if state.0.elapsed() >= MODSYNC_RESOLVE_WINDOW {
                    *state = (std::time::Instant::now(), 0);
                }
                if state.1 < MODSYNC_MAX_PER_MINUTE {
                    state.1 += 1;
                    return;
                }
                MODSYNC_RESOLVE_WINDOW
                    .saturating_sub(state.0.elapsed())
                    .min(std::time::Duration::from_millis(200))
            };
            std::thread::sleep(delay.max(std::time::Duration::from_millis(1)));
        }
    }
}

fn guard() -> &'static RateGuard {
    static GUARD: OnceLock<RateGuard> = OnceLock::new();
    GUARD.get_or_init(RateGuard::default)
}

/// 解析手动及不兼容条目，网络失败整批复试一次。
pub async fn resolve_with_known(
    entries: &[ModSyncEntry],
    known_downloadable: &[ModSyncEntry],
    env: ModSyncEnv,
) -> Result<ResolveOutcome, String> {
    let mut context = ResolveContext::new(known_downloadable, entries);
    let mut resolved = Vec::new();
    let mut failed = Vec::new();
    let mut failure_count = 0;
    for entry in entries {
        match query(entry, &env).await {
            Ok(Some(hit)) => {
                if hit.bucket == MODSYNC_BUCKET_DOWNLOADABLE {
                    process_deps(&hit, &mut context, &env, 1).await;
                }
                resolved.push(hit);
            }
            Ok(None) => {}
            Err(_) => {
                failure_count += 1;
                failed.push(entry);
            }
        }
    }
    if failure_count < MODSYNC_MAX_NET_FAILURES && !failed.is_empty() {
        for entry in failed {
            match query(entry, &env).await {
                Ok(Some(hit)) => {
                    if hit.bucket == MODSYNC_BUCKET_DOWNLOADABLE {
                        process_deps(&hit, &mut context, &env, 1).await;
                    }
                    resolved.push(hit);
                }
                Ok(None) => {}
                Err(_) => failure_count += 1,
            }
        }
    }
    context.net_failures = failure_count;
    Ok(ResolveOutcome {
        resolved,
        dependencies: context.dependencies,
        network_failures: context.net_failures,
    })
}

pub async fn resolve_entries(
    entries: &[ModSyncEntry],
    env: ModSyncEnv,
) -> Result<Vec<ResolvedMod>, String> {
    Ok(resolve_with_known(entries, &[], env).await?.resolved)
}

async fn query(entry: &ModSyncEntry, env: &ModSyncEnv) -> Result<Option<ResolvedMod>, String> {
    let mut project_id = entry.project_id.clone();
    let meta = if !project_id.is_empty() {
        if !entry.title.trim().is_empty() && !entry.icon_url.trim().is_empty() {
            Some(meta_from(entry))
        } else {
            guard().wait();
            env.modrinth().project(&project_id).await?
        }
    } else {
        let query = query_for(entry);
        let mut hit = search_modrinth(&query, true, env).await?;
        if hit.is_none() {
            hit = search_modrinth(&query, false, env).await?;
        }
        if hit.is_none() {
            let raw = strip_jar(&entry.file_name);
            if !raw.trim().is_empty() && !raw.eq_ignore_ascii_case(&query) {
                hit = search_modrinth(raw, false, env).await?;
            }
        }
        if let Some(value) = hit.as_ref() {
            project_id = jstr(value, "project_id");
        }
        hit
    };

    let Some(meta) = meta.filter(|_| !project_id.is_empty()) else {
        return cf_lookup(entry, env).await;
    };

    guard().wait();
    let version = env
        .modrinth()
        .latest_version_for(&project_id, &env.game_version, &env.loader)
        .await?;
    let mut out = ModSyncEntry::new();
    out.project_id = project_id;
    out.slug = jstr(&meta, "slug");
    out.title = jstr(&meta, "title");
    out.icon_url = jstr(&meta, "icon_url");
    out.version_number = entry.version_number.clone();
    let mut dep_project_ids = Vec::new();
    if let Some(version) = version {
        out.version_number = jstr(&version, "version_number");
        out.loaders = string_list(&version, "loaders");
        out.game_versions = string_list(&version, "game_versions");
        if let Some(file) = modrinth_primary_file(&version) {
            apply_modrinth_file(&mut out, file);
        }
        dep_project_ids = required_project_ids(&version);
    }
    let mut cf_dep_ids = Vec::new();
    if out.file_name.is_empty() {
        let title = out.title.clone();
        cf_dep_ids = try_cf_file(&mut out, &title, &entry.file_name, env).await?;
        if out.file_name.is_empty() {
            out.file_name = entry.file_name.clone();
            out.size = entry.size;
        }
    }
    Ok(Some(ResolvedMod::mr(out, dep_project_ids, cf_dep_ids)))
}

async fn search_modrinth(
    query: &str,
    with_version: bool,
    env: &ModSyncEnv,
) -> Result<Option<Value>, String> {
    guard().wait();
    let hits = env
        .modrinth()
        .search(
            query,
            &env.loader,
            if with_version { &env.game_version } else { "" },
        )
        .await?;
    Ok(pick_candidate(&hits, query, "title").cloned())
}

async fn cf_lookup(entry: &ModSyncEntry, env: &ModSyncEnv) -> Result<Option<ResolvedMod>, String> {
    let query = query_for(entry);
    guard().wait();
    let hits = env
        .curseforge()
        .search_by_loader(&query, &env.game_version, &env.loader)
        .await?;
    let mut picked = pick_candidate(&hits, &query, "name").cloned();
    if picked.is_none() {
        let raw = strip_jar(&entry.file_name);
        guard().wait();
        let hits = env.curseforge().search(raw, "", 0).await?;
        picked = pick_candidate(&hits, raw, "name").cloned();
    }
    let Some(picked) = picked else {
        return Ok(None);
    };
    let mut out = ModSyncEntry::new();
    out.title = jstr(&picked, "name");
    out.slug = jstr(&picked, "slug");
    out.icon_url = cf_icon_url(&picked);
    out.file_name = entry.file_name.clone();
    if out.title.is_empty() && out.icon_url.is_empty() {
        return Ok(None);
    }
    if out.title.is_empty() {
        out.title = guess_title_from_file_name(&out.file_name)
    }
    let title = out.title.clone();
    let cf_dep_ids = try_cf_file(&mut out, &title, &entry.file_name, env).await?;
    Ok(Some(ResolvedMod::cf(out, cf_dep_ids)))
}

async fn try_cf_file(
    out: &mut ModSyncEntry,
    query_name: &str,
    file_name_hint: &str,
    env: &ModSyncEnv,
) -> Result<Vec<String>, String> {
    let mut variants = Vec::new();
    let mut seen = HashSet::new();
    for value in [
        query_name.to_owned(),
        guess_title_from_file_name(file_name_hint),
        strip_jar(file_name_hint).to_owned(),
    ] {
        if !value.trim().is_empty() && seen.insert(value.clone()) {
            variants.push(value)
        }
    }
    if variants.is_empty() {
        return Ok(Vec::new());
    }
    let mut picked = None;
    for variant in variants {
        guard().wait();
        let hits = env
            .curseforge()
            .search_by_loader(&variant, &env.game_version, &env.loader)
            .await?;
        if let Some(value) = pick_candidate(&hits, &variant, "name") {
            picked = Some(value.clone());
            break;
        }
    }
    let Some(picked) = picked else {
        return Ok(Vec::new());
    };
    let Some(index) = cf_pick_file_index(Some(&picked), &env.game_version, &env.loader) else {
        return Ok(Vec::new());
    };
    let (Some(file_id), Some(mod_id)) = (cf_file_id(index), cf_mod_id(&picked)) else {
        return Ok(Vec::new());
    };
    guard().wait();
    let Some(file) = env.curseforge().file_detail(mod_id, file_id).await? else {
        return Ok(Vec::new());
    };
    if jstr(&file, "downloadUrl").is_empty() {
        return Ok(Vec::new());
    }
    out.download_url = jstr(&file, "downloadUrl");
    out.file_name = jstr(&file, "fileName");
    out.size = jnum64(&file, "fileLength");
    cf_fill_hash(out, &file);
    Ok(cf_dep_ids_of(&file))
}

fn apply_modrinth_file(out: &mut ModSyncEntry, file: &Value) {
    out.file_name = jstr(file, "filename");
    out.download_url = jstr(file, "url");
    out.size = jnum64(file, "size");
    (out.sha1, out.sha512) = jhashes(file);
}

async fn resolve_mr_dep(project_id: &str, env: &ModSyncEnv) -> Result<Option<ResolvedMod>, String> {
    guard().wait();
    let Some(meta) = env.modrinth().project(project_id).await? else {
        return Ok(None);
    };
    guard().wait();
    let version = env
        .modrinth()
        .latest_version_for(project_id, &env.game_version, &env.loader)
        .await?;
    let dep_project_ids = version
        .as_ref()
        .map(required_project_ids)
        .unwrap_or_default();
    let mut out = ModSyncEntry::from_meta_and_version(Some(&meta), version.as_ref());
    out.project_id = project_id.to_owned();
    let mut cf_dep_ids = Vec::new();
    if out.download_url.is_empty() {
        let title = out.title.clone();
        let file_name = out.file_name.clone();
        cf_dep_ids = try_cf_file(&mut out, &title, &file_name, env).await?;
    }
    Ok(Some(ResolvedMod::mr(out, dep_project_ids, cf_dep_ids)))
}

async fn resolve_cf_dep(
    mod_id: i64,
    file_id: i64,
    env: &ModSyncEnv,
) -> Result<Option<ResolvedMod>, String> {
    guard().wait();
    let Some(file) = env.curseforge().file_detail(mod_id, file_id).await? else {
        return Ok(None);
    };
    let file_name = jstr(&file, "fileName");
    if file_name.is_empty() {
        return Ok(None);
    }
    let mut out = ModSyncEntry::new();
    out.file_name = file_name.clone();
    out.download_url = jstr(&file, "downloadUrl");
    if out.download_url.is_empty() {
        out.download_url = cf_cdn_url(file_id, &file_name)
    }
    out.size = jnum64(&file, "fileLength");
    cf_fill_hash(&mut out, &file);
    guard().wait();
    if let Some(mod_object) = env.curseforge().mod_detail(mod_id).await? {
        out.title = jstr(&mod_object, "name");
        out.slug = jstr(&mod_object, "slug");
        out.icon_url = cf_icon_url(&mod_object);
    }
    if out.title.is_empty() {
        out.title = jstr(&file, "displayName")
    }
    if out.title.is_empty() {
        out.title = guess_title_from_file_name(&out.file_name)
    }
    let cf_dep_ids = cf_dep_ids_of(&file);
    Ok(Some(ResolvedMod::cf(out, cf_dep_ids)))
}

async fn process_deps(
    hit: &ResolvedMod,
    context: &mut ResolveContext,
    env: &ModSyncEnv,
    depth: usize,
) {
    if depth > MODSYNC_MAX_RESOLVE_DEP_DEPTH || context.added >= MODSYNC_MAX_DEP_ADD {
        return;
    }
    for project_id in &hit.dep_project_ids {
        if context.added >= MODSYNC_MAX_DEP_ADD {
            return;
        }
        if !context.seen.insert(format!("mr:{project_id}")) {
            continue;
        }
        let Ok(Some(dep)) = resolve_mr_dep(project_id, env).await else {
            continue;
        };
        if dep.entry.download_url.is_empty() || is_covered(&dep.entry, context, env) {
            continue;
        }
        mark_seen(context, &dep.entry);
        context.added += 1;
        context.dependencies.push(dep.clone());
        Box::pin(process_deps(&dep, context, env, depth + 1)).await;
    }
    for id in &hit.cf_dep_ids {
        if context.added >= MODSYNC_MAX_DEP_ADD {
            return;
        }
        let Some((mod_id, file_id)) = id.split_once(':') else {
            continue;
        };
        let (Ok(mod_id), Ok(file_id)) = (mod_id.parse::<i64>(), file_id.parse::<i64>()) else {
            continue;
        };
        let Ok(Some(dep)) = resolve_cf_dep(mod_id, file_id, env).await else {
            continue;
        };
        if dep.entry.download_url.is_empty() || is_covered(&dep.entry, context, env) {
            continue;
        }
        mark_seen(context, &dep.entry);
        context.added += 1;
        context.dependencies.push(dep.clone());
        Box::pin(process_deps(&dep, context, env, depth + 1)).await;
    }
}

fn is_covered(entry: &ModSyncEntry, context: &ResolveContext, env: &ModSyncEnv) -> bool {
    let normalized = normalize_file_name(&entry.file_name);
    if !normalized.is_empty() && context.norms.contains(&normalized) {
        return true;
    }
    if env.mods_dir.is_empty() {
        return false;
    }
    for jar in crate::modsync::ModSyncJarScan::list_jars(&env.mods_dir) {
        let path = std::path::Path::new(&jar);
        if !normalized.is_empty()
            && normalize_file_name(
                path.file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default(),
            ) == normalized
        {
            return true;
        }
        if !entry.sha1.is_empty()
            && crate::modsync::sha1_file(path).is_ok_and(|hash| hash == entry.sha1)
        {
            return true;
        }
    }
    false
}

fn mark_seen(context: &mut ResolveContext, entry: &ModSyncEntry) {
    if !entry.project_id.is_empty() {
        context.seen.insert(format!("mr:{}", entry.project_id));
    }
    let normalized = normalize_file_name(&entry.file_name);
    if !normalized.is_empty() {
        context.norms.insert(normalized);
    }
}

/// 只升级原条目的展示元数据。
pub fn apply_meta(original: &mut ModSyncEntry, resolved: &ModSyncEntry) {
    for (target, value) in [
        (&mut original.title, &resolved.title),
        (&mut original.icon_url, &resolved.icon_url),
        (&mut original.slug, &resolved.slug),
    ] {
        if !value.is_empty() {
            *target = value.clone()
        }
    }
    if original.project_id.is_empty() {
        original.project_id = resolved.project_id.clone()
    }
}

pub fn bucket_of(entry: &ModSyncEntry, found_on: &str) -> u8 {
    bucket_of_entry(entry, found_on)
}

fn bucket_of_entry(entry: &ModSyncEntry, found_on: &str) -> u8 {
    if !entry.download_url.is_empty() {
        MODSYNC_BUCKET_DOWNLOADABLE
    } else if found_on == "cf" {
        MODSYNC_BUCKET_NOT_FOUND
    } else {
        MODSYNC_BUCKET_INCOMPATIBLE
    }
}

pub fn pick_candidate<'a>(hits: &'a [Value], query: &str, title_field: &str) -> Option<&'a Value> {
    if hits.is_empty() {
        return None;
    }
    let want = query.to_lowercase().replace(' ', "-");
    let mut first = None;
    for hit in hits {
        if !hit.is_object() {
            continue;
        }
        if jstr(hit, "slug") == want {
            return Some(hit);
        }
        if first.is_none() && accept_match(query, &jstr(hit, title_field), &jstr(hit, "slug")) {
            first = Some(hit)
        }
    }
    first
}

pub fn accept_match(query: &str, title: &str, slug: &str) -> bool {
    match_one(query, title, 3) || match_one(query, slug, 4)
}

fn match_one(query: &str, candidate: &str, min_candidate: usize) -> bool {
    let query = norm_match(query);
    let candidate = norm_match(candidate);
    if query.is_empty() || candidate.is_empty() {
        return false;
    }
    (query.len() >= 3 && candidate.contains(&query))
        || (candidate.len() >= min_candidate && query.contains(&candidate))
}

fn norm_match(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|value| value.is_ascii_alphanumeric())
        .collect()
}

pub fn normalize_file_name(file_name: &str) -> String {
    static STOP_WORDS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let stop_words = STOP_WORDS.get_or_init(|| {
        HashSet::from([
            "fabric", "forge", "neoforge", "quilt", "fml", "mc", "all", "for", "the", "with",
        ])
    });
    static NON_LETTER: OnceLock<Regex> = OnceLock::new();
    let regex = NON_LETTER.get_or_init(|| Regex::new(r"[^a-z]+").unwrap());
    let mut value = file_name.to_lowercase();
    if value.ends_with(".jar") {
        value.truncate(value.len() - 4)
    }
    regex
        .split(&value)
        .filter(|token| !token.is_empty() && !stop_words.contains(token))
        .collect()
}

pub fn required_project_ids(version: &Value) -> Vec<String> {
    let Some(dependencies) = jarr(version, "dependencies") else {
        return Vec::new();
    };
    dependencies
        .iter()
        .filter(|dependency| jstr(dependency, "dependency_type").eq_ignore_ascii_case("required"))
        .map(|dependency| jstr(dependency, "project_id"))
        .filter(|id| !id.is_empty())
        .collect()
}

fn query_for(entry: &ModSyncEntry) -> String {
    let query = guess_title_from_file_name(&entry.file_name);
    if query.is_empty() {
        strip_jar(&entry.file_name).to_owned()
    } else {
        query
    }
}

fn strip_jar(file_name: &str) -> &str {
    match file_name.to_lowercase().rfind(".jar") {
        Some(index) if index > 0 => &file_name[..index],
        _ => file_name,
    }
}

fn string_list(object: &Value, key: &str) -> Vec<String> {
    jarr(object, key)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn meta_from(entry: &ModSyncEntry) -> Value {
    serde_json::json!({"slug":entry.slug,"title":entry.title,"icon_url":entry.icon_url})
}

pub fn key_of(entry: &ModSyncEntry) -> String {
    if entry.project_id.is_empty() {
        format!("file:{}", entry.file_name)
    } else {
        format!("id:{}", entry.project_id)
    }
}

pub fn session_key(entries: &[ModSyncEntry]) -> String {
    let mut keys: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            if !entry.project_id.is_empty() {
                Some(format!("mr:{}", entry.project_id))
            } else {
                let normalized = normalize_file_name(&entry.file_name);
                (!normalized.is_empty()).then(|| format!("f:{normalized}"))
            }
        })
        .collect();
    keys.sort();
    keys.join("|")
}

#[cfg(test)]
#[path = "resolver_tests.rs"]
mod tests;
