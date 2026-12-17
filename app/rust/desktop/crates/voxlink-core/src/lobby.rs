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
    /// 对齐 Go `App.ListRooms(queryJSON string)` 的 parseParams：
    /// 参数既可能是已解析的 JSON 对象，也可能是前端/桥接层原样传下来的 JSON 字符串。
    /// 桌面 Tauri 桥（`bridge_call`）传的就是字符串——只按对象反序列化会把整段 JSON
    /// 文本当成结构体，直接报 INVALID_PARAMS（大厅列表永远加载不出来）。
    pub fn from_value(value: &Value) -> Result<Self, APIError> {
        let parsed;
        let value = match value {
            Value::Null => return Ok(Self::default()),
            Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Ok(Self::default());
                }
                parsed = serde_json::from_str::<Value>(trimmed).map_err(|error| {
                    APIError::new("INVALID_PARAMS", format!("参数解析失败: {error}"))
                })?;
                &parsed
            }
            other => other,
        };
        if value.is_null() {
            return Ok(Self::default());
        }
        let object = value
            .as_object()
            .ok_or_else(|| APIError::new("INVALID_PARAMS", "参数解析失败: 参数必须是 JSON 对象"))?;
        let mut query = Self {
            page: int_field(object, "page")?,
            size: int_field(object, "size")?,
            category: string_field(object, "category")?,
            loader: string_field(object, "loader")?,
            source: string_field(object, "source")?,
            search: string_field(object, "search")?,
        };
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

/// null / 缺省等价于 Go `json.Unmarshal` 的零值，显式 null 不应当成类型错误。
fn string_field(object: &ObjectMap, key: &str) -> Result<String, APIError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(APIError::new(
            "INVALID_PARAMS",
            format!("参数解析失败: 字段 {key} 应为字符串，收到 {other}"),
        )),
    }
}

fn int_field(object: &ObjectMap, key: &str) -> Result<i64, APIError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(value) if value.is_i64() || value.is_u64() => value.as_i64().ok_or_else(|| {
            APIError::new(
                "INVALID_PARAMS",
                format!("参数解析失败: 字段 {key} 超出整数范围"),
            )
        }),
        Some(other) => Err(APIError::new(
            "INVALID_PARAMS",
            format!("参数解析失败: 字段 {key} 应为整数，收到 {other}"),
        )),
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
    fn list_query_accepts_json_string_from_desktop_bridge() {
        // 桌面 Tauri 桥把前端 `JSON.stringify({...})` 原样作为字符串传进来，
        // 必须与对象形态解析出完全相同的查询。
        let from_string = ListRoomsQuery::from_value(&json!(
            r#"{"page":2,"size":12,"category":"生存","loader":"fabric","source":"","search":""}"#
        ))
        .unwrap();
        let from_object = ListRoomsQuery::from_value(&json!({
            "page": 2,
            "size": 12,
            "category": "生存",
            "loader": "fabric",
            "source": "",
            "search": ""
        }))
        .unwrap();
        assert_eq!(from_string.page, 2);
        assert_eq!(from_string.size, 12);
        assert_eq!(from_string.category, "生存");
        assert_eq!(from_string.loader, "fabric");
        assert_eq!(
            from_string.wire_query().get("page"),
            from_object.wire_query().get("page")
        );
    }

    #[test]
    fn list_query_tolerates_null_and_missing_fields() {
        let query = ListRoomsQuery::from_value(&json!({
            "page": null,
            "size": null,
            "category": null,
            "loader": null,
            "source": null,
            "search": null
        }))
        .unwrap();
        assert_eq!(query.page, 1);
        assert_eq!(query.size, 20);
        assert!(query.category.is_empty());
        assert!(ListRoomsQuery::from_value(&json!("")).unwrap().page == 1);
        assert_eq!(
            ListRoomsQuery::from_value(&json!("not json"))
                .unwrap_err()
                .code,
            "INVALID_PARAMS"
        );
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
