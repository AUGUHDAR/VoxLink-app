//! 本地 HTTP 契约测试，仅绑定临时回环端口。

use crate::api::{
    build_request_url, call_error_envelope, ApiClient, ApiEnvelope, QueryValues, HTTP_USER_AGENT,
    MAX_RESPONSE_LEN,
};
use crate::lobby::{ListRoomsQuery, Lobby};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        // 停止监听并等待工作线程退出。
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl MockServer {
    fn start(status: u16, headers: &[(&str, &str)], body: impl Into<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let headers = headers
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect::<Vec<_>>();
        let body = body.into();
        let worker = thread::spawn(move || {
            while !worker_stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Windows 上 accept 会继承监听套接字的非阻塞标志
                        let _ = stream.set_nonblocking(false);
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        stream
                            .set_write_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        if worker_stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        let request = read_request(&mut stream);
                        captured.lock().unwrap().push(request);
                        let reason = match status {
                            200 => "OK",
                            400 => "Bad Request",
                            404 => "Not Found",
                            429 => "Too Many Requests",
                            500 => "Internal Server Error",
                            _ => "Test",
                        };
                        let response_headers = headers
                            .iter()
                            .map(|(key, value)| format!("{key}: {value}\r\n"))
                            .collect::<String>();
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{response_headers}\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(error) => panic!("mock accept failed: {error}"),
                }
            }
        });
        Self {
            base_url: format!("http://{address}"),
            requests,
            stopped,
            worker: Some(worker),
        }
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn read_request(stream: &mut std::net::TcpStream) -> CapturedRequest {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    let header_end = loop {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "connection closed before headers");
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(position) = find_subsequence(&bytes, b"\r\n\r\n") {
            break position + 4;
        }
        assert!(bytes.len() < 64 * 1024, "request headers too large");
    };
    let header_text = String::from_utf8_lossy(&bytes[..header_end - 4]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap().to_owned();
    let headers = lines
        .map(|line| {
            let (key, value) = line.split_once(':').unwrap();
            (key.to_owned(), value.trim().to_owned())
        })
        .collect::<Vec<_>>();
    let content_length = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.parse::<usize>().unwrap())
        .unwrap_or_default();
    while bytes.len() - header_end < content_length {
        let count = stream.read(&mut buffer).unwrap();
        assert!(count > 0, "connection closed before request body");
        bytes.extend_from_slice(&buffer[..count]);
    }
    CapturedRequest {
        request_line,
        headers,
        body: bytes[header_end..header_end + content_length].to_vec(),
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[test]
fn build_request_url_matches_go_encoding() {
    let mut query = QueryValues::new();
    query.set("page", "1");
    query.set("size", "20");
    query.set("clientType", "mod");
    let url = build_request_url("https://link.voxdev.top", "/room/list", &query).unwrap();
    assert_eq!(
        url,
        "https://link.voxdev.top/?clientType=mod&page=1&size=20&route=%2Froom%2Flist"
    );
}

#[test]
fn build_request_url_rejects_bad_schemes_and_missing_hosts() {
    for base in ["ftp://example.com", "file:///etc/passwd", "http:///path"] {
        let error = build_request_url(base, "/room/list", &QueryValues::new()).unwrap_err();
        assert_eq!(error.code, "NETWORK");
    }
}

#[test]
fn build_request_url_keeps_base_path_and_existing_query() {
    let mut query = QueryValues::new();
    query.set("route", "/ignored");
    query.set("code", "A B+C");
    let url = build_request_url(
        "http://127.0.0.1:1234/prefix?keep=yes#fragment",
        "/room/info",
        &query,
    )
    .unwrap();
    assert_eq!(
        url,
        "http://127.0.0.1:1234/?code=A+B%2BC&keep=yes&route=%2Froom%2Finfo#fragment"
    );
}

#[test]
fn route_is_last_and_other_queries_are_sorted() {
    let mut query = QueryValues::new();
    query.set("route", "/ignored");
    for key in [
        "source",
        "size",
        "route",
        "page",
        "loader",
        "clientType",
        "category",
    ] {
        query.set(key, format!("{key}-value"));
    }
    let url = build_request_url("http://127.0.0.1", "/room/list", &query).unwrap();
    assert_eq!(
        url,
        "http://127.0.0.1/?category=category-value&clientType=clientType-value&loader=loader-value&page=page-value&size=size-value&source=source-value&route=%2Froom%2Flist"
    );
}

#[test]
fn envelope_success_and_error_shapes_match_go() {
    let success: ApiEnvelope =
        serde_json::from_str(r#"{"success":true,"data":{"code":"ABC123","expiresIn":3600}}"#)
            .unwrap();
    assert!(success.success);
    assert_eq!(success.data.unwrap()["code"], "ABC123");

    let failure: ApiEnvelope =
        serde_json::from_str(r#"{"success":false,"error":"ROOM_EXPIRED","message":"房间已过期"}"#)
            .unwrap();
    assert!(!failure.success);
    assert_eq!(failure.error, "ROOM_EXPIRED");
    assert_eq!(failure.message, "房间已过期");
}

#[tokio::test]
async fn get_sends_go_headers_and_route_query() {
    let server = MockServer::start(200, &[], r#"{"success":true,"data":{"enabled":true}}"#);
    let mut query = QueryValues::new();
    query.set("page", "1");
    let value = ApiClient::new()
        .get::<Value>(&server.base_url, "/room/list", &query)
        .await
        .unwrap();
    assert_eq!(value, json!({"enabled": true}));

    let requests = server.captured();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        request.request_line,
        "GET /?page=1&route=%2Froom%2Flist HTTP/1.1"
    );
    assert_eq!(request.header("Content-Type"), Some("application/json"));
    assert_eq!(request.header("User-Agent"), Some(HTTP_USER_AGENT));
    assert_eq!(
        request.header("X-VoxLink-Version"),
        Some(crate::APP_VERSION)
    );
    assert!(request.body.is_empty());
}

#[tokio::test]
async fn post_sends_exact_json_body_and_client_identity() {
    let server = MockServer::start(200, &[], r#"{"success":true,"data":{"ok":1}}"#);
    ApiClient::new()
        .post::<Value>(
            &server.base_url,
            "/room/test",
            &json!({"clientTag": "pcl2", "clientType": "app"}),
        )
        .await
        .unwrap();
    let requests = server.captured();
    assert_eq!(
        requests[0].request_line,
        "POST /?route=%2Froom%2Ftest HTTP/1.1"
    );
    assert_eq!(requests[0].header("User-Agent"), Some(HTTP_USER_AGENT));
    assert_eq!(
        requests[0].header("X-VoxLink-Version"),
        Some(crate::APP_VERSION)
    );
    assert_eq!(requests[0].header("Content-Type"), Some("application/json"));
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[0].body).unwrap(),
        json!({"clientTag": "pcl2", "clientType": "app"})
    );
}

#[tokio::test]
async fn missing_data_is_null_like_go() {
    let server = MockServer::start(200, &[], r#"{"success":true}"#);
    assert_eq!(
        ApiClient::new()
            .get::<Value>(&server.base_url, "/stun", &QueryValues::new())
            .await
            .unwrap(),
        Value::Null
    );
}

#[tokio::test]
async fn server_error_code_and_message_are_preserved() {
    let server = MockServer::start(
        400,
        &[],
        r#"{"success":false,"error":"ROOM_FULL_未来码","message":"房间已满"}"#,
    );
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/room/info", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "ROOM_FULL_未来码");
    assert_eq!(error.message, "房间已满");
    assert_eq!(error.status, 400);
    let envelope = call_error_envelope(&error);
    assert_eq!(
        serde_json::to_value(envelope).unwrap(),
        json!({
            "ok": false,
            "error": "ROOM_FULL_未来码",
            "code": "ROOM_FULL_未来码",
            "message": "房间已满"
        })
    );
}

#[tokio::test]
async fn rate_limit_defaults_and_retry_after_match_go() {
    let server = MockServer::start(
        429,
        &[("Retry-After", "7")],
        r#"{"success":false,"message":"slow down"}"#,
    );
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/relay/status", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "RATE_LIMITED");
    assert_eq!(error.message, "slow down（请 7 秒后重试）");
    assert_eq!(error.status, 429);
    // 退避必须拿到这个值：丢掉它就只能按固定短退避重试，重试必然再撞同一堵墙。
    assert_eq!(error.retry_after_secs, 7);
}

#[tokio::test]
async fn rate_limit_without_retry_after_leaves_hint_zero() {
    let server = MockServer::start(429, &[], r#"{"success":false,"message":"slow down"}"#);
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/relay/status", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "RATE_LIMITED");
    assert_eq!(
        error.retry_after_secs, 0,
        "无 Retry-After 时不应伪造等待时间"
    );
}

#[tokio::test]
async fn invalid_envelope_maps_to_http_status() {
    let server = MockServer::start(502, &[], "not json");
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/stun", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "HTTP_502");
    assert_eq!(error.message, "响应解析失败（HTTP 502）");
    assert_eq!(error.status, 502);
}

#[tokio::test]
async fn empty_server_error_uses_go_defaults() {
    let server = MockServer::start(404, &[], r#"{"success":false}"#);
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/room/info", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "HTTP_404");
    assert_eq!(error.message, "服务器返回错误（HTTP 404）");
}

#[tokio::test]
async fn plain_transport_errors_map_to_network_envelope() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let error = ApiClient::new()
        .get::<Value>(&format!("http://{address}"), "/stun", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "NETWORK");
    let envelope = call_error_envelope(&error);
    assert_eq!(
        serde_json::to_value(envelope).unwrap()["code"],
        Value::String("NETWORK".to_owned())
    );
}

#[tokio::test]
async fn oversized_response_is_truncated_like_go_limit_reader() {
    let prefix = r#"{"success":true,"data":"#;
    let body = format!(
        "{prefix}{}\"}}",
        "x".repeat((MAX_RESPONSE_LEN + 128) as usize)
    );
    let server = MockServer::start(200, &[], body);
    let error = ApiClient::new()
        .get::<Value>(&server.base_url, "/stun", &QueryValues::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, "HTTP_200");
    assert_eq!(error.message, "响应解析失败（HTTP 200）");
}

#[tokio::test]
async fn lobby_endpoints_use_expected_routes_and_queries() {
    let server = MockServer::start(
        200,
        &[],
        r#"{"success":true,"data":{"name":"Test","rooms":[],"total":0,"enabled":true,"ip":"127.0.0.1"}}"#,
    );
    let lobby = Lobby::new(ApiClient::new(), &server.base_url);

    assert!(lobby.get_categories().await.is_ok());
    assert!(lobby
        .list_rooms(ListRoomsQuery {
            page: 2,
            size: 5,
            category: "survival".to_owned(),
            loader: "fabric".to_owned(),
            source: "happylink".to_owned(),
            search: "not sent".to_owned(),
        })
        .await
        .is_ok());
    assert!(lobby.room_info("ABC234").await.is_ok());
    assert!(lobby.relay_status().await.is_ok());
    assert!(lobby.relay_list().await.is_ok());
    assert!(lobby.get_stun().await.is_ok());

    let requests = server.captured();
    let lines = requests
        .iter()
        .map(|request| request.request_line.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        vec![
            "GET /?route=%2Fcategories HTTP/1.1",
            "GET /?category=survival&clientType=app&loader=fabric&page=2&size=5&source=happylink&route=%2Froom%2Flist HTTP/1.1",
            "GET /?code=ABC234&route=%2Froom%2Finfo HTTP/1.1",
            "GET /?route=%2Frelay%2Fstatus HTTP/1.1",
            "GET /?route=%2Frelay%2Flist HTTP/1.1",
            "GET /?route=%2Fstun HTTP/1.1",
        ]
    );
}

#[tokio::test]
async fn list_rooms_filters_locally_and_recomputes_total() {
    let server = MockServer::start(
        200,
        &[],
        r#"{"success":true,"data":{"rooms":[{"name":"生存小队","code":"A"},{"name":"Redstone World","code":"B"},{"name":"redstone 测试","code":"C"}],"total":9,"page":3,"size":4}}"#,
    );
    let lobby = Lobby::new(ApiClient::new(), &server.base_url);
    let envelope = lobby
        .list_rooms(ListRoomsQuery {
            search: "REDSTONE".to_owned(),
            ..ListRoomsQuery::default()
        })
        .await;
    let value = serde_json::to_value(envelope).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["total"], 2);
    assert_eq!(value["data"]["rooms"].as_array().unwrap().len(), 2);
    assert_eq!(value["data"]["page"], 3);
    assert_eq!(value["data"]["size"], 4);
    assert!(!server.captured()[0].request_line.contains("search"));
}

#[tokio::test]
async fn room_info_rejects_empty_code_without_network_request() {
    let server = MockServer::start(200, &[], r#"{"success":true,"data":{}}"#);
    let lobby = Lobby::new(ApiClient::new(), &server.base_url);
    let envelope = lobby.room_info("").await;
    assert_eq!(
        serde_json::to_value(envelope).unwrap(),
        json!({
            "ok": false,
            "error": "INVALID_PARAMS",
            "code": "INVALID_PARAMS",
            "message": "房间码不能为空"
        })
    );
    assert!(server.captured().is_empty());
}
