use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::str::FromStr;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::time::{timeout, MissedTickBehavior};

pub const OVERLAY_MAX_PACKET_SIZE: usize = 32768;
pub const OVERLAY_READ_BUFFER_SIZE: usize = 65536;
pub const OVERLAY_PING_INTERVAL: Duration = Duration::from_secs(2);
pub const OVERLAY_MAX_PING_FAILURES: i32 = 5;
pub const OVERLAY_MAX_SEEN_SEQ_SIZE: usize = 1000;
pub const OVERLAY_PER_SOURCE_SEEN_CAP: usize = 400;
pub const OVERLAY_MAX_DECOMPRESSED_LEN: usize = 256 * 1024;
pub const OVERLAY_SEEN_CUTOFF_MS: i64 = 60000;
pub const OVERLAY_READ_TIMEOUT: Duration = Duration::from_millis(1000);
pub const OVERLAY_IO_THREADS: usize = 2;
pub const OVERLAY_AUTH_MAC_BYTES: usize = 8;
pub const OVERLAY_AUTH_DROP_LOG_EVERY: i32 = 50;
pub const OVERLAY_GZIP_READ_CHUNK: usize = 8192;
pub const OVERLAY_SEEN_EVICT_CUTOFF: i64 = OVERLAY_SEEN_CUTOFF_MS;

static OVERLAY_DECOMPRESS_DROP_COUNT: AtomicI32 = AtomicI32::new(0);
static OVERLAY_NODE_ID_SALT: AtomicI64 = AtomicI64::new(0);
static OVERLAY_LOG: Mutex<Option<Arc<dyn Fn(&str, &str) + Send + Sync>>> = Mutex::new(None);

pub fn set_overlay_log(log: impl Fn(&str, &str) + Send + Sync + 'static) {
    *OVERLAY_LOG.lock().unwrap() = Some(Arc::new(log));
}

pub(crate) fn overlay_log(level: &str, message: impl AsRef<str>) {
    // 先取快照再放锁，回调里可再次取锁
    let log = OVERLAY_LOG.lock().unwrap().clone();
    if let Some(log) = log {
        log(level, &format!("[Overlay] {}", message.as_ref()));
    }
}

pub type LogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
pub type PacketHandler = Arc<dyn Fn(&str, &str, &Value) + Send + Sync>;
pub type LinkHandler = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum OverlayRole {
    None = 0,
    ChainHead = 1,
    ChainMiddle = 2,
    ChainTail = 3,
}

impl OverlayRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::ChainHead => "CHAIN_HEAD",
            Self::ChainMiddle => "CHAIN_MIDDLE",
            Self::ChainTail => "CHAIN_TAIL",
        }
    }
}

impl From<i32> for OverlayRole {
    fn from(value: i32) -> Self {
        match value {
            1 => Self::ChainHead,
            2 => Self::ChainMiddle,
            3 => Self::ChainTail,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OvObject {
    keys: Vec<String>,
    vals: HashMap<String, Value>,
}

impl OvObject {
    pub fn new() -> Self {
        Self {
            keys: Vec::new(),
            vals: HashMap::new(),
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.vals.contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.vals.get(key)
    }

    pub fn put(&mut self, key: impl Into<String>, value: Value) {
        let key = key.into();
        if !self.vals.contains_key(&key) {
            self.keys.push(key.clone());
        }
        self.vals.insert(key, value);
    }

    pub fn put_string(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.put(key, Value::String(value.into()));
    }

    pub fn put_bool(&mut self, key: impl Into<String>, value: bool) {
        self.put(key, Value::Bool(value));
    }

    pub fn put_int(&mut self, key: impl Into<String>, value: i64) {
        self.put(key, Value::Number(value.into()));
    }

    pub fn remove(&mut self, key: &str) {
        if self.vals.remove(key).is_some() {
            self.keys.retain(|item| item != key);
        }
    }

    pub fn to_map(&self) -> Value {
        let mut output = Map::new();
        for key in &self.keys {
            if let Some(value) = self.vals.get(key) {
                output.insert(key.clone(), ov_to_plain(value));
            }
        }
        Value::Object(output)
    }

    pub fn marshal_gson(&self) -> Vec<u8> {
        let mut output = String::new();
        ov_write_object(&mut output, self);
        output.into_bytes()
    }

    pub fn parse(data: &[u8]) -> Result<Self, String> {
        let mut cursor = 0usize;
        let value = parse_json(data, &mut cursor)?;
        if !value.is_object() {
            return Err("overlay: JSON 顶层不是对象".to_owned());
        }
        let Value::Object(object) = value else {
            unreachable!("已检查 JSON 对象");
        };
        Ok(object_to_ordered(object))
    }
}

impl Default for OvObject {
    fn default() -> Self {
        Self::new()
    }
}

fn ov_to_plain(value: &Value) -> Value {
    match value {
        Value::Object(object) => object_to_ordered(object.clone()).to_map(),
        Value::Array(items) => Value::Array(items.iter().map(ov_to_plain).collect()),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| Value::String(number.to_string()), Value::from),
        _ => value.clone(),
    }
}

fn object_to_ordered(object: Map<String, Value>) -> OvObject {
    let mut ordered = OvObject::new();
    for (key, value) in object {
        ordered.put(key, value);
    }
    ordered
}

pub fn ov_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

pub fn ov_int(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().map_or(default, java_int),
        Some(Value::String(value)) => value.parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn java_int(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated >= i64::MAX as f64 {
        i64::MAX
    } else if truncated <= i64::MIN as f64 {
        i64::MIN
    } else {
        truncated as i64
    }
}

fn ov_write_object(output: &mut String, object: &OvObject) {
    output.push('{');
    for (index, key) in object.keys.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        ov_quote_into(output, key);
        output.push(':');
        if let Some(value) = object.vals.get(key) {
            ov_write_value(output, value);
        }
    }
    output.push('}');
}

fn ov_write_value(output: &mut String, value: &Value) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
        Value::Number(value) => output.push_str(&value.to_string()),
        Value::String(value) => ov_quote_into(output, value),
        Value::Object(value) => ov_write_object(output, &object_to_ordered(value.clone())),
        Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                ov_write_value(output, value);
            }
            output.push(']');
        }
    }
}

