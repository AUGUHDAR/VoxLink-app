//! 引擎信令表、来源门控与字段取值。

use serde_json::Value;

/// 引擎关心的连接信令（含 core Java 的双向确认与反向打洞纠偏）。
pub const ENGINE_SIGNALS: [&str; 29] = [
    "join_request",
    "holepunch_offer",
    "holepunch_mapped",
    "punch_info",
    "peer_port",
    "disconnect",
    "relay_request",
    "relay_notify",
    "relay_accept",
    "relay_declined",
    "relay_setup",
    "relay_ready",
    "turn_alloc",
    "turn_ready",
    "turn_nack",
    "ice_restart",
    "tcp_punch_info",
    "tcp_punch_go",
    "tcp_simopen_request",
    "cancel_connection",
    "turn_bg_punch",
    "turn_stby",
    "connected",
    "reverse_punch_info",
    "reverse_holepunch_offer",
    "host_closing",
    "room_evicted",
    "mods_fetch_request",
    "mods_fetch_done",
];

/// 引擎是否处理该类型。
pub fn is_engine_signal(typ: &str) -> bool {
    ENGINE_SIGNALS.contains(&typ)
}

/// 分派落点：房主侧 / 房客侧 / 双向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalRoute {
    HostOnly,
    GuestOnly,
    Both,
}

/// 信令 → 分派角色（与 Go switch 的角色门一致）。
pub fn signal_route(typ: &str) -> Option<SignalRoute> {
    Some(match typ {
        "join_request"
        | "punch_info"
        | "relay_request"
        | "relay_accept"
        | "turn_alloc"
        | "tcp_punch_info"
        | "tcp_simopen_request" => SignalRoute::HostOnly,
        "holepunch_offer" | "holepunch_mapped" | "relay_notify" | "relay_declined"
        | "relay_setup" | "turn_ready" | "turn_nack" | "tcp_punch_go" => SignalRoute::GuestOnly,
        "peer_port" | "disconnect" | "relay_ready" | "ice_restart" | "cancel_connection"
        | "turn_bg_punch" | "turn_stby" => SignalRoute::Both,
        "connected" => SignalRoute::HostOnly,
        "reverse_punch_info" | "reverse_holepunch_offer" => SignalRoute::GuestOnly,
        // 房间生命周期：服务端可投给房主自身、也可广播给房客，两侧都要认。
        "host_closing" | "room_evicted" => SignalRoute::Both,
        // P2P 补模：房客发起索要（房主侧处理），房主上传完回执（房客侧处理）。
        "mods_fetch_request" => SignalRoute::HostOnly,
        "mods_fetch_done" => SignalRoute::GuestOnly,
        _ => return None,
    })
}

/// 来源门控（conn_engine.go:791 signalFromAllowed）。
pub fn source_allowed(
    is_host: bool,
    typ: &str,
    from: &str,
    known_peer: impl Fn(&str) -> bool,
) -> bool {
    if is_host {
        if typ == "join_request" || from == "host" {
            return true;
        }
        return known_peer(from);
    }
    from == "host"
}

/// 取字符串字段。
pub fn sig_str(data: &Value, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// 取整数字段（浮点截断，同 roomInt）。
pub fn sig_int(data: &Value, key: &str) -> i32 {
    let Some(value) = data.get(key) else {
        return 0;
    };
    if let Some(number) = value.as_i64() {
        return number as i32;
    }
    value.as_f64().map(|n| n as i32).unwrap_or(0)
}

/// 取 64 位整数字段。
pub fn sig_int64(data: &Value, key: &str) -> i64 {
    let Some(value) = data.get(key) else {
        return 0;
    };
    if let Some(number) = value.as_i64() {
        return number;
    }
    value.as_f64().map(|n| n as i64).unwrap_or(0)
}

/// 取布尔字段（缺失/类型不符＝false）。
pub fn sig_bool(data: &Value, key: &str) -> bool {
    data.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// 取整数数组字段。
pub fn sig_ints(data: &Value, key: &str) -> Vec<i32> {
    let Some(items) = data.get(key).and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| {
            if let Some(number) = item.as_i64() {
                number as i32
            } else {
                item.as_f64().map(|n| n as i32).unwrap_or(0)
            }
        })
        .collect()
}

/// 取字符串数组字段。
pub fn sig_strs(data: &Value, key: &str) -> Vec<String> {
    data.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 逐位比较（Go intSlicesEqual）。
pub fn int_slices_equal(left: &[i32], right: &[i32]) -> bool {
    left == right
}

/// 绝对值。
pub fn abs_int(value: i32) -> i32 {
    value.abs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_signal_table_matches_session_contract() {
        assert_eq!(ENGINE_SIGNALS.len(), 29);
        assert_eq!(ENGINE_SIGNALS.as_slice(), crate::session::CONN_SIGNAL_TYPES);
        for typ in ENGINE_SIGNALS {
            assert!(signal_route(typ).is_some(), "{typ} 缺路由");
        }
        // 房间生命周期与补模信令必须被引擎认识（否则只能等心跳兜底 / 干等超时）
        assert!(is_engine_signal("room_evicted"));
        assert!(is_engine_signal("host_closing"));
        assert!(is_engine_signal("reverse_holepunch_offer"));
        assert_eq!(signal_route("host_closing"), Some(SignalRoute::Both));
        assert_eq!(signal_route("room_evicted"), Some(SignalRoute::Both));
        assert_eq!(
            signal_route("mods_fetch_request"),
            Some(SignalRoute::HostOnly)
        );
        assert_eq!(
            signal_route("mods_fetch_done"),
            Some(SignalRoute::GuestOnly)
        );
        assert!(signal_route("unknown_kind").is_none());
        assert_eq!(signal_route("connected"), Some(SignalRoute::HostOnly));
        assert_eq!(
            signal_route("reverse_punch_info"),
            Some(SignalRoute::GuestOnly)
        );
    }

    #[test]
    fn guest_only_accepts_host_source() {
        assert!(source_allowed(false, "holepunch_offer", "host", |_| false));
        assert!(!source_allowed(false, "holepunch_offer", "peer-a", |_| {
            true
        }));
        // 房主：join_request 放行；其余只认在册房客
        assert!(source_allowed(true, "join_request", "new-peer", |_| false));
        assert!(!source_allowed(true, "punch_info", "stranger", |_| false));
        assert!(source_allowed(true, "punch_info", "peer-a", |p| p == "peer-a"));
        assert!(source_allowed(true, "punch_info", "host", |_| false));
    }

    #[test]
    fn sig_helpers_tolerate_mixed_json_numbers() {
        let data = serde_json::json!({
            "s": "text",
            "i": 40000,
            "d": 1.9e3,
            "b": true,
            "arr": [1, 2.0, "3"]
        });
        assert_eq!(sig_str(&data, "s"), "text");
        assert_eq!(sig_str(&data, "i"), "");
        assert_eq!(sig_int(&data, "i"), 40000);
        assert_eq!(sig_int(&data, "d"), 1900);
        assert_eq!(sig_int64(&data, "d"), 1900);
        assert!(sig_bool(&data, "b"));
        assert!(!sig_bool(&data, "s"));
        assert_eq!(sig_ints(&data, "arr"), vec![1, 2, 0]);
        assert_eq!(sig_strs(&data, "arr"), vec!["3"]);
        assert!(int_slices_equal(&[1, 2], &[1, 2]));
        assert!(!int_slices_equal(&[1, 2], &[1]));
        assert_eq!(abs_int(-7), 7);
    }
}
