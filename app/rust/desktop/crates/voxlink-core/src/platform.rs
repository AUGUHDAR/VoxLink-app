use crate::{CoreError, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

#[cfg(any(target_os = "windows", target_os = "macos", test))]
use tokio::process::Command;

#[cfg(any(target_os = "windows", target_os = "macos", test))]
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_MC_PORTS: usize = 3;
const MC_PROCESS_KEYWORDS: [&str; 7] = [
    "minecraft",
    ".minecraft",
    "fabric",
    "forge",
    "neoforge",
    "net.fabricmc",
    "launchwrapper",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McPort {
    pub port: u16,
    pub pid: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectMcPortsResponse {
    pub ports: Vec<McPort>,
}

/// 玩家填完端口后的只读探测结果：端口是否有服务 → 是否 Minecraft → 版本/加载器。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectGamePortResponse {
    pub port: u16,
    pub listening: bool,
    pub is_mc: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<i32>,
    /// 探测到的游戏版本；识别为 MC 但协议号未知时为 “未知”
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub version_known: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

const MC_PROBE_TIMEOUT: Duration = Duration::from_millis(900);
const MC_PROBE_MAX_PACKET: usize = 2 * 1024 * 1024;

pub async fn detect_game_port(port: u16) -> DetectGamePortResponse {
    let mut response = DetectGamePortResponse {
        port,
        ..DetectGamePortResponse::default()
    };
    if port == 0 {
        response.error = Some("端口号无效".to_owned());
        return response;
    }
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        match tokio::time::timeout(MC_PROBE_TIMEOUT, tokio::net::TcpStream::connect(address)).await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                response.error = Some(format!("端口未监听或拒绝连接：{error}"));
                return response;
            }
            Err(_) => {
                response.error = Some("连接超时".to_owned());
                return response;
            }
        };
    response.listening = true;
    match tokio::time::timeout(MC_PROBE_TIMEOUT, mc_status_over_stream(&mut stream, port)).await {
        Ok(Ok(status)) => {
            response.is_mc = true;
            response.protocol = status.protocol;
            response.version = Some(status.version.clone());
            response.version_known = status.version_known;
            response.loader = status.loader;
        }
        Ok(Err(reason)) => {
            response.error = Some(reason);
        }
        Err(_) => {
            response.error = Some("不是 Minecraft 服务或健康检查超时".to_owned());
        }
    }
    response
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McStatusInfo {
    pub protocol: Option<i32>,
    pub version: String,
    pub version_known: bool,
    pub loader: Option<String>,
}

async fn mc_status_over_stream(
    stream: &mut tokio::net::TcpStream,
    port: u16,
) -> Result<McStatusInfo, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut handshake = Vec::new();
    encode_varint(0, &mut handshake); // packet id: handshake
    encode_varint(767, &mut handshake); // protocol version (status ignores mismatch)
    let host = b"localhost";
    encode_varint(host.len() as i32, &mut handshake);
    handshake.extend_from_slice(host);
    handshake.extend_from_slice(&port.to_be_bytes());
    encode_varint(1, &mut handshake); // next state: status
    let mut handshake_frame = Vec::new();
    encode_varint(handshake.len() as i32, &mut handshake_frame);
    handshake_frame.extend_from_slice(&handshake);
    stream
        .write_all(&handshake_frame)
        .await
        .map_err(|error| format!("发送握手失败：{error}"))?;

    let mut status_frame = Vec::new();
    encode_varint(1, &mut status_frame);
    encode_varint(0, &mut status_frame); // status request
    stream
        .write_all(&status_frame)
        .await
        .map_err(|error| format!("发送状态请求失败：{error}"))?;
    stream.flush().await.ok();

    let length = read_varint_async(stream).await?;
    if length <= 0 || length as usize > MC_PROBE_MAX_PACKET {
        return Err("响应长度异常".to_owned());
    }
    let mut payload = vec![0_u8; length as usize];
    stream
        .read_exact(&mut payload)
        .await
        .map_err(|error| format!("读取状态响应失败：{error}"))?;
    let (packet_id, offset) = decode_varint(&payload, 0).ok_or("响应包损坏")?;
    if packet_id != 0 {
        return Err("不是 Minecraft 状态响应".to_owned());
    }
    let (json_len, offset) = decode_varint(&payload, offset).ok_or("响应字符串长度损坏")?;
    if json_len < 0 || offset + json_len as usize > payload.len() {
        return Err("响应字符串越界".to_owned());
    }
    let text = std::str::from_utf8(&payload[offset..offset + json_len as usize])
        .map_err(|_| "状态响应不是 UTF-8".to_owned())?;
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "状态响应不是合法 JSON".to_owned())?;
    if value.get("version").is_none() {
        return Err("状态响应缺少 version 字段".to_owned());
    }
    Ok(parse_mc_status(&value))
}