fn ov_quote_into(output: &mut String, value: &str) {
    output.push('"');
    for character in value.chars() {
        match character {
            '&' => output.push_str("\\u0026"),
            '\'' => output.push_str("\\u0027"),
            '=' => output.push_str("\\u003d"),
            '<' => output.push_str("\\u003c"),
            '>' => output.push_str("\\u003e"),
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            character if character < '\u{20}' => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            _ => output.push(character),
        }
    }
    output.push('"');
}

pub fn ov_quote(value: &str) -> String {
    let mut output = String::new();
    ov_quote_into(&mut output, value);
    output
}

fn skip_whitespace(data: &[u8], cursor: &mut usize) {
    while *cursor < data.len() && matches!(data[*cursor], b' ' | b'\n' | b'\r' | b'\t') {
        *cursor += 1;
    }
}

fn parse_json(data: &[u8], cursor: &mut usize) -> Result<Value, String> {
    skip_whitespace(data, cursor);
    let Some(byte) = data.get(*cursor).copied() else {
        return Err("overlay: JSON 意外结束".to_owned());
    };
    match byte {
        b'{' => parse_object(data, cursor).map(Value::Object),
        b'[' => parse_array(data, cursor).map(Value::Array),
        b'"' => parse_string(data, cursor).map(Value::String),
        b't' if data[*cursor..].starts_with(b"true") => {
            *cursor += 4;
            Ok(Value::Bool(true))
        }
        b'f' if data[*cursor..].starts_with(b"false") => {
            *cursor += 5;
            Ok(Value::Bool(false))
        }
        b'n' if data[*cursor..].starts_with(b"null") => {
            *cursor += 4;
            Ok(Value::Null)
        }
        b'-' | b'0'..=b'9' => parse_number(data, cursor),
        _ => Err("overlay: JSON 值非法".to_owned()),
    }
}

fn parse_object(data: &[u8], cursor: &mut usize) -> Result<Map<String, Value>, String> {
    *cursor += 1;
    let mut object = Map::new();
    skip_whitespace(data, cursor);
    if data.get(*cursor) == Some(&b'}') {
        *cursor += 1;
        return Ok(object);
    }
    loop {
        skip_whitespace(data, cursor);
        if data.get(*cursor) != Some(&b'"') {
            return Err("overlay: 成员名不是字符串".to_owned());
        }
        let key = parse_string(data, cursor)?;
        skip_whitespace(data, cursor);
        if data.get(*cursor) != Some(&b':') {
            return Err("overlay: 成员缺少冒号".to_owned());
        }
        *cursor += 1;
        let value = parse_json(data, cursor)?;
        object.insert(key, value);
        skip_whitespace(data, cursor);
        match data.get(*cursor) {
            Some(b'}') => {
                *cursor += 1;
                return Ok(object);
            }
            Some(b',') => *cursor += 1,
            _ => return Err("overlay: JSON 对象未闭合".to_owned()),
        }
    }
}

fn parse_array(data: &[u8], cursor: &mut usize) -> Result<Vec<Value>, String> {
    *cursor += 1;
    let mut values = Vec::new();
    skip_whitespace(data, cursor);
    if data.get(*cursor) == Some(&b']') {
        *cursor += 1;
        return Ok(values);
    }
    loop {
        values.push(parse_json(data, cursor)?);
        skip_whitespace(data, cursor);
        match data.get(*cursor) {
            Some(b']') => {
                *cursor += 1;
                return Ok(values);
            }
            Some(b',') => *cursor += 1,
            _ => return Err("overlay: JSON 数组未闭合".to_owned()),
        }
    }
}

fn parse_string(data: &[u8], cursor: &mut usize) -> Result<String, String> {
    *cursor += 1;
    let mut output = String::new();
    loop {
        let byte = *data
            .get(*cursor)
            .ok_or_else(|| "overlay: JSON 字符串未闭合".to_owned())?;
        *cursor += 1;
        match byte {
            b'"' => return Ok(output),
            b'\\' => {
                let escape = *data
                    .get(*cursor)
                    .ok_or_else(|| "overlay: JSON 转义未闭合".to_owned())?;
                *cursor += 1;
                match escape {
                    b'"' => output.push('"'),
                    b'\\' => output.push('\\'),
                    b'/' => output.push('/'),
                    b'b' => output.push('\u{8}'),
                    b'f' => output.push('\u{c}'),
                    b'n' => output.push('\n'),
                    b'r' => output.push('\r'),
                    b't' => output.push('\t'),
                    b'u' => {
                        let first = parse_hex_quad(data, cursor)?;
                        if (0xD800..=0xDBFF).contains(&first)
                            && data.get(*cursor..*cursor + 2) == Some(b"\\u")
                        {
                            *cursor += 2;
                            let second = parse_hex_quad(data, cursor)?;
                            let combined = 0x10000
                                + (((first as u32 - 0xD800) << 10) | (second as u32 - 0xDC00));
                            let character = char::from_u32(combined)
                                .ok_or_else(|| "overlay: JSON 代理对非法".to_owned())?;
                            output.push(character);
                        } else {
                            let character = char::from_u32(first as u32)
                                .ok_or_else(|| "overlay: JSON Unicode 非法".to_owned())?;
                            output.push(character);
                        }
                    }
                    _ => return Err("overlay: JSON 转义非法".to_owned()),
                }
            }
            0..=0x1F => return Err("overlay: JSON 控制字符未转义".to_owned()),
            _ => {
                let start = *cursor - 1;
                let width = utf8_width(byte);
                let end = start
                    .checked_add(width)
                    .ok_or_else(|| "overlay: JSON 字符串过长".to_owned())?;
                let raw = data
                    .get(start..end)
                    .ok_or_else(|| "overlay: JSON 字符串未闭合".to_owned())?;
                let character = std::str::from_utf8(raw)
                    .map_err(|_| "overlay: JSON UTF-8 非法".to_owned())?
                    .chars()
                    .next()
                    .ok_or_else(|| "overlay: JSON UTF-8 非法".to_owned())?;
                output.push(character);
                *cursor = end;
            }
        }
    }
}

