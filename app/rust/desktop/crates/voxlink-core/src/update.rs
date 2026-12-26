//! 更新检查与安全替换。
//! 对照 update.go，测试只访问本地服务。

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const UPDATE_GH_OWNER: &str = "AUGUHDAR";
pub const UPDATE_GH_REPO: &str = "VoxLink-app";
pub const UPDATE_GITEE_OWNER: &str = "AUGUHDAR";
pub const UPDATE_GITEE_REPO: &str = "VoxLink-app";
pub const UPDATE_TOTAL_TIMEOUT: Duration = Duration::from_secs(8);
pub const UPDATE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const UPDATE_RESPONSE_LIMIT: u64 = 4 * 1024 * 1024;
pub const UPDATE_COPY_BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub current: String,
    #[serde(default)]
    pub source: String,
    #[serde(default, rename = "assetName")]
    pub asset_name: String,
    #[serde(default, rename = "downloadUrl")]
    pub download_url: String,
    /// 另一个发布源的同一资产下载地址：主源下载失败时自动切换
    #[serde(
        default,
        rename = "fallbackDownloadUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub fallback_download_url: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default, rename = "checkedAt")]
    pub checked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, rename = "sha256", skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
    #[serde(default, rename = "assetSize", skip_serializing_if = "Option::is_none")]
    pub asset_size: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseView {
    pub tag: String,
    pub notes: String,
    pub assets: Vec<ReleaseAsset>,
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformTarget {
    pub os: &'static str,
    pub arch: &'static str,
}

impl PlatformTarget {
    pub fn host() -> Self {
        Self {
            os: if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "linux") {
                "linux"
            } else if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(target_os = "android") {
                "android"
            } else {
                "unknown"
            },
            arch: if cfg!(target_arch = "x86_64") {
                "amd64"
            } else if cfg!(target_arch = "aarch64") {
                "arm64"
            } else if cfg!(target_arch = "x86") {
                "386"
            } else if cfg!(target_arch = "arm") {
                "arm"
            } else {
                "unknown"
            },
        }
    }
    pub fn asset_name(&self) -> String {
        let extension = if self.os == "windows" { ".exe" } else { "" };
        format!("VoxLink-UI-{}-{}{extension}", self.os, self.arch)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Ready,
    Installing,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateState {
    pub info: UpdateInfo,
    pub downloading: bool,
    pub progress: u8,
    pub phase: UpdatePhase,
    pub staged: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct UpdateSnapshot {
    pub info: UpdateInfo,
    pub downloading: bool,
    pub progress: u8,
    pub version: String,
    pub phase: UpdatePhase,
    pub staged: Option<PathBuf>,
}

pub type EventSink = Arc<dyn Fn(&str, Value) + Send + Sync>;
pub type RestartCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
pub struct UpdateConfig {
    pub current_version: String,
    pub target: PlatformTarget,
    pub github_api: String,
    pub gitee_api: String,
    pub total_timeout: Duration,
    pub download_timeout: Duration,
    pub android: bool,
    /// 安卓更新包暂存根目录（默认取 VOXLINK_HOME/update）；测试可注入
    pub android_update_root: Option<PathBuf>,
    pub event_sink: Option<EventSink>,
}

impl std::fmt::Debug for UpdateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateConfig")
            .field("current_version", &self.current_version)
            .field("target", &self.target)
            .finish()
    }
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            current_version: crate::APP_VERSION.to_owned(), target: PlatformTarget::host(),
            github_api: format!("https://api.github.com/repos/{UPDATE_GH_OWNER}/{UPDATE_GH_REPO}/releases/latest"),
            gitee_api: format!("https://gitee.com/api/v5/repos/{UPDATE_GITEE_OWNER}/{UPDATE_GITEE_REPO}/releases/latest"),
            total_timeout: UPDATE_TOTAL_TIMEOUT, download_timeout: UPDATE_DOWNLOAD_TIMEOUT,
            android: cfg!(target_os = "android"), android_update_root: None, event_sink: None,
        }
    }
}

pub struct UpdateManager {
    config: UpdateConfig,
    client: reqwest::Client,
    state: Arc<tokio::sync::Mutex<UpdateState>>,
    checking: Arc<tokio::sync::Mutex<bool>>,
    downloading: Arc<tokio::sync::Mutex<bool>>,
    restart: Arc<tokio::sync::Mutex<Option<RestartCallback>>>,
    installing: Arc<tokio::sync::Mutex<bool>>,
    script_launcher: Option<Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>>,
    executable: Option<PathBuf>,
}

