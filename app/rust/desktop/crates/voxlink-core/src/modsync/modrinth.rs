use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE, USER_AGENT};
use reqwest::Client;
use serde_json::Value;
use std::error::Error as StdError;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use crate::modsync::entry::{jarr, jbool, jhashes, jnum64, jobj, jstr, modrinth_primary_file};

pub const MODRINTH_API: &str = "https://api.modrinth.com/v2";
pub const MODRINTH_MIRROR_API: &str = "https://mod.mcimirror.top/modrinth/v2";
pub const MODRINTH_MIRROR_PREFIX: &str = "https://mod.mcimirror.top";
pub const MODRINTH_MIRROR_TIMEOUT: Duration = Duration::from_secs(4);
pub const MODRINTH_TIMEOUT: Duration = Duration::from_secs(20);
pub const MODRINTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const MODRINTH_CHUNK: usize = 64;
/// 分块并发度：镜像/官方各自独立连接，4 路足以跑满带宽且不触发限流。
pub const MODRINTH_CHUNK_CONCURRENCY: usize = 4;
pub const MODRINTH_MAX_ATTEMPTS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModrinthPermanentError {
    pub message: String,
}

impl fmt::Display for ModrinthPermanentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for ModrinthPermanentError {}

#[derive(Debug)]
enum RequestError {
    Permanent(ModrinthPermanentError),
    Network(String),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permanent(error) => error.fmt(f),
            Self::Network(message) => f.write_str(message),
        }
    }
}

impl StdError for RequestError {}

pub(crate) fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(MODRINTH_CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
            .expect("build Modrinth HTTP client")
    })
}

fn user_agent() -> String {
    format!("VoxLink/{} (modsync)", env!("CARGO_PKG_VERSION"))
}

pub(crate) fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_str(&user_agent()).unwrap());
    headers
}

#[derive(Debug, Clone)]
pub struct ModrinthClient {
    pub api_urls: Vec<String>,
}

impl Default for ModrinthClient {
    fn default() -> Self {
        Self {
            api_urls: vec![MODRINTH_MIRROR_API.to_owned(), MODRINTH_API.to_owned()],
        }
    }
}

impl ModrinthClient {
    pub fn with_api_urls(urls: Vec<String>) -> Self {
        Self { api_urls: urls }
    }

    pub async fn search(
        &self,
        query: &str,
        loader: &str,
        game_version: &str,
    ) -> Result<Vec<Value>, String> {
        let facets = format!(
            "[[\"project_type:mod\"],[\"categories:{}\"]{}]",
            modrinth_escape(loader),
            if game_version.trim().is_empty() {
                String::new()
            } else {
                format!(",[\"versions:{}\"]", modrinth_escape(game_version))
            }
        );
        let path = format!(
            "/search?query={}&facets={}&limit=5",
            encode(query),
            encode(&facets)
        );
        let Some(object) = self.get_json_object(&path, false).await? else {
            return Ok(Vec::new());
        };
        Ok(jarr(&object, "hits").cloned().unwrap_or_default())
    }

    pub async fn project(&self, id_or_slug: &str) -> Result<Option<Value>, String> {
        self.get_json_object(&format!("/project/{}", encode(id_or_slug)), true)
            .await
    }

    pub async fn latest_version_for(
        &self,
        project_id: &str,
        game_version: &str,
        loader: &str,
    ) -> Result<Option<Value>, String> {
        let versions = encode(&format!("[\"{}\"]", modrinth_escape(game_version)));
        let loaders = encode(&format!("[\"{}\"]", modrinth_escape(loader)));
        let path = format!(
            "/project/{}/version?game_versions={versions}&loaders={loaders}",
            encode(project_id)
        );
        let Some(values) = self.get_json_array(&path).await? else {
            return Ok(None);
        };
        Ok(values.into_iter().find(|value| value.is_object()))
    }

