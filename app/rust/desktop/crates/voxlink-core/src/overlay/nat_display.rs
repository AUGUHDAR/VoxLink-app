//! NAT 加入文案：只出语言键，不做判定。

use crate::overlay::nat_labels::{nat_class_to_lang_key, nat_lang_key};
use crate::punch::NatClass;
use serde::Serialize;
use serde_json::Value;

pub const NAT_LABEL_OPPONENT_KEY: &str = "voxlink.nat.label_opponent";
pub const NAT_LABEL_MINE_KEY: &str = "voxlink.nat.label_mine";
pub const NAT_LABEL_DIFFICULTY_KEY: &str = "voxlink.nat.label_difficulty";

pub const NAT_DIFF_EASY_KEY: &str = "voxlink.nat.diff_easy";
pub const NAT_DIFF_MEDIUM_KEY: &str = "voxlink.nat.diff_medium";
pub const NAT_DIFF_HARD_KEY: &str = "voxlink.nat.diff_hard";
pub const NAT_DIFF_HELL_KEY: &str = "voxlink.nat.diff_hell";

pub const HOST_VERSION_UNKNOWN_KEY: &str = "voxlink.host_version_unknown";
pub const HOST_VERSION_LABEL_KEY: &str = "voxlink.host_version_label";

/// 难度键，分支顺序照抄 CM:1064-1120。
pub fn connection_difficulty_key(local: NatClass, remote: NatClass) -> &'static str {
    if local == NatClass::Unknown || remote == NatClass::Unknown {
        // 任一侧未知时只看已知那侧
        let known = if local == NatClass::Unknown {
            remote
        } else {
            local
        };
        if known == NatClass::Cone {
            return NAT_DIFF_MEDIUM_KEY;
        }
        if known.is_symmetric() {
            return NAT_DIFF_HELL_KEY;
        }
        return NAT_DIFF_MEDIUM_KEY;
    }
    if local == NatClass::Cone && remote == NatClass::Cone {
        NAT_DIFF_EASY_KEY
    } else if local == NatClass::HardSym && remote == NatClass::HardSym {
        NAT_DIFF_HELL_KEY
    } else if local == NatClass::HardSym || remote == NatClass::HardSym {
        NAT_DIFF_HARD_KEY
    } else if local.is_symmetric() && remote.is_symmetric() {
        NAT_DIFF_HARD_KEY
    } else {
        NAT_DIFF_MEDIUM_KEY
    }
}

/// 已归类用粗粒度文案，未归类回落原始串。
pub fn nat_display_name_key(nat_class: Option<NatClass>, raw_nat_type: &str) -> &'static str {
    match nat_class {
        Some(class) if class != NatClass::Unknown => nat_class_to_lang_key(class.as_str()),
        _ => nat_lang_key(raw_nat_type),
    }
}

/// 房间侧只读信息，注入实现不绑定具体引擎。
pub trait NatDisplaySource {
    fn is_host(&self) -> bool;
    fn remote_raw_nat(&self) -> String;
    fn host_mod_version(&self) -> String;
}

/// 纯值实现，便于调用方与测试直接注入。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomNatView {
    pub is_host: bool,
    pub remote_raw_nat: String,
    pub host_mod_version: String,
}

impl RoomNatView {
    pub fn new(
        is_host: bool,
        remote_raw_nat: impl Into<String>,
        host_mod_version: impl Into<String>,
    ) -> Self {
        Self {
            is_host,
            remote_raw_nat: remote_raw_nat.into(),
            host_mod_version: host_mod_version.into(),
        }
    }
}

impl NatDisplaySource for RoomNatView {
    fn is_host(&self) -> bool {
        self.is_host
    }

    fn remote_raw_nat(&self) -> String {
        self.remote_raw_nat.clone()
    }

    fn host_mod_version(&self) -> String {
        self.host_mod_version.clone()
    }
}

