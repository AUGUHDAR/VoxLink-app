//! 房主名审核结果：只出稳定通知键，不改渲染层。

use serde::Serialize;
use serde_json::{Map, Value};

pub const CHAT_NAME_APPROVED: &str = "voxlink.chat.name_approved";
pub const CHAT_NAME_REJECTED_HINT: &str = "voxlink.chat.name_rejected_with_hint";
pub const CHAT_REASON_LABEL: &str = "voxlink.chat.reason_label";
pub const CHAT_NAME_UNAVAILABLE: &str = "voxlink.chat.name_unavailable";
pub const CHAT_PLEASE_RETRY: &str = "voxlink.chat.please_retry";
pub const CHAT_UNKNOWN_REASON: &str = "voxlink.chat.unknown_reason";

/// 审核中的占位名，不得覆盖本地好名。
pub const NAME_PENDING_REVIEW: &str = "name_pending_review";

pub const MODERATION_STATUS_APPROVED: &str = "approved";
pub const MODERATION_STATUS_REJECTED: &str = "rejected";
pub const MODERATION_STATUS_UNAVAILABLE: &str = "unavailable";

/// 一条房间通知：键 + 可选状态 + 可选参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notice {
    pub key: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

impl Notice {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// 组一条通知；空状态与空参数都不落键。
pub fn notice(status: &str, key: &'static str, args: &[&str]) -> Notice {
    let args = arg_list(args);
    Notice {
        key,
        status: if status.is_empty() {
            None
        } else {
            Some(status.to_owned())
        },
        args: if args.is_empty() { None } else { Some(args) },
    }
}

/// 去掉空串，保留其余参数原样。
pub fn arg_list(args: &[&str]) -> Vec<String> {
    args.iter()
        .filter(|value| !value.is_empty())
        .map(|value| (*value).to_owned())
        .collect()
}

/// 审核通知转稳定键序列；未知状态不播报。
pub fn moderation_notices(status: &str, reason: &str, new_name: Option<&str>) -> Vec<Notice> {
    match status {
        MODERATION_STATUS_APPROVED => {
            // 名字为空时只发一行
            vec![notice(
                status,
                CHAT_NAME_APPROVED,
                &[new_name.unwrap_or_default()],
            )]
        }
        MODERATION_STATUS_REJECTED => {
            // 原因缺失也要给"未知原因"，绝不静默
            let text = if reason.is_empty() {
                CHAT_UNKNOWN_REASON
            } else {
                reason
            };
            vec![
                notice(status, CHAT_NAME_REJECTED_HINT, &[]),
                notice(status, CHAT_REASON_LABEL, &[text]),
            ]
        }
        MODERATION_STATUS_UNAVAILABLE => vec![
            notice(status, CHAT_NAME_UNAVAILABLE, &[]),
            notice(status, CHAT_PLEASE_RETRY, &[]),
        ],
        _ => Vec::new(),
    }
}

/// 仅通过型走 info，其余按 warn 记日志。
pub fn moderation_level(notice: &Notice) -> &'static str {
    if notice.key == CHAT_NAME_APPROVED {
        "info"
    } else {
        "warn"
    }
}

/// 区分"键不存在"与"键存在但为空串"。
pub fn room_opt_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// 心跳房名过滤：占位名一律丢弃。
pub fn heartbeat_display_name(name: &str) -> &str {
    if name == NAME_PENDING_REVIEW {
        ""
    } else {
        name
    }
}

/// 审核去重状态，调用方持有。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModerationState {
    pub last_status: String,
    pub last_moderated_name: Option<String>,
}

/// 决定这次更新要做什么，不触碰任何房间存储。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModerationPlan {
    pub apply: bool,
    pub approved: bool,
    pub new_name: Option<String>,
    pub notices: Vec<Notice>,
}

impl ModerationPlan {
    pub fn keys(&self) -> Vec<&'static str> {
        self.notices.iter().map(|notice| notice.key).collect()
    }
}

