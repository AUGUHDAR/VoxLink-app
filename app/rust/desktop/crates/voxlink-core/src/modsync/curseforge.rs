use serde_json::Value;
use std::collections::HashMap;

use crate::modsync::entry::{jarr, jnum64, jstr, ModSyncEntry};
use crate::modsync::modrinth::{client, encode, headers};

pub const CF_MIRROR: &str = "https://mod.mcimirror.top/curseforge/v1";
pub const CF_MIRROR_PREFIX_URL: &str = "https://mod.mcimirror.top";
pub const CF_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

pub async fn cf_search(
    query: &str,
    game_version: &str,
    mod_loader_type: i64,
) -> Result<Vec<Value>, String> {
    cf_search_with(query, game_version, mod_loader_type, CF_MIRROR).await
}

async fn cf_search_with(
    query: &str,
    game_version: &str,
    mod_loader_type: i64,
    base_url: &str,
) -> Result<Vec<Value>, String> {
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut url = format!(
        "{base_url}/mods/search?gameId=432&classId=6&sortField=2&sortOrder=desc&pageSize=8"
    );
    if mod_loader_type > 0 {
        url.push_str(&format!("&modLoaderType={mod_loader_type}"));
    }
    if !game_version.trim().is_empty() {
        url.push_str(&format!("&gameVersion={}", encode(game_version)));
    }
    url.push_str(&format!("&searchFilter={}", encode(query)));
    let data = cf_get(&url).await?;
    let Ok(object) = serde_json::from_str::<Value>(&data) else {
        return Ok(Vec::new());
    };
    Ok(jarr(&object, "data").cloned().unwrap_or_default())
}

pub async fn cf_search_by_loader(
    query: &str,
    game_version: &str,
    loader: &str,
) -> Result<Vec<Value>, String> {
    cf_search(query, game_version, cf_loader_type(loader)).await
}

pub async fn cf_file_detail(mod_id: i64, file_id: i64) -> Result<Option<Value>, String> {
    let data = cf_get(&format!("{CF_MIRROR}/mods/{mod_id}/files/{file_id}")).await?;
    Ok(cf_data_object(&data))
}

pub async fn cf_mod_detail(mod_id: i64) -> Result<Option<Value>, String> {
    let data = cf_get(&format!("{CF_MIRROR}/mods/{mod_id}")).await?;
    Ok(cf_data_object(&data))
}

#[derive(Debug, Clone)]
pub struct CurseForgeClient {
    pub base_url: String,
}

impl Default for CurseForgeClient {
    fn default() -> Self {
        Self {
            base_url: CF_MIRROR.to_owned(),
        }
    }
}

impl CurseForgeClient {
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
        }
    }

    pub async fn search(
        &self,
        query: &str,
        game_version: &str,
        mod_loader_type: i64,
    ) -> Result<Vec<Value>, String> {
        cf_search_with(query, game_version, mod_loader_type, &self.base_url).await
    }

    pub async fn search_by_loader(
        &self,
        query: &str,
        game_version: &str,
        loader: &str,
    ) -> Result<Vec<Value>, String> {
        self.search(query, game_version, cf_loader_type(loader))
            .await
    }

    pub async fn file_detail(&self, mod_id: i64, file_id: i64) -> Result<Option<Value>, String> {
        let data = cf_get(&format!("{}/mods/{mod_id}/files/{file_id}", self.base_url)).await?;
        Ok(cf_data_object(&data))
    }

    pub async fn mod_detail(&self, mod_id: i64) -> Result<Option<Value>, String> {
        let data = cf_get(&format!("{}/mods/{mod_id}", self.base_url)).await?;
        Ok(cf_data_object(&data))
    }
}

pub fn cf_cdn_url(file_id: i64, file_name: &str) -> String {
    format!(
        "https://edge.forgecdn.net/files/{}/{}/{}",
        file_id / 1000,
        file_id % 1000,
        file_name
    )
}

pub fn cf_pick_file_index<'a>(
    mod_object: Option<&'a Value>,
    game_version: &str,
    loader: &str,
) -> Option<&'a Value> {
    let indexes = jarr(mod_object?, "latestFilesIndexes")?;
    let loader_type = cf_loader_type(loader);
    let mut best = None;
    let mut best_rank = 99;
    for index in indexes {
        if !index.is_object() || jstr(index, "gameVersion") != game_version {
            continue;
        }
        let mod_loader = jstr(index, "modLoader");
        if loader_type > 0
            && is_all_digits(&mod_loader)
            && mod_loader.parse::<i64>().unwrap_or(-1) != loader_type
        {
            continue;
        }
        let release = jstr(index, "releaseType").parse::<i64>().unwrap_or(3);
        if release < best_rank {
            best_rank = release;
            best = Some(index);
        }
    }
    best
}

pub fn cf_loader_type(loader: &str) -> i64 {
    match loader.to_ascii_lowercase().as_str() {
        "forge" => 1,
        "fabric" => 4,
        "neoforge" => 6,
        _ => 0,
    }
}

async fn cf_get(raw_url: &str) -> Result<String, String> {
    let response = client()
        .get(raw_url)
        .timeout(CF_TIMEOUT)
        .headers(headers())
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let code = response.status().as_u16();
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len().saturating_add(chunk.len()) > 2 * 1024 * 1024 {
            return Err("CF mirror response exceeds 2 MiB".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    let data = String::from_utf8(bytes).map_err(|error| error.to_string())?;
    if !(200..300).contains(&code) {
        return Err(format!("CF mirror HTTP {code}"));
    }
    Ok(data)
}

fn cf_data_object(data: &str) -> Option<Value> {
    let object = serde_json::from_str::<Value>(data).ok()?;
    object
        .get("data")
        .filter(|value| value.is_object())
        .cloned()
}

fn is_all_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub fn cf_fill_hash(entry: &mut ModSyncEntry, file: &Value) {
    let Some(hashes) = jarr(file, "hashes") else {
        return;
    };
    for hash in hashes {
        if jstr(hash, "algo") == "1" {
            entry.sha1 = jstr(hash, "value");
            entry.sha512.clear();
            return;
        }
    }
}

pub fn cf_dep_ids_of(file: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(dependencies) = jarr(file, "dependencies") else {
        return out;
    };
    for dependency in dependencies {
        if jstr(dependency, "relationType") != "3" {
            continue;
        }
        let mod_id = jnum64(dependency, "modId");
        let file_id = jnum64(dependency, "fileId");
        if mod_id > 0 && file_id > 0 {
            out.push(format!("{mod_id}:{file_id}"));
        }
    }
    out
}

pub fn cf_icon_url(mod_object: &Value) -> String {
    let Some(logo) = mod_object.get("logo").filter(|value| value.is_object()) else {
        return String::new();
    };
    let thumbnail = jstr(logo, "thumbnailUrl");
    if thumbnail.is_empty() {
        jstr(logo, "url")
    } else {
        thumbnail
    }
}

pub fn cf_file_id(index: &Value) -> Option<i64> {
    jstr(index, "fileId").parse::<i64>().ok()
}

pub fn cf_mod_id(mod_object: &Value) -> Option<i64> {
    jstr(mod_object, "id").parse::<i64>().ok()
}

pub fn cf_map_from_ids(file_id: i64, file_name: &str, file_length: i64) -> HashMap<String, Value> {
    HashMap::from([
        ("fileId".into(), Value::from(file_id)),
        ("fileName".into(), Value::from(file_name)),
        ("fileLength".into(), Value::from(file_length)),
    ])
}

#[cfg(test)]
#[path = "curseforge_tests.rs"]
mod tests;