pub(crate) fn parse_mc_status(value: &serde_json::Value) -> McStatusInfo {
    let protocol = value
        .get("version")
        .and_then(|version| version.get("protocol"))
        .and_then(serde_json::Value::as_i64)
        .and_then(|protocol| i32::try_from(protocol).ok());
    let raw_name = value
        .get("version")
        .and_then(|version| version.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let (version, version_known) = resolve_mc_version(protocol, raw_name);
    McStatusInfo {
        protocol,
        version,
        version_known,
        loader: detect_mc_loader(value, raw_name),
    }
}

/// 协议号 → 该协议号对应的全部正式版本（含最新补丁）。
pub(crate) fn mc_versions_for_protocol(protocol: i32) -> &'static [&'static str] {
    match protocol {
        4 => &["1.7.2"],
        5 => &["1.7.6"],
        47 => &[
            "1.8", "1.8.1", "1.8.2", "1.8.3", "1.8.4", "1.8.5", "1.8.6", "1.8.7", "1.8.8", "1.8.9",
        ],
        107 => &["1.9"],
        108 => &["1.9.1"],
        109 => &["1.9.2"],
        110 => &["1.9.3", "1.9.4"],
        210 => &["1.10", "1.10.1", "1.10.2"],
        315 => &["1.11"],
        316 => &["1.11.1", "1.11.2"],
        335 => &["1.12"],
        338 => &["1.12.1"],
        340 => &["1.12.2"],
        393 => &["1.13"],
        401 => &["1.13.1"],
        404 => &["1.13.2"],
        477 => &["1.14"],
        480 => &["1.14.1"],
        485 => &["1.14.2"],
        490 => &["1.14.3"],
        498 => &["1.14.4"],
        573 => &["1.15"],
        575 => &["1.15.1"],
        578 => &["1.15.2"],
        735 => &["1.16"],
        736 => &["1.16.1"],
        751 => &["1.16.2"],
        753 => &["1.16.3"],
        754 => &["1.16.4", "1.16.5"],
        755 => &["1.17"],
        756 => &["1.17.1"],
        757 => &["1.18", "1.18.1"],
        758 => &["1.18.2"],
        759 => &["1.19"],
        760 => &["1.19.1", "1.19.2"],
        761 => &["1.19.3"],
        762 => &["1.19.4"],
        763 => &["1.20", "1.20.1"],
        764 => &["1.20.2"],
        765 => &["1.20.3", "1.20.4"],
        766 => &["1.20.5", "1.20.6"],
        767 => &["1.21", "1.21.1"],
        768 => &["1.21.2", "1.21.3"],
        769 => &["1.21.4"],
        770 => &["1.21.5"],
        771 => &["1.21.6"],
        772 => &["1.21.7", "1.21.8"],
        773 => &["1.21.9", "1.21.10"],
        774 => &["1.21.11"],
        775 => &["26.1", "26.1.1", "26.1.2"],
        776 => &["26.2"],
        777 => &["26.3"],
        778 => &["26.4"],
        779 => &["26.4.1"],
        _ => &[],
    }
}

fn resolve_mc_version(protocol: Option<i32>, raw_name: &str) -> (String, bool) {
    let name = raw_name.trim();
    if let Some(candidates) = protocol
        .map(mc_versions_for_protocol)
        .filter(|candidates| !candidates.is_empty())
    {
        // 先看服务器自己报的名字里有没有精确候选（同协议多补丁时最准）
        for candidate in candidates.iter().rev() {
            if name == *candidate {
                return ((*candidate).to_owned(), true);
            }
        }
        for candidate in candidates.iter().rev() {
            if name.contains(candidate) {
                return ((*candidate).to_owned(), true);
            }
        }
        // 名字不含标准版本号（如 Paper 自定义名）时，取该协议最新补丁作为预选
        let latest = candidates.last().copied().unwrap_or("未知");
        return (latest.to_owned(), true);
    }
    if let Some(token) = extract_version_token(name) {
        return (token, true);
    }
    ("未知".to_owned(), false)
}