impl std::fmt::Debug for UpdateManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateManager")
            .field("config", &self.config)
            .finish()
    }
}

impl UpdateManager {
    pub fn new(config: UpdateConfig) -> Self {
        Self {
            config,
            client: reqwest::Client::new(),
            state: Arc::default(),
            checking: Arc::default(),
            downloading: Arc::default(),
            restart: Arc::default(),
            installing: Arc::default(),
            script_launcher: None,
            executable: std::env::current_exe().ok(),
        }
    }

    /// 仅供测试注入替换目标；不会自动安装。
    pub fn with_executable(mut self, path: PathBuf) -> Self {
        self.executable = Some(path);
        self
    }

    /// 仅供测试注入脚本启动器，避免测试执行真实更新。
    pub fn with_script_launcher(
        mut self,
        launcher: Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>,
    ) -> Self {
        self.script_launcher = Some(launcher);
        self
    }

    pub async fn set_restart_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.restart.lock().await = Some(callback);
    }

    pub async fn snapshot(&self) -> UpdateSnapshot {
        let state = self.state.lock().await;
        UpdateSnapshot {
            info: state.info.clone(),
            downloading: state.downloading,
            progress: state.progress,
            version: self.config.current_version.clone(),
            phase: state.phase,
            staged: state.staged.clone(),
        }
    }

    pub async fn info(&self) -> UpdateInfo {
        self.state.lock().await.info.clone()
    }

    pub async fn check_update(&self) -> UpdateInfo {
        {
            let mut checking = self.checking.lock().await;
            if *checking {
                return self.info().await;
            }
            *checking = true;
            self.state.lock().await.phase = UpdatePhase::Checking;
        }
        let result = race_latest_views(
            &self.client,
            &self.config.github_api,
            &self.config.gitee_api,
            self.config.total_timeout,
        )
        .await;
        let mut info = UpdateInfo {
            current: self.config.current_version.clone(),
            checked_at: unix_seconds(),
            ..UpdateInfo::default()
        };
        match result {
            Ok((view, secondary)) => {
                info.version = view.tag.clone();
                info.notes = view.notes.clone();
                info.source = view.source.clone();
                info.available = version_newer(&view.tag, &self.config.current_version);
                if let Some(asset) = pick_asset(&view.assets, self.config.target) {
                    info.asset_name = asset.name.clone();
                    info.download_url = asset.url.clone();
                    info.asset_size = (asset.size > 0).then_some(asset.size);
                    if let Some(other) = secondary
                        .as_ref()
                        .filter(|other| parse_semver(&other.tag) == parse_semver(&view.tag))
                    {
                        info.fallback_download_url = other
                            .assets
                            .iter()
                            .find(|candidate| candidate.name == asset.name)
                            .or_else(|| pick_asset(&other.assets, self.config.target))
                            .map(|candidate| candidate.url.clone())
                            .filter(|url| !url.is_empty() && *url != asset.url);
                    }
                    let mut checksum = asset.sha256.clone();
                    if checksum.is_none() {
                        checksum = resolve_manifest_checksum(
                            &self.client,
                            &view,
                            secondary.as_ref(),
                            &asset.name,
                            self.config.total_timeout,
                        )
                        .await;
                    }
                    info.expected_sha256 = checksum;
                    if info.available && info.expected_sha256.is_none() {
                        info.error =
                            Some("发布源未提供 SHA256 校验值（已阻止未校验更新）".to_owned());
                    }
                } else if info.available {
                    info.error = Some(format!(
                        "发布包缺少当前平台资产({}-{})",
                        self.config.target.os, self.config.target.arch
                    ));
                }
            }
            Err(error) => info.error = Some(error),
        }
        {
            let mut state = self.state.lock().await;
            state.phase = if info.error.is_some() {
                UpdatePhase::Failed
            } else {
                UpdatePhase::Idle
            };
            state.info = info.clone();
        }
        *self.checking.lock().await = false;
        info
    }

    /// 返回 BUSY、NO_UPDATE 或 started=true。
    pub async fn start_update_download(&self) -> Result<Value, (String, String)> {
        {
            let mut downloading = self.downloading.lock().await;
            if *downloading {
                return Err(("BUSY".to_owned(), "已有更新正在下载".to_owned()));
            }
            *downloading = true;
        }
        let info = self.info().await;
        if !info.available || info.download_url.is_empty() {
            *self.downloading.lock().await = false;
            return Err(("NO_UPDATE".to_owned(), "当前没有可用的更新".to_owned()));
        }
        {
            let mut state = self.state.lock().await;
            state.downloading = true;
            state.progress = 0;
            state.phase = UpdatePhase::Downloading;
            state.info.error = None;
            state.staged = None;
        }
        let weak = Arc::downgrade(&self.state);
        let weak_downloading = Arc::downgrade(&self.downloading);
        let config = self.config.clone();
        let client = self.client.clone();
        let executable = self.executable.clone();
        let worker_info = info.clone();
        tokio::spawn(async move {
            let result =
                download_verify_stage(&worker_info, &config, &client, executable.as_deref(), &weak)
                    .await;
            let staged_path = result.as_ref().ok().map(|(_, staged)| staged.clone());
            let result = result.map(|_| ());
            let Some(state) = weak.upgrade() else {
                return;
            };
            let Some(downloading) = weak_downloading.upgrade() else {
                return;
            };
            let mut state = state.lock().await;
            match result {
                Ok(_) => {
                    state.progress = 100;
                    state.phase = UpdatePhase::Ready;
                    state.downloading = false;
                    state.staged = staged_path;
                    *downloading.lock().await = false;
                    drop(state);
                    emit(
                        &config,
                        "update:ready",
                        json!({"version": worker_info.version}),
                    );
                }
                Err(code) => {
                    state.downloading = false;
                    state.phase = UpdatePhase::Failed;
                    state.info.error = Some(code.clone());
                    *downloading.lock().await = false;
                    drop(state);
                    emit(&config, "update:failed", json!({"error": code}));
                }
            }
        });
        Ok(json!({"started": true, "version": info.version}))
    }

    /// 仅在用户明确确认后启动已校验更新的替换。
    pub async fn apply_update(&self) -> Result<Value, (String, String)> {
        {
            let mut installing = self.installing.lock().await;
            if *installing {
                return Err(("BUSY".to_owned(), "更新正在安装".to_owned()));
            }
            *installing = true;
        }
        let snapshot = self.snapshot().await;
        if snapshot.phase != UpdatePhase::Ready {
            *self.installing.lock().await = false;
            return Err(("NOT_READY".to_owned(), "更新下载尚未完成".to_owned()));
        }
        let staged = match snapshot.staged {
            Some(path) => path,
            None => {
                *self.installing.lock().await = false;
                return Err((
                    "NOT_READY".to_owned(),
                    "更新包不可用，请重新下载".to_owned(),
                ));
            }
        };
        if self.config.android {
            // 安卓不替换可执行文件，交给系统安装器；包留在 Ready 便于用户取消后重试
            *self.installing.lock().await = false;
            return Ok(json!({
                "android": true,
                "apkPath": staged.to_string_lossy(),
            }));
        }
        let expected = match snapshot
            .info
            .expected_sha256
            .as_deref()
            .and_then(normalize_sha256)
        {
            Some(value) => value.to_owned(),
            None => {
                *self.installing.lock().await = false;
                return Err((
                    "SHA256".to_owned(),
                    "更新校验信息缺失，请重新下载".to_owned(),
                ));
            }
        };
        let current = match self.executable.clone() {
            Some(path) => path,
            None => {
                *self.installing.lock().await = false;
                return Err(("EXE_PATH".to_owned(), "可执行文件路径未知".to_owned()));
            }
        };
        let script = match prepare_verified_update_script(&current, &staged, &expected) {
            Ok(script) => script,
            Err(error) => {
                let failure = error.clone();
                *self.installing.lock().await = false;
                let mut state = self.state.lock().await;
                state.phase = UpdatePhase::Ready;
                state.info.error = Some(error);
                drop(state);
                emit(&self.config, "update:failed", json!({"error": failure}));
                return Err(("PREPARE".to_owned(), failure));
            }
        };
        {
            let mut state = self.state.lock().await;
            state.phase = UpdatePhase::Installing;
            state.info.error = None;
        }
        let script_launcher = self.script_launcher.clone();
        let result = tokio::task::spawn_blocking(move || match script_launcher {
            Some(launcher) => launcher(&script),
            None => launch_update_script(&script),
        })
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => Err("LAUNCH: 启动替换任务失败".to_owned()),
        };
        if let Err(error) = result {
            let failure = error.clone();
            *self.installing.lock().await = false;
            let mut state = self.state.lock().await;
            state.phase = UpdatePhase::Ready;
            state.info.error = Some(error);
            drop(state);
            emit(&self.config, "update:failed", json!({"error": failure}));
            return Err(("LAUNCH".to_owned(), failure));
        }
        let callback = self.restart.lock().await.clone();
        let config = self.config.clone();
        tokio::spawn(async move {
            emit(&config, "update:installing", json!({}));
            // 给替换脚本留出发现进程退出的时间，再退出当前实例。
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Some(callback) = callback {
                callback();
            }
        });
        Ok(json!({"scheduled": true, "version": snapshot.version}))
    }

    /// 生成重启替换计划，不启动也不退出进程。
    pub async fn schedule_replace(&self) -> Result<PathBuf, String> {
        let staged = self.state.lock().await;
        if staged.phase != UpdatePhase::Ready {
            return Err("SCHEDULE: 更新尚未就绪".to_owned());
        }
        let new_path = staged
            .staged
            .clone()
            .ok_or("SCHEDULE: 更新包不可用，请重新下载")?;
        let current = self
            .executable
            .clone()
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or("EXE_PATH: 可执行文件路径未知")?;
        schedule_replace_and_restart(&current, &new_path)
    }
}