fn utf8_width(byte: u8) -> usize {
    if byte & 0xE0 == 0xC0 {
        2
    } else if byte & 0xF0 == 0xE0 {
        3
    } else if byte & 0xF8 == 0xF0 {
        4
    } else {
        1
    }
}

fn parse_hex_quad(data: &[u8], cursor: &mut usize) -> Result<u16, String> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| "overlay: JSON Unicode 转义过长".to_owned())?;
    let raw = data
        .get(*cursor..end)
        .ok_or_else(|| "overlay: JSON Unicode 转义未闭合".to_owned())?;
    let mut value = 0u16;
    for byte in raw {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return Err("overlay: JSON Unicode 转义非法".to_owned()),
        };
        value = value * 16 + digit as u16;
    }
    *cursor = end;
    Ok(value)
}

fn parse_number(data: &[u8], cursor: &mut usize) -> Result<Value, String> {
    let start = *cursor;
    if data.get(*cursor) == Some(&b'-') {
        *cursor += 1;
    }
    match data.get(*cursor) {
        Some(b'0') => *cursor += 1,
        Some(b'1'..=b'9') => {
            *cursor += 1;
            while data.get(*cursor).is_some_and(u8::is_ascii_digit) {
                *cursor += 1;
            }
        }
        _ => return Err("overlay: JSON 数字非法".to_owned()),
    }
    if data.get(*cursor) == Some(&b'.') {
        *cursor += 1;
        let fraction = *cursor;
        while data.get(*cursor).is_some_and(u8::is_ascii_digit) {
            *cursor += 1;
        }
        if fraction == *cursor {
            return Err("overlay: JSON 小数非法".to_owned());
        }
    }
    if matches!(data.get(*cursor), Some(b'e' | b'E')) {
        *cursor += 1;
        if matches!(data.get(*cursor), Some(b'+' | b'-')) {
            *cursor += 1;
        }
        let exponent = *cursor;
        while data.get(*cursor).is_some_and(u8::is_ascii_digit) {
            *cursor += 1;
        }
        if exponent == *cursor {
            return Err("overlay: JSON 指数非法".to_owned());
        }
    }
    let raw = std::str::from_utf8(&data[start..*cursor])
        .map_err(|_| "overlay: JSON 数字非法".to_owned())?;
    let number =
        serde_json::Number::from_str(raw).map_err(|_| "overlay: JSON 数字非法".to_owned())?;
    Ok(Value::Number(number))
}

pub fn overlay_link_mac_hex(key: &[u8], payload: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC-SHA256 可接受任意密钥");
    mac.update(payload);
    hex::encode(&mac.finalize().into_bytes()[..OVERLAY_AUTH_MAC_BYTES])
}

pub fn overlay_sign_packet(packet: &mut OvObject, key: Option<&[u8]>) {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return;
    };
    if packet.has("mac") {
        return;
    }
    let signature = overlay_link_mac_hex(key, &packet.marshal_gson());
    packet.put_string("mac", signature);
}

pub fn overlay_verify_and_strip_packet(packet: &mut OvObject, key: Option<&[u8]>) -> bool {
    let Some(key) = key else {
        return true;
    };
    let Some(claimed) = ov_string(packet.get("mac")) else {
        return false;
    };
    packet.remove("mac");
    let expected = overlay_link_mac_hex(key, &packet.marshal_gson());
    hmac_equal_ascii(&expected, &claimed)
}

pub fn hmac_equal_ascii(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.bytes().zip(right.bytes()) {
        difference |= left ^ right;
    }
    difference == 0
}

#[derive(Debug, Clone)]
struct PendingPing {
    seq: i32,
    timestamp: i64,
}

#[derive(Debug, Clone)]
struct PacketJob {
    data: Vec<u8>,
    from: SocketAddr,
}

struct ManagerState {
    node_id: String,
    local_port: u16,
    handler: Option<PacketHandler>,
    link_handler: Option<LinkHandler>,
    upstream_id: String,
    downstream_id: String,
    upstream_addr: Option<SocketAddr>,
    downstream_addr: Option<SocketAddr>,
    link_keys: HashMap<String, Vec<u8>>,
    seen_seq: HashMap<String, i64>,
    queue: Vec<PacketJob>,
    pending_upstream_ping: Option<PendingPing>,
    pending_downstream_ping: Option<PendingPing>,
    upstream_latency: i32,
    downstream_latency: i32,
    upstream_ping_failures: i32,
    downstream_ping_failures: i32,
    role: OverlayRole,
    packet_seq: i32,
    auth_drop_count: i32,
}

impl ManagerState {
    fn new(node_id: String, local_port: u16) -> Self {
        Self {
            node_id,
            local_port,
            handler: None,
            link_handler: None,
            upstream_id: String::new(),
            downstream_id: String::new(),
            upstream_addr: None,
            downstream_addr: None,
            link_keys: HashMap::new(),
            seen_seq: HashMap::new(),
            queue: Vec::new(),
            pending_upstream_ping: None,
            pending_downstream_ping: None,
            upstream_latency: -1,
            downstream_latency: -1,
            upstream_ping_failures: 0,
            downstream_ping_failures: 0,
            role: OverlayRole::None,
            packet_seq: 0,
            auth_drop_count: 0,
        }
    }
}

#[derive(Clone)]
pub struct OverlayManager {
    state: Arc<Mutex<ManagerState>>,
    socket: Arc<Mutex<Option<Arc<tokio::net::UdpSocket>>>>,
    running: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<Notify>,
    done: Arc<Notify>,
}

impl OverlayManager {
    pub fn new(node_id: &str, local_port: u16, _log: LogFn) -> Self {
        let id = if node_id.is_empty() {
            format!(
                "node_{}",
                OVERLAY_NODE_ID_SALT.fetch_add(1, Ordering::Relaxed) + 1
            )
        } else {
            node_id.to_owned()
        };
        Self {
            state: Arc::new(Mutex::new(ManagerState::new(id, local_port))),
            socket: Arc::new(Mutex::new(None)),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            wake: Arc::new(Notify::new()),
            done: Arc::new(Notify::new()),
        }
    }