fn extract_version_token(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_digit() {
            let start = index;
            while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
                index += 1;
            }
            let token = &name[start..index];
            let token = token.trim_matches('.');
            if token.contains('.') && token.len() <= 16 {
                return Some(token.to_owned());
            }
        } else {
            index += 1;
        }
    }
    None
}

fn detect_mc_loader(value: &serde_json::Value, raw_name: &str) -> Option<String> {
    let lower_name = raw_name.to_ascii_lowercase();
    if let Some(kind) = value
        .get("modinfo")
        .and_then(|info| info.get("type"))
        .and_then(serde_json::Value::as_str)
    {
        let lower = kind.to_ascii_lowercase();
        if lower.contains("fabric") {
            return Some("fabric".to_owned());
        }
        if lower.contains("neoforge") {
            return Some("neoforge".to_owned());
        }
        if lower.contains("forge") || lower == "fml" {
            return Some("forge".to_owned());
        }
    }
    if value.get("forgeData").is_some() {
        return Some(if lower_name.contains("neoforge") {
            "neoforge".to_owned()
        } else {
            "forge".to_owned()
        });
    }
    if lower_name.contains("neoforge") {
        Some("neoforge".to_owned())
    } else if lower_name.contains("fabric") {
        Some("fabric".to_owned())
    } else if lower_name.contains("forge") {
        Some("forge".to_owned())
    } else {
        None
    }
}

pub(crate) fn encode_varint(value: i32, out: &mut Vec<u8>) {
    let mut value = value as u32;
    loop {
        if value & !0x7F == 0 {
            out.push(value as u8);
            break;
        }
        out.push(((value & 0x7F) | 0x80) as u8);
        value >>= 7;
    }
}

pub(crate) fn decode_varint(bytes: &[u8], mut offset: usize) -> Option<(i32, usize)> {
    let mut result: u32 = 0;
    let mut shift = 0;
    while shift < 35 {
        let byte = *bytes.get(offset)?;
        offset += 1;
        result |= ((byte & 0x7F) as u32) << shift;
        if byte & 0x80 == 0 {
            return Some((result as i32, offset));
        }
        shift += 7;
    }
    None
}

async fn read_varint_async(stream: &mut tokio::net::TcpStream) -> Result<i32, String> {
    use tokio::io::AsyncReadExt;

    let mut result: u32 = 0;
    let mut shift = 0;
    while shift < 35 {
        let byte = stream
            .read_u8()
            .await
            .map_err(|error| format!("读取响应长度失败：{error}"))?;
        result |= ((byte & 0x7F) as u32) << shift;
        if byte & 0x80 == 0 {
            return Ok(result as i32);
        }
        shift += 7;
    }
    Err("VarInt 过长".to_owned())
}

/// 探测本机 Minecraft 监听端口
pub async fn detect_mc_ports() -> Result<DetectMcPortsResponse, CoreError> {
    let entries = collect_mc_ports().await?;
    Ok(DetectMcPortsResponse {
        ports: normalize_ports(entries),
    })
}

#[cfg(target_os = "windows")]
async fn collect_mc_ports() -> Result<Vec<McPort>, CoreError> {
    let processes = windows::list_java_processes().await?;
    let mc_pids: BTreeSet<u32> = processes
        .into_iter()
        .filter(|process| is_mc_process_line(&process.command_line))
        .map(|process| process.pid)
        .collect();
    if mc_pids.is_empty() {
        return Ok(Vec::new());
    }
    let listeners = windows::netstat_listening().await?;
    Ok(listeners
        .into_iter()
        .filter(|entry| mc_pids.contains(&entry.pid))
        .collect())
}

#[cfg(target_os = "linux")]
async fn collect_mc_ports() -> Result<Vec<McPort>, CoreError> {
    let listeners =
        tokio::task::spawn_blocking(|| linux::listen_ports(std::path::Path::new("/proc")))
            .await
            .map_err(|error| process_error("Linux", "扫描监听端口", error))??;
    Ok(listeners
        .into_iter()
        .filter(|entry| is_mc_process_line(&entry.command_line))
        .map(|entry| McPort {
            port: entry.port,
            pid: entry.pid,
        })
        .collect())
}