fn emit(config: &UpdateConfig, event: &str, data: Value) {
    if let Some(sink) = &config.event_sink {
        sink(event, data);
    }
}

#[derive(Debug)]
pub enum ProbeOutcome {
    Hit(ReleaseView),
    Miss(String),
    Timeout,
}

pub async fn probe_source(
    client: &reqwest::Client,
    url: &str,
    source: &str,
    timeout: Duration,
) -> ProbeOutcome {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static("VoxLink-App"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    match client
        .get(url)
        .headers(headers)
        .timeout(timeout)
        .send()
        .await
    {
        Ok(response) => match parse_release_response(response, source).await {
            Ok(view) => ProbeOutcome::Hit(view),
            Err(error) => ProbeOutcome::Miss(error),
        },
        Err(error) if error.is_timeout() => ProbeOutcome::Timeout,
        Err(error) => ProbeOutcome::Miss(error.to_string()),
    }
}

async fn parse_release_response(
    response: reqwest::Response,
    source: &str,
) -> Result<ReleaseView, String> {
    if response.status() != 200 {
        return Err(format!("status {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    let mut response = response;
    while body.len() as u64 <= UPDATE_RESPONSE_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    if body.len() as u64 > UPDATE_RESPONSE_LIMIT {
        return Err("release 响应过大".to_owned());
    }
    let value: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    release_from_value(&value, source)
}

pub fn release_from_value(value: &Value, source: &str) -> Result<ReleaseView, String> {
    let object = value.as_object().ok_or("release 不是对象")?;
    let tag = object
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if tag.trim().is_empty() {
        return Err("release 缺少 tag".to_owned());
    }
    let notes = object
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let checksum = assets_checksum_map(value);
    let mut assets = Vec::new();
    if let Some(values) = object.get("assets").and_then(Value::as_array) {
        for asset in values {
            let Some(name) = asset.get("name").and_then(Value::as_str) else {
                continue;
            };
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if url.is_empty() {
                continue;
            }
            let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
            let sha256 = direct_sha256(asset).or_else(|| checksum_asset(&checksum, name));
            assets.push(ReleaseAsset {
                name: name.to_owned(),
                url: url.to_owned(),
                size,
                sha256,
            });
        }
    }
    Ok(ReleaseView {
        tag,
        notes,
        assets,
        source: source.to_owned(),
    })
}

fn direct_sha256(asset: &Value) -> Option<String> {
    ["sha256", "digest"].into_iter().find_map(|key| {
        let value = asset.get(key).and_then(Value::as_str)?;
        normalize_sha256(value.strip_prefix("sha256:").unwrap_or(value))
    })
}

fn assets_checksum_map(value: &Value) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(files) = value.get("files").and_then(Value::as_array) {
        for file in files {
            if let Some(name) = file.get("name").and_then(Value::as_str) {
                if is_checksum_manifest_name(name) {
                    if let Some(content) = file.get("content").and_then(Value::as_str) {
                        map.insert(name.to_owned(), content.to_owned());
                    }
                }
            }
        }
    }
    map
}

fn is_checksum_manifest_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".txt")
        && (lower == "sha256sums.txt"
            || lower == "checksums.txt"
            || lower.starts_with("sha256sums-")
            || lower.starts_with("sha256sums_"))
}

fn checksum_asset(map: &BTreeMap<String, String>, name: &str) -> Option<String> {
    map.iter()
        .filter(|(file, _)| is_checksum_manifest_name(file))
        .find_map(|(_, text)| checksum_asset_in_text(text, name))
}

fn checksum_asset_in_text(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let digest = normalize_sha256(fields.next()?)?;
        let file = fields.next()?.trim_start_matches('*');
        (file == name).then_some(digest)
    })
}

