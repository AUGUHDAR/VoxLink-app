//! 大厅只读接口，对齐 Go app.go。

use crate::api::{call_error_envelope, APIError, ApiClient, QueryValues};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub type Categories = BTreeMap<String, Value>;
type ObjectMap = serde_json::Map<String, Value>;

/// 保留房间公开字段及附加字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoomInfo {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub host_ip: String,
    #[serde(default)]
    pub host_ipv6: String,
    #[serde(default)]
    pub host_port: i64,
    #[serde(default)]
    pub max_players: i64,
    #[serde(default)]
    pub current_players: i64,
    #[serde(default)]
    pub has_password: bool,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub game_version: String,
    #[serde(default)]
    pub loader: String,
    #[serde(default)]
    pub client_type: String,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub expires_in: i64,
    #[serde(flatten)]
    pub extra: ObjectMap,
}

impl RoomInfo {
    pub fn to_value(&self) -> Value {
        let mut room = self.extra.clone();
        room.insert("code".to_owned(), json!(self.code));
        room.insert("name".to_owned(), json!(self.name));
        room.insert("hostIp".to_owned(), json!(self.host_ip));
        room.insert("hostIpv6".to_owned(), json!(self.host_ipv6));
        room.insert("hostPort".to_owned(), json!(self.host_port));
        room.insert("maxPlayers".to_owned(), json!(self.max_players));
        room.insert("currentPlayers".to_owned(), json!(self.current_players));
        room.insert("hasPassword".to_owned(), json!(self.has_password));
        room.insert("category".to_owned(), json!(self.category));
        room.insert("gameVersion".to_owned(), json!(self.game_version));
        room.insert("loader".to_owned(), json!(self.loader));
        room.insert("clientType".to_owned(), json!(self.client_type));
        room.insert("visible".to_owned(), json!(self.visible));
        room.insert("expiresIn".to_owned(), json!(self.expires_in));
        Value::Object(room)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSummary {
    pub name: String,
    #[serde(flatten)]
    pub extra: ObjectMap,
}

impl RoomSummary {
    pub fn from_value(value: Value) -> Option<Self> {
        let object = value.as_object()?;
        Some(Self {
            name: object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            extra: object.clone(),
        })
    }

    pub fn to_value(&self) -> Value {
        let mut room = self.extra.clone();
        room.insert("name".to_owned(), json!(self.name));
        Value::Object(room)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ListRoomsQuery {
    pub page: i64,
    pub size: i64,
    pub category: String,
    pub loader: String,
    pub source: String,
    pub search: String,
}
impl Default for ListRoomsQuery {
    fn default() -> Self {
        Self {
            page: 1,
            size: 20,
            category: String::new(),
            loader: String::new(),
            source: String::new(),
            search: String::new(),
        }
    }
}

impl ListRoomsQuery {
    pub fn from_value(value: &Value) -> Result<Self, APIError> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let mut query: Self = serde_json::from_value(value.clone())
            .map_err(|error| APIError::new("INVALID_PARAMS", format!("参数解析失败: {error}")))?;
        if query.page <= 0 {
            query.page = 1;
        }
        if query.size <= 0 {
            query.size = 20;
        }
        Ok(query)
    }

    fn wire_query(&self) -> QueryValues {
        let mut query = QueryValues::new();
        query.set("page", self.page.to_string());
        query.set("size", self.size.to_string());
        query.set("clientType", "app");
        if !self.category.is_empty() {
            query.set("category", &self.category);
        }
        if !self.loader.is_empty() {
            query.set("loader", &self.loader);
        }
        if self.source == "voxlink" || self.source == "happylink" {
            query.set("source", &self.source);
        }
        query
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomList {
    #[serde(default)]
    pub rooms: Vec<RoomSummary>,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub page: i64,
    #[serde(default)]
    pub size: i64,
}

impl RoomList {
    pub fn into_value(mut self) -> Value {
        let rooms = self
            .rooms
            .drain(..)
            .map(|room| room.to_value())
            .collect::<Vec<_>>();
        json!({
            "rooms": rooms,
            "total": self.total,
            "page": self.page,
            "size": self.size,
        })
    }
}

/// 六个大厅绑定返回 Go 同款信封。
#[derive(Debug, Clone)]
pub struct Lobby {
    pub api: ApiClient,
    pub base_url: String,
}

impl Lobby {
    pub fn new(api: ApiClient, base_url: impl Into<String>) -> Self {
        Self {
            api,
            base_url: base_url.into(),
        }
    }

    pub fn default_url() -> Self {
        #[cfg(feature = "lab-server-url")]
        let base_url = crate::settings::lab_server_url()
            .unwrap_or_else(|| crate::DEFAULT_SERVER_URL.to_owned());
        #[cfg(not(feature = "lab-server-url"))]
        let base_url = crate::DEFAULT_SERVER_URL.to_owned();
        Self::new(ApiClient::new(), base_url)
    }

    pub async fn get_categories(&self) -> crate::Envelope {
        match self
            .api
            .get::<Categories>(&self.base_url, "/categories", &QueryValues::new())
            .await
        {
            Ok(data) => crate::Envelope::ok(data),
            Err(error) => call_error_envelope(&error),
        }
    }

    pub async fn list_rooms(&self, query: ListRoomsQuery) -> crate::Envelope {
        let wire_query = query.wire_query();
        match self
            .api
            .get::<RoomList>(&self.base_url, "/room/list", &wire_query)
            .await
        {
            Ok(mut data) => {
                if !query.search.is_empty() {
                    let needle = query.search.to_lowercase();
                    data.rooms
                        .retain(|room| room.name.to_lowercase().contains(&needle));
                    data.total = data.rooms.len() as i64;
                }
                crate::Envelope::ok(data.into_value())
            }
            Err(error) => call_error_envelope(&error),
        }
    }

    pub async fn list_rooms_value(&self, query: Value) -> crate::Envelope {
        match ListRoomsQuery::from_value(&query) {
            Ok(query) => self.list_rooms(query).await,
            Err(error) => call_error_envelope(&error),
        }
    }

    pub async fn room_info(&self, code: &str) -> crate::Envelope {
        if code.is_empty() {
            return crate::Envelope::error(crate::ErrorCode::InvalidParams, "房间码不能为空");
        }
        let mut query = QueryValues::new();
        query.set("code", code);
        match self
            .api
            .get::<RoomInfo>(&self.base_url, "/room/info", &query)
            .await
        {
            Ok(room) => crate::Envelope::ok(room.to_value()),
            Err(error) => call_error_envelope(&error),
        }
    }

    pub async fn relay_status(&self) -> crate::Envelope {
        self.get_object("/relay/status", &QueryValues::new()).await
    }

    pub async fn relay_list(&self) -> crate::Envelope {
        self.get_object("/relay/list", &QueryValues::new()).await
    }

    pub async fn get_stun(&self) -> crate::Envelope {
        self.get_object("/stun", &QueryValues::new()).await
    }

    async fn get_object(&self, route: &str, query: &QueryValues) -> crate::Envelope {
        match self
            .api
            .get::<BTreeMap<String, Value>>(&self.base_url, route, query)
            .await
        {
            Ok(data) => crate::Envelope::ok(data),
            Err(error) => call_error_envelope(&error),
        }
    }
}

/// 仅按房名做不区分大小写的包含匹配。
pub fn filter_rooms(rooms: &[RoomSummary], search: &str) -> Vec<RoomSummary> {
    let needle = search.to_lowercase();
    rooms
        .iter()
        .filter(|room| room.name.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_query_defaults_and_optional_fields_match_go() {
        let query = ListRoomsQuery::from_value(&json!({
            "page": 0,
            "size": -1,
            "category": "生存",
            "loader": "fabric",
            "source": "unknown",
            "search": "not sent"
        }))
        .unwrap();
        assert_eq!(query.page, 1);
        assert_eq!(query.size, 20);
        let wire = query.wire_query();
        assert_eq!(wire.get("clientType"), Some("app"));
        assert_eq!(wire.get("category"), Some("生存"));
        assert_eq!(wire.get("loader"), Some("fabric"));
        assert_eq!(wire.get("source"), None);
        assert_eq!(wire.get("search"), None);
    }

    #[test]
    fn source_is_only_sent_for_supported_values() {
        for source in ["voxlink", "happylink"] {
            let query = ListRoomsQuery {
                source: source.to_owned(),
                ..ListRoomsQuery::default()
            };
            assert_eq!(query.wire_query().get("source"), Some(source));
        }
    }

    #[test]
    fn filter_rooms_matches_go_cases() {
        let rooms = [
            RoomSummary::from_value(json!({"name": "生存小队", "code": "A"})).unwrap(),
            RoomSummary::from_value(json!({"name": "Redstone World", "code": "B"})).unwrap(),
            RoomSummary::from_value(json!({"name": "redstone 测试", "code": "C"})).unwrap(),
        ];
        assert_eq!(filter_rooms(&rooms, "REDSTONE").len(), 2);
        assert!(filter_rooms(&rooms, "不存在").is_empty());
    }
}
