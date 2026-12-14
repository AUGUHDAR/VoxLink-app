//! fed / HappyLink 纯状态层，逐函数迁移自 fed_state.go。
//!
//! 不包含隧道网络与生命周期；房间字段沿用 wire 名，便于和 Java RoomInfo 核对。

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const FED_KEY_HOST: &str = "fedHost";
pub const FED_KEY_TUNNEL_PORT: &str = "fedTunnelPort";
pub const FED_KEY_TOKEN: &str = "fedToken";
pub const FED_KEY_PORT: &str = "fedPort";
pub const FED_KEY_CODE: &str = "fedCode";
pub const FED_KEY_SOURCE: &str = "source";
pub const FED_KEY_ADDRESS: &str = "fedAddress";
pub const FED_KEY_CODE_FIELD: &str = "code";

pub const FED_SOURCE_HAPPY_LINK: &str = "happylink";

pub type RoomMap = Map<String, Value>;

fn fed_code_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^HL[A-Z0-9]{5}$").unwrap())
}

fn vox_link_code_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^[A-HJ-NP-Z2-9]{6}$").unwrap())
}

/// 对应 RoomCodeRouter.isFedCode：先按 Locale.ROOT 大写，再匹配七位 HL 码。
pub fn is_fed_code(code: &str) -> bool {
    fed_code_pattern().is_match(&ascii_upper(code))
}

/// 对应 RoomCodeRouter.isVoxLinkCode：六位 VoxLink 码。
pub fn is_vox_link_code(code: &str) -> bool {
    vox_link_code_pattern().is_match(&ascii_upper(code))
}

/// 对应 RoomManager 的加入页放行判据：两种房码之一即放行，由服务端分流。
pub fn validate_join_room_code(code: &str) -> bool {
    let upper = ascii_upper(code);
    is_vox_link_code(&upper) || is_fed_code(&upper)
}

/// 对应 RoomCodeRouter.getRouteName 的诊断分支。
pub fn fed_route_name(code: &str) -> &'static str {
    if is_fed_code(code) {
        "HappyLink"
    } else if is_vox_link_code(code) {
        "VoxLink"
    } else {
        "Unknown"
    }
}

/// 仅当 fed 是 JSON 对象时写入房主凭据，并返回 isFedMirror 的启动门。
///
/// 缺失、null 或类型不符的 host/token/code 归一为 `""`，port 归一为 `0`。
/// 非对象不会写入或清除任何 fed 字段；nil 房间返回 false。
pub fn apply_fed_create_payload(room: &mut RoomMap, fed_any: Option<&Value>) -> bool {
    let Some(fed) = fed_any.and_then(Value::as_object) else {
        return false;
    };

    room.insert(FED_KEY_HOST.to_owned(), json!(fed_string_of(fed, "host")));
    room.insert(
        FED_KEY_TUNNEL_PORT.to_owned(),
        json!(fed_int_of(fed, "tunnelPort")),
    );
    room.insert(FED_KEY_TOKEN.to_owned(), json!(fed_string_of(fed, "token")));
    room.insert(FED_KEY_PORT.to_owned(), json!(fed_int_of(fed, "port")));
    room.insert(FED_KEY_CODE.to_owned(), json!(fed_string_of(fed, "code")));
    room_is_fed_mirror(room)
}

/// 对应 RoomInfo.isFedMirror：只检查 fedPort > 0 且 fedToken 非空。
/// 刻意不校验 fedHost、fedCode 或 tunnelPort。
pub fn room_is_fed_mirror(room: &RoomMap) -> bool {
    room_int_of(room, FED_KEY_PORT) > 0 && !room_string_of(room, FED_KEY_TOKEN).is_empty()
}

/// HELLO 第一字段：fedCode 为空时回退本房码 code。
pub fn fed_hello_code(room: &RoomMap) -> String {
    let code = room_string_of(room, FED_KEY_CODE);
    if code.is_empty() {
        room_string_of(room, FED_KEY_CODE_FIELD).to_owned()
    } else {
        code.to_owned()
    }
}

/// 归一 join 回包的 source / fedAddress，并保证两个键始终存在。
pub fn apply_fed_join_payload(room: &mut RoomMap) {
    let source = room_string_of(room, FED_KEY_SOURCE).to_owned();
    let address = room_string_of(room, FED_KEY_ADDRESS).to_owned();
    room.insert(FED_KEY_SOURCE.to_owned(), Value::String(source));
    room.insert(FED_KEY_ADDRESS.to_owned(), Value::String(address));
}

