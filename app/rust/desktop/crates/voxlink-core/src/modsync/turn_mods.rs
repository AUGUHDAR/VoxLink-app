//! TURN 节点的模组直传客户端（对齐 Java 侧 `TurnModsClient`）。
//!
//! 定位：只处理 MR/CF 查不到的小众模组（房主本地 jar → 节点 → 房客）。
//! 能找到的一律走镜像/官方 CDN，绝不占用节点带宽。
//!
//! 协议（节点侧 modsfile.go 实现）：
//!   PUT  /mods/{sha1}  需 X-VoxLink-Room；≤5MB；节点校验内容哈希
//!   GET  /mods/{sha1}  内容寻址，无需鉴权
//!   HEAD /mods/{sha1}  探测是否已缓存
//!
//! 节点地址来自已有的 /relay/list（信令零参与）。

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::Client;
use serde_json::Value;

/// 单文件上限，与节点侧一致。
pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// HEAD 探测超时：节点同机房，2.5s 足够；过长会拖慢取消响应。
const PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
/// 上传超时（5MB 慢速网络也要够）。
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);
/// 节点可用性缓存时长。
const NODE_TTL_MS: u128 = 120_000;
/// 单次会话最多上传条数。
const MAX_UPLOADS_PER_SESSION: usize = 20;

/// 死节点缓存：base_url → 失效截止时间（毫秒时间戳）。
static NODE_DEAD_UNTIL: std::sync::LazyLock<Mutex<Vec<(String, u128)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn client() -> &'static Client {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(6))
            .redirect(reqwest::redirect::Policy::limited(4))
            .build()
            .expect("build TURN mods client")
    })
}

/// 从 /relay/list 的 nodes 数组里挑一个可用节点，返回 HTTP 基地址。
pub fn pick_base_url(nodes: &Value) -> Option<String> {
    let array = nodes.as_array()?;
    let now = now_ms();
    let dead = NODE_DEAD_UNTIL
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    for node in array {
        let host = node.get("host").and_then(Value::as_str).unwrap_or("");
        let port = node.get("port").and_then(Value::as_i64).unwrap_or(0);
        if host.is_empty() || port <= 0 {
            continue;
        }
        let base = format!("http://{host}:{port}");
        let is_dead = dead.iter().any(|(b, until)| b == &base && *until > now);
        if is_dead {
            continue;
        }
        return Some(base);
    }
    None
}

/// 标记节点不可用（模组服务未启用或持续失败）。
pub fn mark_node_dead(base_url: &str) {
    if base_url.is_empty() {
        return;
    }
    if let Ok(mut list) = NODE_DEAD_UNTIL.lock() {
        let now = now_ms();
        list.retain(|(_, until)| *until > now);
        list.push((base_url.to_owned(), now + NODE_TTL_MS));
    }
}

/// 判断文件是否值得走 TURN（≤5MB）。
pub fn worth_uploading(size: u64) -> bool {
    size > 0 && size <= MAX_FILE_BYTES
}