/// 对位模组的两层门：外门看状态与名字，内门只放行状态变化或通过。
pub fn plan_name_moderation_update(
    state: &ModerationState,
    status: &str,
    reason: &str,
    new_name: Option<&str>,
    approved: bool,
) -> ModerationPlan {
    if status.is_empty() {
        // 空状态整条丢弃
        return ModerationPlan::default();
    }
    let status_changed = status != state.last_status;
    let same_name = new_name.is_some() && new_name == state.last_moderated_name.as_deref();
    let outer = status_changed || new_name.is_none() || !same_name;
    if !(outer && (status_changed || approved)) {
        return ModerationPlan::default();
    }
    // 占位名与空名都不得覆盖已有房名
    let new_name_owned = new_name.map(str::to_owned);
    let apply_name =
        approved && new_name.is_some_and(|name| !name.is_empty() && name != NAME_PENDING_REVIEW);
    ModerationPlan {
        apply: true,
        approved,
        new_name: if apply_name { new_name_owned } else { None },
        notices: moderation_notices(status, reason, new_name),
    }
}

/// 提交本次计划：状态推进与通知外发由调用方注入。
pub fn commit_moderation_plan(
    state: &mut ModerationState,
    plan: &ModerationPlan,
    status: &str,
    new_name: Option<&str>,
    host: &mut impl ModerationHost,
) -> bool {
    if !plan.apply {
        return false;
    }
    state.last_status = status.to_owned();
    if let Some(name) = new_name {
        state.last_moderated_name = Some(name.to_owned());
    }
    host.set_name_approved(plan.approved);
    if let Some(name) = &plan.new_name {
        host.set_room_name(name);
    }
    for notice in &plan.notices {
        host.log(moderation_level(notice), notice.key);
        host.emit_notice(notice);
    }
    host.emit_state();
    true
}

/// 房间读写与事件外发，实现方自行绑定传输层。
pub trait ModerationHost {
    fn in_room(&self) -> bool;
    fn set_name_approved(&mut self, approved: bool);
    fn set_room_name(&mut self, name: &str);
    fn emit_notice(&mut self, notice: &Notice);
    fn emit_state(&mut self);
    fn log(&mut self, level: &str, key: &str);
}

