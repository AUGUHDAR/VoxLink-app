use super::*;
use crate::ticket::TicketStore;
use serde_json::json;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("voxlink-tests-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct MockState {
    detail_target: String,
    user_agent: String,
    version: String,
    route: String,
    fields: std::collections::BTreeMap<String, String>,
    files: Vec<(String, Vec<u8>)>,
}

fn multipart_boundary(headers: &str) -> String {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-type") {
                Some(
                    value
                        .split("boundary=")
                        .nth(1)?
                        .trim()
                        .trim_matches('"')
                        .to_owned(),
                )
            } else {
                None
            }
        })
        .expect("multipart boundary")
}

type MultipartFields = std::collections::BTreeMap<String, String>;
type MultipartFiles = Vec<(String, Vec<u8>)>;

fn parse_multipart(body: &[u8], headers: &str) -> (MultipartFields, MultipartFiles) {
    let boundary = format!("--{}", multipart_boundary(headers));
    let mut fields = std::collections::BTreeMap::new();
    let mut files = Vec::new();
    let mut remaining = body;
    while let Some(start) = remaining
        .windows(boundary.len())
        .position(|window| window == boundary.as_bytes())
    {
        remaining = &remaining[start + boundary.len()..];
        if remaining.starts_with(b"--") {
            break;
        }
        remaining = remaining.strip_prefix(b"\r\n").unwrap_or(remaining);
        let Some(separator) = remaining
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        else {
            break;
        };
        let header = String::from_utf8_lossy(&remaining[..separator]);
        let content_start = separator + 4;
        let Some(next) = remaining[content_start..]
            .windows(boundary.len())
            .position(|window| window == boundary.as_bytes())
        else {
            break;
        };
        let mut content = remaining[content_start..content_start + next].to_vec();
        if content.ends_with(b"\r\n") {
            content.truncate(content.len() - 2);
        }
        let disposition = header
            .lines()
            .find(|line| {
                line.to_ascii_lowercase()
                    .starts_with("content-disposition:")
            })
            .unwrap_or_default();
        let name = disposition
            .split("name=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default();
        if let Some(filename) = disposition.split("filename=\"").nth(1) {
            files.push((
                filename.split('"').next().unwrap_or_default().to_owned(),
                content,
            ));
        } else {
            fields.insert(
                name.to_owned(),
                String::from_utf8_lossy(&content).into_owned(),
            );
        }
        remaining = &remaining[content_start + next..];
    }
    (fields, files)
}

struct MockServer {
    base_url: String,
    state: Arc<Mutex<MockState>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl MockServer {
    fn start(
        status: u16,
        handler: impl Fn(Arc<Mutex<MockState>>, &str, &str, &str) -> String + Send + Sync + 'static,
    ) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let server_state = state.clone();
        let handler = Arc::new(handler);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            while !server_stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(std::time::Duration::from_secs(5)))
                            .unwrap();
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 8192];
                        let header_end = loop {
                            let count = stream.read(&mut buffer).unwrap();
                            if count == 0 {
                                break request.len();
                            }
                            request.extend_from_slice(&buffer[..count]);
                            if let Some(position) =
                                request.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                break position + 4;
                            }
                        };
                        let header_text =
                            String::from_utf8_lossy(&request[..header_end]).into_owned();
                        let content_length = header_text
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or_default();
                        while request.len() < header_end + content_length {
                            let count = stream.read(&mut buffer).unwrap();
                            if count == 0 {
                                break;
                            }
                            request.extend_from_slice(&buffer[..count]);
                        }
                        let headers = String::from_utf8_lossy(&request[..header_end]).into_owned();
                        let request_line = headers.lines().next().unwrap_or_default();
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_owned();
                        let target = parts.next().unwrap_or_default().to_owned();
                        let route = target
                            .split("route=")
                            .nth(1)
                            .unwrap_or_default()
                            .split('&')
                            .next()
                            .unwrap_or_default()
                            .replace("%2F", "/")
                            .replace("%2f", "/");
                        {
                            let mut state = server_state.lock().unwrap();
                            state.user_agent = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("user-agent")
                                        .then(|| value.trim().to_owned())
                                })
                                .unwrap_or_default();
                            state.version = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("x-voxlink-version")
                                        .then(|| value.trim().to_owned())
                                })
                                .unwrap_or_default();
                            state.route = route.to_owned();
                            state.detail_target = target.to_owned();
                            if method == "POST"
                                && headers.lines().any(|line| {
                                    line.to_ascii_lowercase()
                                        .starts_with("content-type: multipart/form-data")
                                })
                            {
                                (state.fields, state.files) =
                                    parse_multipart(&request[header_end..], &headers);
                            } else if method == "POST" {
                                let body = String::from_utf8_lossy(&request[header_end..]);
                                state.fields = serde_json::from_str::<
                                    std::collections::BTreeMap<String, String>,
                                >(&body)
                                .unwrap_or_default();
                            }
                        }
                        let body = handler(server_state.clone(), &method, &route, &headers);
                        let reason = match status {
                            200 => "OK",
                            403 => "Forbidden",
                            429 => "Too Many Requests",
                            _ => "Test",
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock accept failed: {error}"),
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            state,
            stop,
            handle: Some(handle),
        }
    }
}

