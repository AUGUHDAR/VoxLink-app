//! peer_server.rs — 本机 /info 服务（peer_server.go 迁移）。
//!
//! 只绑回环、随机端口；GET /info?token=<房间令牌> 校验通过后返回房间信息。
//! 令牌比较走常量时间；失败一律 403 + 固定错误体。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::overlay::{ov_int, ov_quote, ov_string};
use crate::APP_VERSION;

/// :63
pub const PEER_INFO_PATH: &str = "/info";
/// :89 逐字节
pub const PEER_UNAUTHORIZED: &str = r#"{"error":"unauthorized"}"#;
/// :82/:90
pub const PEER_CONTENT_TYPE: &str = "application/json";
/// :111 httpServer.stop(1)
pub const PEER_STOP_GRACE_SECS: u64 = 1;
/// :169
pub const PEER_ROOM_MISSING: &str = "RoomManager not initialized";

/// 一条 mod 记录（Java LinkedHashMap{"id","version"}）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerModEntry {
    pub id: String,
    pub version: String,
}

impl PeerModEntry {
    pub fn new(id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
        }
    }
}

/// refreshCache() 写入的缓存（:37-39, :190-194）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerCacheValues {
    pub game_version: String,
    pub server_protocol_version: i64,
    pub mods: Vec<PeerModEntry>,
    pub geyser_loaded: bool,
    pub voxlink_version: String,
}

/// 房间视图（RoomInfo 的字段子集）。
pub type PeerRoom = HashMap<String, serde_json::Value>;

/// 缓存取数口（app 侧注入）。
pub type PeerCacheProvider = Arc<dyn Fn() -> PeerCacheValues + Send + Sync>;
/// 房间与令牌取数口（app 侧注入）。
pub type PeerRoomProvider = Arc<dyn Fn() -> Option<(PeerRoom, String)> + Send + Sync>;

/// /info 服务实例状态。
struct PeerServer {
    port: i32,
    abort: AbortHandle,
    shutdown: watch::Sender<bool>,
    cache_provider: Option<PeerCacheProvider>,
    room_provider: Option<PeerRoomProvider>,
    cache: PeerCacheValues,
}

static PEER_SERVER: OnceLock<Mutex<Option<Arc<Mutex<PeerServer>>>>> = OnceLock::new();
static PEER_PORT: AtomicI32 = AtomicI32::new(-1);
static PEER_STARTED: AtomicBool = AtomicBool::new(false);

fn peer_slot() -> &'static Mutex<Option<Arc<Mutex<PeerServer>>>> {
    PEER_SERVER.get_or_init(|| Mutex::new(None))
}

fn instance() -> Option<Arc<Mutex<PeerServer>>> {
    peer_slot().lock().ok().and_then(|slot| slot.clone())
}

/// 未启动为 -1（:123-125 getPort）。
pub fn peer_server_port() -> i32 {
    PEER_PORT.load(SeqCst)
}

/// 是否在跑（诊断用）。
pub fn peer_server_started() -> bool {
    PEER_STARTED.load(SeqCst)
}

/// 当前缓存快照（诊断/测试用）。
pub fn peer_cache_snapshot() -> Option<PeerCacheValues> {
    let server = instance()?;
    let guard = server.lock().ok()?;
    Some(guard.cache.clone())
}

/// 便于外部取当前监听地址。
pub fn peer_server_address() -> Option<SocketAddr> {
    let port = peer_server_port();
    if port <= 0 {
        return None;
    }
    Some(SocketAddr::from(([127, 0, 0, 1], port as u16)))
}