/// 三行文案的键与存疑标志。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NatDisplaySnapshot {
    pub label_opponent_key: &'static str,
    pub label_mine_key: &'static str,
    pub label_difficulty_key: &'static str,
    pub opponent_key: &'static str,
    pub mine_key: &'static str,
    pub difficulty_key: &'static str,
    pub doubt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_mod_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_mod_version_key: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_host_version_key: Option<&'static str>,
}

impl NatDisplaySnapshot {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// 组装三行文案；`room` 为 None 表示无会话。
pub fn nat_display_snapshot(
    local: NatClass,
    remote: NatClass,
    local_raw_nat: &str,
    room: Option<&dyn NatDisplaySource>,
) -> NatDisplaySnapshot {
    let is_host = room.is_some_and(|source| source.is_host());
    // 只有房客侧取房间 natType
    let remote_raw = match room {
        Some(source) if !is_host => source.remote_raw_nat(),
        _ => String::new(),
    };
    let mut snapshot = NatDisplaySnapshot {
        label_opponent_key: NAT_LABEL_OPPONENT_KEY,
        label_mine_key: NAT_LABEL_MINE_KEY,
        label_difficulty_key: NAT_LABEL_DIFFICULTY_KEY,
        opponent_key: nat_display_name_key(Some(remote), &remote_raw),
        mine_key: nat_display_name_key(Some(local), local_raw_nat),
        difficulty_key: connection_difficulty_key(local, remote),
        doubt: local == NatClass::Unknown || remote == NatClass::Unknown,
        host_mod_version: None,
        host_mod_version_key: None,
        label_host_version_key: None,
    };
    if let Some(source) = room {
        let version = source.host_mod_version();
        if version.is_empty() {
            snapshot.host_mod_version_key = Some(HOST_VERSION_UNKNOWN_KEY);
        } else {
            snapshot.host_mod_version = Some(version);
            // 有版本时无需"未知"文案键
            snapshot.host_mod_version_key = Some("");
        }
        snapshot.label_host_version_key = Some(HOST_VERSION_LABEL_KEY);
    }
    snapshot
}

/// 从 STUN 缓存取本端原始串，作为参数注入上游。
pub fn cached_local_raw_nat() -> String {
    crate::protocol::stun_probe::stun_get_cached_result()
        .map(|result| result.nat_type.key().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::punch::NatClass::{Cone, EasySym, HardSym, Unknown};

    #[test]
    fn difficulty_matrix_covers_every_branch() {
        for (local, remote, expected) in [
            (Cone, Cone, NAT_DIFF_EASY_KEY),
            (HardSym, HardSym, NAT_DIFF_HELL_KEY),
            (HardSym, Cone, NAT_DIFF_HARD_KEY),
            (Cone, HardSym, NAT_DIFF_HARD_KEY),
            (EasySym, EasySym, NAT_DIFF_HARD_KEY),
            (EasySym, Cone, NAT_DIFF_MEDIUM_KEY),
            (Cone, EasySym, NAT_DIFF_MEDIUM_KEY),
            (Cone, Unknown, NAT_DIFF_MEDIUM_KEY),
            (Unknown, Cone, NAT_DIFF_MEDIUM_KEY),
            (EasySym, Unknown, NAT_DIFF_HELL_KEY),
            (Unknown, HardSym, NAT_DIFF_HELL_KEY),
            (Unknown, Unknown, NAT_DIFF_MEDIUM_KEY),
        ] {
            assert_eq!(
                connection_difficulty_key(local, remote),
                expected,
                "{local} x {remote}"
            );
        }
    }

    #[test]
    fn classified_side_uses_coarse_key() {
        assert_eq!(
            nat_display_name_key(Some(Cone), "port_restricted_cone"),
            "voxlink.nat.cone"
        );
        assert_eq!(
            nat_display_name_key(Some(EasySym), ""),
            "voxlink.nat.easy_sym"
        );
        assert_eq!(
            nat_display_name_key(Some(HardSym), ""),
            "voxlink.nat.hard_sym"
        );
    }

    #[test]
    fn unknown_class_falls_back_to_raw() {
        assert_eq!(
            nat_display_name_key(Some(Unknown), "port_restricted_cone"),
            "voxlink.nat.port_restricted_cone"
        );
        assert_eq!(
            nat_display_name_key(Some(Unknown), ""),
            "voxlink.nat.unknown"
        );
        assert_eq!(
            nat_display_name_key(None, "symmetric"),
            "voxlink.nat.symmetric"
        );
        assert_eq!(nat_display_name_key(None, "bogus"), "voxlink.nat.unknown");
    }

    #[test]
    fn snapshot_labels_and_doubt() {
        let room = RoomNatView::new(false, "port_restricted_cone", "1.2.0");
        let snapshot = nat_display_snapshot(Cone, Unknown, "full_cone", Some(&room));
        assert_eq!(snapshot.label_mine_key, NAT_LABEL_MINE_KEY);
        assert_eq!(snapshot.label_opponent_key, NAT_LABEL_OPPONENT_KEY);
        assert_eq!(snapshot.label_difficulty_key, NAT_LABEL_DIFFICULTY_KEY);
        assert_eq!(snapshot.mine_key, "voxlink.nat.cone");
        // 对端未归类时回落房间原始串
        assert_eq!(snapshot.opponent_key, "voxlink.nat.port_restricted_cone");
        assert_eq!(snapshot.difficulty_key, NAT_DIFF_MEDIUM_KEY);
        assert!(snapshot.doubt);
        assert_eq!(snapshot.host_mod_version.as_deref(), Some("1.2.0"));
        assert_eq!(snapshot.host_mod_version_key, Some(""));
        assert_eq!(
            snapshot.label_host_version_key,
            Some(HOST_VERSION_LABEL_KEY)
        );
    }

    #[test]
    fn missing_host_version_uses_unknown_key() {
        let room = RoomNatView::new(true, "", "");
        let snapshot = nat_display_snapshot(Cone, Cone, "full_cone", Some(&room));
        assert!(!snapshot.doubt);
        assert_eq!(snapshot.difficulty_key, NAT_DIFF_EASY_KEY);
        assert_eq!(snapshot.host_mod_version, None);
        assert_eq!(
            snapshot.host_mod_version_key,
            Some(HOST_VERSION_UNKNOWN_KEY)
        );
    }

    #[test]
    fn host_side_ignores_room_nat_type() {
        let room = RoomNatView::new(true, "symmetric", "1.0.0");
        let snapshot = nat_display_snapshot(Unknown, Unknown, "", Some(&room));
        assert_eq!(snapshot.opponent_key, "voxlink.nat.unknown");
        assert!(snapshot.doubt);
    }

    #[test]
    fn absent_room_has_no_host_row() {
        let snapshot = nat_display_snapshot(Cone, Cone, "full_cone", None);
        assert_eq!(snapshot.host_mod_version, None);
        assert_eq!(snapshot.host_mod_version_key, None);
        assert_eq!(snapshot.label_host_version_key, None);
        assert_eq!(snapshot.mine_key, "voxlink.nat.cone");
    }

    #[test]
    fn snapshot_serializes_camel_case() {
        let room = RoomNatView::new(false, "restricted_cone", "1.0.3");
        let value = nat_display_snapshot(Cone, Unknown, "full_cone", Some(&room)).to_value();
        assert_eq!(value["labelMineKey"], NAT_LABEL_MINE_KEY);
        assert_eq!(value["mineKey"], "voxlink.nat.cone");
        assert_eq!(value["opponentKey"], "voxlink.nat.restricted_cone");
        assert_eq!(value["doubt"], true);
        assert_eq!(value["hostModVersion"], "1.0.3");
        // 文案层不出任何密码字段
        assert!(value.get("password").is_none());
    }
}
