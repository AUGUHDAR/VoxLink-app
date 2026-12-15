use crate::{CoreError, ErrorCode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

#[cfg(any(target_os = "windows", target_os = "macos", test))]
use tokio::process::Command;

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
        .filter(|entry| linux::is_mc_process_line(&entry.command_line))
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

#[derive(Debug, Clone)]
pub(crate) struct JavaProcess {
    pub pid: u32,
    pub command_line: String,
}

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
    fn csv_handles_quotes_and_crlf() {
        let records = csv_records(
            "\"LocalPort\",\"OwningProcess\",\"Name\"\r\n25565,42,\"java \"\"x\"\"\"\r\n",
        )
        .unwrap();
        assert_eq!(records[1], vec!["25565", "42", "java \"x\""]);
        assert!(csv_records("\"unterminated").is_err());
    }
}
