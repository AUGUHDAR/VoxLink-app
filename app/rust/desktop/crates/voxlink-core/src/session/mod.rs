mod coordinator;
mod heartbeat;
mod model;
mod runtime;
mod signaling;
mod transport;

#[cfg(test)]
mod coordinator_tests;
#[cfg(test)]
mod runtime_tests;

pub use runtime::{
    decode_signal, heartbeat_backoff, is_fatal_api_error, is_fatal_auth_error,
    is_soft_server_error, poll_backoff, run_heartbeat_loop, run_poll_loop, run_safety_net,
    HeartbeatFailure, HeartbeatReply, RuntimeConfig, SessionRuntime, DEFAULT_HEARTBEAT_INTERVAL,
    HTTP_POLL_INTERVAL, MAX_HEARTBEAT_FAILURES, MAX_POLL_FAILURES, SIGNALING_DEGRADED_INTERVAL,
    SIGNALING_DEGRADED_THRESHOLD, WS_SAFETY_NET_EVERY,
};

#[cfg(test)]
pub(crate) use coordinator::wire_dispatcher_to_engine;
pub use coordinator::{
    valid_join_code, CreateRoomRequest, JoinRoomRequest, SessionCoordinator, SessionServices,
};
pub use heartbeat::{
    run_heartbeat, run_heartbeat_with, HeartbeatCancellation, HeartbeatConfig, HeartbeatError,
    HeartbeatEvent, HeartbeatResponse, HeartbeatRun, HeartbeatSnapshot, HeartbeatStopReason,
    HeartbeatTopology, HeartbeatTransport,
};
pub use model::{
    JoinAttemptGeneration, Role, RoomSnapshot, SessionId, SessionPhase, SessionSnapshot,
};
pub use signaling::{
    ModSyncHandler, PeerSource, SignalCursor, SignalDispatcher, SignalHandler, SignalHandlers,
    SignalKind, SignalMessage, CONN_SIGNAL_TYPES,
};
pub use transport::{
    HttpSignalingTransport, PollResult, SignalingTransport, TransportError, TransportOptions,
    WebSocketSignalingTransport, WsFrame,
};