    pub fn with_log(node_id: &str, local_port: u16) -> Self {
        Self::new(node_id, local_port, Arc::new(|_, _| {}))
    }

    pub fn start(&self, handler: PacketHandler, link_handler: LinkHandler) -> Result<u16, String> {
        if self.running.load(Ordering::Acquire) {
            return Ok(self.local_port());
        }
        let port = self.state.lock().unwrap().local_port;
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
            .map_err(|error| format!("failed to bind overlay socket: {error}"))?;
        socket
            .set_read_timeout(Some(OVERLAY_READ_TIMEOUT))
            .map_err(|error| format!("failed to configure overlay socket: {error}"))?;
        // Tokio 要求非阻塞套接字
        socket
            .set_nonblocking(true)
            .map_err(|error| format!("failed to configure overlay socket: {error}"))?;
        let port = socket
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let socket = tokio::net::UdpSocket::from_std(socket)
            .map_err(|error| format!("failed to adopt overlay socket: {error}"))?;
        {
            // 端口 0 时须回写真实绑定端口
            let mut state = self.state.lock().unwrap();
            state.handler = Some(handler);
            state.link_handler = Some(link_handler);
            state.local_port = port;
        }
        *self.socket.lock().unwrap() = Some(Arc::new(socket));
        self.running.store(true, Ordering::Release);
        for _ in 0..OVERLAY_IO_THREADS {
            let manager = self.clone();
            tokio::spawn(async move { manager.io_worker().await });
        }
        let manager = self.clone();
        tokio::spawn(async move { manager.read_loop().await });
        let manager = self.clone();
        tokio::spawn(async move { manager.ping_loop().await });
        self.rlog(
            "info",
            format!("P2P overlay started, port {port}, node {}", self.node_id()),
        );
        Ok(port)
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        state.upstream_addr = None;
        state.downstream_addr = None;
        state.upstream_id.clear();
        state.downstream_id.clear();
        drop(state);
        drop(self.socket.lock().unwrap().take());
        self.done.notify_waiters();
        self.wake.notify_waiters();
        let mut state = self.state.lock().unwrap();
        state.role = OverlayRole::None;
        state.seen_seq.clear();
        state.link_keys.clear();
        drop(state);
        self.rlog("info", "P2P overlay stopped");
    }

    pub fn rlog(&self, level: &str, message: impl AsRef<str>) {
        overlay_log(level, message);
    }

    pub fn node_id(&self) -> String {
        self.state.lock().unwrap().node_id.clone()
    }

    pub fn set_node_id(&self, id: String) {
        self.state.lock().unwrap().node_id = id;
    }

    pub fn local_port(&self) -> u16 {
        if let Some(socket) = self.socket.lock().unwrap().clone() {
            if let Ok(SocketAddr::V4(address)) = socket.local_addr() {
                if address.port() != 0 {
                    return address.port();
                }
            }
        }
        self.state.lock().unwrap().local_port
    }

    pub fn role(&self) -> OverlayRole {
        self.state.lock().unwrap().role
    }

    pub fn upstream_latency(&self) -> i32 {
        self.state.lock().unwrap().upstream_latency
    }

    pub fn downstream_latency(&self) -> i32 {
        self.state.lock().unwrap().downstream_latency
    }

    pub fn connect_upstream(&self, peer_id: &str, host: &str, port: u16) {
        if !self.running.load(Ordering::Acquire) || host.is_empty() {
            return;
        }
        let address = ov_resolve(host, port);
        let mut state = self.state.lock().unwrap();
        state.upstream_addr = Some(address);
        state.upstream_id = peer_id.to_owned();
        state.role = if state.downstream_addr.is_some() {
            OverlayRole::ChainMiddle
        } else {
            OverlayRole::ChainTail
        };
        drop(state);
        self.rlog(
            "info",
            format!(
                "Upstream connection: {peer_id} at {host}:{port} role {}",
                self.role().as_str()
            ),
        );
        self.send_handshake(address);
    }

    pub fn set_downstream(&self, peer_id: &str, host: &str, port: u16) {
        if !self.running.load(Ordering::Acquire) || host.is_empty() {
            return;
        }
        let address = ov_resolve(host, port);
        let mut state = self.state.lock().unwrap();
        state.downstream_addr = Some(address);
        state.downstream_id = peer_id.to_owned();
        if !matches!(
            state.role,
            OverlayRole::ChainHead | OverlayRole::ChainMiddle
        ) {
            state.role = if state.upstream_addr.is_some() {
                OverlayRole::ChainMiddle
            } else {
                OverlayRole::ChainTail
            };
        }
        drop(state);
        self.rlog(
            "info",
            format!("Downstream set: {peer_id} at {host}:{port}"),
        );
    }

    pub fn become_head(
        &self,
        downstream_peer_id: &str,
        downstream_host: &str,
        downstream_port: u16,
    ) {
        if !self.running.load(Ordering::Acquire) {
            return;
        }
        let address = if !downstream_peer_id.is_empty() && !downstream_host.is_empty() {
            Some(ov_resolve(downstream_host, downstream_port))
        } else {
            None
        };
        let mut state = self.state.lock().unwrap();
        state.role = OverlayRole::ChainHead;
        state.upstream_addr = None;
        state.upstream_id.clear();
        state.downstream_addr = address;
        state.downstream_id = if address.is_some() {
            downstream_peer_id.to_owned()
        } else {
            String::new()
        };
        drop(state);
        if let Some(address) = address {
            self.send_handshake(address);
        }
        self.rlog(
            "info",
            format!(
                "Became chain head, downstream: {}",
                ov_or_nil_string(downstream_peer_id)
            ),
        );
    }

    pub fn switch_to_direct_mode(&self) {
        let mut state = self.state.lock().unwrap();
        state.role = OverlayRole::None;
        state.upstream_addr = None;
        state.downstream_addr = None;
        state.upstream_id.clear();
        state.downstream_id.clear();
        drop(state);
        self.rlog("info", "Switched to direct mode");
    }