/// 起服务（:54-107）：已启动直接返回既有端口（幂等）。
pub async fn start_peer_server(
    cache_provider: Option<PeerCacheProvider>,
    room_provider: Option<PeerRoomProvider>,
    logf: Option<super::LogFn>,
) -> i32 {
    if let Some(existing) = instance() {
        return existing.lock().map(|guard| guard.port).unwrap_or(-1);
    }
    let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(listener) => listener,
        Err(error) => {
            PEER_PORT.store(-1, SeqCst);
            if let Some(f) = &logf {
                f("error", &format!("Peer server start failed: {error}"));
            }
            return -1;
        }
    };
    let port = match listener.local_addr() {
        Ok(address) => address.port() as i32,
        Err(error) => {
            PEER_PORT.store(-1, SeqCst);
            if let Some(f) = &logf {
                f("error", &format!("Peer server start failed: {error}"));
            }
            return -1;
        }
    };
    let cache = cache_provider
        .as_ref()
        .map(|provider| provider())
        .unwrap_or_default();
    let (shutdown, shutdown_rx) = watch::channel(false);

    // 先建占位实例再替换 abort 句柄：实例要在 serve_loop 里被读到。
    let task = tokio::spawn(async {});
    let abort = task.abort_handle();
    let server = Arc::new(Mutex::new(PeerServer {
        port,
        abort,
        shutdown: shutdown.clone(),
        cache_provider,
        room_provider,
        cache,
    }));
    *peer_slot().lock().unwrap() = Some(Arc::clone(&server));
    PEER_PORT.store(port, SeqCst);
    PEER_STARTED.store(true, SeqCst);

    let serve_server = Arc::clone(&server);
    let handle = tokio::spawn(async move {
        serve_loop(listener, shutdown_rx, serve_server).await;
    });
    if let Ok(mut guard) = server.lock() {
        guard.abort = handle.abort_handle();
    }
    if let Some(f) = &logf {
        f("info", &format!("Peer server started, port {port}"));
    }
    port
}

/// 停服（:109-121）：给在途请求 1s 收尾，然后端口复位 -1。
pub async fn stop_peer_server() {
    let Some(server) = peer_slot().lock().ok().and_then(|mut slot| slot.take()) else {
        PEER_PORT.store(-1, SeqCst);
        PEER_STARTED.store(false, SeqCst);
        return;
    };
    let (shutdown, abort) = match server.lock() {
        Ok(guard) => (guard.shutdown.clone(), guard.abort.clone()),
        Err(_) => return,
    };
    let _ = shutdown.send(true);
    // 在途请求 1s 收尾
    tokio::time::sleep(Duration::from_secs(PEER_STOP_GRACE_SECS)).await;
    abort.abort();
    if let Ok(mut guard) = server.lock() {
        guard.port = -1;
    }
    PEER_PORT.store(-1, SeqCst);
    PEER_STARTED.store(false, SeqCst);
}

/// 刷新缓存（:127-163）：有 provider 就取，没有就保留现值。
pub fn refresh_peer_cache() {
    let Some(server) = instance() else {
        return;
    };
    let provider = match server.lock() {
        Ok(guard) => guard.cache_provider.clone(),
        Err(_) => return,
    };
    let Some(provider) = provider else {
        return;
    };
    let values = provider();
    let mut guard = match server.lock() {
        Ok(guard) => guard,
        Err(_) => return,
    };
    guard.cache = values;
}

// ---- HTTP 服务循环 ----

async fn serve_loop(
    listener: TcpListener,
    mut shutdown: watch::Receiver<bool>,
    server: Arc<Mutex<PeerServer>>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else { continue };
                let server = Arc::clone(&server);
                tokio::spawn(async move {
                    handle_connection(stream, server).await;
                });
            }
        }
    }
}

/// 单请求处理：只认 `GET /info[?...]`，其余一律 404。
async fn handle_connection(mut stream: TcpStream, server: Arc<Mutex<PeerServer>>) {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await;
        let count = match read {
            Ok(Ok(count)) => count,
            _ => return,
        };
        if count == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..count]);
        if let Some(position) = find_subsequence(&buf, b"\r\n\r\n") {
            break position;
        }
        if buf.len() > 16 * 1024 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let request_line = head.split("\r\n").next().unwrap_or_default().to_owned();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    if method != "GET" || path != PEER_INFO_PATH {
        write_response(&mut stream, 404, "text/plain", b"not found").await;
        return;
    }

    let (cache, room_provider) = match server.lock() {
        Ok(guard) => (guard.cache.clone(), guard.room_provider.clone()),
        Err(_) => return,
    };
    let room_and_token = room_provider.as_ref().and_then(|provider| provider());
    let token = peer_query_token(raw_query);
    let valid = match (&room_and_token, &token) {
        (Some((room, room_token)), Some(token)) => {
            !room.is_empty() && constant_time_equal_utf8(token, room_token)
        }
        _ => false,
    };
    if !valid {
        write_response(
            &mut stream,
            403,
            PEER_CONTENT_TYPE,
            PEER_UNAUTHORIZED.as_bytes(),
        )
        .await;
        return;
    }
    let (room, _token) = room_and_token.expect("已校验存在");
    let body = peer_build_info(Some(&room), &cache);
    write_response(&mut stream, 200, PEER_CONTENT_TYPE, body.as_bytes()).await;
}

async fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 取 token 查询参数（:64-74）：按 & 切、按第一个 = 分左右、URL 解码。
pub fn peer_query_token(raw_query: &str) -> Option<String> {
    if raw_query.is_empty() {
        return None;
    }
    for param in raw_query.split('&') {
        let Some((key, value)) = param.split_once('=') else {
            continue;
        };
        if key == "token" {
            return percent_decode(value);
        }
    }
    None
}

/// MessageDigest.isEqual 的等价物：长度不等直接 false。
pub fn constant_time_equal_utf8(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        difference |= left ^ right;
    }
    difference == 0
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex(bytes[index + 1])?;
            let low = hex(bytes[index + 2])?;
            decoded.push(high * 16 + low);
            index += 3;
            continue;
        }
        decoded.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8(decoded).ok()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ---- 信息体（Gson 保序 + HTML-safe 转义）----

/// 组 /info 信息体（:165-195）：字段顺序与 addProperty 调用顺序一致。
pub fn peer_build_info(room: Option<&PeerRoom>, cache: &PeerCacheValues) -> String {
    let mut out = String::new();
    out.push('{');
    let mut first = true;
    let mut field = |out: &mut String, key: &str, value: InfoValue| {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&ov_quote(key));
        out.push(':');
        match value {
            InfoValue::Str(text) => out.push_str(&ov_quote(&text)),
            InfoValue::Int(number) => out.push_str(&number.to_string()),
            InfoValue::Bool(flag) => out.push_str(if flag { "true" } else { "false" }),
            InfoValue::Mods(mods) => write_mods(out, &mods),
        }
    };

    match room {
        Some(room) => {
            field(&mut out, "hasRoom", InfoValue::Bool(true));
            field(&mut out, "code", InfoValue::Str(room_str(room, "code")));
            field(&mut out, "name", InfoValue::Str(room_str(room, "name")));
            field(
                &mut out,
                "currentPlayers",
                InfoValue::Int(room_int(room, "currentPlayers")),
            );
            field(
                &mut out,
                "maxPlayers",
                InfoValue::Int(room_int(room, "maxPlayers")),
            );
            field(
                &mut out,
                "hasPassword",
                InfoValue::Bool(room_bool(room, "hasPassword")),
            );
            let category = room_str_opt(room, "category").unwrap_or_else(|| "other".to_string()); // :181
            field(&mut out, "category", InfoValue::Str(category));
            field(
                &mut out,
                "natType",
                InfoValue::Str(room_str(room, "natType")),
            );
            field(
                &mut out,
                "hostPort",
                InfoValue::Int(room_int(room, "hostPort")),
            );
            field(
                &mut out,
                "bedrockPort",
                InfoValue::Int(room_int(room, "bedrockPort")),
            );
            field(
                &mut out,
                "protocolVersion",
                InfoValue::Int(room_int(room, "serverProtocolVersion")),
            );
        }
        None => field(&mut out, "hasRoom", InfoValue::Bool(false)),
    }

    field(
        &mut out,
        "gameVersion",
        InfoValue::Str(cache.game_version.clone()),
    );
    field(
        &mut out,
        "serverProtocolVersion",
        InfoValue::Int(cache.server_protocol_version),
    );
    field(
        &mut out,
        "geyserLoaded",
        InfoValue::Bool(cache.geyser_loaded),
    );
    let voxlink = if cache.voxlink_version.is_empty() {
        APP_VERSION.to_string()
    } else {
        cache.voxlink_version.clone()
    };
    field(&mut out, "voxlinkVersion", InfoValue::Str(voxlink));
    field(&mut out, "mods", InfoValue::Mods(cache.mods.clone()));
    out.push('}');
    out
}

enum InfoValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Mods(Vec<PeerModEntry>),
}

fn write_mods(out: &mut String, mods: &[PeerModEntry]) {
    out.push('[');
    for (index, entry) in mods.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&ov_quote(&entry.id));
        out.push_str(",\"version\":");
        out.push_str(&ov_quote(&entry.version));
        out.push('}');
    }
    out.push(']');
}