#[cfg(target_os = "macos")]
async fn collect_mc_ports() -> Result<Vec<McPort>, CoreError> {
    let processes = macos::list_processes().await?;
    let mc_pids: BTreeSet<u32> = processes
        .into_iter()
        .filter(|process| is_mc_process_line(&process.command_line))
        .map(|process| process.pid)
        .collect();
    if mc_pids.is_empty() {
        return Ok(Vec::new());
    }
    let listeners = macos::listen_ports().await?;
    Ok(listeners
        .into_iter()
        .filter(|entry| mc_pids.contains(&entry.pid))
        .collect())
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
async fn collect_mc_ports() -> Result<Vec<McPort>, CoreError> {
    Err(process_error(
        "端口探测",
        "检测",
        "当前平台不支持自动探测游戏端口，请手动填写",
    ))
}

pub(crate) fn is_mc_process_line(command_line: &str) -> bool {
    let lower = command_line.to_ascii_lowercase();
    MC_PROCESS_KEYWORDS
        .iter()
        .any(|keyword| lower.contains(keyword))
}

fn normalize_ports(mut entries: Vec<McPort>) -> Vec<McPort> {
    entries.retain(|entry| entry.port != 0 && entry.pid != 0);
    entries.sort_by_key(|entry| (entry.port, entry.pid));
    entries.dedup();
    entries.truncate(MAX_MC_PORTS);
    entries
}

fn process_error(tool: &str, stage: &str, message: impl std::fmt::Display) -> CoreError {
    CoreError::Api {
        code: ErrorCode::BridgeError,
        message: format!("{tool} {stage}失败: {message}"),
    }
}

// macos 模块在 test 下也会编译（Windows 本地跑测试时同样如此），
// 所以这个共用助手必须跟着 test 一起放行，否则 Linux 上编译不过。
#[cfg(any(target_os = "windows", target_os = "macos", test))]
async fn command_output(program: &str, args: &[&str]) -> Result<Vec<u8>, CoreError> {
    use std::process::Stdio;

    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let child = command
        .spawn()
        .map_err(|error| process_error(program, "启动", error))?;
    let pid = child.id();
    let mut output = None;
    let reason = match tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(completed)) => {
            if completed.status.success() {
                output = Some(completed.stdout);
                None
            } else {
                let detail = String::from_utf8_lossy(&completed.stderr);
                let detail = detail.trim();
                Some(if detail.is_empty() {
                    format!("状态码 {:?}", completed.status.code())
                } else {
                    detail.to_owned()
                })
            }
        }
        Ok(Err(error)) => Some(format!("等待失败: {error}")),
        Err(_) => Some(format!("超过 20 秒超时（pid {pid:?}）")),
    };
    if let Some(reason) = reason {
        return Err(process_error(program, "执行", reason));
    }
    Ok(output.unwrap_or_default())
}

#[cfg(any(target_os = "windows", test))]
fn csv_records(output: &str) -> Result<Vec<Vec<String>>, CoreError> {
    fn parse_records(input: &str) -> Option<Vec<Vec<String>>> {
        let mut records = Vec::new();
        let mut record = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        let mut chars = input.chars().peekable();
        while let Some(character) = chars.next() {
            if quoted {
                if character == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        quoted = false;
                    }
                } else {
                    field.push(character);
                }
            } else {
                match character {
                    '"' if field.is_empty() => quoted = true,
                    ',' => record.push(std::mem::take(&mut field)),
                    '\r' => {
                        if chars.peek() == Some(&'\n') {
                            chars.next();
                        }
                        record.push(std::mem::take(&mut field));
                        if !record.iter().all(|value| value.is_empty()) {
                            records.push(std::mem::take(&mut record));
                        } else {
                            record.clear();
                        }
                    }
                    '\n' => {
                        record.push(std::mem::take(&mut field));
                        if !record.iter().all(|value| value.is_empty()) {
                            records.push(std::mem::take(&mut record));
                        } else {
                            record.clear();
                        }
                    }
                    _ => field.push(character),
                }
            }
        }
        if quoted {
            return None;
        }
        if !field.is_empty() || !record.is_empty() {
            record.push(field);
            if !record.iter().all(|value| value.is_empty()) {
                records.push(record);
            }
        }
        Some(records)
    }
    parse_records(output)
        .filter(|records| !records.is_empty())
        .ok_or_else(|| process_error("端口探测", "解析 CSV", "引号未闭合"))
}

