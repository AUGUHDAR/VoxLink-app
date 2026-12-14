//! ModSync 迁移、双源解析与清单同步。

mod curseforge;
mod download;
mod download_source;
mod entry;
mod env;
mod facade;
mod guest;
mod hasher;
mod jarmeta;
mod manifest;
mod modrinth;
mod resolver;
mod segmented;
mod turn_mods;

#[cfg(test)]
mod entry_tests;
#[cfg(test)]
mod hasher_tests;
#[cfg(test)]
mod segmented_tests;
#[cfg(test)]
mod test_support;

pub use curseforge::{
    cf_file_detail, cf_mod_detail, cf_search, cf_search_by_loader, CurseForgeClient,
};
pub use download::{
    DownloadCache, DownloadContext, DownloadError, MODSYNC_DOWNLOAD_EVENT, MODSYNC_PROGRESS_EVENT,
};
pub use entry::{
    guess_title_from_file_name, jarr, jbool, jhashes, jnum64, jobj, jstr, jstr_list,
    modrinth_primary_file, ModSyncEntry,
};
pub use env::{
    detect_default_instance_with, infer_from_mods_dir, infer_from_version_json,
    modsync_cache_file_for_dir, ModSyncEnv as ModSyncLocalEnv, ModSyncEnvState, ModSyncInstance,
    ModSyncProbeContext, ModSyncSettings, MODSYNC_DEFAULT_LOADER, MODSYNC_PROTOCOL_VERSION,
};
pub use facade::{
    ModSyncManifestPublisher, ModSyncService, ModSyncSettingsInput, ModSyncSettingsView,
};
pub use guest::{
    clean_text, is_voxlink_code, normalize_file_name, normalize_room_code, normalize_scope,
    ApiManifestTransport, ManifestTransport, ModSyncDiffResult, ModSyncFetchResult,
    ModSyncGateRequest, ModSyncGateResponse, ModSyncGuestEnv, ModSyncGuestService,
    ModSyncRetryTimings, MODSYNC_FETCH_BYPASSED, MODSYNC_FETCH_EMPTY, MODSYNC_FETCH_MANIFEST,
    MODSYNC_FETCH_NOT_CONFIGURED, MODSYNC_FETCH_NOT_READY, MODSYNC_FETCH_UNSUPPORTED,
    MODSYNC_GATE_DISABLED, MODSYNC_RESOLVED_EVENT, MODSYNC_RESOLVE_EVENT,
};
pub use hasher::{
    hash_file, sha1_file, sha1_of_bytes, sha512_file, ModSyncJarScan, TempDir, MODSYNC_HASH_BUF,
    MODSYNC_MAX_JARS,
};
pub use manifest::{
    ApiModrinthClient, ModSyncCacheRoot, ModSyncManifestCache, ModSyncModrinthClient,
    ModSyncScopeManifest,
};
pub use modrinth::{
    modrinth_api_urls, modrinth_ensure_safe_file_name, modrinth_escape, modrinth_is_server_only,
    modrinth_latest_version_for, modrinth_mirror_download_url, modrinth_project,
    modrinth_projects_by_ids, modrinth_search, modrinth_versions_from_sha1, modsync_safe_file_name,
    ModrinthClient, ModrinthPermanentError, MODRINTH_API, MODRINTH_MIRROR_API,
    MODRINTH_MIRROR_TIMEOUT, MODRINTH_TIMEOUT,
};
pub use turn_mods::{
    download_url_if_cached, find_local_jar_by_sha1, mark_node_dead, pick_base_url,
    probe as turn_mods_probe, serve_fetch_request, upload as turn_mods_upload,
    upload_unknown_mods as turn_upload_unknown_mods,
    valid_room_code as turn_valid_room_code, worth_uploading as turn_worth_uploading,
    MAX_FILE_BYTES as TURN_MODS_MAX_FILE_BYTES,
};
pub use resolver::{
    accept_match, apply_meta, bucket_of, key_of,
    normalize_file_name as resolver_normalize_file_name, pick_candidate, required_project_ids,
    resolve_entries, resolve_with_known, session_key, ModSyncEnv, ResolveOutcome, ResolvedMod,
    MODSYNC_BUCKET_DOWNLOADABLE, MODSYNC_BUCKET_INCOMPATIBLE, MODSYNC_BUCKET_NOT_FOUND,
    MODSYNC_MAX_DEP_ADD, MODSYNC_MAX_NET_FAILURES, MODSYNC_MAX_PER_MINUTE,
    MODSYNC_MAX_RESOLVE_DEP_DEPTH, MODSYNC_RESOLVE_POOL_SIZE, MODSYNC_RESOLVE_WINDOW,
};
