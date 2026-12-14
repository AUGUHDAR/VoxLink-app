//! `ui serve`：本机回环宿主，参数与 Go 一致。

use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

use voxlink_core::ui_server::UiServer;
use voxlink_core::{Envelope, ErrorCode};

use crate::commands;
use crate::exec::App;

/// 解析 `ui serve` 参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeOptions {
    pub port: u16,
    pub portfile: String,
    pub token: String,
}

impl ServeOptions {
    pub fn from_payload(payload: &str) -> Result<Self, String> {
        let value = if payload.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_str::<Value>(payload)
                .map_err(|error| format!("参数解析失败: {error}"))?
        };
        let port = value.get("port").and_then(Value::as_i64).unwrap_or(0);
        let port = u16::try_from(port).map_err(|_| "port 必须在 0-65535 之间".to_owned())?;
        Ok(Self {
            port,
            portfile: commands::field_string(payload, "portfile"),
            token: commands::field_string(payload, "token").trim().to_owned(),
        })
    }

    fn portfile_path(&self) -> Option<PathBuf> {
        if self.portfile.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(&self.portfile))
        }
    }
}

/// 32 位十六进制随机令牌（Go 用 crypto/rand 16 字节）。
fn random_token() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let seed = (nanos as u64) ^ ((nanos >> 64) as u64) ^ (std::process::id() as u64);
    let mut state = seed | 1;
    let mut text = String::with_capacity(32);
    for _ in 0..2 {
        // xorshift64：只需不可预测性够用，令牌仅守回环。
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        text.push_str(&format!("{state:016x}"));
    }
    text
}

/// 起服务并阻塞到收到信号；返回 `{"stopped":true}`。
pub async fn serve(app: &App, payload: &str) -> Envelope {
    let options = match ServeOptions::from_payload(payload) {
        Ok(options) => options,
        Err(message) => return Envelope::error(ErrorCode::InvalidParams, message),
    };
    let token = if options.token.is_empty() {
        random_token()
    } else {
        options.token.clone()
    };
    let server = UiServer::with_token(app.state.clone(), token.clone());
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let portfile = options.portfile_path();
    let handle =
        tokio::spawn(async move { server.serve(options.port, portfile, shutdown_rx).await });

    log_ready(&options, &token).await;

    let _ = tokio::signal::ctrl_c().await;
    let _ = shutdown_tx.send(true);
    if let Ok(Err(error)) = handle.await {
        return Envelope::error(ErrorCode::Internal, error.to_string());
    }
    app.state.logs.shutdown();
    Envelope::ok(json!({"stopped": true}))
}

/// 就绪日志走 stderr，stdout 只留信封与事件。
async fn log_ready(options: &ServeOptions, token: &str) {
    let port = match options.portfile_path() {
        // serve 先写端口文件再监听，读回即可拿到真实端口。
        Some(path) => read_port(&path).await.unwrap_or(options.port),
        None => options.port,
    };
    eprintln!("VoxLink UI 已就绪: http://127.0.0.1:{port}/?token={token}");
}

async fn read_port(path: &std::path::Path) -> Option<u16> {
    for _ in 0..50 {
        if let Ok(raw) = tokio::fs::read_to_string(path).await {
            if let Ok(value) = serde_json::from_str::<Value>(&raw) {
                if let Some(port) = value.get("port").and_then(Value::as_u64) {
                    return u16::try_from(port).ok();
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_options_match_go_defaults() {
        let options = ServeOptions::from_payload("").unwrap();
        assert_eq!(
            options,
            ServeOptions {
                port: 0,
                portfile: String::new(),
                token: String::new(),
            }
        );
    }

    #[test]
    fn serve_options_read_payload_fields() {
        let options = ServeOptions::from_payload(
            r#"{"port":8123,"portfile":"/tmp/pf.json","token":" abc "}"#,
        )
        .unwrap();
        assert_eq!(options.port, 8123);
        assert_eq!(options.portfile, "/tmp/pf.json");
        assert_eq!(options.token, "abc");
    }

    #[test]
    fn serve_options_reject_out_of_range_port() {
        let error = ServeOptions::from_payload(r#"{"port":70000}"#).unwrap_err();
        assert_eq!(error, "port 必须在 0-65535 之间");
    }

    #[test]
    fn random_token_is_32_hex_chars() {
        let token = random_token();
        assert_eq!(token.len(), 32);
        assert!(token.chars().all(|character| character.is_ascii_hexdigit()));
        assert_ne!(token, random_token());
    }
}