    pub fn set_link_key_for_peer(&self, peer_node_id: &str, key: Option<Vec<u8>>) {
        if peer_node_id.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        match key {
            None => {
                state.link_keys.remove(peer_node_id);
            }
            Some(key) if !key.is_empty() => {
                state.link_keys.insert(peer_node_id.to_owned(), key);
            }
            _ => {}
        }
    }

    pub fn link_key_for(&self, node_id: &str) -> Option<Vec<u8>> {
        if node_id.is_empty() {
            return None;
        }
        self.state.lock().unwrap().link_keys.get(node_id).cloned()
    }

    pub fn submit(&self, data: Vec<u8>, from: SocketAddr) {
        let mut state = self.state.lock().unwrap();
        state.queue.push(PacketJob { data, from });
        drop(state);
        self.wake.notify_one();
    }

    pub async fn process_packet(&self, data: &[u8], from: SocketAddr) {
        let json = match overlay_decompress(data) {
            Some(json) => json,
            None => return,
        };
        let mut packet = match OvObject::parse(&json) {
            Ok(packet) => packet,
            Err(error) => {
                self.rlog("debug", format!("Overlay packet process failed: {error}"));
                return;
            }
        };
        let packet_type = ov_string(packet.get("type")).unwrap_or_default();
        let from_id = ov_string(packet.get("from")).unwrap_or_default();
        let key = self.link_key_for(&from_id);
        if key.is_some() && !overlay_verify_and_strip_packet(&mut packet, key.as_deref()) {
            let drop = {
                let mut state = self.state.lock().unwrap();
                state.auth_drop_count = state.auth_drop_count.wrapping_add(1);
                state.auth_drop_count
            };
            if drop == 1 || drop % OVERLAY_AUTH_DROP_LOG_EVERY == 0 {
                self.rlog("warn", format!("Overlay packet from configured peer {from_id} failed MAC verification (drop #{drop})"));
            }
            return;
        }
        match packet_type.as_str() {
            "handshake" => self.handle_handshake(&packet, from).await,
            "ping" => self.handle_ping(&packet, from).await,
            "pong" => self.handle_pong(&packet),
            "data_relay" => self.handle_data_relay(&packet, from).await,
            _ => self.rlog(
                "debug",
                format!("Unknown overlay packet type: {packet_type}"),
            ),
        }
    }

    async fn handle_handshake(&self, packet: &OvObject, from: SocketAddr) {
        if !self.is_known_link_address(from) {
            let drop = {
                let mut state = self.state.lock().unwrap();
                state.auth_drop_count = state.auth_drop_count.wrapping_add(1);
                state.auth_drop_count
            };
            self.rlog(
                "warn",
                format!("Rejected overlay handshake from unknown source {from} (drop #{drop})"),
            );
            return;
        }
        let peer_id = ov_string(packet.get("from")).unwrap_or_default();
        self.rlog("info", format!("Received downstream handshake: {peer_id}"));
        let mut state = self.state.lock().unwrap();
        if matches!(
            state.role,
            OverlayRole::ChainHead | OverlayRole::ChainMiddle
        ) {
            state.downstream_addr = Some(from);
            state.downstream_id = peer_id;
        }
        let handler = state.link_handler.clone();
        drop(state);
        if let Some(handler) = handler {
            handler("ready");
        }
    }

    fn is_known_link_address(&self, from: SocketAddr) -> bool {
        let state = self.state.lock().unwrap();
        state
            .downstream_addr
            .is_none_or(|downstream| ov_same_host(downstream, from))
    }

    async fn handle_ping(&self, packet: &OvObject, sender: SocketAddr) {
        let mut pong = OvObject::new();
        pong.put_string("type", "pong");
        pong.put_string("from", self.node_id());
        pong.put_int("seq", ov_int(packet.get("seq"), 0));
        if let Some(direction) = ov_string(packet.get("dir")) {
            pong.put_string("dir", direction);
        }
        self.send_packet_to(&pong, sender).await;
    }

    fn handle_pong(&self, packet: &OvObject) {
        let now = now_ms();
        let seq = ov_int(packet.get("seq"), -1) as i32;
        let direction = ov_string(packet.get("dir")).unwrap_or_else(|| "up".to_owned());
        let mut state = self.state.lock().unwrap();
        if direction == "down" {
            if state
                .pending_downstream_ping
                .as_ref()
                .is_some_and(|pending| pending.seq == seq)
            {
                if let Some(pending) = state.pending_downstream_ping.take() {
                    state.downstream_latency = (now - pending.timestamp) as i32;
                }
                state.downstream_ping_failures = 0;
            }
        } else if state
            .pending_upstream_ping
            .as_ref()
            .is_some_and(|pending| pending.seq == seq)
        {
            if let Some(pending) = state.pending_upstream_ping.take() {
                state.upstream_latency = (now - pending.timestamp) as i32;
            }
            state.upstream_ping_failures = 0;
        }
    }

    async fn handle_data_relay(&self, packet: &OvObject, from: SocketAddr) {
        let from_id = ov_string(packet.get("from")).unwrap_or_default();
        let seq = ov_int(packet.get("seq"), 0);
        if self.count_seen_for_source(&from_id) >= OVERLAY_PER_SOURCE_SEEN_CAP {
            return;
        }
        let key = format!("{from_id}:{seq}");
        let now = now_ms();
        {
            let mut state = self.state.lock().unwrap();
            if state.seen_seq.contains_key(&key) {
                return;
            }
            state.seen_seq.insert(key, now);
            Self::evict_seen_locked(&mut state.seen_seq, now);
        }
        let to_present = packet.get("to").is_some_and(|value| !value.is_null());
        let to = ov_string(packet.get("to")).unwrap_or_default();
        let priority = ov_string(packet.get("priority")).unwrap_or_else(|| "L2".to_owned());
        let payload = match packet.get("payload") {
            Some(Value::Object(payload)) => ov_to_plain(&Value::Object(payload.clone())),
            Some(_) => return,
            None => Value::Object(Map::new()),
        };
        let node_id = self.node_id();
        let handler = self.state.lock().unwrap().handler.clone();
        if let Some(handler) = handler {
            if !to_present || to == node_id {
                handler(&from_id, &priority, &payload);
            }
        }
        if to_present && to == node_id {
            return;
        }
        let (upstream, downstream) = {
            let state = self.state.lock().unwrap();
            (state.upstream_addr, state.downstream_addr)
        };
        if ov_addr_equal(upstream, from) {
            self.forward_to_downstream(packet).await;
        } else if ov_addr_equal(downstream, from) {
            self.forward_to_upstream(packet).await;
        }
    }

