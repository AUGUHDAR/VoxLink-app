use crate::api::APIError;
use crate::modsync::download::response_success;
use crate::modsync::env::{ModSyncEnv, ModSyncEnvState, ModSyncInstance, ModSyncSettings};
use crate::modsync::manifest::{
    compute_state_hash, ApiModrinthClient, ModSyncManifestCache, ModSyncModrinthClient,
};
use crate::modsync::{ModSyncEntry, ModSyncGateRequest, ModSyncGuestEnv, ModSyncGuestService};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::broadcast;
use tokio::task::JoinSet;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncSettingsView {
    pub configured: bool,
    pub instances: Vec<ModSyncInstance>,
    pub active_instance: String,
    pub join_required_mods_check: bool,
    pub host_mod_sync_publish: bool,
    pub mods_dir: String,
    pub loader: String,
    pub mc_version: String,
    pub cache_file: String,
}

#[derive(Debug, Clone)]
pub struct ModSyncService {
    inner: Arc<ModSyncServiceInner>,
}

pub type ModSyncManifestPublisher =
    Arc<dyn Fn(ModSyncEnv, crate::modsync::manifest::ModSyncCacheRoot) + Send + Sync>;

pub struct ModSyncServiceInner {
    state: RwLock<ModSyncEnvState>,
    cache: Mutex<Option<ModSyncManifestCache>>,
    guest: RwLock<Arc<ModSyncGuestService>>,
    events: broadcast::Sender<Value>,
    host_tasks: Mutex<JoinSet<()>>,
    base_url: String,
    modrinth: Arc<dyn ModSyncModrinthClient>,
    publisher: RwLock<Option<ModSyncManifestPublisher>>,
    download_cancelled: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for ModSyncServiceInner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModSyncServiceInner")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModSyncSettingsInput {
    #[serde(default)]
    pub instances: Vec<ModSyncInstance>,
    #[serde(default)]
    pub active_instance: String,
    pub join_required_mods_check: Option<bool>,
    pub host_mod_sync_publish: Option<bool>,
}

impl ModSyncSettingsInput {
    fn into_settings(self, current: &ModSyncSettings) -> ModSyncSettings {
        let mut defaults = current.clone();
        defaults.instances.clear();
        defaults.active_instance.clear();
        defaults.apply_input(self)
    }

    pub fn from_json(value: Value) -> Result<Self, APIError> {
        serde_json::from_value(value)
            .map_err(|error| APIError::new("INVALID_PARAMS", format!("ModSync 设置无效: {error}")))
    }
}

impl From<ModSyncSettingsView> for ModSyncSettingsInput {
    fn from(view: ModSyncSettingsView) -> Self {
        Self {
            instances: view.instances,
            active_instance: view.active_instance,
            join_required_mods_check: Some(view.join_required_mods_check),
            host_mod_sync_publish: Some(view.host_mod_sync_publish),
        }
    }
}

impl ModSyncSettings {
    fn apply_input(mut self, input: ModSyncSettingsInput) -> Self {
        self.instances = input.instances;
        self.active_instance = input.active_instance;
        if let Some(value) = input.join_required_mods_check {
            self.join_required_mods = value;
        }
        if let Some(value) = input.host_mod_sync_publish {
            self.host_mod_sync_publish = value;
        }
        self
    }
}

impl ModSyncService {
    pub fn new(home: impl Into<PathBuf>, base_url: impl Into<String>) -> Result<Self, APIError> {
        Self::with_modrinth(home, base_url, Arc::new(ApiModrinthClient))
    }

