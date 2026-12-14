//! upnp.rs — IGD 端口映射（upnp.go / UPnPManager.java 迁移）。
//!
//! 最小实现：SSDP 发现 → 设备描述解析 → SOAP AddPortMapping /
//! DeletePortMapping；3600s 租约 + 50 分钟续租；停机清理。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::task::AbortHandle;

use super::LogFn;

// ---- 常量（逐条照抄 upnp.go:34-55）----

/// SSDP 组播地址
pub const UPNP_SSDP_ADDR: &str = "239.255.255.250";
/// SSDP 端口
pub const UPNP_SSDP_PORT: u16 = 1900;
/// 搜索超时 1500ms
pub const UPNP_SEARCH_TIMEOUT: Duration = Duration::from_millis(1500);
/// DESCRIPTION/SOAP 超时 3000ms
pub const UPNP_HTTP_TIMEOUT: Duration = Duration::from_millis(3000);
/// 网关与本机 IP 缓存 60s
pub const UPNP_CACHE_DURATION: Duration = Duration::from_secs(60);
/// 续租提前量 50 分钟
pub const UPNP_RENEW_LEAD: Duration = Duration::from_secs(50 * 60);
/// 租约秒数 3600
pub const UPNP_LEASE_SECONDS: u32 = 3600;
/// SSDP 收包缓冲 4096B
pub const UPNP_SSDP_BUF_SIZE: usize = 4096;
/// 发现整体等待 2000ms
pub const UPNP_JOIN_TIMEOUT: Duration = Duration::from_millis(2000);
/// 响应体读取上限 4MB
pub const UPNP_READ_BODY_MAX: usize = 4 << 20;

/// 两条 M-SEARCH 报文（:305-308），顺序照抄。
pub const UPNP_SEARCH_MESSAGES: [&str; 2] = [
    "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\n\r\n",
    "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nST: urn:schemas-upnp-org:service:WANIPConnection:1\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\n\r\n",
];

/// SOAP 信封头（三处字面量相同，提取为常量）
pub const UPNP_ENVELOPE_HEAD: &str = "<?xml version=\"1.0\"?>\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\n<s:Body>";

// ---- 错误 ----

/// UPnP 失败原因（明确错误，不静默降级）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpnpError {
    #[error("upnp: 未发现网关设备")]
    NoGateway,
    #[error("upnp: 无本机 IPv4 地址")]
    NoLocalIp,
    #[error("upnp: 协议非法 {0}（只接受 TCP/UDP）")]
    InvalidProtocol(String),
    #[error("upnp: SSDP 发送失败: {0}")]
    Ssdp(String),
    #[error("upnp: 设备描述解析失败: {0}")]
    Parse(String),
    #[error("upnp: HTTP 请求失败: {0}")]
    Http(String),
}

// ---- 数据结构 ----

/// 网关三要素（record GatewayInfo）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpnpGateway {
    pub base_url: String,
    pub control_url: String,
    pub service_type: String,
}

/// 映射结果（record UPnPResult）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpnpResult {
    /// 是否找到网关
    pub available: bool,
    /// 映射是否成功
    pub success: bool,
    /// 请求的外部端口
    pub external_port: u16,
}

impl UpnpResult {
    fn no_gateway(port: u16) -> Self {
        Self {
            available: false,
            success: false,
            external_port: port,
        }
    }
    fn failed(port: u16) -> Self {
        Self {
            available: true,
            success: false,
            external_port: port,
        }
    }
    fn ok(port: u16) -> Self {
        Self {
            available: true,
            success: true,
            external_port: port,
        }
    }
}

// ---- 进程级状态 ----

struct UpnpState {
    gateway: Option<UpnpGateway>,
    gateway_at_ms: i64,
    local_ip: String,
    local_at_ms: i64,
    /// key = `port_protocol`
    mapped: HashMap<String, ()>,
    /// key = `internal_external_protocol` → 续租任务
    renew: HashMap<String, AbortHandle>,
    stopped: bool,
    startup_attempted: bool,
    logf: Option<LogFn>,
}

static STATE: OnceLock<Mutex<UpnpState>> = OnceLock::new();

fn state() -> &'static Mutex<UpnpState> {
    STATE.get_or_init(|| {
        Mutex::new(UpnpState {
            gateway: None,
            gateway_at_ms: 0,
            local_ip: String::new(),
            local_at_ms: 0,
            mapped: HashMap::new(),
            renew: HashMap::new(),
            stopped: false,
            startup_attempted: false,
            logf: None,
        })
    })
}

/// 挂日志出口（不挂则静默）。
pub fn set_upnp_log(logf: Option<LogFn>) {
    state().lock().unwrap().logf = logf;
}