    fn evict_seen_locked(seen: &mut HashMap<String, i64>, now: i64) {
        if seen.len() <= OVERLAY_MAX_SEEN_SEQ_SIZE {
            return;
        }
        let cutoff = now - OVERLAY_SEEN_EVICT_CUTOFF;
        // 先按时间淘汰，再按容量淘汰最旧
        seen.retain(|_, timestamp| *timestamp >= cutoff);
        if seen.len() <= OVERLAY_MAX_SEEN_SEQ_SIZE {
            return;
        }
        let mut entries: Vec<_> = seen
            .iter()
            .map(|(key, timestamp)| (key.clone(), *timestamp))
            .collect();
        entries.sort_by_key(|(_, timestamp)| *timestamp);
        let remove = seen.len() - OVERLAY_MAX_SEEN_SEQ_SIZE;
        for (key, _) in entries.into_iter().take(remove) {
            seen.remove(&key);
        }
    }

    pub fn count_seen_for_source(&self, from: &str) -> usize {
        if from.is_empty() {
            return 0;
        }
        let prefix = format!("{from}:");
        self.state
            .lock()
            .unwrap()
            .seen_seq
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .take(OVERLAY_PER_SOURCE_SEEN_CAP)
            .count()
    }

    async fn forward_to_downstream(&self, packet: &OvObject) {
        let downstream = self.state.lock().unwrap().downstream_addr;
        if let Some(address) = downstream {
            self.send_packet_to(packet, address).await;
        }
    }

    async fn forward_to_upstream(&self, packet: &OvObject) {
        let upstream = self.state.lock().unwrap().upstream_addr;
        if let Some(address) = upstream {
            self.send_packet_to(packet, address).await;
        }
    }

    fn send_handshake(&self, address: SocketAddr) {
        let mut handshake = OvObject::new();
        handshake.put_string("type", "handshake");
        handshake.put_string("from", self.node_id());
        let manager = self.clone();
        tokio::spawn(async move { manager.send_packet_to(&handshake, address).await });
    }

    async fn ping_task(&self) {
        if !self.running.load(Ordering::Acquire) || self.role() == OverlayRole::None {
            return;
        }
        let node_id = self.node_id();
        for direction in ["up", "down"] {
            let address = {
                let state = self.state.lock().unwrap();
                if direction == "up" {
                    state.upstream_addr
                } else {
                    state.downstream_addr
                }
            };
            let Some(address) = address else {
                continue;
            };
            let seq = {
                let mut state = self.state.lock().unwrap();
                let has_current = if direction == "up" {
                    state.pending_upstream_ping.is_some()
                } else {
                    state.pending_downstream_ping.is_some()
                };
                if has_current {
                    if direction == "up" {
                        state.upstream_ping_failures += 1;
                    } else {
                        state.downstream_ping_failures += 1;
                    }
                    let failures = if direction == "up" {
                        state.upstream_ping_failures
                    } else {
                        state.downstream_ping_failures
                    };
                    if failures >= OVERLAY_MAX_PING_FAILURES {
                        let name = if direction == "up" {
                            "Upstream"
                        } else {
                            "Downstream"
                        };
                        self.rlog(
                            "warn",
                            format!("{name} link broken, {failures} consecutive ping failures"),
                        );
                        if direction == "up" {
                            state.upstream_ping_failures = 0;
                            state.pending_upstream_ping = None;
                        } else {
                            state.downstream_ping_failures = 0;
                            state.pending_downstream_ping = None;
                        }
                        let handler = state.link_handler.clone();
                        drop(state);
                        if let Some(handler) = handler {
                            handler(&format!("{direction}stream_timeout"));
                        }
                        return;
                    }
                } else if direction == "up" {
                    state.upstream_ping_failures = 0;
                } else {
                    state.downstream_ping_failures = 0;
                }
                state.packet_seq = state.packet_seq.wrapping_add(1);
                let seq = state.packet_seq;
                let ping = PendingPing {
                    seq,
                    timestamp: now_ms(),
                };
                if direction == "up" {
                    state.pending_upstream_ping = Some(ping);
                } else {
                    state.pending_downstream_ping = Some(ping);
                }
                seq
            };
            let mut ping = OvObject::new();
            ping.put_string("type", "ping");
            ping.put_string("from", node_id.clone());
            ping.put_int("seq", seq as i64);
            ping.put_string("dir", direction);
            self.send_packet_to(&ping, address).await;
        }
    }

