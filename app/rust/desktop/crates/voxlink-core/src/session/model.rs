use crate::events::SessionSnapshot as WireSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(pub u64);

impl SessionId {
    pub const fn value(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Host,
    Guest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Idle,
    Creating,
    Joining,
    Hosting(SessionId),
    InRoom(SessionId),
    Leaving(SessionId),
}

impl SessionPhase {
    pub const fn is_busy(self) -> bool {
        !matches!(self, Self::Idle)
    }

    pub const fn is_idle(self) -> bool {
        matches!(self, Self::Idle)
    }

    pub const fn session_id(self) -> Option<SessionId> {
        match self {
            Self::Hosting(id) | Self::InRoom(id) | Self::Leaving(id) => Some(id),
            Self::Idle | Self::Creating | Self::Joining => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomSnapshot(pub Value);

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    pub phase: SessionPhase,
    pub room: Option<RoomSnapshot>,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            phase: SessionPhase::Idle,
            room: None,
        }
    }
}

impl SessionSnapshot {
    pub const fn busy(&self) -> bool {
        self.phase.is_busy()
    }

    pub fn clear_if_current(&mut self, session_id: SessionId) -> bool {
        if self.phase.session_id() != Some(session_id) {
            return false;
        }
        *self = Self::default();
        true
    }

    pub fn to_wire(&self) -> WireSnapshot {
        let state = match self.phase {
            SessionPhase::Hosting(_) => crate::events::SessionState::Hosting,
            SessionPhase::InRoom(_) => crate::events::SessionState::InRoom,
            SessionPhase::Idle
            | SessionPhase::Creating
            | SessionPhase::Joining
            | SessionPhase::Leaving(_) => crate::events::SessionState::Idle,
        };
        let room = if matches!(
            self.phase,
            SessionPhase::Hosting(_) | SessionPhase::InRoom(_)
        ) {
            self.room.clone().unwrap_or(RoomSnapshot(Value::Null))
        } else {
            RoomSnapshot(Value::Null)
        };
        WireSnapshot {
            state,
            room: room.0,
        }
    }
}

impl Serialize for SessionSnapshot {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_wire().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SessionSnapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = WireSnapshot::deserialize(deserializer)?;
        let phase = match wire.state {
            crate::events::SessionState::Idle => SessionPhase::Idle,
            crate::events::SessionState::Hosting => SessionPhase::Hosting(SessionId(0)),
            crate::events::SessionState::InRoom => SessionPhase::InRoom(SessionId(0)),
        };
        let room = if wire.room.is_null() {
            None
        } else {
            Some(RoomSnapshot(wire.room))
        };
        Ok(Self { phase, room })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinAttemptGeneration(u64);

impl Default for JoinAttemptGeneration {
    fn default() -> Self {
        Self(1)
    }
}

impl JoinAttemptGeneration {
    pub fn begin(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(1).max(1);
        self.0
    }

    pub const fn current(self) -> u64 {
        self.0
    }

    pub const fn is_current(self, generation: u64) -> bool {
        self.0 == generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generation_is_monotonic() {
        let mut generation = JoinAttemptGeneration::default();
        let first = generation.begin();
        let second = generation.begin();
        assert!(second > first);
        assert!(generation.is_current(second));
        assert!(!generation.is_current(first));
    }

    #[test]
    fn transient_phases_stay_publicly_idle() {
        for phase in [SessionPhase::Creating, SessionPhase::Joining] {
            assert!(phase.is_busy());
            let snapshot = SessionSnapshot { phase, room: None };
            assert_eq!(
                serde_json::to_value(snapshot).unwrap(),
                json!({"state":"idle","room":null})
            );
        }
    }

    #[test]
    fn active_phases_round_trip_room() {
        let snapshot = SessionSnapshot {
            phase: SessionPhase::Hosting(SessionId(9)),
            room: Some(RoomSnapshot(json!({"code":"ABC234","isHost":true}))),
        };
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap(),
            json!({"state":"hosting","room":{"code":"ABC234","isHost":true}})
        );
        let decoded: SessionSnapshot = serde_json::from_value(
            json!({"state":"in_room","room":{"code":"ABC234","isHost":false}}),
        )
        .unwrap();
        assert_eq!(decoded.phase, SessionPhase::InRoom(SessionId(0)));
    }

    #[test]
    fn leaving_hides_room_and_old_clear_is_rejected() {
        let mut current = SessionSnapshot {
            phase: SessionPhase::InRoom(SessionId(2)),
            room: Some(RoomSnapshot(json!({"code":"ABC234"}))),
        };
        assert!(!current.clear_if_current(SessionId(1)));
        current.phase = SessionPhase::Leaving(SessionId(2));
        assert_eq!(
            serde_json::to_value(&current).unwrap(),
            json!({"state":"idle","room":null})
        );
        assert!(current.clear_if_current(SessionId(2)));
        assert_eq!(current.phase, SessionPhase::Idle);
        assert!(current.room.is_none());
    }
}
