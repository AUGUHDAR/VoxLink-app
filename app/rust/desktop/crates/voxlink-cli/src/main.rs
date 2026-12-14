//! VoxLink CLI 入口：一条命令一行 JSON。

// 迁移期保留 Go 对应能力，接线收窄前允许未调用
#![allow(dead_code)]

mod commands;
mod exec;
mod modsync;
mod output;
mod settings;
mod ui;

use std::time::Duration;

use voxlink_core::Envelope;

use exec::App;

#[tokio::main]
async fn main() {
    // CLI 进程默认按 "cli" 上报日志客户端类型，与桌面 app / 安卓 android 区分开。
    // 必须在任何 ServiceState 构造之前设置（LogUploadConfig::new 读它）。
    if std::env::var_os("VOXLINK_CLIENT_TYPE").is_none() {
        // SAFETY: 单线程启动早期设置，尚无其他线程读取环境。
        unsafe {
            std::env::set_var("VOXLINK_CLIENT_TYPE", "cli");
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(args).await);
}

async fn run(args: Vec<String>) -> i32 {
    if args.is_empty() {
        print!("{}", commands::usage_text(voxlink_core::APP_VERSION));
        return output::EXIT_OK;
    }
    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print!("{}", commands::usage_text(voxlink_core::APP_VERSION));
            return output::EXIT_OK;
        }
        // describe/--version 忽略其后参数（Go 同）。
        "--version" | "version" => {
            output::emit_line(&Envelope::ok(output::version_data()).to_json_string());
            return output::EXIT_OK;
        }
        "describe" => {
            output::emit_line(&Envelope::ok(commands::describe_data()).to_json_string());
            return output::EXIT_OK;
        }
        _ => {}
    }

    let parsed = match commands::parse_args(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            output::emit_line(
                &Envelope::error(voxlink_core::ErrorCode::Usage, message).to_json_string(),
            );
            return output::EXIT_USAGE;
        }
    };
    let payload = match commands::build_payload(&parsed) {
        Ok(payload) => payload,
        Err(message) => {
            output::emit_line(
                &Envelope::error(voxlink_core::ErrorCode::InvalidParams, message).to_json_string(),
            );
            return output::EXIT_USAGE;
        }
    };
    let timeout = match parse_timeout(&parsed.timeout) {
        Ok(timeout) => timeout,
        Err(message) => {
            output::emit_line(
                &Envelope::error(voxlink_core::ErrorCode::Usage, message).to_json_string(),
            );
            return output::EXIT_USAGE;
        }
    };

    let live = parsed.events == "ndjson";
    let app = App::new();
    let command = parsed.command;
    let sink = output::NdjsonSink::new(live);
    let mut events = app.state.events.subscribe();
    let pump = tokio::spawn(async move { sink.pump(&mut events).await });
    let logs = (command.path != "ui serve").then(|| {
        // CLI 一次性命令追加写，不截断（截断会抹掉 UI 那一场的上传样本）。
        let files = voxlink_core::logfile::LogFiles::new(
            voxlink_core::settings::home_dir().join("logs"),
            false,
        );
        std::sync::Arc::new(files)
    });
    if let Some(files) = logs.clone() {
        let mut net_logs = app.state.events.subscribe();
        tokio::spawn(async move {
            while let Ok(event) = net_logs.recv().await {
                if event.event == "net:log" {
                    let level = event
                        .data
                        .get("level")
                        .and_then(|v| v.as_str())
                        .unwrap_or("info");
                    let message = event.data.get("msg").and_then(|v| v.as_str()).unwrap_or("");
                    files.write(level, message);
                }
            }
        });
    }

    let raw = exec::run(&app, command, &payload).await;
    let line = output::normalize_envelope(&raw);
    output::emit_line(&line);

    // 驻留：结果已出口，之后只推事件，直到信号或超时。
    if live {
        wait_for_exit(timeout).await;
        app.state.session.shutdown();
    }
    // Go 用 defer 收尾：先停会话再补发退出样本。
    app.state.logs.on_exit();
    pump.abort();

    if output::is_ok_envelope(&line) {
        output::EXIT_OK
    } else {
        output::EXIT_BUSINESS
    }
}

/// `--timeout` 解析：`90s`、`5m`、`0`（不限）。
fn parse_timeout(raw: &str) -> Result<Option<Duration>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "0" || raw == "0s" || raw == "0m" {
        return Ok(None);
    }
    let unit_start = raw
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(raw.len());
    let (number, unit) = raw.split_at(unit_start);
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid value \"{raw}\" for flag -timeout: parse error"))?;
    let seconds = match unit {
        "" | "s" => value,
        "ms" => value / 1000.0,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        _ => {
            return Err(format!(
                "invalid value \"{raw}\" for flag -timeout: parse error"
            ))
        }
    };
    if seconds <= 0.0 {
        return Ok(None);
    }
    Ok(Some(Duration::from_secs_f64(seconds)))
}

/// 等 SIGINT/SIGTERM 或超时到点。
async fn wait_for_exit(timeout: Option<Duration>) {
    let signal = tokio::signal::ctrl_c();
    match timeout {
        Some(limit) => {
            tokio::select! {
                _ = signal => {}
                _ = tokio::time::sleep(limit) => {}
            }
        }
        None => {
            let _ = signal.await;
        }
    }
}

#[cfg(test)]
mod cli_tests;
