//! 房主提早就绪（hostTrickleV1）纯函数与常量。

use serde_json::{Map, Value};

pub const CAP_HOST_TRICKLE_V1: &str = "hostTrickleV1";
pub const FIELD_CAPS: &str = "caps";
pub const FIELD_MORE: &str = "more";
pub const TRICKLE_BASE_BATCH_MS: i64 = 800;
pub const TRICKLE_MAX_WAIT_MS: i64 = 8_000;

pub fn caps_field() -> String {
    CAP_HOST_TRICKLE_V1.to_owned()
}

pub fn supports(caps: &str) -> bool {
    caps.split(',')
        .any(|item| item.trim() == CAP_HOST_TRICKLE_V1)
}

pub fn parse_more(map: Option<&Map<String, Value>>) -> Option<bool> {
    map.and_then(|map| map.get(FIELD_MORE))
        .and_then(Value::as_bool)
}

pub fn merge_ports(existing: &[i32], incoming: &[i32]) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::with_capacity(existing.len() + incoming.len());
    for port in existing.iter().chain(incoming.iter()) {
        if *port > 0 && !out.contains(port) {
            out.push(*port);
        }
    }
    out
}

pub fn new_ports(existing: &[i32], incoming: &[i32]) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::new();
    for port in incoming {
        if *port > 0 && !existing.contains(port) && !out.contains(port) {
            out.push(*port);
        }
    }
    out
}

/// 收尾批（含旧路径无 more 字段）。
pub fn final_batch(more: Option<bool>) -> bool {
    !matches!(more, Some(true))
}

/// COVERAGE 起算时刻，0 表示尚未起算。
pub fn coverage_start_ms(final_batch: bool, now_ms: i64, first_batch_ms: i64) -> i64 {
    if final_batch {
        return now_ms;
    }
    if first_batch_ms > 0 && now_ms - first_batch_ms >= TRICKLE_MAX_WAIT_MS {
        return first_batch_ms + TRICKLE_MAX_WAIT_MS;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_field_lists_only_local_capability() {
        assert_eq!(caps_field(), "hostTrickleV1");
        assert!(supports("hostTrickleV1"));
        assert!(supports("punchAuthV1, hostTrickleV1"));
        assert!(!supports(""));
        assert!(!supports("punchAuthV1"));
    }

    #[test]
    fn more_flag_parsing() {
        let mut map = Map::new();
        assert_eq!(parse_more(Some(&map)), None);
        map.insert(FIELD_MORE.to_owned(), Value::Bool(true));
        assert_eq!(parse_more(Some(&map)), Some(true));
        map.insert(FIELD_MORE.to_owned(), Value::Bool(false));
        assert_eq!(parse_more(Some(&map)), Some(false));
        assert_eq!(parse_more(None), None);
        assert!(!final_batch(Some(true)));
        assert!(final_batch(Some(false)));
        assert!(final_batch(None));
    }

    #[test]
    fn merge_is_ordered_and_idempotent() {
        let merged = merge_ports(&[40000, 40002], &[40002, 40004]);
        assert_eq!(merged, vec![40000, 40002, 40004]);
        assert_eq!(merge_ports(&merged, &[40004]), merged);
        assert_eq!(new_ports(&merged, &[40000, 40004, 40006]), vec![40006]);
        assert_eq!(new_ports(&merged, &[40000]), Vec::<i32>::new());
        assert_eq!(merge_ports(&[], &[0, -1, 40001]), vec![40001]);
    }

    #[test]
    fn coverage_start_covers_three_cases() {
        // 首批（more=true）不起算。
        assert_eq!(coverage_start_ms(false, 5_000, 1_000), 0);
        // 收尾批立即起算。
        assert_eq!(coverage_start_ms(true, 5_000, 1_000), 5_000);
        // 首批后 8000ms 兜底。
        assert_eq!(coverage_start_ms(false, 9_000, 1_000), 9_000);
        // 未到 8000ms 仍不起算。
        assert_eq!(coverage_start_ms(false, 8_999, 1_000), 0);
        assert_eq!(coverage_start_ms(false, 9_000, 0), 0);
    }
}
