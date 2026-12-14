//! CLI 行为测试：参数解析、退出码分类、错误信封、命令表完整性。

use crate::commands;
use crate::output;
use crate::{parse_timeout, run};

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// 退出码只看信封：0=成功、1=业务失败、2=用法错误。
#[test]
fn exit_code_classification_matches_go() {
    assert_eq!(output::EXIT_OK, 0);
    assert_eq!(output::EXIT_BUSINESS, 1);
    assert_eq!(output::EXIT_USAGE, 2);

    assert_eq!(
        output::exit_code_for(r#"{"ok":true,"data":{}}"#),
        output::EXIT_OK
    );
    assert_eq!(
        output::exit_code_for(r#"{"ok":false,"error":"NO_SESSION","message":"x"}"#),
        output::EXIT_BUSINESS
    );
    // 无法解析的输出按失败处理，绝不当成功。
    assert_eq!(output::exit_code_for("not json"), output::EXIT_BUSINESS);
}

#[test]
fn usage_errors_are_exit_two_and_invalid_params_are_exit_two() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // 未知命令 → USAGE / 2
    let code = runtime.block_on(run(args(&["room", "nope"])));
    assert_eq!(code, output::EXIT_USAGE);
    // flag 解析失败 → USAGE / 2
    let code = runtime.block_on(run(args(&["room", "leave", "--bogus"])));
    assert_eq!(code, output::EXIT_USAGE);
    // --json 非法 → INVALID_PARAMS / 2
    let code = runtime.block_on(run(args(&["room", "leave", "--json", "{bad"])));
    assert_eq!(code, output::EXIT_USAGE);
    // 多余位置参数 → USAGE / 2
    let code = runtime.block_on(run(args(&["room", "info", "extra"])));
    assert_eq!(code, output::EXIT_USAGE);
}

#[test]
fn business_failures_are_exit_one() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    // 业务校验在流程层完成 → 1
    let code = runtime.block_on(run(args(&["room", "create", "--name", "x"])));
    assert_eq!(code, output::EXIT_BUSINESS);
    let code = runtime.block_on(run(args(&["room", "info"])));
    assert_eq!(code, output::EXIT_BUSINESS);
    let code = runtime.block_on(run(args(&["room", "update", "--name", "x"])));
    assert_eq!(code, output::EXIT_BUSINESS);
}

#[test]
fn help_version_and_describe_are_exit_zero() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(runtime.block_on(run(args(&[]))), output::EXIT_OK);
    assert_eq!(runtime.block_on(run(args(&["--help"]))), output::EXIT_OK);
    assert_eq!(runtime.block_on(run(args(&["help"]))), output::EXIT_OK);
    assert_eq!(
        runtime.block_on(run(args(&["--version", "--bogus"]))),
        output::EXIT_OK,
        "Go 的 --version 忽略后续参数"
    );
    assert_eq!(
        runtime.block_on(run(args(&["describe", "--bogus"]))),
        output::EXIT_OK,
        "Go 的 describe 忽略后续参数"
    );
}

#[test]
fn error_envelope_shape_matches_go() {
    let line = output::normalize_envelope(
        &voxlink_core::Envelope::error(voxlink_core::ErrorCode::InvalidParams, "房间码不能为空")
            .to_json_string(),
    );
    assert_eq!(
        line,
        r#"{"code":"INVALID_PARAMS","error":"INVALID_PARAMS","message":"房间码不能为空","ok":false}"#
    );
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], value["code"]);
}

#[test]
fn server_error_codes_pass_through_untouched() {
    // 服务端任意错误码必须原样保留（Go wrapCallErr 语义）。
    for code in [
        "BUSY",
        "NOT_CONFIGURED",
        "DOWNLOAD_TIMEOUT",
        "MODSYNC_CHOOSE",
    ] {
        let line = output::normalize_envelope(&format!(
            r#"{{"ok":false,"error":"{code}","message":"m"}}"#
        ));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["error"], code);
        assert_eq!(value["code"], code);
    }
}