/// 对应 RoomInfo.getFedSource；缺失或非字符串返回 `""`。
pub fn room_fed_source(room: &RoomMap) -> String {
    room_string_of(room, FED_KEY_SOURCE).to_owned()
}

/// 对应 RoomInfo.getFedAddress；缺失或非字符串返回 `""`。
pub fn room_fed_address(room: &RoomMap) -> String {
    room_string_of(room, FED_KEY_ADDRESS).to_owned()
}

/// 对应 RoomInfo.isHappyLink：精确、大小写敏感地等于 "happylink"。
pub fn room_is_happy_link(room: &RoomMap) -> bool {
    room_string_of(room, FED_KEY_SOURCE) == FED_SOURCE_HAPPY_LINK
}

fn fed_string_of(map: &RoomMap, key: &str) -> String {
    map.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// 对应 roomInt：JSON number 截断为 i32，其他类型统一返回 0。
fn fed_int_of(map: &RoomMap, key: &str) -> i32 {
    map.get(key)
        .and_then(Value::as_f64)
        .map(|value| value as i32)
        .unwrap_or(0)
}

fn room_string_of<'a>(room: &'a RoomMap, key: &str) -> &'a str {
    room.get(key).and_then(Value::as_str).unwrap_or("")
}

fn room_int_of(room: &RoomMap, key: &str) -> i32 {
    fed_int_of(room, key)
}