pub fn normalize_sha256(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
}

pub fn pick_asset(assets: &[ReleaseAsset], target: PlatformTarget) -> Option<&ReleaseAsset> {
    if target.os == "android" {
        return assets
            .iter()
            .find(|asset| {
                asset.name.starts_with("VoxLink-App-android-v")
                    && asset.name.ends_with(".apk")
                    && !asset.name.contains("TEST")
            })
            .or_else(|| {
                assets.iter().find(|asset| {
                    asset.name.contains("android")
                        && asset.name.ends_with(".apk")
                        && !asset.name.contains("TEST")
                })
            });
    }
    let exact = target.asset_name();
    assets.iter().find(|asset| asset.name == exact).or_else(|| {
        let prefix = format!("VoxLink-UI-{}-{}", target.os, target.arch);
        assets.iter().find(|asset| asset.name.starts_with(&prefix))
    })
}

async fn resolve_manifest_checksum(
    client: &reqwest::Client,
    primary: &ReleaseView,
    secondary: Option<&ReleaseView>,
    asset_name: &str,
    timeout: Duration,
) -> Option<String> {
    for view in std::iter::once(primary).chain(secondary) {
        let Some(manifest) = view
            .assets
            .iter()
            .find(|asset| is_checksum_manifest_name(&asset.name))
        else {
            continue;
        };
        let Ok(response) = client
            .get(&manifest.url)
            .timeout(timeout.min(Duration::from_secs(4)))
            .send()
            .await
        else {
            continue;
        };
        if response.status() != 200 {
            continue;
        }
        let Ok(text) = response.text().await else {
            continue;
        };
        if let Some(digest) = checksum_asset_in_text(&text, asset_name) {
            return Some(digest);
        }
    }
    None
}

