use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub event: String,
    pub data: Value,
    pub ts: i64,
}

impl Event {
    pub fn new(name: impl Into<String>, data: Value) -> Self {
        Self {
            event: name.into(),
            data,
            ts: chrono::Utc::now().timestamp_millis(),
        }
    }

    pub fn to_ndjson(&self) -> String {
        let mut fields = serde_json::Map::new();
        fields.insert("event".to_owned(), Value::String(self.event.clone()));
        fields.insert("ts".to_owned(), Value::Number(self.ts.into()));
        match &self.data {
            Value::Object(data) => {
                for (key, value) in data {
                    fields.insert(key.clone(), value.clone());
                }
            }
            data => {
                fields.insert("data".to_owned(), data.clone());
            }
        }
        // Go encoding/json 对 map 键排序，这里必须一致
        let mut sorted: Vec<(String, Value)> = fields.into_iter().collect();
        sorted.sort_by(|left, right| left.0.cmp(&right.0));
        let ordered: serde_json::Map<String, Value> = sorted.into_iter().collect();
        serde_json::to_string(&ordered).unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<Event>,
}

impl Default for EventBus {
    fn default() -> Self {
        let (sender, _) = broadcast::channel(1024);
        Self { sender }
    }
}

impl EventBus {
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.sender.subscribe()
    }

    pub fn emit(&self, name: impl Into<String>, data: Value) {
        let _ = self.sender.send(Event::new(name, data));
    }

    pub fn emit_event(&self, event: Event) {
        let _ = self.sender.send(event);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Hosting,
    InRoom,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionSnapshot {
    pub state: SessionState,
    pub room: Value,
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            state: SessionState::Idle,
            room: Value::Null,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnPhase {
    P2p,
    Direct,
    Prelay,
    Turn,
    Fed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnStatus {
    Trying,
    Failed,
    Success,
    Idle,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConnState {
    pub phase: String,
    pub status: ConnStatus,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nat: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Value>,
}

impl Default for ConnState {
    fn default() -> Self {
        Self {
            phase: String::new(),
            status: ConnStatus::Idle,
            address: String::new(),
            detail: String::new(),
            nat: None,
            progress: None,
        }
    }
}

pub fn known_events() -> Value {
    serde_json::json!([
        {"event":"session:state","fields":["state","room"]},
        {"event":"conn:state","fields":["phase","status","address","detail","nat","progress"]},
        {"event":"signal","fields":["type","from","data","timestamp"]},
        {"event":"net:log","fields":["level","msg","ts"]},
        {"event":"modsync:progress","fields":["overallPct","done","total","current"]},
        {"event":"modsync:download","fields":["outcome","downloaded"]},
        {"event":"modsync:resolve","fields":["resolving"]},
        {"event":"modsync:resolved","fields":["key","title","bucket"]},
        {"event":"log:uploaded","fields":["scope","ok","size"]},
        {"event":"update:progress","fields":["progress"]},
        {"event":"update:failed","fields":["error"]},
        {"event":"update:ready","fields":["version"]}
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ndjson_flattens_data_like_go() {
        let event = Event {
            event: "conn:state".to_owned(),
            data: json!({"phase":"p2p","status":"success"}),
            ts: 123,
        };
        assert_eq!(
            event.to_ndjson(),
            r#"{"event":"conn:state","phase":"p2p","status":"success","ts":123}"#
        );
    }

    #[test]
    fn bus_delivers_events_to_subscribers() {
        let bus = EventBus::default();
        let mut receiver = bus.subscribe();
        bus.emit("session:state", json!({"state":"idle"}));
        let event = receiver.try_recv().unwrap();
        assert_eq!(event.event, "session:state");
        assert_eq!(event.data["state"], "idle");
    }

    #[test]
    fn idle_snapshot_matches_frontend_contract() {
        assert_eq!(
            serde_json::to_value(SessionSnapshot::default()).unwrap(),
            json!({"state":"idle","room":null})
        );
    }

    #[test]
    fn empty_conn_snapshot_uses_go_zero_values() {
        let snapshot = ConnState::default();
        assert_eq!(
            serde_json::to_value(snapshot).unwrap(),
            json!({"phase":"","status":"idle","address":"","detail":""})
        );
    }
}