// Windows 的进程列表与 macOS 的 ps 扫描共用这个结构体；只放行 windows/test 会让 macOS 正式构建报未定义类型。
#[cfg(any(target_os = "windows", target_os = "macos", test))]
#[derive(Debug, Clone)]
pub(crate) struct JavaProcess {
    pub pid: u32,
    pub command_line: String,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_java_process_csv(output: &str) -> Result<Vec<JavaProcess>, CoreError> {
    let records = csv_records(output)?;
    let headers = records
        .first()
        .ok_or_else(|| process_error("端口探测", "解析 CSV", "输出为空"))?;
    let field = |name: &str| {
        headers
            .iter()
            .position(|header| header.trim().trim_matches('"').eq_ignore_ascii_case(name))
    };
    let command_index = field("CommandLine");
    let pid_index = field("ProcessId");
    let (Some(command_index), Some(pid_index)) = (command_index, pid_index) else {
        return Err(process_error(
            "端口探测",
            "解析 CSV",
            "表头缺少 CommandLine/ProcessId",
        ));
    };
    let mut processes = Vec::new();
    for row in records.iter().skip(1) {
        let Some(pid) = row
            .get(pid_index)
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|pid| *pid != 0)
        else {
            continue;
        };
        processes.push(JavaProcess {
            pid,
            command_line: row
                .get(command_index)
                .map(|value| value.trim().to_owned())
                .unwrap_or_default(),
        });
    }
    Ok(processes)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_netstat_listening(output: &str) -> Vec<McPort> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 5
            || !fields[0].eq_ignore_ascii_case("TCP")
            || !fields[3].eq_ignore_ascii_case("LISTENING")
        {
            continue;
        }
        let (Some(port), Some(pid)) = (
            fields[1]
                .rsplit_once(':')
                .and_then(|(_, port)| port.parse::<u16>().ok())
                .filter(|port| *port != 0),
            fields
                .last()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|pid| *pid != 0),
        ) else {
            continue;
        };
        entries.push(McPort { port, pid });
    }
    normalize_ports(entries)
}

#[cfg(target_os = "windows")]
mod windows {
    use super::*;

    const WMIC_SCRIPT: &str = "wmic process where \"name='java.exe' or name='javaw.exe'\" get ProcessId,CommandLine /FORMAT:CSV";
    const POWERSHELL_SCRIPT: &str = "Get-CimInstance Win32_Process -Filter \"Name='java.exe' or Name='javaw.exe'\" | Select-Object ProcessId,CommandLine | ConvertTo-Csv -NoTypeInformation";