fn upnp_log(level: &str, msg: &str) {
    let logf = state().lock().ok().and_then(|guard| guard.logf.clone());
    if let Some(f) = logf {
        f(level, msg);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn mapped_key(port: u16, protocol: &str) -> String {
    format!("{port}_{protocol}")
}

fn renew_key(internal: u16, external: u16, protocol: &str) -> String {
    format!("{internal}_{external}_{protocol}")
}

// ---- 对外入口 ----

/// TCP 映射（openPort(port, description)）。
pub async fn upnp_open_port(port: u16, description: &str) -> Result<UpnpResult, UpnpError> {
    upnp_open_port_proto(port, description, "TCP").await
}

/// UDP 映射（openUdpPort）。
pub async fn upnp_open_udp_port(port: u16, description: &str) -> Result<UpnpResult, UpnpError> {
    upnp_open_port_proto(port, description, "UDP").await
}

/// 映射主体（openPort(port, description, protocol)，:67-99）。
pub async fn upnp_open_port_proto(
    port: u16,
    description: &str,
    protocol: &str,
) -> Result<UpnpResult, UpnpError> {
    if protocol != "TCP" && protocol != "UDP" {
        return Err(UpnpError::InvalidProtocol(protocol.to_string())); // :69
    }
    let Some(gateway) = cached_gateway().await? else {
        upnp_log("info", "upnp_no_gateway"); // :75
        return Ok(UpnpResult::no_gateway(port));
    };
    let local_ip = cached_local_ip().await?;
    if local_ip.is_empty() {
        upnp_log("warn", "upnp_no_local_ip"); // :80
        return Ok(UpnpResult::failed(port));
    }
    let body = build_add_port_mapping(port, &local_ip, description, protocol);
    let response = send_soap(&gateway, "AddPortMapping", &body).await?;
    if !response.is_empty() && !response.contains("errorCode") {
        state()
            .lock()
            .unwrap()
            .mapped
            .insert(mapped_key(port, protocol), ()); // :86
        upnp_log(
            "info",
            &format!("upnp_port_opened protocol={protocol} port={port}"), // :87
        );
        return Ok(UpnpResult::ok(port));
    }
    upnp_log(
        "warn",
        &format!("upnp_port_open_failed protocol={protocol} port={port}"), // :90
    );
    Ok(UpnpResult::failed(port))
}

/// 关 TCP 映射（closePort(port)）。
pub async fn upnp_close_port(port: u16) {
    upnp_close_port_proto(port, "TCP").await;
}

/// 关 UDP 映射（closeUdpPort）。
pub async fn upnp_close_udp_port(port: u16) {
    upnp_close_port_proto(port, "UDP").await;
}

/// 关映射主体（:109-132）。
pub async fn upnp_close_port_proto(port: u16, protocol: &str) {
    let key = mapped_key(port, protocol);
    let is_mapped = state().lock().unwrap().mapped.contains_key(&key);
    if is_mapped {
        match cached_gateway().await {
            Ok(Some(gateway)) => {
                let body = build_delete_port_mapping(port, protocol);
                // :118 返回值不判（模组同样不判）
                let _ = send_soap(&gateway, "DeletePortMapping", &body).await;
                state().lock().unwrap().mapped.remove(&key); // :119
                upnp_log(
                    "info",
                    &format!("upnp_port_closed protocol={protocol} port={port}"), // :120
                );
            }
            Ok(None) => {}
            Err(error) => {
                upnp_log("error", &format!("upnp_close_error err={error}")); // :122
            }
        }
    }
    // :126-131 只摘续租键不 cancel：任务下拍发现键已不在即自退
    drop_renew_keys(port, protocol);
}

/// 停续租并清空全部任务（stop()，:134-145）。幂等。
pub fn upnp_stop() {
    let aborts: Vec<AbortHandle> = {
        let mut guard = state().lock().unwrap();
        if guard.stopped {
            return;
        }
        guard.stopped = true;
        guard.renew.drain().map(|(_, handle)| handle).collect()
    };
    for handle in aborts {
        handle.abort(); // :140-142 f.cancel(false)
    }
}

/// 复位全部状态（用例间互不污染；同时取消续租任务）。
pub fn reset_upnp_state() {
    let aborts: Vec<AbortHandle> = {
        let mut guard = state().lock().unwrap();
        guard.stopped = false;
        guard.startup_attempted = false;
        guard.gateway = None;
        guard.gateway_at_ms = 0;
        guard.local_ip.clear();
        guard.local_at_ms = 0;
        guard.mapped.clear();
        guard.renew.drain().map(|(_, handle)| handle).collect()
    };
    for handle in aborts {
        handle.abort();
    }
}

/// 带 3600s 租约的 UDP 映射 + 50 分钟续租（:147-177）。
pub async fn upnp_add_port_mapping(
    internal_port: u16,
    external_port: u16,
) -> Result<bool, UpnpError> {
    let key = renew_key(internal_port, external_port, "UDP"); // :148
    let Some(gateway) = cached_gateway().await? else {
        upnp_log("info", "upnp_no_gateway"); // :152
        return Ok(false);
    };
    let local_ip = cached_local_ip().await?;
    if local_ip.is_empty() {
        upnp_log("warn", "upnp_no_local_ip"); // :157
        return Ok(false);
    }
    let body = build_add_port_mapping_lease(
        internal_port,
        external_port,
        &local_ip,
        "VoxLink",
        "UDP",
        UPNP_LEASE_SECONDS, // :160
    );
    let response = send_soap(&gateway, "AddPortMapping", &body).await?;
    if !response.is_empty() && !response.contains("errorCode") {
        state()
            .lock()
            .unwrap()
            .mapped
            .insert(mapped_key(external_port, "UDP"), ()); // :163
        schedule_renewal(&key, internal_port, external_port); // :165
        return Ok(true);
    }
    upnp_log(
        "warn",
        &format!("upnp_udp_mapping_failed port={external_port}"), // :168
    );
    Ok(false)
}

/// 内外部同端口（addPortMapping(port)）。
pub async fn upnp_add_port_mapping_port(port: u16) -> Result<bool, UpnpError> {
    upnp_add_port_mapping(port, port).await
}

/// 启动期预发现（:264-301）：只暖两个缓存，进程内只跑一次。
pub async fn upnp_try_map_at_startup() {
    let should_run = {
        let mut guard = state().lock().unwrap();
        if guard.startup_attempted {
            false
        } else {
            guard.startup_attempted = true;
            true
        }
    };
    if !should_run {
        return;
    }
    upnp_log("info", "upnp_startup_prediscovery_begin"); // :299
    let started = std::time::Instant::now();
    match cached_gateway().await {
        Ok(Some(_)) => {}
        Ok(None) => {
            upnp_log(
                "info",
                &format!(
                    "upnp_startup_prediscovery_no_gateway elapsed_ms={}",
                    started.elapsed().as_millis() // :279-281
                ),
            );
            return;
        }
        Err(error) => {
            upnp_log(
                "warn",
                &format!("upnp_startup_prediscovery_exception err={error}"), // :294-295
            );
            return;
        }
    }
    match cached_local_ip().await {
        Ok(ip) if !ip.is_empty() => {
            upnp_log(
                "info",
                &format!(
                    "upnp_startup_prediscovery_ok elapsed_ms={}",
                    started.elapsed().as_millis()
                ),
            );
        }
        Ok(_) => {
            upnp_log(
                "warn",
                &format!(
                    "upnp_startup_prediscovery_no_local_ip elapsed_ms={}", // :284-288
                    started.elapsed().as_millis()
                ),
            );
        }
        Err(error) => {
            upnp_log(
                "warn",
                &format!("upnp_startup_prediscovery_exception err={error}"),
            );
        }
    }
}

// ---- 缓存 ----

/// 命中 60s 缓存则复用，否则重新发现（:236-248）。
pub async fn cached_gateway() -> Result<Option<UpnpGateway>, UpnpError> {
    {
        let guard = state().lock().unwrap();
        if let Some(gateway) = &guard.gateway {
            if now_ms() - guard.gateway_at_ms < UPNP_CACHE_MS {
                return Ok(Some(gateway.clone()));
            }
        }
    }
    let gateway = discover_gateway().await?;
    if let Some(found) = &gateway {
        let mut guard = state().lock().unwrap();
        guard.gateway = Some(found.clone());
        guard.gateway_at_ms = now_ms();
    }
    Ok(gateway)
}

const UPNP_CACHE_MS: i64 = 60_000;

/// 本机 IPv4 的 60s 缓存（:250-262）。
pub async fn cached_local_ip() -> Result<String, UpnpError> {
    {
        let guard = state().lock().unwrap();
        if !guard.local_ip.is_empty() && now_ms() - guard.local_at_ms < UPNP_CACHE_MS {
            return Ok(guard.local_ip.clone());
        }
    }
    let ip = local_ip().await?;
    if !ip.is_empty() {
        let mut guard = state().lock().unwrap();
        guard.local_ip = ip.clone();
        guard.local_at_ms = now_ms();
    }
    Ok(ip)
}

// ---- SSDP 发现 ----

/// 发 M-SEARCH 收 LOCATION，首个解析成功者胜（:303-413）。
/// 返回 None 表示未发现，不当作错误。
pub async fn discover_gateway() -> Result<Option<UpnpGateway>, UpnpError> {
    let bind_addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|error| UpnpError::Ssdp(error.to_string()))?;
    let target: SocketAddr = format!("{UPNP_SSDP_ADDR}:{UPNP_SSDP_PORT}")
        .parse()
        .map_err(|_| UpnpError::Ssdp("组播地址非法".to_string()))?;
    for message in UPNP_SEARCH_MESSAGES {
        socket
            .send_to(message.as_bytes(), target)
            .await
            .map_err(|error| UpnpError::Ssdp(error.to_string()))?;
    }
    let deadline = tokio::time::Instant::now() + UPNP_SEARCH_TIMEOUT;
    let mut buf = vec![0u8; UPNP_SSDP_BUF_SIZE];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let received = match tokio::time::timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok(value)) => value,
            // 超时或收包错误都收口（模组 :367-375 同样 return）
            _ => return Ok(None),
        };
        let (count, _from) = received;
        let response = String::from_utf8_lossy(&buf[..count]).into_owned();
        let location = extract_header(&response, "LOCATION"); // :345
        if location.is_empty() {
            continue;
        }
        if let Some(gateway) = parse_gateway(&location).await {
            return Ok(Some(gateway)); // :347-349
        }
    }
}