/// 与 Go 一样容忍前导 v 与非数字段。
pub fn parse_semver(value: &str) -> [u64; 3] {
    let value = value.trim();
    let value = value.strip_prefix('v').unwrap_or(value);
    let mut output = [0_u64; 3];
    for (index, part) in value.split('.').take(3).enumerate() {
        output[index] = part
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .fold(0_u64, |n, c| {
                n.saturating_mul(10).saturating_add((c as u8 - b'0') as u64)
            });
    }
    output
}

pub fn version_newer(remote: &str, local: &str) -> bool {
    parse_semver(remote) > parse_semver(local)
}

/// 并行探测 GitHub / Gitee：任一源先返回就先可用，给另一源短暂宽限比拼版本，
/// 避免慢源把整个检查拖死；两边都慢时在总超时内返回已拿到的结果。
pub async fn race_latest_views(
    client: &reqwest::Client,
    github_url: &str,
    gitee_url: &str,
    timeout: Duration,
) -> Result<(ReleaseView, Option<ReleaseView>), String> {
    let source_timeout = timeout.min(Duration::from_secs(4));
    let github = probe_source(client, github_url, "github", source_timeout);
    let gitee = probe_source(client, gitee_url, "gitee", source_timeout);
    tokio::pin!(github);
    tokio::pin!(gitee);

    let mut github_done = false;
    let mut gitee_done = false;
    let mut github_view = None;
    let mut gitee_view = None;
    let mut best: Option<ReleaseView> = None;
    let mut last_error: Option<String> = None;
    let mut first_source: Option<&'static str> = None;
    let mut grace_armed = false;

    let grace = tokio::time::sleep(Duration::from_millis(900));
    tokio::pin!(grace);
    let deadline_fut = tokio::time::sleep_until(tokio::time::Instant::now() + timeout);
    tokio::pin!(deadline_fut);

    loop {
        if github_done && gitee_done {
            break;
        }
        tokio::select! {
            outcome = &mut github, if !github_done => {
                github_done = true;
                let view = absorb_probe(outcome, &mut best, &mut last_error);
                if view.is_some() && first_source.is_none() {
                    first_source = Some("github");
                }
                github_view = view;
            }
            outcome = &mut gitee, if !gitee_done => {
                gitee_done = true;
                let view = absorb_probe(outcome, &mut best, &mut last_error);
                if view.is_some() && first_source.is_none() {
                    first_source = Some("gitee");
                }
                gitee_view = view;
            }
            _ = &mut grace, if grace_armed => break,
            _ = &mut deadline_fut => break,
        }
        if best.is_some() && !grace_armed {
            grace_armed = true;
        }
    }

    let choose_gitee = match (&github_view, &gitee_view) {
        (Some(github), Some(gitee)) => {
            version_newer(&gitee.tag, &github.tag)
                || (parse_semver(&gitee.tag) == parse_semver(&github.tag)
                    && first_source == Some("gitee"))
        }
        (None, Some(_)) => true,
        _ => false,
    };
    match (github_view, gitee_view) {
        (Some(github), Some(gitee)) if choose_gitee => Ok((gitee, Some(github))),
        (Some(github), Some(gitee)) => Ok((github, Some(gitee))),
        (Some(github), None) => Ok((github, None)),
        (None, Some(gitee)) => Ok((gitee, None)),
        (None, None) => Err(last_error.unwrap_or_else(|| "无可用的发布源".to_owned())),
    }
}