    async fn ping_loop(&self) {
        let mut ticker = tokio::time::interval(OVERLAY_PING_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = self.done.notified() => break,
                _ = ticker.tick() => self.ping_task().await,
            }
        }
    }

    async fn read_loop(&self) {
        let mut buffer = vec![0u8; OVERLAY_READ_BUFFER_SIZE];
        while self.running.load(Ordering::Acquire) {
            let socket = self.socket.lock().unwrap().clone();
            let Some(socket) = socket else {
                return;
            };
            match timeout(OVERLAY_READ_TIMEOUT, socket.recv_from(&mut buffer)).await {
                Ok(Ok((length, from))) => self.submit(buffer[..length].to_vec(), from),
                Ok(Err(error)) => {
                    if self.running.load(Ordering::Acquire) {
                        self.rlog("debug", format!("Overlay read socket temp error: {error}"));
                    }
                }
                Err(_) => {}
            }
        }
    }

    async fn io_worker(&self) {
        loop {
            let job = {
                let mut state = self.state.lock().unwrap();
                if state.queue.is_empty() {
                    None
                } else {
                    Some(state.queue.remove(0))
                }
            };
            if let Some(job) = job {
                self.process_packet(&job.data, job.from).await;
                continue;
            }
            tokio::select! {
                _ = self.done.notified() => break,
                _ = self.wake.notified() => {}
            }
        }
    }

    pub async fn send_packet(&self, packet: &OvObject) {
        let (role, upstream_id, downstream_id) = {
            let state = self.state.lock().unwrap();
            (
                state.role,
                state.upstream_id.clone(),
                state.downstream_id.clone(),
            )
        };
        match role {
            OverlayRole::ChainHead => self.forward_to_downstream(packet).await,
            OverlayRole::ChainTail => self.forward_to_upstream(packet).await,
            OverlayRole::ChainMiddle => {
                let to_present = packet.get("to").is_some_and(|value| !value.is_null());
                let to = ov_string(packet.get("to")).unwrap_or_default();
                if !to_present || (to != upstream_id && to != downstream_id) {
                    self.forward_to_upstream(packet).await;
                    self.forward_to_downstream(packet).await;
                } else if to == upstream_id {
                    self.forward_to_upstream(packet).await;
                } else {
                    self.forward_to_downstream(packet).await;
                }
            }
            OverlayRole::None => {}
        }
    }

    pub async fn send_packet_to(&self, packet: &OvObject, address: SocketAddr) {
        let socket = self.socket.lock().unwrap().clone();
        let Some(socket) = socket else {
            return;
        };
        let payload = match overlay_compress(&packet.marshal_gson()) {
            Ok(payload) => payload,
            Err(error) => {
                self.rlog("debug", format!("Send packet to {address} failed: {error}"));
                return;
            }
        };
        let framed = overlay_frame_packet(&payload);
        if let Err(error) = socket.send_to(&framed, address).await {
            self.rlog("debug", format!("Send packet to {address} failed: {error}"));
        }
    }
}

pub fn overlay_compress(data: &[u8]) -> Result<Vec<u8>, io::Error> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    std::io::Write::write_all(&mut encoder, data)?;
    encoder.finish()
}

pub fn overlay_decompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 {
        return None;
    }
    let payload_len = i32::from_be_bytes(data[..4].try_into().ok()?) as isize;
    if payload_len <= 0 || payload_len > (data.len() - 4) as isize {
        return None;
    }
    let end = 4usize.checked_add(payload_len as usize)?;
    let output = overlay_read_bounded(data.get(4..end)?, OVERLAY_MAX_DECOMPRESSED_LEN);
    if output.is_none() {
        let drops = OVERLAY_DECOMPRESS_DROP_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        overlay_log(
            "warn",
            format!("Overlay packet decompressed size exceeded {OVERLAY_MAX_DECOMPRESSED_LEN} bytes, dropped (drop #{drops})"),
        );
    }
    output
}

pub fn overlay_read_bounded(compressed: &[u8], limit: usize) -> Option<Vec<u8>> {
    let decoder = MultiGzDecoder::new(compressed);
    let mut output = Vec::new();
    let mut bounded = decoder.take(limit as u64 + 1);
    if bounded.read_to_end(&mut output).is_err() {
        return None;
    }
    if output.len() > limit {
        None
    } else {
        Some(output)
    }
}

pub fn overlay_frame_packet(compressed: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(4 + compressed.len());
    framed.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    framed.extend_from_slice(compressed);
    framed
}

pub fn ov_resolve(host: &str, port: u16) -> SocketAddr {
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))
}

pub fn ov_same_host(left: SocketAddr, right: SocketAddr) -> bool {
    left.ip() == right.ip() && !left.ip().is_unspecified()
}

pub fn ov_addr_equal(left: Option<SocketAddr>, right: SocketAddr) -> bool {
    left == Some(right)
}

pub fn ov_or_nil_string(value: &str) -> &str {
    if value.is_empty() {
        "none"
    } else {
        value
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as i64)
}