/// 本机默认路由的 IPv4（getLocalIp 的最小实现）。
pub async fn local_ip() -> Result<String, UpnpError> {
    // 不发包：UDP connect 只选路
    let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|error| UpnpError::Ssdp(error.to_string()))?;
    probe
        .connect(format!("{UPNP_SSDP_ADDR}:{UPNP_SSDP_PORT}"))
        .await
        .map_err(|error| UpnpError::Ssdp(error.to_string()))?;
    let address = probe
        .local_addr()
        .map_err(|error| UpnpError::Ssdp(error.to_string()))?;
    match address.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Ok(ip.to_string()),
        _ => Ok(String::new()),
    }
}

// ---- 设备描述解析 ----

/// GET LOCATION 抽 serviceType + controlURL（:415-482，索引式截取）。
pub async fn parse_gateway(location: &str) -> Option<UpnpGateway> {
    let url = url_parts(location)?;
    if url.scheme != "http" && url.scheme != "https" {
        return None; // :418 非 http(s) 视为解析失败
    }
    let client = http_client();
    let response = client.get(location).send().await.ok()?; // :419-420
    let body = read_body_limited(response).await?; // :423-424
    parse_gateway_document(&body, &url)
}

/// 设备描述 URL 三要素（测试可见）。
pub struct UrlParts {
    pub scheme: String,
    pub host: String,
    pub port: String,
}