fn absorb_probe(
    outcome: ProbeOutcome,
    best: &mut Option<ReleaseView>,
    last_error: &mut Option<String>,
) -> Option<ReleaseView> {
    match outcome {
        ProbeOutcome::Hit(view) => {
            if best
                .as_ref()
                .is_none_or(|current: &ReleaseView| version_newer(&view.tag, &current.tag))
            {
                *best = Some(view.clone());
            }
            Some(view)
        }
        ProbeOutcome::Miss(error) => {
            *last_error = Some(error);
            None
        }
        ProbeOutcome::Timeout => {
            *last_error = Some("发布源请求超时".to_owned());
            None
        }
    }
}

pub async fn race_latest(
    client: &reqwest::Client,
    github_url: &str,
    gitee_url: &str,
    timeout: Duration,
) -> Result<ReleaseView, String> {
    race_latest_views(client, github_url, gitee_url, timeout)
        .await
        .map(|(view, _)| view)
}

async fn download_verify_stage(
    info: &UpdateInfo,
    config: &UpdateConfig,
    client: &reqwest::Client,
    executable: Option<&Path>,
    state: &std::sync::Weak<tokio::sync::Mutex<UpdateState>>,
) -> Result<(PathBuf, PathBuf), String> {
    let expected = info
        .expected_sha256
        .as_deref()
        .and_then(normalize_sha256)
        .ok_or("SHA256: 发布元数据缺少有效校验值")?;
    let current = executable
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf);
    if !config.android && current.is_none() {
        return Err("EXE_PATH: 可执行文件路径未知".to_owned());
    }
    let mut urls: Vec<&str> = Vec::new();
    for url in [
        Some(info.download_url.as_str()),
        info.fallback_download_url.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !url.is_empty() && !urls.contains(&url) {
            urls.push(url);
        }
    }
    if urls.is_empty() {
        return Err("DOWNLOAD: 更新地址为空".to_owned());
    }
    let temp_dir = unique_temp_dir("voxlink-upd-")?;
    let mut downloaded = temp_dir.join("update.download");
    let mut verified = false;
    let mut last_error = String::new();
    for (index, url) in urls.iter().enumerate() {
        let candidate = temp_dir.join(format!("update-{index}.download"));
        match download_file(url, &candidate, info.asset_size, config, client, state).await {
            Ok(()) => match sha256_file(&candidate) {
                Ok(actual) if actual == expected => {
                    downloaded = candidate;
                    verified = true;
                    break;
                }
                Ok(_) => {
                    last_error = "SHA256: 更新资产校验失败".to_owned();
                }
                Err(error) => {
                    last_error = format!("SHA256: {error}");
                }
            },
            Err(error) => {
                last_error = format!("DOWNLOAD: {error}");
            }
        }
    }
    if !verified {
        let _ = fs::remove_dir_all(&temp_dir);
        return Err(if last_error.is_empty() {
            "SHA256: 更新资产校验失败".to_owned()
        } else {
            last_error
        });
    }
    if config.android {
        let root = config
            .android_update_root
            .clone()
            .or_else(|| {
                std::env::var_os("VOXLINK_HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| std::env::temp_dir().join("voxlink"));
        let update_dir = root.join("update");
        fs::create_dir_all(&update_dir).map_err(|error| format!("STAGE: {error}"))?;
        let name = sanitize_update_filename(&info.asset_name);
        let staged = update_dir.join(name);
        if staged.exists() {
            let _ = fs::remove_file(&staged);
        }
        copy_file(&downloaded, &staged).map_err(|error| format!("STAGE: {error}"))?;
        let _ = fs::remove_dir_all(&temp_dir);
        return Ok((PathBuf::new(), staged));
    }
    let current = current.ok_or("EXE_PATH: 可执行文件路径未知")?;
    let staged = PathBuf::from(format!("{}.new", current.to_string_lossy()));
    copy_file(&downloaded, &staged).map_err(|error| format!("STAGE: {error}"))?;
    let _ = fs::remove_dir_all(&temp_dir);
    Ok((current, staged))
}

fn sanitize_update_filename(asset_name: &str) -> String {
    let cleaned: String = asset_name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .collect();
    let lowered = cleaned.to_ascii_lowercase();
    if lowered.ends_with(".apk") && cleaned.len() > 4 {
        cleaned
    } else {
        "VoxLink-update.apk".to_owned()
    }
}

async fn download_file(
    url: &str,
    destination: &Path,
    expected_size: Option<u64>,
    config: &UpdateConfig,
    client: &reqwest::Client,
    state: &std::sync::Weak<tokio::sync::Mutex<UpdateState>>,
) -> Result<(), String> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static("VoxLink-App"));
    let mut response = client
        .get(url)
        .headers(headers)
        .timeout(config.download_timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() != 200 {
        return Err(format!("status {}", response.status().as_u16()));
    }
    let total = response.content_length().or(expected_size);
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let mut written = 0_u64;
    let mut progress = 0_u8;
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        output.write_all(&chunk).map_err(|e| e.to_string())?;
        written += chunk.len() as u64;
        if let Some(total) = total.filter(|total| *total > 0) {
            let next = (written.saturating_mul(100) / total).min(100) as u8;
            if next != progress {
                progress = next;
                if let Some(state) = state.upgrade() {
                    state.lock().await.progress = next;
                    emit(config, "update:progress", json!({"progress": next}));
                }
            }
        }
    }
    output.flush().map_err(|e| e.to_string())?;
    output.sync_all().map_err(|e| e.to_string())?;
    if let Some(total) = total {
        if written != total {
            return Err(format!("下载不完整 {written}/{total}"));
        }
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; UPDATE_COPY_BUFFER];
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hex::encode(hash.finalize()))
}