/// 房码字符表仅含 ASCII；逐字节大写与 Go ToUpper / Java Locale.ROOT 在这些输入上等价。
fn ascii_upper(value: &str) -> String {
    value
        .bytes()
        .map(|byte| char::from(byte.to_ascii_uppercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fed_code_keeps_router_pattern_and_case_folding() {
        for (code, expected) in [
            ("HLQZ8T3", true),
            ("hlqz8t3", true),
            ("HlQz8t3", true),
            ("HLABCDE", true), // 刻意宽于服务端产出字符表。
            ("HLI1O0S", true), // 服务端可返回 ROOM_NOT_FOUND，客户端不收紧。
            ("HL00000", true),
            ("HLQZ8T", false),
            ("HLQZ8T34", false),
            ("K7M2QP", false),
            ("XLQZ8T3", false),
            ("HLQZ8T!", false),
            (" HLQZ8T3", false),
            ("HLQZ8T3\n", false),
            ("HLQZ8İ3", false),
            ("hlqſ8t3", false),
            ("", false),
        ] {
            assert_eq!(is_fed_code(code), expected, "fed code {code:?}");
        }
    }

    #[test]
    fn vox_link_code_keeps_exact_charset_and_length() {
        for (code, expected) in [
            ("K7M2QP", true),
            ("k7m2qp", true),
            ("ABCDEF", true),
            ("HJNP23", true),
            ("Z99999", true),
            ("HLQZ8T", true), // 合法 VoxLink 码，但不是七位 fed 码。
            ("K7M2QI", false),
            ("K7M2QO", false),
            ("K7M2Q0", false),
            ("K7M2Q1", false),
            ("K7M2QX", true),
            ("K7M2QPX", false),
            ("K7M2Q", false),
            ("K7M2Q!", false),
            (" K7M2QP", false),
            ("K7M2QP\n", false),
            ("", false),
        ] {
            assert_eq!(is_vox_link_code(code), expected, "VoxLink code {code:?}");
        }
    }

    #[test]
    fn join_validation_accepts_either_route_and_rejects_other_input() {
        for code in ["K7M2QP", "k7m2qp", "HLQZ8T3", "hlqz8t3", "HLQZ8T"] {
            assert!(validate_join_room_code(code), "join code {code:?}");
        }
        for code in [
            "",
            "ABC",
            "K7M2QI",
            "K7M2QO",
            "HLQZ8T34",
            "HLQZ8T!",
            "U/ABCD-1234-5678-90AB",
        ] {
            assert!(!validate_join_room_code(code), "join code {code:?}");
        }
    }

    #[test]
    fn route_name_prioritizes_fed_then_vox_link() {
        assert_eq!(fed_route_name("HLQZ8T3"), "HappyLink");
        assert_eq!(fed_route_name("hlqz8t3"), "HappyLink");
        assert_eq!(fed_route_name("HLQZ8T"), "VoxLink");
        assert_eq!(fed_route_name("k7m2qp"), "VoxLink");
        assert_eq!(fed_route_name("HLI1O0S"), "HappyLink");
        assert_eq!(fed_route_name("zzz"), "Unknown");
        assert_eq!(fed_route_name(""), "Unknown");
    }

    #[test]
    fn create_node_mode_writes_all_credentials_and_hello_code() {
        let mut room = RoomMap::from_iter([("code".to_owned(), json!("K7M2QP"))]);
        let fed = json!({
            "host": "hl-node.example",
            "tunnelPort": 9000.9,
            "token": "3f9c8a1b2c3d4e5f",
            "port": 23471.8,
            "code": "HLQZ8T3"
        });

        assert!(apply_fed_create_payload(&mut room, Some(&fed)));
        assert_eq!(room[FED_KEY_HOST], json!("hl-node.example"));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(9000));
        assert_eq!(room[FED_KEY_TOKEN], json!("3f9c8a1b2c3d4e5f"));
        assert_eq!(room[FED_KEY_PORT], json!(23471));
        assert_eq!(room[FED_KEY_CODE], json!("HLQZ8T3"));
        assert_eq!(fed_hello_code(&room), "HLQZ8T3");
        assert_eq!(room[FED_KEY_CODE_FIELD], json!("K7M2QP"));
    }

    #[test]
    fn create_tenant_mode_defaults_fed_code_and_falls_back_to_room_code() {
        let mut room = RoomMap::from_iter([("code".to_owned(), json!("K7M2QP"))]);
        let fed = json!({
            "host": "47.117.189.43",
            "tunnelPort": 9000,
            "token": "tok",
            "port": 23500
        });

        assert!(apply_fed_create_payload(&mut room, Some(&fed)));
        assert_eq!(room[FED_KEY_CODE], json!(""));
        assert_eq!(fed_hello_code(&room), "K7M2QP");
    }

    #[test]
    fn create_defaults_every_missing_or_invalid_field() {
        let mut room = RoomMap::new();
        assert!(!apply_fed_create_payload(&mut room, Some(&json!({}))));
        assert_eq!(
            room,
            RoomMap::from_iter([
                (FED_KEY_HOST.to_owned(), json!("")),
                (FED_KEY_TUNNEL_PORT.to_owned(), json!(0)),
                (FED_KEY_TOKEN.to_owned(), json!("")),
                (FED_KEY_PORT.to_owned(), json!(0)),
                (FED_KEY_CODE.to_owned(), json!("")),
            ])
        );

        let fed = json!({
            "host": null,
            "tunnelPort": null,
            "token": null,
            "port": null,
            "code": null,
            "unrelated": "ignored"
        });
        assert!(!apply_fed_create_payload(&mut room, Some(&fed)));
        assert_eq!(room[FED_KEY_HOST], json!(""));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(0));
        assert_eq!(room[FED_KEY_TOKEN], json!(""));
        assert_eq!(room[FED_KEY_PORT], json!(0));
        assert_eq!(room[FED_KEY_CODE], json!(""));
        assert!(!room.contains_key("unrelated"));

        let fed = json!({
            "host": 123,
            "tunnelPort": "9000",
            "token": false,
            "port": "23471",
            "code": ["HLQZ8T3"]
        });
        assert!(!apply_fed_create_payload(&mut room, Some(&fed)));
        assert_eq!(room[FED_KEY_HOST], json!(""));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(0));
        assert_eq!(room[FED_KEY_TOKEN], json!(""));
        assert_eq!(room[FED_KEY_PORT], json!(0));
        assert_eq!(room[FED_KEY_CODE], json!(""));
    }

    #[test]
    fn create_replaces_stale_credentials_with_defaults() {
        let mut room = RoomMap::from_iter([
            (FED_KEY_HOST.to_owned(), json!("old-host")),
            (FED_KEY_TUNNEL_PORT.to_owned(), json!(9000)),
            (FED_KEY_TOKEN.to_owned(), json!("old-token")),
            (FED_KEY_PORT.to_owned(), json!(23471)),
            (FED_KEY_CODE.to_owned(), json!("HLQZ8T3")),
        ]);

        assert!(!apply_fed_create_payload(&mut room, Some(&json!({}))));
        assert_eq!(room[FED_KEY_HOST], json!(""));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(0));
        assert_eq!(room[FED_KEY_TOKEN], json!(""));
        assert_eq!(room[FED_KEY_PORT], json!(0));
        assert_eq!(room[FED_KEY_CODE], json!(""));
    }

    #[test]
    fn create_skips_every_non_object_without_mutating_room() {
        for fed in [
            Value::Null,
            json!("fed?"),
            json!([]),
            json!([{"port": 1, "token": "t"}]),
            json!(true),
            json!(1),
        ] {
            let mut room = RoomMap::from_iter([
                ("code".to_owned(), json!("K7M2QP")),
                (FED_KEY_HOST.to_owned(), json!("unchanged")),
                (FED_KEY_TOKEN.to_owned(), json!("t")),
                (FED_KEY_PORT.to_owned(), json!(1)),
            ]);
            let before = room.clone();
            assert!(!apply_fed_create_payload(&mut room, Some(&fed)));
            assert_eq!(room, before, "fed payload {fed}");
            assert!(!apply_fed_create_payload(&mut room, None));
            assert_eq!(room, before, "missing fed payload");
        }

        let mut room = RoomMap::new();
        // 空 fed 对象写入全默认值，但不是镜像房。
        assert!(!apply_fed_create_payload(&mut room, Some(&json!({}))));
        assert_eq!(room[FED_KEY_HOST], json!(""));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(0));
        assert_eq!(room[FED_KEY_TOKEN], json!(""));
        assert_eq!(room[FED_KEY_PORT], json!(0));
        assert_eq!(room[FED_KEY_CODE], json!(""));
    }

    #[test]
    fn mirror_gate_uses_only_positive_port_and_nonempty_token() {
        for (port, token, expected) in [
            (json!(1), json!("t"), true),
            (json!(23471), json!(" "), true), // 非空即可，不裁剪 token。
            (json!(0), json!("t"), false),
            (json!(-1), json!("t"), false),
            (json!(1), json!(""), false),
            (json!(0), json!(""), false),
            (json!(-1), json!(""), false),
            (Value::Null, json!("t"), false),
            (json!(1), Value::Null, false),
            (json!("1"), json!("t"), false),
            (json!(1), json!(123), false),
        ] {
            let room = RoomMap::from_iter([
                (FED_KEY_PORT.to_owned(), port.clone()),
                (FED_KEY_TOKEN.to_owned(), token.clone()),
            ]);
            assert_eq!(room_is_fed_mirror(&room), expected, "{room:?}");
        }

        let room = RoomMap::from_iter([
            (FED_KEY_PORT.to_owned(), json!(23471)),
            (FED_KEY_TOKEN.to_owned(), json!("t")),
        ]);
        assert!(room_is_fed_mirror(&room)); // host/code/tunnelPort 均缺失仍为 true。
        assert!(!room_is_fed_mirror(&RoomMap::new()));
    }

    #[test]
    fn mirror_gate_is_exposed_by_create_without_host_or_code() {
        let mut room = RoomMap::new();
        assert!(apply_fed_create_payload(
            &mut room,
            Some(&json!({"port": 23471, "token": "t"}))
        ));
        assert_eq!(room[FED_KEY_HOST], json!(""));
        assert_eq!(room[FED_KEY_CODE], json!(""));
        assert_eq!(room[FED_KEY_TUNNEL_PORT], json!(0));

        assert!(!apply_fed_create_payload(
            &mut room,
            Some(&json!({"host": "h", "token": "t", "tunnelPort": 9000}))
        ));
        assert!(!apply_fed_create_payload(
            &mut room,
            Some(&json!({"host": "h", "port": 23471, "tunnelPort": 9000}))
        ));
    }

    #[test]
    fn hello_code_prefers_nonempty_fed_code_without_validation_or_trim() {
        for fed_code in ["HLQZ8T3", "not-a-fed-code", " ", "k7m2qp"] {
            let room = RoomMap::from_iter([
                (FED_KEY_CODE.to_owned(), json!(fed_code)),
                (FED_KEY_CODE_FIELD.to_owned(), json!("ABCDEF")),
            ]);
            assert_eq!(fed_hello_code(&room), fed_code);
        }
    }

    #[test]
    fn hello_code_falls_back_only_for_empty_missing_or_nonstring_fed_code() {
        for room in [
            RoomMap::from_iter([(FED_KEY_CODE.to_owned(), json!(""))]),
            RoomMap::new(),
            RoomMap::from_iter([(FED_KEY_CODE.to_owned(), Value::Null)]),
            RoomMap::from_iter([(FED_KEY_CODE.to_owned(), json!(123))]),
        ] {
            assert_eq!(fed_hello_code(&room), "");
        }

        let room = RoomMap::from_iter([
            (FED_KEY_CODE.to_owned(), json!("")),
            (FED_KEY_CODE_FIELD.to_owned(), json!("K7M2QP")),
        ]);
        assert_eq!(fed_hello_code(&room), "K7M2QP");

        let room = RoomMap::from_iter([
            (FED_KEY_CODE.to_owned(), json!("")),
            (FED_KEY_CODE_FIELD.to_owned(), Value::Null),
        ]);
        assert_eq!(fed_hello_code(&room), "");

        let room = RoomMap::from_iter([
            (FED_KEY_CODE.to_owned(), Value::Null),
            (FED_KEY_CODE_FIELD.to_owned(), json!(123)),
        ]);
        assert_eq!(fed_hello_code(&room), "");
    }

    #[test]
    fn join_payload_inserts_and_normalizes_both_keys() {
        let mut room = RoomMap::new();
        apply_fed_join_payload(&mut room);
        assert_eq!(
            room,
            RoomMap::from_iter([
                (FED_KEY_SOURCE.to_owned(), json!("")),
                (FED_KEY_ADDRESS.to_owned(), json!("")),
            ])
        );

        room.insert(FED_KEY_SOURCE.to_owned(), Value::Null);
        room.insert(FED_KEY_ADDRESS.to_owned(), Value::Null);
        apply_fed_join_payload(&mut room);
        assert_eq!(room[FED_KEY_SOURCE], json!(""));
        assert_eq!(room[FED_KEY_ADDRESS], json!(""));

        room.insert(FED_KEY_SOURCE.to_owned(), json!(123));
        room.insert(FED_KEY_ADDRESS.to_owned(), json!(false));
        apply_fed_join_payload(&mut room);
        assert_eq!(room[FED_KEY_SOURCE], json!(""));
        assert_eq!(room[FED_KEY_ADDRESS], json!(""));
    }

    #[test]
    fn join_payload_preserves_strings_and_unrelated_room_fields() {
        let mut room = RoomMap::from_iter([
            (FED_KEY_SOURCE.to_owned(), json!("happylink")),
            (FED_KEY_ADDRESS.to_owned(), json!("47.117.189.43:23471")),
            ("code".to_owned(), json!("K7M2QP")),
        ]);
        apply_fed_join_payload(&mut room);
        assert_eq!(room[FED_KEY_SOURCE], json!("happylink"));
        assert_eq!(room[FED_KEY_ADDRESS], json!("47.117.189.43:23471"));
        assert_eq!(room["code"], json!("K7M2QP"));
        assert!(room_is_happy_link(&room));
        assert_eq!(room_fed_address(&room), "47.117.189.43:23471");
    }

    #[test]
    fn join_source_is_exact_case_sensitive_and_untrimmed() {
        for (source, expected) in [
            ("happylink", true),
            ("HappyLink", false),
            ("HAPPYLINK", false),
            ("happylink ", false),
            (" happylink", false),
            ("happylink\n", false),
            ("voxlink", false),
            ("", false),
        ] {
            let room = RoomMap::from_iter([(FED_KEY_SOURCE.to_owned(), json!(source))]);
            assert_eq!(room_is_happy_link(&room), expected, "source {source:?}");
            assert_eq!(room_fed_source(&room), source);
        }

        let room = RoomMap::new();
        assert!(!room_is_happy_link(&room));
        assert_eq!(room_fed_source(&room), "");
        assert_eq!(room_fed_address(&room), "");

        let room = RoomMap::from_iter([
            (FED_KEY_SOURCE.to_owned(), Value::Null),
            (FED_KEY_ADDRESS.to_owned(), json!(123)),
        ]);
        assert!(!room_is_happy_link(&room));
        assert_eq!(room_fed_source(&room), "");
        assert_eq!(room_fed_address(&room), "");
    }
}