fn url_parts(location: &str) -> Option<UrlParts> {
    let (scheme, rest) = location.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host.to_string(), port.to_string())
        }
        _ => (authority.to_string(), String::new()),
    };
    if host.is_empty() {
        return None;
    }
    let port = if port.is_empty() {
        if scheme == "http" {
            "80".to_string()
        } else {
            "443".to_string()
        }
    } else {
        port
    };
    Some(UrlParts {
        scheme: scheme.to_string(),
        host,
        port,
    })
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(UPNP_HTTP_TIMEOUT)
        .build()
        .unwrap_or_default()
}

async fn read_body_limited(response: reqwest::Response) -> Option<String> {
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > UPNP_READ_BODY_MAX {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// 设备描述 XML 的索引式截取（:431-475）。
pub fn parse_gateway_document(doc: &str, url: &UrlParts) -> Option<UpnpGateway> {
    let st_idx = doc
        .find(":WANIPConnection:")
        .or_else(|| doc.find(":WANPPPConnection:"))?; // :431-434
    let mut type_start = doc[..st_idx + 1].rfind("<serviceType>").map(|i| i as i64);
    if type_start.is_none() {
        type_start = doc[..st_idx + 1].rfind(":serviceType>").map(|i| i as i64);
    }
    let from = type_start.map(|value| value as usize).unwrap_or(0);
    let mut type_end = index_of_from(doc, "</serviceType>", from); // :442
    if type_end < 0 {
        if let Some(start) = type_start {
            let gt = index_of_from(doc, ">", start as usize);
            if gt >= 0 {
                // :443-448 命名空间闭合兜底
                let ns_end = index_of_from(doc, ":serviceType>", (gt + 1) as usize);
                if ns_end > 0 {
                    type_end = doc[..(ns_end as usize + 1)]
                        .rfind("</")
                        .map(|i| i as i64)
                        .unwrap_or(-1);
                }
            }
        }
    }
    let start = type_start?;
    if type_end <= start {
        return None;
    }
    let gt = index_of_from(doc, ">", start as usize);
    if gt < 0 || (gt as usize + 1) > type_end as usize {
        return None;
    }
    let service_type = doc[(gt + 1) as usize..type_end as usize].to_string(); // :451

    let url_from = if type_end >= 0 { type_end as usize } else { 0 }; // :454
    let mut url_start = index_of_from(doc, "<controlURL>", url_from);
    if url_start < 0 {
        url_start = index_of_from(doc, ":controlURL>", url_from); // :455-457
    }
    if url_start < 0 {
        return None;
    }
    let mut url_end = index_of_from(doc, "</controlURL>", url_start as usize); // :459
    if url_end < 0 {
        let gt = index_of_from(doc, ">", url_start as usize);
        if gt >= 0 {
            // :460-465 命名空间闭合兜底
            let ns_end = index_of_from(doc, ":controlURL>", (gt + 1) as usize);
            if ns_end > 0 {
                url_end = doc[..(ns_end as usize + 1)]
                    .rfind("</")
                    .map(|i| i as i64)
                    .unwrap_or(-1);
            }
        }
    }
    if url_end <= url_start {
        return None;
    }
    let gt = index_of_from(doc, ">", url_start as usize);
    if gt < 0 || (gt as usize + 1) > url_end as usize {
        return None;
    }
    let control_url = doc[(gt + 1) as usize..url_end as usize].to_string(); // :468
    Some(UpnpGateway {
        base_url: format!("{}://{}:{}", url.scheme, url.host, url.port), // :474
        control_url,
        service_type,
    })
}

/// Java String.indexOf(str, from)。
fn index_of_from(haystack: &str, needle: &str, from: usize) -> i64 {
    if from > haystack.len() {
        return -1;
    }
    match haystack[from..].find(needle) {
        Some(offset) => (from + offset) as i64,
        None => -1,
    }
}

// ---- SOAP ----

/// 向 controlURL POST 一个 SOAP 信封（:484-508）。
/// HTTP>=400 返回空串（等价模组的 null 路径）。
pub async fn send_soap(
    gateway: &UpnpGateway,
    action: &str,
    body: &str,
) -> Result<String, UpnpError> {
    let endpoint = format!("{}{}", gateway.base_url, gateway.control_url); // :485
    let client = http_client();
    let response = client
        .post(&endpoint)
        .header("Content-Type", "text/xml; charset=utf-8") // :491
        .header(
            "SOAPAction",
            format!("\"{}#{}\"", gateway.service_type, action), // :492
        )
        .body(body.to_string())
        .send()
        .await
        .map_err(|error| UpnpError::Http(error.to_string()))?;
    if response.status().as_u16() >= 400 {
        return Ok(String::new()); // :498-501
    }
    read_body_limited(response)
        .await
        .ok_or_else(|| UpnpError::Http("响应体读取失败".to_string())) // :503-504
}

// ---- SOAP 请求体（:510-552）----

/// 描述字段 XML 转义（:511-513）：& 必须最先替换。
pub fn escape_desc(description: Option<&str>) -> String {
    match description {
        None => "VoxLink".to_string(), // :511 description != null ? ... : "VoxLink"
        Some(text) => text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;"),
    }
}

/// 外部=内部、NewLeaseDuration=0（:510-525）。
pub fn build_add_port_mapping(
    port: u16,
    local_ip: &str,
    description: &str,
    protocol: &str,
) -> String {
    let safe_desc = escape_desc(Some(description));
    format!(
        "{UPNP_ENVELOPE_HEAD}<m:AddPortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{protocol}</NewProtocol><NewInternalPort>{port}</NewInternalPort><NewInternalClient>{local_ip}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{safe_desc}</NewPortMappingDescription><NewLeaseDuration>0</NewLeaseDuration></m:AddPortMapping></s:Body></s:Envelope>"
    )
}

/// 内外端口可不同、带租约（:527-544）。
pub fn build_add_port_mapping_lease(
    internal_port: u16,
    external_port: u16,
    local_ip: &str,
    description: &str,
    protocol: &str,
    lease_duration: u32,
) -> String {
    let safe_desc = escape_desc(Some(description));
    format!(
        "{UPNP_ENVELOPE_HEAD}<m:AddPortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{external_port}</NewExternalPort><NewProtocol>{protocol}</NewProtocol><NewInternalPort>{internal_port}</NewInternalPort><NewInternalClient>{local_ip}</NewInternalClient><NewEnabled>1</NewEnabled><NewPortMappingDescription>{safe_desc}</NewPortMappingDescription><NewLeaseDuration>{lease_duration}</NewLeaseDuration></m:AddPortMapping></s:Body></s:Envelope>"
    )
}

/// 删除映射（:546-552）。
pub fn build_delete_port_mapping(port: u16, protocol: &str) -> String {
    format!(
        "{UPNP_ENVELOPE_HEAD}<m:DeletePortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\"><NewRemoteHost></NewRemoteHost><NewExternalPort>{port}</NewExternalPort><NewProtocol>{protocol}</NewProtocol></m:DeletePortMapping></s:Body></s:Envelope>"
    )
}

// ---- SSDP 报文头抽取（:554-577）----

/// 大小写不敏感地在行首找 `header:`，取值并 trim；空串等价 null。
pub fn extract_header(response: &str, header: &str) -> String {
    let search = format!("{}:", header.to_ascii_lowercase());
    let lower = response.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = search.as_bytes();
    let mut idx: Option<usize> = None;
    // 边界照抄：末尾那点长度不检
    let limit = bytes.len().saturating_sub(needle.len());
    for i in 0..limit {
        if bytes[i..].starts_with(needle) && (i == 0 || bytes[i - 1] == b'\n') {
            idx = Some(i); // :560
            break;
        }
    }
    let Some(idx) = idx else {
        return String::new();
    };
    let header_end = idx + needle.len(); // :570
    let rest = &response[header_end..];
    let end = match rest.find("\r\n") {
        Some(position) => position, // :571
        None => match rest.find('\n') {
            // :572-574
            Some(position) => position,
            None => return String::new(),
        },
    };
    if end > 0 {
        rest[..end].trim().to_string() // :576
    } else {
        String::new()
    }
}

// ---- 续租 ----

/// 登记/替换一条映射的续租排期（:179-223）。
fn schedule_renewal(key: &str, internal_port: u16, external_port: u16) {
    let previous = {
        let mut guard = state().lock().unwrap();
        if guard.stopped {
            return; // :180-182 stop 之后不再排
        }
        guard.renew.remove(key) // :183-187 同名键先取消旧任务
    };
    if let Some(handle) = previous {
        handle.abort();
    }
    let task_key = key.to_string();
    let handle = tokio::spawn(async move {
        loop {
            tokio::time::sleep(UPNP_RENEW_LEAD).await;
            let alive = renew_tick(&task_key, internal_port, external_port).await;
            if !alive {
                return;
            }
        }
    })
    .abort_handle();
    state()
        .lock()
        .unwrap()
        .renew
        .insert(key.to_string(), handle); // :222
}

/// 一次续租（:190-218）；返回 false 表示任务应停止。
async fn renew_tick(key: &str, internal_port: u16, external_port: u16) -> bool {
    let mapped = mapped_key(external_port, "UDP"); // :190
    {
        let guard = state().lock().unwrap();
        let still_mapped = guard.mapped.contains_key(&mapped);
        if guard.stopped || !still_mapped {
            // :191-195 键已被摘走则什么都不做
            return false;
        }
    }
    let gateway = match cached_gateway().await {
        Ok(Some(gateway)) => gateway,
        Ok(None) => {
            upnp_log(
                "warn",
                &format!("upnp_renew_skipped internal={internal_port} external={external_port}"),
            );
            return true; // :200-203
        }
        Err(error) => {
            upnp_log("warn", &format!("upnp_renew_exception {error}")); // :216-218
            return true;
        }
    };
    let ip = match cached_local_ip().await {
        Ok(ip) if !ip.is_empty() => ip,
        Ok(_) => {
            upnp_log(
                "warn",
                &format!("upnp_renew_skipped internal={internal_port} external={external_port}"),
            );
            return true;
        }
        Err(error) => {
            upnp_log("warn", &format!("upnp_renew_exception {error}"));
            return true;
        }
    };
    let body = build_add_port_mapping_lease(
        internal_port,
        external_port,
        &ip,
        "VoxLink",
        "UDP",
        UPNP_LEASE_SECONDS, // :204
    );
    match send_soap(&gateway, "AddPortMapping", &body).await {
        Ok(response) if !response.is_empty() && !response.contains("errorCode") => {
            upnp_log(
                "info",
                &format!("upnp_renew_ok internal={internal_port} external={external_port}"), // :214
            );
            true
        }
        Ok(_) => {
            upnp_log(
                "warn",
                &format!("upnp_renew_failed internal={internal_port} external={external_port}"),
            );
            let mut guard = state().lock().unwrap();
            guard.mapped.remove(&mapped); // :208 dropping mapping
            guard.renew.remove(key); // :209-212
            false
        }
        Err(error) => {
            upnp_log("warn", &format!("upnp_renew_exception {error}"));
            true
        }
    }
}

/// 复刻 :126-131 的 removeIf：只摘键，不 cancel。
fn drop_renew_keys(port: u16, protocol: &str) {
    let suffix = format!("_{protocol}");
    let infix = format!("_{port}_");
    let mut guard = state().lock().unwrap();
    guard
        .renew
        .retain(|key, _| !(key.ends_with(&suffix) && key.contains(&infix)));
}

/// cancelRenewal(key)（:225-230）。
pub fn upnp_cancel_renewal(key: &str) {
    let handle = state().lock().unwrap().renew.remove(key);
    if let Some(handle) = handle {
        handle.abort();
    }
}

/// 当前登记的映射键（诊断/测试用）。
pub fn mapped_ports_snapshot() -> Vec<String> {
    let mut keys: Vec<String> = state().lock().unwrap().mapped.keys().cloned().collect();
    keys.sort();
    keys
}

/// 当前续租键（诊断/测试用）。
pub fn renew_keys_snapshot() -> Vec<String> {
    let mut keys: Vec<String> = state().lock().unwrap().renew.keys().cloned().collect();
    keys.sort();
    keys
}

/// 直接种入网关缓存（测试/接线用：跳过 SSDP）。
pub fn seed_gateway_cache(gateway: UpnpGateway, local_ip: Option<String>) {
    let mut guard = state().lock().unwrap();
    guard.gateway = Some(gateway);
    guard.gateway_at_ms = now_ms();
    if let Some(ip) = local_ip {
        guard.local_ip = ip;
        guard.local_at_ms = now_ms();
    }
}

// 测试串行锁必须跨 await 持有，clippy 的保守告警在此不适用
#[allow(clippy::await_holding_lock)]
#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn soap_server(
        status: u16,
        body: &'static str,
    ) -> (String, std::sync::Arc<Mutex<Vec<(String, String, String)>>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(Mutex::new(Vec::new()));
        let store = std::sync::Arc::clone(&captured);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let mut total = Vec::new();
                    let header_end = loop {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        total.extend_from_slice(&buf[..count]);
                        if let Some(position) = find(&total, b"\r\n\r\n") {
                            break position + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&total[..header_end - 4]).into_owned();
                    let mut lines = head.split("\r\n");
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let (soap_action, content_length) = lines
                        .filter_map(|line| line.split_once(':'))
                        .fold((String::new(), 0usize), |mut acc, (key, value)| {
                            if key.eq_ignore_ascii_case("soapaction") {
                                acc.0 = value.trim().to_string();
                            }
                            if key.eq_ignore_ascii_case("content-length") {
                                acc.1 = value.trim().parse().unwrap_or(0);
                            }
                            acc
                        });
                    while total.len() - header_end < content_length {
                        let Ok(count) = stream.read(&mut buf).await else {
                            return;
                        };
                        if count == 0 {
                            break;
                        }
                        total.extend_from_slice(&buf[..count]);
                    }
                    let body_text = String::from_utf8_lossy(&total[header_end..]).into_owned();
                    store.lock().unwrap().push((path, soap_action, body_text));
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\ncontent-type: text/xml\r\ncontent-length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(body.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (address.to_string(), captured)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn gateway_for(address: &str, control: &str) -> UpnpGateway {
        UpnpGateway {
            base_url: format!("http://{address}"),
            control_url: control.to_string(),
            service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
        }
    }

    #[test]
    fn constants_match_go() {
        assert_eq!(UPNP_SSDP_ADDR, "239.255.255.250");
        assert_eq!(UPNP_SSDP_PORT, 1900);
        assert_eq!(UPNP_SEARCH_TIMEOUT, Duration::from_millis(1500));
        assert_eq!(UPNP_HTTP_TIMEOUT, Duration::from_millis(3000));
        assert_eq!(UPNP_CACHE_DURATION, Duration::from_secs(60));
        assert_eq!(UPNP_RENEW_LEAD, Duration::from_secs(50 * 60));
        assert_eq!(UPNP_LEASE_SECONDS, 3600);
        assert_eq!(UPNP_SSDP_BUF_SIZE, 4096);
        assert_eq!(UPNP_JOIN_TIMEOUT, Duration::from_millis(2000));
        assert_eq!(UPNP_SEARCH_MESSAGES.len(), 2);
        assert!(UPNP_SEARCH_MESSAGES[0].contains("device:InternetGatewayDevice:1"));
        assert!(UPNP_SEARCH_MESSAGES[1].contains("service:WANIPConnection:1"));
        for message in UPNP_SEARCH_MESSAGES {
            assert!(message.ends_with("\r\n\r\n"));
            assert!(message.contains("MX: 3"));
            assert!(message.contains("MAN: \"ssdp:discover\""));
        }
    }

    #[test]
    fn add_port_mapping_is_byte_exact() {
        let got = build_add_port_mapping(25565, "192.0.2.10", "VoxLink-Test", "TCP");
        let want = concat!(
            "<?xml version=\"1.0\"?>\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\n",
            "<s:Body><m:AddPortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\">",
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>25565</NewExternalPort>",
            "<NewProtocol>TCP</NewProtocol><NewInternalPort>25565</NewInternalPort>",
            "<NewInternalClient>192.0.2.10</NewInternalClient><NewEnabled>1</NewEnabled>",
            "<NewPortMappingDescription>VoxLink-Test</NewPortMappingDescription>",
            "<NewLeaseDuration>0</NewLeaseDuration></m:AddPortMapping></s:Body></s:Envelope>"
        );
        assert_eq!(got, want);
    }

    #[test]
    fn add_port_mapping_lease_is_byte_exact() {
        let got = build_add_port_mapping_lease(51600, 51601, "192.0.2.10", "VoxLink", "UDP", 3600);
        let want = concat!(
            "<?xml version=\"1.0\"?>\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\n",
            "<s:Body><m:AddPortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\">",
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>51601</NewExternalPort>",
            "<NewProtocol>UDP</NewProtocol><NewInternalPort>51600</NewInternalPort>",
            "<NewInternalClient>192.0.2.10</NewInternalClient><NewEnabled>1</NewEnabled>",
            "<NewPortMappingDescription>VoxLink</NewPortMappingDescription>",
            "<NewLeaseDuration>3600</NewLeaseDuration></m:AddPortMapping></s:Body></s:Envelope>"
        );
        assert_eq!(got, want);
    }

    #[test]
    fn delete_port_mapping_is_byte_exact() {
        let got = build_delete_port_mapping(25565, "UDP");
        let want = concat!(
            "<?xml version=\"1.0\"?>\n",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\n",
            "<s:Body><m:DeletePortMapping xmlns:m=\"urn:schemas-upnp-org:service:WANIPConnection:1\">",
            "<NewRemoteHost></NewRemoteHost><NewExternalPort>25565</NewExternalPort>",
            "<NewProtocol>UDP</NewProtocol></m:DeletePortMapping></s:Body></s:Envelope>"
        );
        assert_eq!(got, want);
    }

    #[test]
    fn escape_desc_orders_amp_first() {
        assert_eq!(escape_desc(None), "VoxLink");
        assert_eq!(
            escape_desc(Some("a&b<c>d\"e'f")),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
        assert_eq!(escape_desc(Some("plain")), "plain");
    }

    #[test]
    fn extract_header_matches_go_semantics() {
        let response = "HTTP/1.1 200 OK\r\nLOCATION: http://192.0.2.1:5000/rootDesc.xml\r\nST: upnp:rootdevice\r\n\r\n";
        assert_eq!(
            extract_header(response, "LOCATION"),
            "http://192.0.2.1:5000/rootDesc.xml"
        );
        assert_eq!(
            extract_header(response, "location"),
            "http://192.0.2.1:5000/rootDesc.xml"
        );
        assert_eq!(extract_header(response, "ST"), "upnp:rootdevice");
        assert_eq!(extract_header(response, "MISSING"), "");
        // 非行首不匹配
        assert_eq!(extract_header("xLOCATION: nope\r\n", "LOCATION"), "");
        // 只有 \n 收尾
        assert_eq!(
            extract_header("LOCATION: http://a/b\nX: 1\n", "LOCATION"),
            "http://a/b"
        );
        // 空值
        assert_eq!(extract_header("LOCATION: \r\n", "LOCATION"), "");
    }

    #[test]
    fn parse_gateway_document_handles_wan_connection() {
        let doc = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
    <serviceList>
      <service>
        <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
        <controlURL>/ctl/IPConn</controlURL>
      </service>
    </serviceList>
  </device>
</root>"#;
        let url = url_parts("http://192.0.2.1:5000/rootDesc.xml").unwrap();
        let gateway = parse_gateway_document(doc, &url).expect("必须解析成功");
        assert_eq!(gateway.base_url, "http://192.0.2.1:5000");
        assert_eq!(gateway.control_url, "/ctl/IPConn");
        assert_eq!(
            gateway.service_type,
            "urn:schemas-upnp-org:service:WANIPConnection:1"
        );
    }

    #[test]
    fn parse_gateway_document_handles_wanppp_and_default_ports() {
        let doc = r#"<service><serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType><controlURL>/ppp</controlURL></service>"#;
        let url = url_parts("http://gw.local/desc.xml").unwrap();
        assert_eq!(url.port, "80");
        let gateway = parse_gateway_document(doc, &url).unwrap();
        assert_eq!(gateway.base_url, "http://gw.local:80");
        assert_eq!(gateway.control_url, "/ppp");

        let url = url_parts("https://gw.local:8443/desc.xml").unwrap();
        assert_eq!(url.port, "8443");
    }

    #[test]
    fn parse_gateway_document_rejects_missing_service() {
        let url = url_parts("http://192.0.2.1/desc.xml").unwrap();
        assert!(parse_gateway_document("<root><device/></root>", &url).is_none());
        assert!(url_parts("not-a-url").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parse_gateway_fetches_description() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let doc = r#"<root><service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType><controlURL>/ctl</controlURL></service></root>"#;
        let (address, _captured) = soap_server(200, doc).await;
        let location = format!("http://{address}/rootDesc.xml");
        let gateway = parse_gateway(&location).await.expect("必须解析成功");
        assert_eq!(gateway.control_url, "/ctl");
        assert_eq!(gateway.base_url, format!("http://{address}"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_port_success_error_code_and_http_error() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        let (address, captured) = soap_server(
            200,
            "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>",
        )
        .await;
        seed_gateway_cache(
            gateway_for(&address, "/ctl"),
            Some("192.0.2.10".to_string()),
        );

        let result = upnp_open_port(25565, "VoxLink").await.unwrap();
        assert!(result.available && result.success);
        assert_eq!(result.external_port, 25565);
        {
            let rows = captured.lock().unwrap();
            assert_eq!(rows.len(), 1);
            let (path, soap_action, body) = &rows[0];
            assert_eq!(path, "/ctl");
            assert_eq!(
                soap_action,
                "\"urn:schemas-upnp-org:service:WANIPConnection:1#AddPortMapping\""
            );
            assert!(body.contains("<NewExternalPort>25565</NewExternalPort>"));
            assert!(body.contains("<NewProtocol>TCP</NewProtocol>"));
        }
        assert_eq!(mapped_ports_snapshot(), vec!["25565_TCP".to_string()]);
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_port_reports_error_code_as_failure() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        let (address, _captured) = soap_server(
            200,
            "<s:Body><u:AddPortMapping><errorCode>714</errorCode></u:AddPortMapping></s:Body>",
        )
        .await;
        seed_gateway_cache(
            gateway_for(&address, "/ctl"),
            Some("192.0.2.10".to_string()),
        );
        let result = upnp_open_udp_port(25565, "VoxLink-UDP").await.unwrap();
        assert!(result.available);
        assert!(!result.success);
        assert!(mapped_ports_snapshot().is_empty());
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_error_status_is_failure() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        let (address, _captured) = soap_server(500, "<s:Body/>").await;
        seed_gateway_cache(
            gateway_for(&address, "/ctl"),
            Some("192.0.2.10".to_string()),
        );
        let result = upnp_open_port_proto(25566, "x", "UDP").await.unwrap();
        assert!(result.available);
        assert!(!result.success, "HTTP 500 必须判失败");
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_protocol_is_explicit_error() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let error = upnp_open_port_proto(1, "x", "SCTP").await.unwrap_err();
        assert_eq!(error, UpnpError::InvalidProtocol("SCTP".to_string()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_port_sends_delete_and_clears_mapping() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        let (address, captured) = soap_server(
            200,
            "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>",
        )
        .await;
        seed_gateway_cache(
            gateway_for(&address, "/ctl"),
            Some("192.0.2.10".to_string()),
        );
        let _ = upnp_open_port(25565, "VoxLink").await.unwrap();
        assert_eq!(mapped_ports_snapshot().len(), 1);

        upnp_close_port(25565).await;
        assert!(mapped_ports_snapshot().is_empty());
        let rows = captured.lock().unwrap().clone();
        let (_, soap_action, body) = rows.last().unwrap();
        assert_eq!(
            soap_action,
            "\"urn:schemas-upnp-org:service:WANIPConnection:1#DeletePortMapping\""
        );
        assert!(body.contains("<NewExternalPort>25565</NewExternalPort>"));
        assert!(body.contains("<NewProtocol>TCP</NewProtocol>"));
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn add_port_mapping_registers_renew_task() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        let (address, _captured) = soap_server(
            200,
            "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>",
        )
        .await;
        seed_gateway_cache(
            gateway_for(&address, "/ctl"),
            Some("192.0.2.10".to_string()),
        );
        assert!(upnp_add_port_mapping(51600, 51601).await.unwrap());
        assert_eq!(mapped_ports_snapshot(), vec!["51601_UDP".to_string()]);
        assert_eq!(
            renew_keys_snapshot(),
            vec!["51600_51601_UDP".to_string()],
            "必须登记续租任务（:165）"
        );
        // close 只摘键不 cancel：任务保留但下拍自退
        // 摘键按端口段匹配，映射登记的是外部端口 51601
        upnp_close_port_proto(51601, "UDP").await;
        assert!(renew_keys_snapshot().is_empty(), "removeIf 必须摘掉续租键");
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_gateway_returns_clear_availability_flag() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        reset_upnp_state();
        // 不种缓存 + SSDP 在本机必然超时 → 无网关
        let result = upnp_open_port(25565, "VoxLink").await.unwrap();
        assert!(!result.available);
        assert!(!result.success);
        assert_eq!(result.external_port, 25565);
        reset_upnp_state();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_ip_is_never_loopback_literal() {
        #[allow(clippy::await_holding_lock)]
        let _serial = crate::loopback_test_lock().await;
        let ip = local_ip().await.unwrap();
        assert!(!ip.starts_with("127."), "不得回环地址: {ip}");
    }

    #[test]
    fn stop_is_idempotent_and_clears_renew() {
        reset_upnp_state();
        upnp_stop();
        upnp_stop();
        assert!(renew_keys_snapshot().is_empty());
        reset_upnp_state();
    }
}