pub fn copy_file(source: &Path, destination: &Path) -> io::Result<()> {
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(destination)?;
    io::copy(&mut input, &mut output)?;
    output.flush()?;
    output.sync_all()
}

fn unique_temp_dir(prefix: &str) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let path = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::new_v4()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("TEMP_DIR: {error}")),
        }
    }
    Err("TEMP_DIR: 无法创建临时目录".to_owned())
}

/// 先重新校验用户确认时磁盘上的更新包，再生成带回滚保护的替换脚本。
pub fn prepare_verified_update_script(
    current: &Path,
    staged: &Path,
    expected_sha256: &str,
) -> Result<PathBuf, String> {
    let expected = normalize_sha256(expected_sha256).ok_or("SHA256: 更新校验值无效")?;
    let actual = sha256_file(staged).map_err(|error| format!("SHA256: 读取更新包失败: {error}"))?;
    if actual != expected {
        return Err("SHA256: 更新包已被修改，请重新下载".to_owned());
    }
    schedule_replace_and_restart(current, staged)
}

/// 安卓没有「替换自身可执行文件再重启」的能力（APK 由系统安装器管理），
/// 这里给同签名的桩：调用明确失败，让上层把错误透给界面。桌面三平台见下面的实现。
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub fn launch_update_script(_script: &Path) -> Result<(), String> {
    Err("LAUNCH: 当前平台不支持自动替换".to_owned())
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub fn launch_update_script(script: &Path) -> Result<(), String> {
    let script = script
        .canonicalize()
        .map_err(|error| format!("LAUNCH: {error}"))?;
    let parent = script.parent().ok_or("LAUNCH: 缺少脚本目录")?;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/D", "/C", "start", "", "/B", "cmd", "/D", "/C"])
            .arg(&script)
            .current_dir(parent)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("LAUNCH: {error}"))
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn setsid() -> i32;
        }
        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg(&script)
            .current_dir(parent)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // pre_exec 是 unsafe fn（子进程 fork 前的钩子）：闭包里只调 setsid，
        // 让更新脚本脱离当前会话，父进程退出后继续跑。
        unsafe {
            command.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
        command
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("LAUNCH: {error}"))
    }
}

