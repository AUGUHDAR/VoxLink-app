//! Overlay 链路、拓扑调度与加入期文案层。

pub mod name_moderation;
pub mod nat_display;
pub mod nat_labels;
pub mod overlay;
pub mod topology;

pub use name_moderation::{
    arg_list, commit_moderation_plan, handle_name_moderation_update, heartbeat_display_name,
    moderation_level, moderation_notices, notice, plan_name_moderation_update, room_opt_str,
    ModerationHost, ModerationPlan, ModerationState, Notice, CHAT_NAME_APPROVED,
    CHAT_NAME_REJECTED_HINT, CHAT_NAME_UNAVAILABLE, CHAT_PLEASE_RETRY, CHAT_REASON_LABEL,
    CHAT_UNKNOWN_REASON, MODERATION_STATUS_APPROVED, MODERATION_STATUS_REJECTED,
    MODERATION_STATUS_UNAVAILABLE, NAME_PENDING_REVIEW,
};
pub use nat_display::{
    cached_local_raw_nat, connection_difficulty_key, nat_display_name_key, nat_display_snapshot,
    NatDisplaySnapshot, NatDisplaySource, RoomNatView, HOST_VERSION_LABEL_KEY,
    HOST_VERSION_UNKNOWN_KEY, NAT_DIFF_EASY_KEY, NAT_DIFF_HARD_KEY, NAT_DIFF_HELL_KEY,
    NAT_DIFF_MEDIUM_KEY, NAT_LABEL_DIFFICULTY_KEY, NAT_LABEL_MINE_KEY, NAT_LABEL_OPPONENT_KEY,
};
pub use nat_labels::{
    nat_class_to_lang_key, nat_lang_key, nat_raw_to_lang_key, NAT_LANG_UNKNOWN_KEY,
};
pub use overlay::{
    hmac_equal_ascii, ov_addr_equal, ov_int, ov_or_nil_string, ov_quote, ov_resolve, ov_same_host,
    ov_string, overlay_compress, overlay_decompress, overlay_frame_packet, overlay_link_mac_hex,
    overlay_read_bounded, overlay_sign_packet, overlay_verify_and_strip_packet, set_overlay_log,
    LinkHandler, LogFn, OvObject, OverlayManager, OverlayRole, PacketHandler,
    OVERLAY_AUTH_DROP_LOG_EVERY, OVERLAY_AUTH_MAC_BYTES, OVERLAY_GZIP_READ_CHUNK,
    OVERLAY_IO_THREADS, OVERLAY_MAX_DECOMPRESSED_LEN, OVERLAY_MAX_PACKET_SIZE,
    OVERLAY_MAX_PING_FAILURES, OVERLAY_MAX_SEEN_SEQ_SIZE, OVERLAY_PER_SOURCE_SEEN_CAP,
    OVERLAY_PING_INTERVAL, OVERLAY_READ_BUFFER_SIZE, OVERLAY_READ_TIMEOUT, OVERLAY_SEEN_CUTOFF_MS,
    OVERLAY_SEEN_EVICT_CUTOFF,
};
pub use topology::{
    set_topology_main_thread, shutdown_topology_delay, topo_bool, topo_create_node_id,
    topo_err_code, topo_int, topo_str, topology_delay_schedule, topology_handle_instruction,
    topology_handle_signal, topology_overlay_port, topology_peer_latency, topology_prefetch_relay,
    topology_run_on_main_thread, topology_session_phase, TopologyCallback, TopologyClient,
    TOPO_AWAIT_POLL_EVERY, TOPO_AWAIT_TERMINATION, TOPO_ROUTE_POLL, TOPO_ROUTE_REPORT_READY,
    TOPO_SCHEDULE_DELAY_MS, TOPO_SCHEDULE_PERIOD_MS, TOPO_UUID_PREFIX_LEN,
};