    pub fn with_modrinth(
        home: impl Into<PathBuf>,
        base_url: impl Into<String>,
        modrinth: Arc<dyn ModSyncModrinthClient>,
    ) -> Result<Self, APIError> {
        let mut state = ModSyncEnvState::new(home);
        state
            .load()
            .map_err(|error| APIError::new("IO", format!("加载 ModSync 设置失败: {error}")))?;
        let base_url = base_url.into();
        let events = broadcast::channel(1024).0;
        let guest = Arc::new(build_guest(&state, &base_url, events.clone()));
        Ok(Self {
            inner: Arc::new(ModSyncServiceInner {
                state: RwLock::new(state),
                cache: Mutex::new(Some(ModSyncManifestCache::default())),
                guest: RwLock::new(guest),
                events,
                host_tasks: Mutex::new(JoinSet::new()),
                base_url,
                modrinth,
                publisher: RwLock::new(None),
                download_cancelled: std::sync::atomic::AtomicBool::new(false),
            }),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.inner.events.subscribe()
    }

    pub fn events(&self) -> broadcast::Sender<Value> {
        self.inner.events.clone()
    }

    pub fn capabilities(&self, base: &[String]) -> Vec<String> {
        self.inner
            .state
            .read()
            .map(|state| state.capabilities(base))
            .unwrap_or_else(|_| base.to_vec())
    }

    /// 当前生效的 ModSync 环境（mods 目录 / loader / 游戏版本）。
    /// 房主响应 P2P 补模索要时要用 mods_dir 去扫本地 jar。
    pub fn env(&self) -> ModSyncEnv {
        self.inner
            .state
            .read()
            .map(|state| state.env())
            .unwrap_or_default()
    }

    pub fn set_manifest_publisher(&self, publisher: ModSyncManifestPublisher) {
        match self.inner.publisher.write() {
            Ok(mut current) => *current = Some(publisher),
            Err(error) => tracing::error!(%error, "设置 ModSync 发布器失败"),
        }
    }

    pub fn clear_manifest_publisher(&self) {
        if let Ok(mut publisher) = self.inner.publisher.write() {
            *publisher = None;
        }
    }

    pub async fn ensure_host_manifest(
        &self,
        scope: impl AsRef<str>,
    ) -> Result<crate::modsync::manifest::ModSyncScopeManifest, APIError> {
        let env = self.host_env()?;
        let root = self.ensure_cache(&env).await?;
        let scope = crate::modsync::manifest::normalize_scope(scope.as_ref());
        root.scope_manifest(scope)
            .cloned()
            .ok_or_else(|| APIError::new("INTERNAL", format!("缺少 {scope} 清单")))
    }

    async fn publish_host_manifests(
        &self,
        env: &ModSyncEnv,
        root: &crate::modsync::manifest::ModSyncCacheRoot,
    ) {
        if !self
            .inner
            .state
            .read()
            .map(|state| state.settings().host_mod_sync_publish)
            .unwrap_or(false)
        {
            return;
        }
        let publisher = self
            .inner
            .publisher
            .read()
            .ok()
            .and_then(|publisher| publisher.clone());
        if let Some(publisher) = publisher {
            publisher(env.clone(), root.clone());
        }
    }

    fn host_env(&self) -> Result<ModSyncEnv, APIError> {
        let env = self.guest_env();
        if !env.configured() {
            return Err(APIError::new(
                "NOT_CONFIGURED",
                "尚未配置 MC 实例的 mods 目录",
            ));
        }
        Ok(env)
    }

    pub async fn get_settings(&self) -> Result<Value, APIError> {
        let (settings, env) = {
            let state = self.inner.state.read().map_err(lock_error)?;
            (state.settings().clone(), resolved_env(&state))
        };
        Ok(response_success(settings_value(settings_view(
            &settings, &env,
        ))))
    }

    pub async fn save_settings(&self, settings: ModSyncSettingsInput) -> Result<Value, APIError> {
        let (view, guest) = {
            let mut state = self.inner.state.write().map_err(lock_error)?;
            let next = settings.into_settings(state.settings());
            state.apply_settings_view(next);
            let env = resolved_env(&state);
            state
                .save()
                .map_err(|error| APIError::new("IO", format!("保存 ModSync 设置失败: {error}")))?;
            let guest = build_guest(&state, &self.inner.base_url, self.inner.events.clone());
            let view = settings_view(state.settings(), &env);
            (view, guest)
        };
        replace_guest(&self.inner.guest, guest);
        let _ = self.cache()?;
        Ok(response_success(settings_value(view)))
    }

    pub async fn infer_instance_from_dir(&self, dir: impl AsRef<str>) -> Result<Value, APIError> {
        let dir = dir.as_ref().trim();
        if dir.is_empty() {
            return Ok(response_success(
                json!({"loader": "", "gameVersion": "", "modsDir": ""}),
            ));
        }
        let Some((loader, game_version, mods_dir)) =
            crate::modsync::env::infer_instance_from_path(dir)
        else {
            return Ok(response_success(
                json!({"loader": "", "gameVersion": "", "modsDir": ""}),
            ));
        };
        Ok(response_success(json!({
            "loader": loader,
            "gameVersion": game_version,
            "modsDir": mods_dir
        })))
    }

    pub async fn gate(&self, request: ModSyncGateRequest) -> Result<Value, APIError> {
        let guest = self.inner.guest.read().map_err(lock_error)?.clone();
        guest.gate(&request).await
    }

    pub async fn bypass(&self, room_code: impl AsRef<str>) -> Result<Value, APIError> {
        Ok(self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .bypass(room_code.as_ref()))
    }

    pub async fn clear_gate(&self, room_code: impl AsRef<str>) -> Result<Value, APIError> {
        Ok(self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .clear_gate(room_code.as_ref()))
    }

    pub async fn mark_skipped(&self, keys: Vec<String>) -> Result<Value, APIError> {
        Ok(self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .mark_skipped(keys))
    }

    pub async fn take_pending_note(&self) -> Result<Value, APIError> {
        Ok(self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .take_pending_note())
    }

    pub async fn start_download(&self, entries: Vec<ModSyncEntry>) -> Result<Value, APIError> {
        self.inner
            .download_cancelled
            .store(false, std::sync::atomic::Ordering::Release);
        self.inner
            .guest
            .read()
            .map_err(lock_error)?
            .start_download(entries)
    }

    pub async fn cancel_download(&self) -> Result<Value, APIError> {
        self.inner
            .download_cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .cancel_download())
    }

    pub async fn download_state(&self) -> Result<Value, APIError> {
        let mut state = self
            .inner
            .guest
            .read()
            .map_err(lock_error)?
            .download_state();
        if let Some(data) = state.get_mut("data").and_then(Value::as_object_mut) {
            if data.get("running").and_then(Value::as_bool) == Some(false) {
                data.insert(
                    "abort".to_owned(),
                    Value::Bool(
                        self.inner
                            .download_cancelled
                            .load(std::sync::atomic::Ordering::Acquire),
                    ),
                );
            }
        }
        Ok(state)
    }

    pub async fn reap_download_tasks(&self) {
        let guest = self
            .inner
            .guest
            .read()
            .map_err(lock_error)
            .map(|guest| guest.clone());
        if let Ok(guest) = guest {
            guest.reap_download_tasks().await;
        }
    }

    pub async fn host_status(&self) -> Result<Value, APIError> {
        let env = self.guest_env();
        if !env.configured() {
            return Ok(response_success(json!({
                "configured": false,
                "loader": env.loader,
                "mcVersion": env.game_version
            })));
        }
        let mut output = json!({
            "configured": true,
            "loader": env.loader,
            "mcVersion": env.game_version,
            "modsDir": env.mods_dir,
            "cacheFile": env.cache_file,
            "publishOn": self.inner.state.read().map_err(lock_error)?.settings().host_mod_sync_publish,
            "joinCheckOn": self.inner.state.read().map_err(lock_error)?.settings().join_required_mods,
        });
        match self.ensure_cache(&env).await {
            Ok(root) => {
                output["required"] = json!(manifest_mods(root.required.as_ref()));
                output["all"] = json!(manifest_mods(root.all.as_ref()));
                if let Some(count) = root.jar_count {
                    output["jarCount"] = json!(count);
                }
            }
            Err(error) => {
                output["error"] = json!(error.message);
            }
        }
        Ok(response_success(output))
    }

    pub async fn rebuild(&self) -> Result<Value, APIError> {
        let env = self.host_env()?;
        let service = self.clone();
        self.inner
            .host_tasks
            .lock()
            .map_err(lock_error)?
            .spawn(async move {
                if let Err(error) = service.rebuild_cache(&env).await {
                    tracing::warn!(%error, "手动重建 ModSync 清单失败");
                }
            });
        Ok(response_success(json!({"queued": true})))
    }

    fn guest_env(&self) -> ModSyncEnv {
        self.inner
            .state
            .read()
            .map(|state| resolved_env(&state))
            .unwrap_or_default()
    }

    fn cache(&self) -> Result<ModSyncManifestCache, APIError> {
        Ok(self
            .inner
            .cache
            .lock()
            .map_err(lock_error)?
            .take()
            .unwrap_or_default())
    }

    fn store_cache(&self, cache: ModSyncManifestCache) -> Result<(), APIError> {
        *self.inner.cache.lock().map_err(lock_error)? = Some(cache);
        Ok(())
    }

    async fn ensure_cache(
        &self,
        env: &ModSyncEnv,
    ) -> Result<crate::modsync::manifest::ModSyncCacheRoot, APIError> {
        if env.cache_file.is_empty() {
            return Err(APIError::new("NOT_CONFIGURED", "清单缓存路径为空"));
        }
        let (state_hash, scan) = tokio::task::spawn_blocking({
            let env = env.clone();
            move || compute_state_hash(&env)
        })
        .await
        .map_err(|error| APIError::new("INTERNAL", format!("扫描任务失败: {error}")))?;
        let mut cache = self.cache()?;
        let result = cache
            .ensure_cache_with_scan(env, &state_hash, scan, self.inner.modrinth.as_ref())
            .await;
        self.store_cache(cache)?;
        Ok(result)
    }

    async fn rebuild_cache(&self, env: &ModSyncEnv) -> Result<(), APIError> {
        let _ = self.cache()?;
        let mut cache = ModSyncManifestCache::default();
        let (state_hash, scan) = tokio::task::spawn_blocking({
            let env = env.clone();
            move || compute_state_hash(&env)
        })
        .await
        .map_err(|error| APIError::new("INTERNAL", format!("扫描任务失败: {error}")))?;
        let root = cache
            .ensure_cache_with_scan(env, &state_hash, scan, self.inner.modrinth.as_ref())
            .await;
        self.store_cache(cache)?;
        self.publish_host_manifests(env, &root).await;
        tracing::info!(
            required = manifest_mods(root.required.as_ref()),
            all = manifest_mods(root.all.as_ref()),
            "ModSync 清单重建完成"
        );
        Ok(())
    }
}

fn resolved_env(state: &ModSyncEnvState) -> ModSyncEnv {
    if !state.settings().instances.is_empty() && state.settings().active_instance.is_empty() {
        ModSyncEnv::default()
    } else {
        state.env()
    }
}

fn build_guest(
    state: &ModSyncEnvState,
    base_url: &str,
    events: broadcast::Sender<Value>,
) -> ModSyncGuestService {
    let env = resolved_env(state);
    ModSyncGuestService::new(
        ModSyncGuestEnv {
            loader: env.loader,
            game_version: env.game_version,
            mods_dir: env.mods_dir,
        },
        state.settings().join_required_mods,
        base_url,
        events,
    )
}

fn replace_guest(guest: &RwLock<Arc<ModSyncGuestService>>, next: ModSyncGuestService) {
    match guest.write() {
        Ok(mut current) => *current = Arc::new(next),
        Err(error) => tracing::error!(%error, "更新 ModSync 访客环境失败"),
    }
}

fn settings_view(settings: &ModSyncSettings, env: &ModSyncEnv) -> ModSyncSettingsView {
    ModSyncSettingsView {
        configured: env.configured(),
        instances: settings.instances.clone(),
        active_instance: settings.active_instance.clone(),
        join_required_mods_check: settings.join_required_mods,
        host_mod_sync_publish: settings.host_mod_sync_publish,
        mods_dir: env.mods_dir.clone(),
        loader: env.loader.clone(),
        mc_version: env.game_version.clone(),
        cache_file: env.cache_file.clone(),
    }
}

fn settings_value(settings: ModSyncSettingsView) -> Value {
    serde_json::to_value(settings).expect("ModSync 设置视图可序列化")
}

fn lock_error<T>(error: std::sync::PoisonError<T>) -> APIError {
    APIError::new("INTERNAL", format!("ModSync 状态锁异常: {error}"))
}

fn manifest_mods(manifest: Option<&crate::modsync::manifest::ModSyncScopeManifest>) -> usize {
    manifest.map_or(0, |manifest| manifest.mods.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modsync::test_support::{MockResponse, MockServer};
    use crate::modsync::{MODSYNC_FETCH_NOT_CONFIGURED, MODSYNC_GATE_DISABLED};
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;

    struct MockModrinth;

    impl ModSyncModrinthClient for MockModrinth {
        fn versions_from_sha1<'a>(
            &'a self,
            _hashes: &'a [String],
        ) -> Pin<Box<dyn Future<Output = BTreeMap<String, Value>> + Send + 'a>> {
            Box::pin(async { BTreeMap::new() })
        }

        fn projects_by_ids<'a>(
            &'a self,
            _ids: &'a [String],
        ) -> Pin<Box<dyn Future<Output = BTreeMap<String, Value>> + Send + 'a>> {
            Box::pin(async { BTreeMap::new() })
        }
    }

    fn service(home: &std::path::Path) -> ModSyncService {
        ModSyncService::with_modrinth(home, "http://127.0.0.1:1", Arc::new(MockModrinth)).unwrap()
    }

    fn settings(active_instance: &str) -> ModSyncSettingsInput {
        ModSyncSettingsInput {
            instances: vec![ModSyncInstance {
                name: "main".into(),
                loader: "fabric".into(),
                game_version: "1.20.1".into(),
                mods_dir: "game/mods".into(),
            }],
            active_instance: active_instance.into(),
            join_required_mods_check: Some(true),
            host_mod_sync_publish: Some(true),
        }
    }

    #[tokio::test]
    async fn settings_round_trip_and_guest_refresh() {
        let temp = crate::modsync::TempDir::new().unwrap();
        let service = service(temp.path());
        let saved = service.save_settings(settings("main")).await.unwrap();
        assert_eq!(saved["data"]["configured"], true);
        assert_eq!(saved["data"]["loader"], "fabric");
        assert_eq!(saved["data"]["mcVersion"], "1.20.1");
        assert!(saved["data"]["cacheFile"].is_string());

        let loaded = ModSyncService::with_modrinth(
            temp.path(),
            "http://127.0.0.1:1",
            Arc::new(MockModrinth),
        )
        .unwrap();
        let view = loaded.get_settings().await.unwrap();
        assert_eq!(view["data"]["instances"][0]["name"], "main");
        assert_eq!(view["data"]["activeInstance"], "main");
    }

    #[tokio::test]
    async fn empty_active_instance_disables_sync() {
        let temp = crate::modsync::TempDir::new().unwrap();
        let service = service(temp.path());
        let saved = service.save_settings(settings("")).await.unwrap();
        assert_eq!(saved["data"]["configured"], false);
        assert_eq!(saved["data"]["activeInstance"], "");
        let loaded = ModSyncService::with_modrinth(
            temp.path(),
            "http://127.0.0.1:1",
            Arc::new(MockModrinth),
        )
        .unwrap();
        assert_eq!(
            loaded.get_settings().await.unwrap()["data"]["configured"],
            false
        );
        assert!(service.rebuild().await.is_err());
    }

    #[tokio::test]
    async fn gate_disabled_and_not_configured() {
        let temp = crate::modsync::TempDir::new().unwrap();
        let service = service(temp.path());
        let disabled = service.save_settings(settings("")).await.unwrap();
        assert_eq!(disabled["data"]["configured"], false);
        let gate = service
            .gate(ModSyncGateRequest {
                code: "ABC234".into(),
                scope: "required".into(),
            })
            .await
            .unwrap();
        assert_eq!(gate["data"]["outcome"], MODSYNC_FETCH_NOT_CONFIGURED);

        let mut input = settings("main");
        input.join_required_mods_check = Some(false);
        service.save_settings(input).await.unwrap();
        let gate = service
            .gate(ModSyncGateRequest {
                code: "ABC234".into(),
                scope: "required".into(),
            })
            .await
            .unwrap();
        assert_eq!(gate["data"]["outcome"], MODSYNC_GATE_DISABLED);
    }

    #[tokio::test]
    async fn download_state_tracks_cancel_and_final_result() {
        let temp = crate::modsync::TempDir::new().unwrap();
        let server = MockServer::start(vec![MockResponse {
            status: 200,
            content_type: "application/octet-stream",
            body: b"mod".to_vec(),
        }]);
        let service = service(temp.path());
        let mut input = settings("main");
        input.instances[0].mods_dir = temp.path().join("mods").to_string_lossy().into_owned();
        service.save_settings(input).await.unwrap();
        let state = service.download_state().await.unwrap();
        assert_eq!(state["data"]["running"], false);
        assert_eq!(state["data"]["abort"], false);

        let started = service
            .start_download(vec![ModSyncEntry {
                project_id: "P".into(),
                title: "Test".into(),
                file_name: "test.jar".into(),
                download_url: format!("{}/test.jar", server.url),
                size: 3,
                ..Default::default()
            }])
            .await
            .unwrap();
        assert_eq!(started["data"]["started"], 1);
        service.cancel_download().await.unwrap();
        let mut completed = false;
        for _ in 0..100 {
            let state = service.download_state().await.unwrap();
            if state["data"]["running"] == false {
                assert_eq!(state["data"]["abort"], true);
                assert!(state["data"]["last"].is_object());
                completed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(completed, "download task did not finish");
        service.reap_download_tasks().await;
    }
}