/// 仅生成替换计划，不启动或退出。
pub fn schedule_replace_and_restart(current: &Path, staged: &Path) -> Result<PathBuf, String> {
    if !current.is_file() {
        return Err("SCHEDULE: 当前可执行文件不存在".to_owned());
    }
    if !staged.is_file() {
        return Err("SCHEDULE: 更新包不存在，请重新下载".to_owned());
    }
    let parent = current.parent().ok_or("SCHEDULE: 缺少可执行文件目录")?;
    if cfg!(target_os = "windows") {
        let script = parent.join("voxlink-update.cmd");
        let current = cmd_quote(current);
        let staged = cmd_quote(staged);
        let rollback = format!(
            ":rollback\r\ncopy /y \"{0}.bak\" \"{0}\" >nul 2>nul\r\ndel /f /q \"{0}.new\" >nul 2>nul\r\n:failed\r\necho VoxLink update failed. The original executable was restored if possible. > \"{0}.update-error\"\r\n",
            current
        );
        let content = format!("@echo off\r\nchcp 65001 >nul\r\n:wait\r\ntimeout /t 1 /nobreak >nul\r\ntasklist /FI \"PID eq {0}\" 2>nul | find \"{0}\" >nul && goto wait\r\ncopy /y \"{1}\" \"{1}.bak\" >nul\r\nif errorlevel 1 goto failed\r\nmove /y \"{2}\" \"{1}\"\r\nif errorlevel 1 goto rollback\r\nstart \"\" \"{1}\"\r\nif errorlevel 1 goto rollback\r\ndel /f /q \"{1}.bak\" >nul 2>nul\r\ndel \"%~f0\"\r\nexit /b 0\r\n{3}", std::process::id(), current, staged, rollback);
        fs::write(&script, content).map_err(|e| format!("SCHEDULE: {e}"))?;
        Ok(script)
    } else {
        let script = parent.join("voxlink-update.sh");
        let current = shell_quote(current);
        let staged = shell_quote(staged);
        let backup = format!("{}.bak", current.trim_matches('\''));
        let error_file = format!("{}.update-error", current.trim_matches('\''));
        let backup = shell_quote(Path::new(&backup));
        let error_file = shell_quote(Path::new(&error_file));
        let content = format!("#!/bin/sh\nwhile kill -0 {} 2>/dev/null; do sleep 1; done\ncp -p {staged} {backup} || {{ echo failed > {error_file}; exit 1; }}\nmv -f {staged} {current} || {{ cp -p {backup} {current}; echo failed > {error_file}; exit 1; }}\n{current} &\nif [ $? -ne 0 ]; then cp -p {backup} {current}; rm -f {staged}; echo failed > {error_file}; exit 1; fi\nrm -f {backup}\nrm -f {error_file}\nrm -f \"$0\"\n", std::process::id());
        fs::write(&script, content).map_err(|e| format!("SCHEDULE: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("SCHEDULE: {e}"))?;
        }
        Ok(script)
    }
}

fn cmd_quote(path: &Path) -> String {
    path.to_string_lossy().replace(['"', '%', '!'], "")
}
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests;
