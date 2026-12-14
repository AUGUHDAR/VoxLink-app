//! NAT 文案层：只出语言键，不参与任何打洞/中继判定。

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::OnceLock;

pub const NAT_LANG_UNKNOWN_KEY: &str = "voxlink.nat.unknown";

/// RAW→语言键映射，逐条与 NatLabels.java 静态块一致。
pub fn nat_raw_to_lang_key(raw: &str) -> Option<&'static str> {
    match raw {
        "unknown" => Some(NAT_LANG_UNKNOWN_KEY),
        "full_cone" => Some("voxlink.nat.full_cone"),
        "restricted_cone" => Some("voxlink.nat.restricted_cone"),
        "port_restricted_cone" => Some("voxlink.nat.port_restricted_cone"),
        "symmetric_easy_inc" => Some("voxlink.nat.symmetric_easy_inc"),
        "symmetric_easy_dec" => Some("voxlink.nat.symmetric_easy_dec"),
        "symmetric" => Some("voxlink.nat.symmetric"),
        "open" => Some("voxlink.nat.open"),
        "moderate" => Some("voxlink.nat.moderate"),
        "strict" => Some("voxlink.nat.strict"),
        _ => None,
    }
}

/// NAT 归类→语言键，逐条与 NatLabels.java 静态块一致。
pub fn nat_class_to_lang_key(nat_class: &str) -> &'static str {
    match nat_class {
        "CONE" => "voxlink.nat.cone",
        "EASY_SYM" => "voxlink.nat.easy_sym",
        "HARD_SYM" => "voxlink.nat.hard_sym",
        _ => NAT_LANG_UNKNOWN_KEY,
    }
}

/// 每个未收录的原始值只提示一次。
fn unrecognized_set() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn nat_label_log_once(raw: &str) {
    let mut set = unrecognized_set().lock().unwrap();
    if set.insert(raw.to_owned()) {
        tracing::warn!(
            raw = %raw,
            "未收录的 NAT 类型, 界面回退为未知(请补 voxlink.nat 文案)"
        );
    }
}

/// 对应 NatLabels.langKey（:57-73）。null/空/未收录一律回退 unknown。
pub fn nat_lang_key(raw_nat_type: &str) -> &'static str {
    if raw_nat_type.is_empty() {
        return NAT_LANG_UNKNOWN_KEY;
    }
    let normalized = raw_nat_type.trim().to_lowercase();
    match nat_raw_to_lang_key(&normalized) {
        Some(key) => key,
        None => {
            nat_label_log_once(raw_nat_type);
            NAT_LANG_UNKNOWN_KEY
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_raw_keys_map_exactly() {
        for (raw, expected) in [
            ("unknown", NAT_LANG_UNKNOWN_KEY),
            ("full_cone", "voxlink.nat.full_cone"),
            ("restricted_cone", "voxlink.nat.restricted_cone"),
            ("port_restricted_cone", "voxlink.nat.port_restricted_cone"),
            ("symmetric_easy_inc", "voxlink.nat.symmetric_easy_inc"),
            ("symmetric_easy_dec", "voxlink.nat.symmetric_easy_dec"),
            ("symmetric", "voxlink.nat.symmetric"),
            ("open", "voxlink.nat.open"),
            ("moderate", "voxlink.nat.moderate"),
            ("strict", "voxlink.nat.strict"),
        ] {
            assert_eq!(nat_raw_to_lang_key(raw), Some(expected), "raw={raw}");
        }
    }

    #[test]
    fn unknown_raw_falls_back_and_never_crashes() {
        assert_eq!(nat_raw_to_lang_key("bogus"), None);
        assert_eq!(nat_lang_key("bogus"), NAT_LANG_UNKNOWN_KEY);
        assert_eq!(nat_lang_key(""), NAT_LANG_UNKNOWN_KEY);
    }

    #[test]
    fn trim_and_lowercase_normalization() {
        assert_eq!(nat_lang_key("  FULL_CONE  "), "voxlink.nat.full_cone");
        assert_eq!(nat_lang_key("Symmetric"), "voxlink.nat.symmetric");
    }

    #[test]
    fn nat_class_keys_map_to_coarse_labels() {
        assert_eq!(nat_class_to_lang_key("CONE"), "voxlink.nat.cone");
        assert_eq!(nat_class_to_lang_key("EASY_SYM"), "voxlink.nat.easy_sym");
        assert_eq!(nat_class_to_lang_key("HARD_SYM"), "voxlink.nat.hard_sym");
        assert_eq!(nat_class_to_lang_key("UNKNOWN"), NAT_LANG_UNKNOWN_KEY);
    }

    #[test]
    fn empty_string_is_unknown() {
        assert_eq!(nat_lang_key("   "), NAT_LANG_UNKNOWN_KEY);
    }
}