#[cfg(test)]
pub(crate) fn packet_relay(from: &str, seq: i64, to: Option<&str>, payload: Value) -> OvObject {
    let mut packet = OvObject::new();
    packet.put_string("type", "data_relay");
    packet.put_string("from", from);
    packet.put_int("seq", seq);
    if let Some(to) = to {
        packet.put_string("to", to);
    }
    packet.put("payload", payload);
    packet
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::time::sleep;

    #[test]
    fn ordered_json_preserves_gson_escaping_and_signature() {
        let mut packet = OvObject::new();
        packet.put_string("type", "data_relay");
        packet.put_string("from", "node<&");
        packet.put_int("seq", 7);
        packet.put_bool("flag", true);
        packet.put("nil", Value::Null);
        assert_eq!(
            String::from_utf8(packet.marshal_gson()).unwrap(),
            r#"{"type":"data_relay","from":"node\u003c\u0026","seq":7,"flag":true,"nil":null}"#
        );
        let unsigned = packet.marshal_gson();
        overlay_sign_packet(&mut packet, Some(b"secret"));
        assert_eq!(packet.keys.last().map(String::as_str), Some("mac"));
        assert_eq!(
            ov_string(packet.get("mac")).as_deref(),
            Some("900496c952f9c4a2")
        );
        assert!(overlay_verify_and_strip_packet(
            &mut packet,
            Some(b"secret")
        ));
        assert_eq!(packet.marshal_gson(), unsigned);
        assert!(!packet.has("mac"));
    }

    #[test]
    fn hmac_rejects_tampering_and_missing_mac() {
        let mut packet = OvObject::new();
        packet.put_string("type", "ping");
        overlay_sign_packet(&mut packet, Some(b"key"));
        packet.put_int("seq", 2);
        assert!(!overlay_verify_and_strip_packet(&mut packet, Some(b"key")));
        let mut missing = OvObject::new();
        missing.put_string("type", "ping");
        assert!(!overlay_verify_and_strip_packet(&mut missing, Some(b"key")));
    }

    #[test]
    fn ordered_parser_handles_duplicates_and_escaped_unicode() {
        let packet = OvObject::parse(br#"{"a":"\u4f60\u597d","a":2,"n":1.25}"#).unwrap();
        assert_eq!(packet.keys, ["a", "n"]);
        assert_eq!(ov_string(packet.get("a")).as_deref(), Some("2"));
        assert_eq!(ov_int(packet.get("n"), 0), 1);
    }

    #[test]
    fn frame_and_bounded_decompression_match_limits() {
        let raw = vec![b'x'; OVERLAY_MAX_DECOMPRESSED_LEN];
        assert!(overlay_read_bounded(
            &overlay_compress(&raw).unwrap(),
            OVERLAY_MAX_DECOMPRESSED_LEN
        )
        .is_some());
        let oversized = vec![b'x'; OVERLAY_MAX_DECOMPRESSED_LEN + 1];
        let compressed = overlay_compress(&oversized).unwrap();
        assert!(overlay_read_bounded(&compressed, OVERLAY_MAX_DECOMPRESSED_LEN).is_none());
        let framed = overlay_frame_packet(&compressed);
        assert!(overlay_decompress(&framed).is_none());
        assert!(overlay_decompress(&framed[..3]).is_none());
    }

    // 阻塞 recv_from 会占死单线程 runtime，必须多线程
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn local_loopback_handshake_ping_and_relay_dedup() {
        let manager = OverlayManager::with_log("node_a", 0);
        let received = Arc::new(Mutex::new(Vec::new()));
        let output = received.clone();
        let manager_handler = manager.clone();
        manager
            .start(
                Arc::new(move |from, priority, payload| {
                    output.lock().unwrap().push((
                        from.to_owned(),
                        priority.to_owned(),
                        payload.clone(),
                    ));
                }),
                Arc::new(move |reason| {
                    manager_handler.rlog("info", reason);
                }),
            )
            .unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let mut handshake = OvObject::new();
        handshake.put_string("type", "handshake");
        handshake.put_string("from", "node_b");
        manager.send_packet_to(&handshake, peer_addr).await;
        let mut buffer = [0u8; OVERLAY_READ_BUFFER_SIZE];
        let (length, source) = peer.recv_from(&mut buffer).unwrap();
        assert_eq!(source.port(), manager.local_port());
        let packet = OvObject::parse(&overlay_decompress(&buffer[..length]).unwrap()).unwrap();
        assert_eq!(ov_string(packet.get("type")).as_deref(), Some("handshake"));
        manager.switch_to_direct_mode();
        manager.become_head("", "", 0);
        manager.set_downstream("node_b", "127.0.0.1", peer_addr.port());
        let relay = packet_relay("node_b", 1, None, json!({"ok":true}));
        for _ in 0..2 {
            let framed = overlay_frame_packet(&overlay_compress(&relay.marshal_gson()).unwrap());
            peer.send_to(&framed, source).unwrap();
        }
        sleep(Duration::from_millis(50)).await;
        assert_eq!(received.lock().unwrap().len(), 1);
        assert_eq!(manager.count_seen_for_source("node_b"), 1);
        let mut ping = OvObject::new();
        ping.put_string("type", "ping");
        ping.put_int("seq", 9);
        let framed = overlay_frame_packet(&overlay_compress(&ping.marshal_gson()).unwrap());
        peer.send_to(&framed, source).unwrap();
        // ping_loop 也会向 peer 发 ping，须读到 pong 为止
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let pong = loop {
            assert!(std::time::Instant::now() < deadline, "等待 pong 超时");
            let (length, _) = peer.recv_from(&mut buffer).unwrap();
            let Ok(parsed) = OvObject::parse(&overlay_decompress(&buffer[..length]).unwrap())
            else {
                continue;
            };
            if ov_string(parsed.get("type")).as_deref() == Some("pong") {
                break parsed;
            }
        };
        assert_eq!(ov_int(pong.get("seq"), 0), 9);
        manager.stop();
    }

    // 阻塞 recv_from 会占死单线程 runtime，必须多线程
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn configured_peer_requires_valid_hmac_on_loopback() {
        let manager = OverlayManager::with_log("node_a", 0);
        manager
            .start(Arc::new(|_, _, _| {}), Arc::new(|_| {}))
            .unwrap();
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut packet = OvObject::new();
        packet.put_string("type", "ping");
        packet.put_string("from", "node_b");
        packet.put_int("seq", 3);
        manager.set_link_key_for_peer("node_b", Some(b"secret".to_vec()));
        let framed = overlay_frame_packet(&overlay_compress(&packet.marshal_gson()).unwrap());
        peer.send_to(
            &framed,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), manager.local_port()),
        )
        .unwrap();
        sleep(Duration::from_millis(30)).await;
        overlay_sign_packet(&mut packet, Some(b"secret"));
        let framed = overlay_frame_packet(&overlay_compress(&packet.marshal_gson()).unwrap());
        peer.send_to(
            &framed,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), manager.local_port()),
        )
        .unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buffer = [0u8; OVERLAY_READ_BUFFER_SIZE];
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(std::time::Instant::now() < deadline, "等待 pong 超时");
            let (length, _) = peer.recv_from(&mut buffer).unwrap();
            let Ok(parsed) = OvObject::parse(&overlay_decompress(&buffer[..length]).unwrap())
            else {
                continue;
            };
            if ov_string(parsed.get("type")).as_deref() == Some("pong") {
                break;
            }
        }
    }

    #[test]
    fn source_cap_and_oldest_eviction_are_enforced() {
        let mut seen = HashMap::new();
        for index in 0..=OVERLAY_MAX_SEEN_SEQ_SIZE {
            seen.insert(format!("node:{index}"), 1);
        }
        OverlayManager::evict_seen_locked(&mut seen, 1);
        assert_eq!(seen.len(), OVERLAY_MAX_SEEN_SEQ_SIZE);
        for index in 0..OVERLAY_PER_SOURCE_SEEN_CAP {
            seen.insert(format!("other:{index}"), 2);
        }
        let manager = OverlayManager::with_log("node", 0);
        manager.state.lock().unwrap().seen_seq = seen;
        assert_eq!(
            manager.count_seen_for_source("other"),
            OVERLAY_PER_SOURCE_SEEN_CAP
        );
    }
}