fn data(value: Value) -> String {
    json!({"success": true, "data": value}).to_string()
}

#[test]
fn ticket_submit_keeps_secret_local() {
    let dir = TempDir::new().unwrap();
    let attachment = dir.path().join("latest.log");
    std::fs::write(&attachment, vec![b'x'; 4096]).unwrap();
    let secret = "a3630f5682cfdab541ec78c5aabc5a99";
    let server = MockServer::start(200, move |_, _, route, _| {
        if route == "/ticket/submit" {
            data(json!({"id": "abcd1234ef567890", "ticketSecret": secret}))
        } else {
            data(json!({"ok": true}))
        }
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let settings = dir.path().join("settings.json");
    let response = runtime.block_on(crate::ticket::submit(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        &json!({"description": "打洞失败", "files": [attachment.to_string_lossy()]}).to_string(),
    ));
    assert_eq!(
        response.to_json_string(),
        r#"{"ok":true,"data":{"id":"abcd1234ef567890"}}"#
    );
    let state = server.state.lock().unwrap();
    assert_eq!(state.fields["client"], "app");
    assert_eq!(state.files.len(), 1);
    assert_eq!(
        state.user_agent,
        format!("VoxLink-App/{}", crate::APP_VERSION)
    );
    assert_eq!(state.version, crate::APP_VERSION);
    drop(state);
    let raw = std::fs::read_to_string(settings.parent().unwrap().join("tickets.json")).unwrap();
    assert!(raw.contains(secret));
    let list = runtime
        .block_on(crate::ticket::list(&settings))
        .to_json_string();
    assert!(list.contains("abcd1234ef567890"));
    assert!(!list.contains(secret));
}

#[test]
fn ticket_requests_carry_secret() {
    let dir = TempDir::new().unwrap();
    let secret = "deadbeefdeadbeefdeadbeefdeadbeef";
    let server = MockServer::start(200, move |state, method, route, _| {
        if route == "/ticket/detail" {
            assert!(state.lock().unwrap().detail_target.contains("secret="));
            return data(
                json!({"description": "打洞失败", "messages": [{"from": "admin", "text": "已收到"}]}),
            );
        }
        if route == "/ticket/reply" {
            let secret_value = state.lock().unwrap().fields["secret"].clone();
            assert_eq!(secret_value, secret);
        } else if matches!(
            route,
            "/ticket/viewed" | "/ticket/delete" | "/ticket/retract"
        ) {
            assert_eq!(state.lock().unwrap().fields["secret"], secret);
        }
        if method == "GET" {
            data(json!({"ok": true}))
        } else {
            data(json!({"id": "1111222233334444"}))
        }
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let settings = dir.path().join("settings.json");
    let store = TicketStore::new(&settings);
    store.upsert("1111222233334444", secret, 1).unwrap();
    assert!(runtime
        .block_on(crate::ticket::detail(
            &settings,
            &ApiClient::new(),
            &server.base_url,
            "1111222233334444"
        ))
        .is_ok());
    let reply = runtime.block_on(crate::ticket::reply(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        r#"{"id":"1111222233334444","text":"补充"}"#,
    ));
    assert!(reply.is_ok());
    assert!(runtime
        .block_on(crate::ticket::retract(
            &settings,
            &ApiClient::new(),
            &server.base_url,
            r#"{"id":"1111222233334444","msg":"msg1"}"#,
        ))
        .is_ok());
    let viewed = runtime.block_on(crate::ticket::viewed(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        "1111222233334444",
    ));
    assert!(viewed.is_ok());
    let deleted = runtime.block_on(crate::ticket::delete(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        "1111222233334444",
    ));
    assert!(deleted.is_ok(), "{deleted:?}");
    assert!(!runtime
        .block_on(crate::ticket::list(&settings))
        .to_json_string()
        .contains("1111222233334444"));
    let forbidden = MockServer::start(403, |_, _, _, _| {
        json!({"success": false, "error": "TICKET_FORBIDDEN", "message": "forbidden"}).to_string()
    });
    let response = runtime.block_on(crate::ticket::detail(
        &settings,
        &ApiClient::new(),
        &forbidden.base_url,
        "1111222233334444",
    ));
    assert!(response.to_json_string().contains("TICKET_FORBIDDEN"));
}

#[test]
fn feedback_defaults_to_logs_and_uses_mod_client() {
    let dir = TempDir::new().unwrap();
    let logs = dir.path().join("logs");
    std::fs::create_dir(&logs).unwrap();
    std::fs::write(logs.join("latest.log"), b"latest").unwrap();
    std::fs::write(logs.join("debug.log"), b"debug").unwrap();
    let server = MockServer::start(200, |_, _, route, _| {
        assert_eq!(route, "/feedback/submit");
        data(json!({"id": "fb1"}))
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let settings = dir.path().join("settings.json");
    let response = runtime.block_on(crate::ticket::feedback_submit(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        r#"{"description":"反馈"}"#,
        FEEDBACK_TIMEOUT,
    ));
    assert!(response.is_ok(), "{response:?}");
    let state = server.state.lock().unwrap();
    assert_eq!(state.fields["client"], "mod");
    assert_eq!(state.files.len(), 2);
    assert_eq!(state.files[0].0, "latest.log");
    assert_eq!(state.files[1].0, "debug.log");
}

#[test]
fn poll_refreshes_unread_and_removes_gone_tickets() {
    let dir = TempDir::new().unwrap();
    let settings = dir.path().join("settings.json");
    let store = TicketStore::new(&settings);
    store.upsert("keep", "secret", 1).unwrap();
    store.upsert("gone", "secret2", 1).unwrap();
    let server = MockServer::start(200, |_, _, route, _| {
        assert_eq!(route, "/ticket/poll");
        data(json!({
            "tickets": [{"id": "keep", "hasUnread": true, "replyCount": 2, "lastTime": 1790000500}],
            "removed": ["gone"]
        }))
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let response = runtime.block_on(crate::ticket::poll(
        &settings,
        &ApiClient::new(),
        &server.base_url,
    ));
    let value = serde_json::to_value(response).unwrap();
    assert_eq!(value["data"]["unread"], 1);
    assert_eq!(value["data"]["tickets"][0]["replyCount"], 2);
    assert!(!value.to_string().contains("gone"));
    assert!(!value.to_string().contains("secret"));
}

#[test]
fn feedback_include_logs_false_skips_default_logs() {
    let dir = TempDir::new().unwrap();
    let logs = dir.path().join("logs");
    std::fs::create_dir(&logs).unwrap();
    std::fs::write(logs.join("latest.log"), b"latest").unwrap();
    let server = MockServer::start(200, |_, _, _, _| data(json!({"id": "fb1"})));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let settings = dir.path().join("settings.json");
    let response = runtime.block_on(crate::ticket::feedback_submit(
        &settings,
        &ApiClient::new(),
        &server.base_url,
        r#"{"description":"反馈","includeLogs":false}"#,
        FEEDBACK_TIMEOUT,
    ));
    assert!(response.is_ok(), "{response:?}");
    assert!(server.state.lock().unwrap().files.is_empty());
}

#[test]
fn file_prechecks_match_go() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("a.log");
    std::fs::write(&file, b"hello").unwrap();
    assert!(crate::ticket::check_ticket_files(&[file.to_string_lossy().into_owned()]).is_ok());
    assert!(matches!(
        crate::ticket::check_ticket_files(&[dir
            .path()
            .join("missing.log")
            .to_string_lossy()
            .into_owned()]),
        Err(crate::ticket::TicketFileError::Invalid(_))
    ));
    assert!(matches!(
        crate::ticket::check_ticket_files(&[dir.path().to_string_lossy().into_owned()]),
        Err(crate::ticket::TicketFileError::Invalid(_))
    ));
    assert!(matches!(
        feedback_parse_response(json!({"success": false, "error": "FEEDBACK_EMPTY"})).error_code,
        "FEEDBACK_EMPTY"
    ));
    assert_eq!(
        feedback_normalize_url(" example.com/// "),
        Some("https://example.com/?route=/feedback/submit".to_owned())
    );
}