    pub(super) async fn list_java_processes() -> Result<Vec<JavaProcess>, CoreError> {
        if let Ok(output) = command_output(
            "wmic.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                WMIC_SCRIPT,
            ],
        )
        .await
        {
            if let Ok(processes) = parse_java_process_csv(&String::from_utf8_lossy(&output)) {
                if !processes.is_empty() {
                    return Ok(processes);
                }
            }
        }
        let output = command_output(
            "powershell.exe",
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                POWERSHELL_SCRIPT,
            ],
        )
        .await?;
        let text = String::from_utf8_lossy(&output);
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        parse_java_process_csv(&text)
    }

    pub(super) async fn netstat_listening() -> Result<Vec<McPort>, CoreError> {
        let output = command_output("netstat.exe", &["-ano", "-p", "TCP"]).await?;
        Ok(parse_netstat_listening(&String::from_utf8_lossy(&output)))
    }
}

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    #[derive(Debug, Clone)]
    pub(super) struct ListeningPort {
        pub port: u16,
        pub pid: u32,
        pub command_line: String,
    }

    #[derive(Debug, Clone)]
    pub(super) struct ProcListener {
        pub(super) port: u16,
        pub(super) inode: u64,
    }

    pub(super) fn parse_proc_net(raw: &str) -> Vec<ProcListener> {
        let mut entries = Vec::new();
        for line in raw.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[3] != "0A" {
                continue;
            }
            let (Some(port), Some(inode)) = (
                fields[1]
                    .rsplit_once(':')
                    .and_then(|(_, port)| u16::from_str_radix(port, 16).ok())
                    .filter(|port| *port != 0),
                fields[9].parse::<u64>().ok().filter(|inode| *inode != 0),
            ) else {
                continue;
            };
            entries.push(ProcListener { port, inode });
        }
        entries
    }

    pub(super) fn process_command_line(path: &Path) -> String {
        fs::read_to_string(path.join("cmdline"))
            .unwrap_or_default()
            .replace('\0', " ")
            .trim()
            .to_owned()
    }

    pub(super) fn parse_fd_socket(target: &std::ffi::OsStr) -> Option<u64> {
        let text = target.to_string_lossy();
        let inode = text.strip_prefix("socket:[")?.strip_suffix(']')?;
        inode.parse().ok().filter(|inode| *inode != 0)
    }

    pub(super) fn attach_processes(
        listeners: Vec<ProcListener>,
        proc_root: &Path,
    ) -> Result<Vec<ListeningPort>, CoreError> {
        let inodes: BTreeSet<u64> = listeners.iter().map(|entry| entry.inode).collect();
        let mut owners: BTreeMap<u64, (u32, String)> = BTreeMap::new();
        let directories = fs::read_dir(proc_root)
            .map_err(|error| process_error("Linux", "读取 /proc 进程目录", error))?;
        for directory in directories {
            let directory = match directory {
                Ok(directory) => directory,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
                Err(error) => return Err(process_error("Linux", "枚举进程", error)),
            };
            let Some(pid) = directory
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|pid| *pid != 0)
            else {
                continue;
            };
            let path = directory.path();
            let command_line = process_command_line(&path);
            let Ok(descriptors) = fs::read_dir(path.join("fd")) else {
                continue;
            };
            for descriptor in descriptors.flatten() {
                let Ok(target) = fs::read_link(descriptor.path()) else {
                    continue;
                };
                let Some(inode) = parse_fd_socket(target.as_os_str()) else {
                    continue;
                };
                if inodes.contains(&inode) {
                    owners
                        .entry(inode)
                        .or_insert_with(|| (pid, command_line.clone()));
                }
            }
        }
        Ok(listeners
            .into_iter()
            .filter_map(|listener| {
                owners
                    .get(&listener.inode)
                    .map(|(pid, command_line)| ListeningPort {
                        port: listener.port,
                        pid: *pid,
                        command_line: command_line.clone(),
                    })
            })
            .collect())
    }

    pub(super) fn listen_ports(proc_root: &Path) -> Result<Vec<ListeningPort>, CoreError> {
        let mut listeners = Vec::new();
        let mut opened = false;
        for name in ["tcp", "tcp6"] {
            match fs::read_to_string(proc_root.join("net").join(name)) {
                Ok(raw) => {
                    opened = true;
                    listeners.extend(parse_proc_net(&raw));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(process_error(
                        "Linux",
                        &format!("读取 /proc/net/{name}"),
                        error,
                    ));
                }
            }
        }
        if !opened {
            return Err(process_error(
                "Linux",
                "读取监听表",
                "/proc/net/tcp 与 /proc/net/tcp6 均不可用或无权限",
            ));
        }
        attach_processes(listeners, proc_root)
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos {
    use super::*;

    pub(super) async fn list_processes() -> Result<Vec<JavaProcess>, CoreError> {
        let output = command_output("ps", &["-axo", "pid=,command="]).await?;
        let mut processes = Vec::new();
        for line in String::from_utf8_lossy(&output).lines() {
            let mut fields = line.trim().splitn(2, char::is_whitespace);
            let Some(pid) = fields
                .next()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|pid| *pid != 0)
            else {
                continue;
            };
            processes.push(JavaProcess {
                pid,
                command_line: fields.next().unwrap_or_default().trim().to_owned(),
            });
        }
        Ok(processes)
    }

    pub(super) async fn listen_ports() -> Result<Vec<McPort>, CoreError> {
        let output = command_output("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpc"]).await?;
        parse_lsof(&String::from_utf8_lossy(&output))
    }

    pub(super) fn parse_lsof(output: &str) -> Result<Vec<McPort>, CoreError> {
        let mut entries = Vec::new();
        let mut pid = None;
        for line in output.lines() {
            let (kind, value) = line.split_at(1);
            match kind {
                "p" => {
                    pid = value.parse::<u32>().ok().filter(|value| *value != 0);
                }
                "n" => {
                    let Some(port) = value
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse::<u16>().ok())
                        .filter(|port| *port != 0)
                    else {
                        continue;
                    };
                    if let Some(pid) = pid {
                        entries.push(McPort { port, pid });
                    }
                }
                _ => {}
            }
        }
        Ok(normalize_ports(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_sorts_deduplicates_and_limits_to_three() {
        let entries = vec![
            McPort {
                port: 25565,
                pid: 20,
            },
            McPort {
                port: 8080,
                pid: 30,
            },
            McPort {
                port: 25565,
                pid: 20,
            },
            McPort {
                port: 25565,
                pid: 10,
            },
            McPort {
                port: 25566,
                pid: 10,
            },
            McPort { port: 0, pid: 10 },
            McPort { port: 9000, pid: 0 },
        ];
        assert_eq!(
            normalize_ports(entries),
            vec![
                McPort {
                    port: 8080,
                    pid: 30
                },
                McPort {
                    port: 25565,
                    pid: 10
                },
                McPort {
                    port: 25565,
                    pid: 20
                },
            ]
        );
    }

    #[test]
    fn java_process_csv_uses_command_line_and_pid() {
        let processes = parse_java_process_csv(
            "\"ProcessId\",\"CommandLine\"\r\n42,\"java -jar launcher.jar\"\r\n43,\"javaw -Dfabric.gameDir=.minecraft\"\r\n",
        )
        .unwrap();
        assert_eq!(processes.len(), 2);
        assert_eq!(processes[0].pid, 42);
        assert_eq!(processes[1].pid, 43);
        assert!(is_mc_process_line(&processes[1].command_line));
        assert!(!is_mc_process_line(&processes[0].command_line));
        assert!(parse_java_process_csv("Wrong,Header\n1,2\n").is_err());
    }

    #[test]
    fn netstat_only_keeps_tcp_listening_rows() {
        let entries = parse_netstat_listening(
            "  TCP    0.0.0.0:25565    0.0.0.0:0    LISTENING    22456\n  TCP    [::]:25566       [::]:0         LISTENING    22457\n  UDP    0.0.0.0:25565    0.0.0.0:0    22456\n  TCP    0.0.0.0:25567    0.0.0.0:0    ESTABLISHED  22458\n",
        );
        assert_eq!(
            entries,
            vec![
                McPort {
                    port: 25565,
                    pid: 22456
                },
                McPort {
                    port: 25566,
                    pid: 22457
                },
            ]
        );
    }

    #[test]
    fn linux_maps_socket_inode_to_process_fd() {
        let raw = "header\n0: 00000000:63DD 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 321 1\n1: 00000000:1F90 00000000:0000 01 00000000:00000000 00:00000000 00000000 0 0 322 1\n";
        let listeners = linux::parse_proc_net(raw);
        assert_eq!(listeners.len(), 1);
        assert_eq!(listeners[0].port, 25565);
        assert_eq!(listeners[0].inode, 321);
        let ipv6 = linux::parse_proc_net("header\n0: 00000000000000000000000000000000:1F91 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 456\n");
        assert_eq!(ipv6[0].port, 8081);
        assert_eq!(ipv6[0].inode, 456);
        assert!(linux::parse_proc_net("").is_empty());
        assert_eq!(
            linux::parse_fd_socket(std::ffi::OsStr::new("socket:[456]")),
            Some(456)
        );
        assert_eq!(
            linux::parse_fd_socket(std::ffi::OsStr::new("pipe:[1]")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_fixture_resolves_pid_and_filters_minecraft_command() {
        use std::os::unix::fs::symlink;

        let root = crate::modsync::TempDir::new().unwrap();
        let proc_root = root.path();
        std::fs::create_dir_all(proc_root.join("net")).unwrap();
        std::fs::create_dir_all(proc_root.join("42/fd")).unwrap();
        std::fs::create_dir_all(proc_root.join("43/fd")).unwrap();
        std::fs::write(
            proc_root.join("net/tcp"),
            "header\n0: 00000000:63DD 00000000:0000 0A 00000000:00000000 00:00000000 00000000 0 0 321 1\n",
        )
        .unwrap();
        std::fs::write(
            proc_root.join("42/cmdline"),
            "java\0-Dfabric.gameDir=.minecraft\0",
        )
        .unwrap();
        std::fs::write(proc_root.join("43/cmdline"), "java\0-jar\0proxy.jar\0").unwrap();
        symlink("socket:[321]", proc_root.join("42/fd/3")).unwrap();
        symlink("socket:[999]", proc_root.join("43/fd/4")).unwrap();
        let entries = linux::listen_ports(proc_root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pid, 42);
        assert_eq!(entries[0].port, 25565);
        assert!(is_mc_process_line(&entries[0].command_line));
    }

    #[test]
    fn macos_parses_field_records() {
        let parsed =
            macos::parse_lsof("p123\ncjava\nn*:25565\nn127.0.0.1:25566\np456\ncproxy\nn*:8080\n")
                .unwrap();
        assert_eq!(
            parsed,
            vec![
                McPort {
                    port: 8080,
                    pid: 456
                },
                McPort {
                    port: 25565,
                    pid: 123
                },
                McPort {
                    port: 25566,
                    pid: 123
                },
            ]
        );
        assert!(macos::parse_lsof("p1\ncjava\nninvalid\n")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn varint_roundtrips() {
        for value in [0, 1, 127, 128, 255, 25565, 767, i32::MAX, -1] {
            let mut buffer = Vec::new();
            encode_varint(value, &mut buffer);
            let (decoded, offset) = decode_varint(&buffer, 0).unwrap();
            assert_eq!(decoded, value);
            assert_eq!(offset, buffer.len());
        }
        assert_eq!(
            decode_varint(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01], 0),
            None
        );
    }

    #[test]
    fn protocol_maps_to_known_versions() {
        assert_eq!(mc_versions_for_protocol(763), &["1.20", "1.20.1"]);
        assert_eq!(mc_versions_for_protocol(767), &["1.21", "1.21.1"]);
        assert_eq!(mc_versions_for_protocol(778), &["26.4"]);
        assert_eq!(mc_versions_for_protocol(779), &["26.4.1"]);
        assert!(mc_versions_for_protocol(9999).is_empty());
    }

    #[test]
    fn parses_status_version_and_loader() {
        let paper = serde_json::json!({
            "version": {"name": "Paper 1.21.1", "protocol": 767}
        });
        let info = parse_mc_status(&paper);
        assert_eq!(info.protocol, Some(767));
        assert_eq!(info.version, "1.21.1");
        assert!(info.version_known);
        assert_eq!(info.loader, None);

        let fabric = serde_json::json!({
            "version": {"name": "fabric 1.20.1", "protocol": 763},
            "modinfo": {"type": "fabric"}
        });
        let info = parse_mc_status(&fabric);
        assert_eq!(info.version, "1.20.1");
        assert_eq!(info.loader.as_deref(), Some("fabric"));

        let forge = serde_json::json!({
            "version": {"name": "1.20.1", "protocol": 763},
            "forgeData": {"channels": []}
        });
        assert_eq!(parse_mc_status(&forge).loader.as_deref(), Some("forge"));

        let neoforge = serde_json::json!({
            "version": {"name": "NeoForge 1.21.1", "protocol": 767}
        });
        assert_eq!(
            parse_mc_status(&neoforge).loader.as_deref(),
            Some("neoforge")
        );

        // 协议号未知时退化为从版本名提取，仍无法识别则显示“未知”
        let unknown_protocol = serde_json::json!({
            "version": {"name": "Custom 1.21.1", "protocol": 9999}
        });
        let info = parse_mc_status(&unknown_protocol);
        assert_eq!(info.version, "1.21.1");
        assert!(info.version_known);
        assert_eq!(info.protocol, Some(9999));

        let mystery = serde_json::json!({
            "version": {"name": "Mystery Server", "protocol": 9999}
        });
        let info = parse_mc_status(&mystery);
        assert_eq!(info.version, "未知");
        assert!(!info.version_known);
    }

    #[tokio::test]
    async fn detect_game_port_recognizes_mock_mc_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buffer = [0_u8; 256];
                let _ = stream.read(&mut buffer).await;
                let body = br#"{"version":{"name":"Paper 1.21.1","protocol":767},"players":{"max":20,"online":0}}"#;
                let mut payload = Vec::new();
                encode_varint(0, &mut payload);
                encode_varint(body.len() as i32, &mut payload);
                payload.extend_from_slice(body);
                let mut frame = Vec::new();
                encode_varint(payload.len() as i32, &mut frame);
                frame.extend_from_slice(&payload);
                let _ = stream.write_all(&frame).await;
            }
        });
        let response = detect_game_port(port).await;
        let _ = server.await;
        assert!(response.listening);
        assert!(response.is_mc, "{response:?}");
        assert_eq!(response.protocol, Some(767));
        assert_eq!(response.version.as_deref(), Some("1.21.1"));
        assert!(response.version_known);
    }

    #[tokio::test]
    async fn detect_game_port_reports_non_mc_and_closed_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                use tokio::io::AsyncWriteExt;
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        let response = detect_game_port(port).await;
        let _ = server.await;
        assert!(response.listening);
        assert!(!response.is_mc);

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        let response = detect_game_port(closed_port).await;
        assert!(!response.listening);
        assert!(!response.is_mc);
    }

    #[test]
    fn csv_handles_quotes_and_crlf() {
        let records = csv_records(
            "\"LocalPort\",\"OwningProcess\",\"Name\"\r\n25565,42,\"java \"\"x\"\"\"\r\n",
        )
        .unwrap();
        assert_eq!(records[1], vec!["25565", "42", "java \"x\""]);
        assert!(csv_records("\"unterminated").is_err());
    }
}