#[test]
fn describe_declares_capabilities_and_exit_codes() {
    let data = commands::describe_data();
    assert_eq!(data["build"], "cli");
    // os/arch 按 Go runtime.GOOS/GOARCH 口径，启动器可直接比对。
    assert_eq!(data["os"], output::go_os());
    assert_eq!(data["arch"], output::go_arch());
    assert_ne!(output::go_arch(), "x86_64", "不得泄漏 Rust 架构名");
    assert_eq!(
        data["capabilities"],
        serde_json::json!([
            "relay",
            "ice_restart",
            "continuous_retry",
            "punchAuthV1",
            "overlayAuthV1",
            "stdTurnV1",
            "relayMuxV1"
        ])
    );
    assert_eq!(
        data["envelope"],
        "{ok,data} / {ok:false,error,code,message}"
    );
    assert_eq!(data["exitCodes"]["0"], "ok");
    assert_eq!(data["exitCodes"]["1"], "business failure");
    assert_eq!(data["exitCodes"]["2"], "usage error");
    let global: Vec<&str> = data["globalFlags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag["name"].as_str().unwrap())
        .collect();
    assert_eq!(global, ["--events", "--timeout", "--json"]);
    let events: Vec<&str> = data["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["event"].as_str().unwrap())
        .collect();
    assert_eq!(events, ["session:state", "conn:state", "signal", "net:log"]);
}

#[test]
fn ui_serve_keeps_go_parameters() {
    let command = commands::find("ui serve").expect("ui serve 在表内");
    let names: Vec<&str> = command.params.iter().map(|param| param.name).collect();
    assert_eq!(names, ["port", "portfile", "token"]);
    let port = command
        .params
        .iter()
        .find(|param| param.name == "port")
        .unwrap();
    assert_eq!(port.field, "port");
    assert_eq!(port.default, commands::Default::Int(0));
}

#[test]
fn timeout_parsing_accepts_go_duration_forms() {
    assert_eq!(parse_timeout("0").unwrap(), None);
    assert_eq!(parse_timeout("").unwrap(), None);
    assert_eq!(parse_timeout("90s").unwrap().unwrap().as_secs(), 90);
    assert_eq!(parse_timeout("5m").unwrap().unwrap().as_secs(), 300);
    assert_eq!(parse_timeout("1h").unwrap().unwrap().as_secs(), 3600);
    assert_eq!(parse_timeout("1500ms").unwrap().unwrap().as_millis(), 1500);
    assert!(parse_timeout("abc").is_err());
}

#[test]
fn every_command_is_reachable_by_lookup() {
    // 三段路径在 Go 里不可达（已知缺陷），其余路径必须能命中。
    for command in commands::COMMANDS {
        if command.path.split(' ').count() > 2 {
            continue;
        }
        let words: Vec<&str> = command.path.split(' ').collect();
        let (found, consumed) = commands::lookup(&args(&words)).unwrap();
        assert_eq!(found.path, command.path, "{} 无法被解析", command.path);
        assert_eq!(consumed, words.len());
    }
}

#[test]
fn modsync_settings_save_is_documented_as_unreachable() {
    let data = commands::describe_data();
    let defects = data["knownDefects"].as_array().unwrap();
    let unreachable = defects
        .iter()
        .find(|entry| entry["kind"] == "unreachable")
        .expect("必须标注不可达命令");
    assert_eq!(unreachable["command"], "modsync settings save");
    // 行为与 Go 一致：解析为 modsync settings + 多余位置参数。
    let error = commands::parse_args(&args(&["modsync", "settings", "save"])).unwrap_err();
    assert_eq!(error, "多余的位置参数: save");
}

#[test]
fn room_join_modsync_mode_flag_parses() {
    let parsed = commands::parse_args(&args(&[
        "room",
        "join",
        "--code",
        "ABC234",
        "--modsync",
        "apply",
    ]))
    .unwrap();
    let payload = commands::build_payload(&parsed).unwrap();
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(value["code"], "ABC234");
    assert_eq!(value["modsync"], "apply");
    // 未给出的参数不得出现在 payload 里。
    assert!(value.get("password").is_none());
    assert!(value.get("downloadTimeoutSec").is_none());
}

#[test]
fn ndjson_sink_is_silent_when_not_live() {
    let sink = output::NdjsonSink::new(false);
    // 非 live 时 emit 直接返回，不写 stdout；这里只验证结构存在且可构造。
    sink.emit("session:state", &serde_json::json!({"state": "idle"}));
    let live = output::NdjsonSink::new(true);
    assert_ne!(format!("{sink:?}"), format!("{live:?}"));
}