/// 房间码格式：6 位 VoxLink 码或 HL 前缀 7 位互通码。
pub fn valid_room_code(room: &str) -> bool {
    let bytes = room.as_bytes();
    if bytes.len() == 6 {
        return bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    }
    if bytes.len() == 7 && room.starts_with("HL") {
        return bytes[2..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    }
    false
}

/// HEAD 探测：节点上是否已有该文件。
pub async fn probe(url: &str) -> bool {
    let request = client().head(url).timeout(PROBE_TIMEOUT);
    match request.send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

/// 在本地 mods 目录里按 sha1 找 jar（对齐 Java `TurnModsClient.findLocalJarBySha1`）。
/// 只看 .jar / .jar.disabled，命中即返回路径。
pub fn find_local_jar_by_sha1(mods_dir: &Path, sha1: &str) -> Option<std::path::PathBuf> {
    let want = sha1.to_ascii_lowercase();
    if want.len() != 40 || !mods_dir.is_dir() {
        return None;
    }
    let entries = std::fs::read_dir(mods_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = match path.file_name().and_then(|v| v.to_str()) {
            Some(name) => name.to_ascii_lowercase(),
            None => continue,
        };
        if !name.ends_with(".jar") && !name.ends_with(".jar.disabled") {
            continue;
        }
        match crate::modsync::hasher::sha1_file(&path) {
            Ok(got) if got.eq_ignore_ascii_case(&want) => return Some(path),
            _ => continue,
        }
    }
    None
}

/// 房主响应 `mods_fetch_request`：按 sha1 找到本地 jar 并上传到节点。
/// 对齐 Java `TurnModsClient.serveFetchRequest`：找不到或超上限都算失败。
pub async fn serve_fetch_request(base_url: &str, room: &str, mods_dir: &Path, sha1: &str) -> bool {
    let key = sha1.to_ascii_lowercase();
    if base_url.is_empty() || key.len() != 40 {
        return false;
    }
    let Some(jar) = find_local_jar_by_sha1(mods_dir, &key) else {
        tracing::info!(sha = %&key[..8], "fetch request miss: no local jar");
        return false;
    };
    match std::fs::metadata(&jar) {
        Ok(meta) if worth_uploading(meta.len()) => {}
        Ok(meta) => {
            tracing::info!(
                sha = %&key[..8],
                size = meta.len(),
                "fetch request skip: exceeds relay cap"
            );
            return false;
        }
        Err(_) => return false,
    }
    upload(base_url, room, &jar, &key).await
}

/// 该 sha1 的文件已在节点上时返回下载地址。
pub async fn download_url_if_cached(base_url: &str, sha1: &str) -> Option<String> {
    if base_url.is_empty() || sha1.len() != 40 {
        return None;
    }
    let url = format!("{base_url}/mods/{}", sha1.to_ascii_lowercase());
    if probe(&url).await {
        Some(url)
    } else {
        None
    }
}

/// 上传一个本地 jar 到节点。已存在时跳过。
pub async fn upload(base_url: &str, room: &str, jar: &Path, sha1: &str) -> bool {
    if base_url.is_empty() || sha1.len() != 40 || !valid_room_code(room) {
        return false;
    }
    let Ok(meta) = std::fs::metadata(jar) else {
        return false;
    };
    if !worth_uploading(meta.len()) {
        return false;
    }
    let Ok(data) = std::fs::read(jar) else {
        return false;
    };
    if data.len() as u64 != meta.len() {
        return false;
    }

    let url = format!("{base_url}/mods/{}", sha1.to_ascii_lowercase());
    if probe(&url).await {
        return true;
    }

    let result = client()
        .put(&url)
        .header("Content-Type", "application/java-archive")
        .header("X-VoxLink-Room", room)
        .timeout(UPLOAD_TIMEOUT)
        .body(data)
        .send()
        .await;

    match result {
        Ok(resp) => {
            if resp.status().is_success() {
                true
            } else {
                let code = resp.status().as_u16();
                if code == 404 || code == 405 {
                    mark_node_dead(base_url);
                }
                tracing::warn!(sha = %&sha1[..8], status = code, "TURN 模组上传被拒");
                false
            }
        }
        Err(error) => {
            tracing::warn!(sha = %&sha1[..8], %error, "TURN 模组上传失败");
            false
        }
    }
}

/// 批量上传小众模组（≤5MB，单次最多 20 条）。
pub async fn upload_unknown_mods(
    base_url: &str,
    room: &str,
    jars: &[(std::path::PathBuf, String)],
) -> usize {
    if base_url.is_empty() || jars.is_empty() {
        return 0;
    }
    let mut ok = 0;
    let mut attempted = 0;
    for (jar, sha1) in jars {
        if attempted >= MAX_UPLOADS_PER_SESSION {
            tracing::info!(cap = MAX_UPLOADS_PER_SESSION, "TURN 上传达到单次上限");
            break;
        }
        let Ok(meta) = std::fs::metadata(jar) else {
            continue;
        };
        if !worth_uploading(meta.len()) {
            continue;
        }
        attempted += 1;
        if upload(base_url, room, jar, sha1).await {
            ok += 1;
        }
    }
    if attempted > 0 {
        tracing::info!(ok, attempted, "TURN 小众模组上传完成");
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn room_code_rules() {
        assert!(valid_room_code("ABC123"));
        assert!(valid_room_code("HLABCDE"));
        assert!(!valid_room_code(""));
        assert!(!valid_room_code("AB"));
        assert!(!valid_room_code("abcdef"));
        assert!(!valid_room_code("../etc"));
    }

    #[test]
    fn worth_uploading_bounds() {
        assert!(!worth_uploading(0));
        assert!(worth_uploading(1024));
        assert!(worth_uploading(MAX_FILE_BYTES));
        assert!(!worth_uploading(MAX_FILE_BYTES + 1));
    }

    #[test]
    fn picks_first_healthy_node() {
        let nodes = json!([
            {"host": "1.2.3.4", "port": 47000},
            {"host": "5.6.7.8", "port": 37000}
        ]);
        assert_eq!(
            pick_base_url(&nodes).as_deref(),
            Some("http://1.2.3.4:47000")
        );
    }

    #[test]
    fn skips_nodes_without_host_or_port() {
        let nodes = json!([{"port": 1}, {"host": "x"}, {"host": "1.1.1.1", "port": 0}]);
        assert_eq!(pick_base_url(&nodes), None);
        assert_eq!(pick_base_url(&json!([])), None);
        assert_eq!(pick_base_url(&json!(null)), None);
    }

    #[test]
    fn dead_node_is_skipped() {
        let dead = "http://9.9.9.9:1234";
        mark_node_dead(dead);
        let nodes = json!([{"host": "9.9.9.9", "port": 1234}]);
        assert_eq!(pick_base_url(&nodes), None, "已标记死节点应被跳过");
    }
}