/// 门面：不在房内不写任何状态，通知一律经 host 外发。
pub fn handle_name_moderation_update(
    host: &mut impl ModerationHost,
    state: &mut ModerationState,
    status: &str,
    reason: &str,
    new_name: Option<&str>,
    approved: bool,
) -> bool {
    if status.is_empty() {
        return true;
    }
    if !host.in_room() {
        // 不在房里不处理，但仍算已消费
        return true;
    }
    let plan = plan_name_moderation_update(state, status, reason, new_name, approved);
    commit_moderation_plan(state, &plan, status, new_name, host);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, Default)]
    struct RecordingHost {
        in_room: bool,
        approved: Option<bool>,
        room_name: Option<String>,
        notices: Vec<Notice>,
        states: usize,
        logs: Vec<(String, String)>,
    }

    impl ModerationHost for RecordingHost {
        fn in_room(&self) -> bool {
            self.in_room
        }

        fn set_name_approved(&mut self, approved: bool) {
            self.approved = Some(approved);
        }

        fn set_room_name(&mut self, name: &str) {
            self.room_name = Some(name.to_owned());
        }

        fn emit_notice(&mut self, notice: &Notice) {
            self.notices.push(notice.clone());
        }

        fn emit_state(&mut self) {
            self.states += 1;
        }

        fn log(&mut self, level: &str, key: &str) {
            self.logs.push((level.to_owned(), key.to_owned()));
        }
    }

    fn room_host() -> RecordingHost {
        RecordingHost {
            in_room: true,
            ..RecordingHost::default()
        }
    }

    #[test]
    fn notices_key_sequences_per_status() {
        assert_eq!(
            moderation_notices("approved", "", Some("新名"))
                .iter()
                .map(|notice| notice.key)
                .collect::<Vec<_>>(),
            vec![CHAT_NAME_APPROVED]
        );
        assert_eq!(
            moderation_notices("rejected", "含敏感词", Some("x"))
                .iter()
                .map(|notice| notice.key)
                .collect::<Vec<_>>(),
            vec![CHAT_NAME_REJECTED_HINT, CHAT_REASON_LABEL]
        );
        assert_eq!(
            moderation_notices("unavailable", "", None)
                .iter()
                .map(|notice| notice.key)
                .collect::<Vec<_>>(),
            vec![CHAT_NAME_UNAVAILABLE, CHAT_PLEASE_RETRY]
        );
        assert!(moderation_notices("pending", "", None).is_empty());
    }

    #[test]
    fn approved_carries_name_arg_but_empty_name_has_none() {
        let approved = &moderation_notices("approved", "", Some("通过后的名字"))[0];
        assert_eq!(approved.status.as_deref(), Some("approved"));
        assert_eq!(
            approved.args.as_deref(),
            Some(&["通过后的名字".to_owned()][..])
        );
        let empty = &moderation_notices("approved", "", Some(""))[0];
        assert_eq!(empty.key, CHAT_NAME_APPROVED);
        assert!(empty.args.is_none());
        assert!(moderation_notices("approved", "", None)[0].args.is_none());
    }

    #[test]
    fn rejected_without_reason_falls_back_to_unknown() {
        let notices = moderation_notices("rejected", "", Some("n2"));
        assert_eq!(notices[1].key, CHAT_REASON_LABEL);
        assert_eq!(
            notices[1].args.as_deref(),
            Some(&[CHAT_UNKNOWN_REASON.to_owned()][..])
        );
    }

    #[test]
    fn room_opt_str_separates_missing_key_from_empty() {
        let mut map = Map::new();
        map.insert("empty".into(), json!(""));
        map.insert("nullish".into(), Value::Null);
        assert_eq!(room_opt_str(&map, "empty"), Some(String::new()));
        assert_eq!(room_opt_str(&map, "missing"), None);
        assert_eq!(room_opt_str(&map, "nullish"), None);
        map.insert("named".into(), json!("房间"));
        assert_eq!(room_opt_str(&map, "named").as_deref(), Some("房间"));
    }

    #[test]
    fn heartbeat_display_name_drops_placeholder() {
        assert_eq!(heartbeat_display_name(NAME_PENDING_REVIEW), "");
        assert_eq!(heartbeat_display_name("正常房名"), "正常房名");
        assert_eq!(heartbeat_display_name(""), "");
    }

    #[test]
    fn approved_renames_and_marks() {
        let mut host = room_host();
        let mut state = ModerationState::default();
        assert!(handle_name_moderation_update(
            &mut host,
            &mut state,
            "approved",
            "",
            Some("通过后的名字"),
            true
        ));
        assert_eq!(host.approved, Some(true));
        assert_eq!(host.room_name.as_deref(), Some("通过后的名字"));
        assert_eq!(state.last_status, "approved");
        assert_eq!(state.last_moderated_name.as_deref(), Some("通过后的名字"));
        assert_eq!(host.states, 1);
        assert_eq!(host.logs[0].0, "info");
    }

    #[test]
    fn rejected_keeps_old_name_and_carries_reason() {
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(
            &mut host,
            &mut state,
            "rejected",
            "含敏感词",
            Some("违规名字"),
            false,
        );
        assert_eq!(host.approved, Some(false));
        assert_eq!(host.room_name, None);
        assert_eq!(host.notices.len(), 2);
        assert_eq!(
            host.notices[1].args.as_deref(),
            Some(&["含敏感词".to_owned()][..])
        );
        assert_eq!(host.logs[0].0, "warn");
    }

    #[test]
    fn dedupe_gates_match_module() {
        // 同状态同名字不重复播
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r", Some("n"), false);
        let first = host.notices.len();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r", Some("n"), false);
        assert_eq!(host.notices.len(), first);

        // 驳回换名字仍不重复播
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r1", Some("a"), false);
        let first = host.notices.len();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r2", Some("b"), false);
        assert_eq!(host.notices.len(), first);

        // 无名字的重复驳回同样只播一次
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r", None, false);
        let first = host.notices.len();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r", None, false);
        assert_eq!(host.notices.len(), first);

        // approved 改名每次都播
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(&mut host, &mut state, "approved", "", Some("甲"), true);
        let first = host.notices.len();
        handle_name_moderation_update(&mut host, &mut state, "approved", "", Some("乙"), true);
        assert!(host.notices.len() > first);
        assert_eq!(host.room_name.as_deref(), Some("乙"));

        // 状态来回变化每次都播
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(&mut host, &mut state, "rejected", "r", Some("x"), false);
        let first = host.notices.len();
        handle_name_moderation_update(&mut host, &mut state, "approved", "", Some("y"), true);
        assert!(host.notices.len() > first);
    }

    #[test]
    fn placeholder_name_never_written() {
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(
            &mut host,
            &mut state,
            "approved",
            "",
            Some(NAME_PENDING_REVIEW),
            true,
        );
        assert_eq!(host.room_name, None);
        assert_eq!(host.approved, Some(true));
    }

    #[test]
    fn pending_sets_flag_without_notice() {
        let mut host = room_host();
        let mut state = ModerationState::default();
        handle_name_moderation_update(
            &mut host,
            &mut state,
            "pending",
            "",
            Some("审核中名字"),
            false,
        );
        assert_eq!(host.approved, Some(false));
        assert_eq!(host.room_name, None);
        assert!(host.notices.is_empty());
        assert_eq!(host.states, 1);
    }

    #[test]
    fn outside_room_is_inert() {
        let mut host = RecordingHost::default();
        let mut state = ModerationState::default();
        assert!(handle_name_moderation_update(
            &mut host,
            &mut state,
            "approved",
            "",
            Some("某房名"),
            true
        ));
        assert!(host.notices.is_empty());
        assert_eq!(host.states, 0);
        assert_eq!(host.approved, None);
        assert_eq!(state, ModerationState::default());
    }

    #[test]
    fn empty_status_is_dropped() {
        let mut host = room_host();
        let mut state = ModerationState::default();
        assert!(handle_name_moderation_update(
            &mut host,
            &mut state,
            "",
            "",
            Some("x"),
            true
        ));
        assert!(host.notices.is_empty());
        assert_eq!(host.states, 0);
        assert_eq!(host.approved, None);
    }

    #[test]
    fn plan_reports_keys_for_all_three_states() {
        let approved = plan_name_moderation_update(
            &ModerationState::default(),
            "approved",
            "",
            Some("名"),
            true,
        );
        assert_eq!(approved.keys(), vec![CHAT_NAME_APPROVED]);
        let rejected = plan_name_moderation_update(
            &ModerationState::default(),
            "rejected",
            "原因",
            Some("名"),
            false,
        );
        assert_eq!(
            rejected.keys(),
            vec![CHAT_NAME_REJECTED_HINT, CHAT_REASON_LABEL]
        );
        let unavailable = plan_name_moderation_update(
            &ModerationState::default(),
            "unavailable",
            "",
            None,
            false,
        );
        assert_eq!(
            unavailable.keys(),
            vec![CHAT_NAME_UNAVAILABLE, CHAT_PLEASE_RETRY]
        );
    }

    #[test]
    fn notices_serialize_without_empty_fields() {
        let value = notice("approved", CHAT_NAME_APPROVED, &[]).to_value();
        assert_eq!(value["key"], CHAT_NAME_APPROVED);
        assert_eq!(value["status"], "approved");
        assert!(value.get("args").is_none());
    }
}