/// Java RoomManager==null 分支：整份信息只有一个 error 键（:168-171）。
pub fn peer_build_error_info() -> String {
    format!("{{\"error\":{}}}", ov_quote(PEER_ROOM_MISSING))
}

fn room_str(room: &PeerRoom, key: &str) -> String {
    ov_string(room.get(key)).unwrap_or_default()
}

fn room_str_opt(room: &PeerRoom, key: &str) -> Option<String> {
    ov_string(room.get(key))
}

fn room_int(room: &PeerRoom, key: &str) -> i64 {
    ov_int(room.get(key), 0)
}

fn room_bool(room: &PeerRoom, key: &str) -> bool {
    matches!(room.get(key), Some(serde_json::Value::Bool(true)))
}

/// 复位服务状态（用例间互不污染）。
pub async fn reset_peer_server() {
    stop_peer_server().await;
    if let Ok(mut slot) = peer_slot().lock() {
        *slot = None;
    }
    PEER_PORT.store(-1, SeqCst);
    PEER_STARTED.store(false, SeqCst);
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_room() -> PeerRoom {
        let mut room = PeerRoom::new();
        room.insert("code".into(), json!("QW4RTY"));
        room.insert("name".into(), json!("测试=房间"));
        room.insert("currentPlayers".into(), json!(1));
        room.insert("maxPlayers".into(), json!(20));
        room.insert("hasPassword".into(), json!(false));
        room.insert("category".into(), json!("survival"));
        room.insert("natType".into(), json!("unknown"));
        room.insert("hostPort".into(), json!(25565));
        room.insert("bedrockPort".into(), json!(0));
        room.insert("serverProtocolVersion".into(), json!(765));
        room
    }

    async fn http_get(port: i32, target: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port as u16))
            .await
            .unwrap();
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ =
            tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response)).await;
        let text = String::from_utf8_lossy(&response).into_owned();
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn start_is_idempotent_and_stop_resets_port() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_peer_server().await;
        let port = start_peer_server(None, None, None).await;
        assert!(port > 0, "没起到回环端口，得到 {port}");
        assert_eq!(peer_server_port(), port);
        assert_eq!(start_peer_server(None, None, None).await, port);
        assert!(peer_server_started());
        assert_eq!(peer_server_address().unwrap().ip().to_string(), "127.0.0.1");
        reset_peer_server().await;
        assert_eq!(peer_server_port(), -1);
        assert!(!peer_server_started());
        assert!(peer_server_address().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_gate_and_field_order() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_peer_server().await;
        let room = test_room();
        let room_provider: PeerRoomProvider =
            Arc::new(move || Some((room.clone(), "tok-abc".to_string())));
        let cache = PeerCacheValues {
            game_version: "1.20.1".into(),
            server_protocol_version: 0,
            mods: Vec::new(),
            geyser_loaded: false,
            voxlink_version: String::new(),
        };
        let cache_provider: PeerCacheProvider = Arc::new(move || cache.clone());
        let port = start_peer_server(Some(cache_provider), Some(room_provider), None).await;
        assert!(port > 0);

        for target in ["/info", "/info?token=nope"] {
            let (status, body) = http_get(port, target).await;
            assert_eq!(status, 403, "{target} 必须 403");
            assert_eq!(body, PEER_UNAUTHORIZED, "{target} 错误体必须逐字节一致");
        }

        let (status, body) = http_get(port, "/info?token=tok-abc").await;
        assert_eq!(status, 200, "令牌对了却返回 {status}: {body}");
        assert!(
            body.starts_with(r#"{"hasRoom":true,"code":"QW4RTY","name":"#),
            "字段顺序必须与 addProperty 一致，得到 {}",
            &body[..body.len().min(120)]
        );
        assert!(
            body.contains(r"测试\u003d房间"),
            "Gson 的 HTML 转义要保持，得到 {body}"
        );
        let decoded: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(decoded["currentPlayers"], 1);
        assert_eq!(decoded["maxPlayers"], 20);
        assert_eq!(decoded["gameVersion"], "1.20.1");
        assert_eq!(decoded["voxlinkVersion"], APP_VERSION);
        assert_eq!(decoded["protocolVersion"], 765);
        assert_eq!(decoded["serverProtocolVersion"], 0);
        assert_eq!(decoded["geyserLoaded"], false);
        assert_eq!(decoded["mods"], json!([]));

        let (status, _) = http_get(port, "/other").await;
        assert_eq!(status, 404);
        reset_peer_server().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_room_means_forbidden() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_peer_server().await;
        let port = start_peer_server(None, Some(Arc::new(|| None)), None).await;
        let (status, body) = http_get(port, "/info?token=anything").await;
        assert_eq!(status, 403);
        assert_eq!(body, PEER_UNAUTHORIZED);
        reset_peer_server().await;
    }

    #[test]
    fn query_token_parsing() {
        assert_eq!(peer_query_token(""), None);
        assert_eq!(peer_query_token("a=1&token=abc"), Some("abc".to_string()));
        assert_eq!(peer_query_token("token=a%20b"), Some("a b".to_string()));
        assert_eq!(peer_query_token("token=a+b"), Some("a b".to_string()));
        assert_eq!(peer_query_token("token="), Some(String::new()));
        assert_eq!(peer_query_token("token=%zz"), None);
        assert_eq!(peer_query_token("token=%4"), None);
        assert_eq!(peer_query_token("notoken=1"), None);
        assert_eq!(peer_query_token("tokenx=1"), None);
    }

    #[test]
    fn constant_time_compare_semantics() {
        assert!(constant_time_equal_utf8("abc", "abc"));
        assert!(!constant_time_equal_utf8("abc", "abd"));
        assert!(!constant_time_equal_utf8("abc", "abcd"));
        assert!(constant_time_equal_utf8("", ""));
    }

    #[test]
    fn info_without_room_reports_has_room_false() {
        let info = peer_build_info(None, &PeerCacheValues::default());
        assert!(
            info.starts_with(r#"{"hasRoom":false,"gameVersion":""#),
            "{info}"
        );
    }

    #[test]
    fn error_info_matches_java_branch() {
        assert_eq!(
            peer_build_error_info(),
            r#"{"error":"RoomManager not initialized"}"#
        );
    }

    #[test]
    fn mods_array_preserves_key_order() {
        let mut cache = PeerCacheValues::default();
        cache.mods = vec![
            PeerModEntry::new("voxlink", "1.0.3"),
            PeerModEntry::new("sodium", "0.5"),
        ];
        let info = peer_build_info(None, &cache);
        assert!(
            info.ends_with(
                r#""mods":[{"id":"voxlink","version":"1.0.3"},{"id":"sodium","version":"0.5"}]}"#
            ),
            "{info}"
        );
        let decoded: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(decoded["mods"][0]["id"], "voxlink");
        assert_eq!(decoded["mods"][1]["version"], "0.5");
    }

    #[test]
    fn category_defaults_to_other() {
        let mut room = PeerRoom::new();
        room.insert("code".into(), json!("X"));
        let info = peer_build_info(Some(&room), &PeerCacheValues::default());
        assert!(info.contains(r#""category":"other""#), "{info}");
    }

    #[test]
    fn voxlink_version_falls_back_to_app_version() {
        let cache = PeerCacheValues::default();
        let info = peer_build_info(None, &cache);
        assert!(
            info.contains(&format!(r#""voxlinkVersion":"{}""#, APP_VERSION)),
            "{info}"
        );
        let mut custom = PeerCacheValues::default();
        custom.voxlink_version = "9.9.9".into();
        let info = peer_build_info(None, &custom);
        assert!(info.contains(r#""voxlinkVersion":"9.9.9""#), "{info}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_cache_updates_snapshot() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_peer_server().await;
        let flag = Arc::new(AtomicBool::new(false));
        let provider_flag = Arc::clone(&flag);
        let provider: PeerCacheProvider = Arc::new(move || {
            let mut values = PeerCacheValues::default();
            if provider_flag.load(SeqCst) {
                values.game_version = "1.21".into();
            }
            values
        });
        start_peer_server(Some(provider), None, None).await;
        assert_eq!(peer_cache_snapshot().unwrap().game_version, "");
        flag.store(true, SeqCst);
        refresh_peer_cache();
        assert_eq!(peer_cache_snapshot().unwrap().game_version, "1.21");
        reset_peer_server().await;
    }
}