    /// 批量 sha1 反查版本。分块并发（最多 CHUNK_CONCURRENCY 路），
    /// 单块失败只损失该块，不作废整批。
    pub async fn versions_from_sha1(
        &self,
        sha1_list: &[String],
    ) -> std::collections::HashMap<String, Value> {
        use futures_util::stream::{self, StreamExt};

        let chunks: Vec<Vec<String>> = sha1_list
            .chunks(MODRINTH_CHUNK)
            .map(<[String]>::to_vec)
            .collect();
        let results = stream::iter(chunks)
            .map(|chunk| async move {
                let body = serde_json::json!({"hashes":chunk,"algorithm":"sha1"}).to_string();
                match self.post_json("/version_files", &body).await {
                    Ok(Some(object)) => object
                        .as_object()
                        .map(|map| {
                            map.iter()
                                .filter(|(_, v)| v.is_object())
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                }
            })
            .buffer_unordered(MODRINTH_CHUNK_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        results.into_iter().flatten().collect()
    }

    /// 批量项目元数据。分块并发，单块失败降级（元数据缺失由调用方 fail-open）。
    pub async fn projects_by_ids(
        &self,
        ids: &[String],
    ) -> std::collections::HashMap<String, Value> {
        use futures_util::stream::{self, StreamExt};

        let chunks: Vec<Vec<String>> = ids.chunks(MODRINTH_CHUNK).map(<[String]>::to_vec).collect();
        let results = stream::iter(chunks)
            .map(|chunk| async move {
                let query = serde_json::to_string(&chunk).unwrap_or_default();
                match self
                    .get_json_array(&format!("/projects?ids={}", encode(&query)))
                    .await
                {
                    Ok(Some(values)) => values
                        .into_iter()
                        .filter_map(|value| {
                            let id = jstr(&value, "id");
                            if id.is_empty() {
                                None
                            } else {
                                Some((id, value))
                            }
                        })
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                }
            })
            .buffer_unordered(MODRINTH_CHUNK_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        results.into_iter().flatten().collect()
    }

    async fn post_json(&self, path: &str, body: &str) -> Result<Option<Value>, String> {
        let (code, data) = self
            .send_any(path, "Modrinth POST", Method::Post, Some(body))
            .await
            .map_err(|error| error.to_string())?;
        if !(200..300).contains(&code) {
            return Err(format!("Modrinth POST failed: HTTP {code}"));
        }
        Ok(serde_json::from_str(&data).ok().filter(Value::is_object))
    }

    async fn get_json_array(&self, path: &str) -> Result<Option<Vec<Value>>, String> {
        let (code, data) = self
            .send_any(path, "Modrinth GET", Method::Get, None)
            .await
            .map_err(|error| error.to_string())?;
        if !(200..300).contains(&code) {
            return Err(format!("Modrinth GET failed: HTTP {code}"));
        }
        Ok(serde_json::from_str::<Value>(&data)
            .ok()
            .and_then(|value| value.as_array().cloned()))
    }

    async fn get_json_object(
        &self,
        path: &str,
        null_on_404: bool,
    ) -> Result<Option<Value>, String> {
        match self.send_any(path, "Modrinth GET", Method::Get, None).await {
            Ok((code, data)) => {
                if !(200..300).contains(&code) {
                    return Err(format!("Modrinth GET failed: HTTP {code}"));
                }
                Ok(serde_json::from_str(&data).ok().filter(Value::is_object))
            }
            Err(RequestError::Permanent(error))
                if null_on_404 && error.message.ends_with(" 404") =>
            {
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    async fn send_any(
        &self,
        path: &str,
        label: &str,
        method: Method,
        body: Option<&str>,
    ) -> Result<(u16, String), RequestError> {
        let mut last_error = None;
        for (index, base) in self.api_urls.iter().enumerate() {
            let last = index + 1 == self.api_urls.len();
            let url = format!("{}{path}", base.trim_end_matches('/'));
            let timeout = if url.starts_with(MODRINTH_MIRROR_PREFIX) {
                MODRINTH_MIRROR_TIMEOUT
            } else {
                MODRINTH_TIMEOUT
            };
            let mut request = client()
                .request(method.into(), &url)
                .timeout(timeout)
                .headers(headers());
            if matches!(method, Method::Post) {
                request = request
                    .header(CONTENT_TYPE, "application/json")
                    .body(body.unwrap_or_default().to_owned());
            }
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(RequestError::Network(error.to_string()));
                    if last {
                        return Err(last_error.unwrap());
                    }
                    continue;
                }
            };
            let status = response.status();
            let code = status.as_u16();
            let retry_after = parse_retry_after(
                response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok()),
            );
            let mut data = String::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|error| RequestError::Network(error.to_string()))?
            {
                if data.len().saturating_add(chunk.len()) > 2 * 1024 * 1024 {
                    return Err(RequestError::Network(format!(
                        "{label} response exceeds 2 MiB"
                    )));
                }
                data.push_str(
                    std::str::from_utf8(&chunk)
                        .map_err(|error| RequestError::Network(error.to_string()))?,
                );
            }
            if code == 429 {
                if !last {
                    tokio::time::sleep(Duration::from_secs(retry_after.min(3))).await;
                    continue;
                }
                return Err(RequestError::Network(format!(
                    "{label} HTTP 429 (exhausted)"
                )));
            }
            if (400..500).contains(&code) {
                if last {
                    return Err(RequestError::Permanent(ModrinthPermanentError {
                        message: format!("{label} HTTP {code}"),
                    }));
                }
                continue;
            }
            if (500..600).contains(&code) {
                if last {
                    return Err(RequestError::Network(format!("{label} HTTP {code}")));
                }
                continue;
            }
            return Ok((code, data));
        }
        Err(last_error
            .unwrap_or_else(|| RequestError::Network(format!("{label}: no endpoint answered"))))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Method {
    Get,
    Post,
}

impl From<Method> for reqwest::Method {
    fn from(method: Method) -> Self {
        match method {
            Method::Get => Self::GET,
            Method::Post => Self::POST,
        }
    }
}

pub async fn modrinth_search(
    query: &str,
    loader: &str,
    game_version: &str,
) -> Result<Vec<Value>, String> {
    ModrinthClient::default()
        .search(query, loader, game_version)
        .await
}

pub async fn modrinth_project(id_or_slug: &str) -> Result<Option<Value>, String> {
    ModrinthClient::default().project(id_or_slug).await
}

pub async fn modrinth_latest_version_for(
    project_id: &str,
    game_version: &str,
    loader: &str,
) -> Result<Option<Value>, String> {
    ModrinthClient::default()
        .latest_version_for(project_id, game_version, loader)
        .await
}

pub async fn modrinth_versions_from_sha1(
    sha1_list: &[String],
) -> std::collections::HashMap<String, Value> {
    ModrinthClient::default()
        .versions_from_sha1(sha1_list)
        .await
}

pub async fn modrinth_projects_by_ids(ids: &[String]) -> std::collections::HashMap<String, Value> {
    ModrinthClient::default().projects_by_ids(ids).await
}

pub fn modrinth_api_urls(path_and_query: &str) -> Vec<String> {
    vec![
        format!("{MODRINTH_MIRROR_API}{path_and_query}"),
        format!("{MODRINTH_API}{path_and_query}"),
    ]
}

pub fn modrinth_is_server_only(project: Option<&Value>) -> bool {
    let Some(project) = project else {
        return false;
    };
    if project
        .get("client_side")
        .is_some_and(|value| !value.is_null())
    {
        return jstr(project, "client_side").eq_ignore_ascii_case("unsupported");
    }
    jarr(project, "environment")
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|value| value.eq_ignore_ascii_case("server_only"))
}

pub fn modrinth_distinct_project_ids(versions: &[Value]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for version in versions {
        let id = jstr(version, "project_id");
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

pub fn parse_retry_after(value: Option<&str>) -> u64 {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(3)
}

pub fn modrinth_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn modrinth_mirror_download_url(raw_url: &str) -> String {
    if let Some(path) = raw_url.strip_prefix("https://cdn.modrinth.com/") {
        return format!("{MODRINTH_MIRROR_PREFIX}/{path}");
    }
    let Ok(url) = reqwest::Url::parse(raw_url) else {
        return raw_url.to_owned();
    };
    let host = url.host_str().unwrap_or_default();
    let mirror = host == "edge.forgecdn.net"
        || host == "mediafilez.forgecdn.net"
        || host == "media.forgecdn.net"
        || host.ends_with("-service.overwolf.wtf");
    if !mirror {
        return raw_url.to_owned();
    }
    let mut out = format!("{MODRINTH_MIRROR_PREFIX}{}", url.path());
    if let Some(query) = url.query() {
        out.push('?');
        out.push_str(query);
    }
    out
}

pub fn modrinth_ensure_safe_file_name(file_name: &str) -> Result<(), String> {
    if file_name.trim().is_empty() {
        return Err("unsafe fileName: empty".to_owned());
    }
    if file_name.contains("..")
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains(':')
    {
        return Err(format!("unsafe fileName: {file_name}"));
    }
    if file_name
        .chars()
        .any(|value| value < '\u{20}' || value == '\u{7f}')
    {
        return Err(format!("unsafe fileName (control char): {file_name}"));
    }
    Ok(())
}

pub fn modsync_safe_file_name(file_name: &str, mods_dir: &std::path::Path) -> bool {
    if modrinth_ensure_safe_file_name(file_name).is_err() {
        return false;
    }
    let Ok(root) = mods_dir.canonicalize() else {
        return false;
    };
    let target = root.join(file_name);
    target.parent() == Some(root.as_path())
        && target.file_name().and_then(|value| value.to_str()) == Some(file_name)
}

pub fn primary_file(version: &Value) -> Option<&Value> {
    modrinth_primary_file(version)
}

pub fn file_hashes(file: &Value) -> (String, String) {
    jhashes(file)
}

pub fn file_size(file: &Value) -> i64 {
    jnum64(file, "size")
}

pub fn file_name(file: &Value) -> String {
    jstr(file, "filename")
}

pub fn file_url(file: &Value) -> String {
    jstr(file, "url")
}

pub fn file_primary(file: &Value) -> bool {
    jbool(file, "primary")
}

pub fn file_object(value: &Value) -> Option<&Value> {
    jobj(value, "data")
}

pub(crate) fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
#[path = "modrinth_tests.rs"]
mod tests;
