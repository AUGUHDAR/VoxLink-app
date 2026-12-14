//! 命令表：解析、--help 与 describe --json 都从这张表出来。

use serde_json::{json, Map, Value};

/// 一个命令行参数：`--kebab-name` 映射到流程层 JSON 字段 camelCase。
#[derive(Debug, Clone)]
pub struct Param {
    /// 参数名（不带 `--`）。
    pub name: &'static str,
    /// 流程层字段名。
    pub field: &'static str,
    pub kind: ParamKind,
    pub default: Default,
    pub help: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamKind {
    Str,
    Int,
    Bool,
    Strings,
}

impl ParamKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Str => "string",
            Self::Int => "int",
            Self::Bool => "bool",
            Self::Strings => "strings",
        }
    }
}

/// 默认值；`None` 对应 Go 里"刻意不写 Default"的可选开关。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Default {
    None,
    Str(&'static str),
    Int(i64),
    Bool(bool),
}

impl Default {
    pub fn to_json(self) -> Value {
        match self {
            Self::None => Value::Null,
            Self::Str(text) => Value::String(text.to_owned()),
            Self::Int(number) => Value::from(number),
            Self::Bool(flag) => Value::Bool(flag),
        }
    }
}

impl Param {
    const fn str(name: &'static str, field: &'static str, help: &'static str) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Str,
            default: Default::None,
            help,
        }
    }

    const fn str_with(
        name: &'static str,
        field: &'static str,
        default: &'static str,
        help: &'static str,
    ) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Str,
            default: Default::Str(default),
            help,
        }
    }

    const fn int(
        name: &'static str,
        field: &'static str,
        default: i64,
        help: &'static str,
    ) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Int,
            default: Default::Int(default),
            help,
        }
    }

    const fn boolean(name: &'static str, field: &'static str, help: &'static str) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Bool,
            default: Default::None,
            help,
        }
    }

    const fn boolean_with(
        name: &'static str,
        field: &'static str,
        default: bool,
        help: &'static str,
    ) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Bool,
            default: Default::Bool(default),
            help,
        }
    }

    const fn strings(name: &'static str, field: &'static str, help: &'static str) -> Self {
        Self {
            name,
            field,
            kind: ParamKind::Strings,
            default: Default::None,
            help,
        }
    }
}

/// 一条命令；`single` 非空表示流程层收裸字符串。
#[derive(Debug, Clone)]
pub struct Command {
    pub path: &'static str,
    pub summary: &'static str,
    pub single: Option<&'static str>,
    pub params: &'static [Param],
    /// Go 侧已知缺陷说明；`None` 表示无差异。
    pub known_defect: Option<&'static str>,
}

const ROOM_CREATE_PARAMS: &[Param] = &[
    Param::str("name", "name", "房间名"),
    Param::int("port", "hostPort", 25565, "本地游戏端口"),
    Param::str("password", "password", "房间密码（可空）"),
    Param::str_with("category", "category", "other", "分类标签"),
    Param::str_with("loader", "loader", "unknown", "加载器名，如实上报"),
    Param::str_with("game-version", "gameVersion", "unknown", "游戏版本"),
    Param::boolean_with("public", "visible", true, "是否公开进大厅"),
    Param::str(
        "client-tag",
        "clientTag",
        "服务端显示的客户端标签，≤10 字（例：--client-tag=pcl2 / --client-tag=星光启动器）",
    ),
];

const ROOM_JOIN_PARAMS: &[Param] = &[
    Param::str("code", "code", "6 位房号"),
    Param::str("password", "password", "房间密码"),
    Param::str_with(
        "modsync",
        "modsync",
        "gate",
        "必装模组门控：gate|apply|skip|off（默认 gate：需要装东西就返回差异分区、不加入）",
    ),
    Param::int(
        "downloadTimeoutSec",
        "downloadTimeoutSec",
        900,
        "modsync=apply 时等下载终局的秒数",
    ),
];

const LOBBY_LIST_PARAMS: &[Param] = &[
    Param::int("page", "page", 1, "页码"),
    Param::int("size", "size", 20, "每页条数"),
    Param::str("category", "category", "按分类过滤"),
    Param::str("loader", "loader", "按加载器过滤"),
    Param::str("search", "search", "按房间名模糊搜索"),
];

const ROOM_UPDATE_PARAMS: &[Param] = &[
    Param::str("name", "name", "新房间名"),
    Param::str("category", "category", "新分类"),
    Param::boolean("public", "visible", "是否公开"),
    Param::str("password", "password", "新密码（空串=清除）"),
];

const TICKET_SUBMIT_PARAMS: &[Param] = &[
    Param::str("text", "description", "问题描述"),
    Param::strings("files", "files", "附件路径，逗号分隔"),
];

const TICKET_REPLY_PARAMS: &[Param] = &[
    Param::str("id", "id", "工单号"),
    Param::str("text", "text", "追问内容"),
    Param::strings("files", "files", "附件路径，逗号分隔"),
];

const TICKET_RETRACT_PARAMS: &[Param] = &[
    Param::str("id", "id", "工单号"),
    Param::str("msg", "msg", "要撤回的消息号"),
];

const MODSYNC_GATE_PARAMS: &[Param] = &[
    Param::str("code", "code", "6 位房号（VoxLink 房号才走门控）"),
    Param::str("scope", "scope", "检查范围：required|all（留空按设置走）"),
];

// Go 侧这两个参数不写 Default（describe 里是 null），字段名保持一致。
const MODSYNC_DOWNLOAD_PARAMS: &[Param] = &[
    Param::str("code", "code", "6 位房号"),
    Param::str("scope", "scope", "检查范围"),
    Param::int(
        "downloadTimeoutSec",
        "downloadTimeoutSec",
        900,
        "等下载终局的秒数",
    ),
];

const MODSYNC_WAIT_PARAMS: &[Param] = &[Param::int("timeout-sec", "timeoutSec", 900, "等待秒数")];

const MODSYNC_KEYS_PARAMS: &[Param] = &[Param::strings("keys", "keys", "版本冲突键，逗号分隔")];

const MODSYNC_SETTINGS_SAVE_PARAMS: &[Param] = &[Param::str(
    "json",
    "jsonRaw",
    "modSyncSettingsView 的完整 JSON（可只给要改的块）",
)];

const CODE_PARAMS: &[Param] = &[Param::str("code", "code", "6 位房号")];

const ID_PARAMS: &[Param] = &[Param::str("id", "id", "工单号")];

const UI_SERVE_PARAMS: &[Param] = &[
    Param::int("port", "port", 0, "HTTP 监听端口，0=随机"),
    Param::str(
        "portfile",
        "portfile",
        "握手文件：写入 {port,token} 供壳读取",
    ),
    Param::str("token", "token", "固定访问令牌（缺省随机生成）"),
];

const SETTINGS_SAVE_PARAMS: &[Param] = &[
    Param::str("theme", "theme", "light|dark"),
    Param::str(
        "client-tag",
        "clientTag",
        "持久客户端标签（≤10 字）；room create --client-tag 只影响当次",
    ),
    Param::boolean_with(
        "relay-enabled",
        "relayEnabled",
        true,
        "是否允许中继（默认开）",
    ),
];

/// 全表：新增命令只加这里。
pub static COMMANDS: &[Command] = &[
    Command {
        path: "room create",
        summary: "创建房间并开启会话",
        single: None,
        params: ROOM_CREATE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "room join",
        summary: "加入房间并开启会话（默认先过必装模组门控）",
        single: None,
        params: ROOM_JOIN_PARAMS,
        known_defect: None,
    },
    Command {
        path: "room leave",
        summary: "离开当前房间",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "room status",
        summary: "当前会话状态",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "room info",
        summary: "查询房间公开信息",
        single: Some("code"),
        params: CODE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "room update",
        summary: "修改自己房间的信息",
        single: None,
        params: ROOM_UPDATE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "room mods",
        summary: "查询房间模组清单",
        single: Some("code"),
        params: CODE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "lobby list",
        summary: "列出大厅房间",
        single: None,
        params: LOBBY_LIST_PARAMS,
        known_defect: None,
    },
    Command {
        path: "lobby categories",
        summary: "列出可用分类",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "settings get",
        summary: "读取设置",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "settings save",
        summary: "保存设置",
        single: None,
        params: SETTINGS_SAVE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "relay status",
        summary: "中继服务是否可用",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "relay list",
        summary: "中继节点列表",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "net stun",
        summary: "服务端看到的本机公网地址",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "net ports",
        summary: "本机在监听的游戏端口",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "ticket list",
        summary: "本机工单列表",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "ticket poll",
        summary: "轮询未读与状态",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "ticket submit",
        summary: "提交工单",
        single: None,
        params: TICKET_SUBMIT_PARAMS,
        known_defect: None,
    },
    Command {
        path: "ticket detail",
        summary: "工单详情",
        single: Some("id"),
        params: ID_PARAMS,
        known_defect: None,
    },
    Command {
        path: "ticket reply",
        summary: "追问",
        single: None,
        params: TICKET_REPLY_PARAMS,
        known_defect: None,
    },
    Command {
        path: "ticket retract",
        summary: "撤回自己最后一条追问",
        single: None,
        params: TICKET_RETRACT_PARAMS,
        known_defect: None,
    },
    Command {
        path: "ticket viewed",
        summary: "标记已读",
        single: Some("id"),
        params: ID_PARAMS,
        known_defect: None,
    },
    Command {
        path: "ticket delete",
        summary: "本地软删除工单",
        single: Some("id"),
        params: ID_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync gate",
        summary: "跑加入前的必装模组门控（只查不动）",
        single: None,
        params: MODSYNC_GATE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync download",
        summary: "门控后下载全部可自动安装条目，并等终局",
        single: None,
        params: MODSYNC_DOWNLOAD_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync state",
        summary: "下载是否在跑 + 上一轮终局快照",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync wait",
        summary: "等当前下载终局（不重新发起）",
        single: None,
        params: MODSYNC_WAIT_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync cancel",
        summary: "取消进行中的下载",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync bypass",
        summary: "记下本房跳过门控（等价 UI 的直接进入）",
        single: Some("code"),
        params: CODE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync clear",
        summary: "清除本房门控状态",
        single: Some("code"),
        params: CODE_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync skipped",
        summary: "记住这些版本冲突键已被放行",
        single: None,
        params: MODSYNC_KEYS_PARAMS,
        known_defect: None,
    },
    Command {
        path: "modsync note",
        summary: "取直通提示一行（key+args，不渲染）",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync host-status",
        summary: "房主侧清单服务状态",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync rebuild",
        summary: "重建房主本地清单缓存",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync settings",
        summary: "读模组同步设置（实例/mods 目录/开关）",
        single: None,
        params: &[],
        known_defect: None,
    },
    Command {
        path: "modsync settings save",
        // Go 里这条永远走不到：lookupCommand 只比较前两词，于是 "save" 变成多余位置参数
        // → USAGE/2。保留同名入口，行为与 Go 一致，并在 describe 里标注。
        summary: "写模组同步设置",
        single: None,
        params: MODSYNC_SETTINGS_SAVE_PARAMS,
        known_defect: Some(
            "Go 二段前缀匹配使本命令不可达（\"save\" 被判为多余位置参数）；Rust 保持同一行为",
        ),
    },
    Command {
        path: "ui serve",
        summary: "本机回环起移动端 Web UI（安卓壳/Termux 浏览器用）",
        single: None,
        params: UI_SERVE_PARAMS,
        known_defect: None,
    },
];

/// 按路径查命令。
pub fn find(path: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.path == path)
}

/// 最长前缀匹配；返回命令与已消费的词数。
///
/// 逐字复刻 Go `lookupCommand`：只比较"前两词"与整个路径，因此三段路径
/// （`modsync settings save`）永远匹配不到——这是 Go 侧已知缺陷，此处保留。
pub fn lookup(args: &[String]) -> Result<(&'static Command, usize), String> {
    let Some(first) = args.first() else {
        return Err("未知命令 \"\"，用 --help 或 describe --json 看可用命令".to_owned());
    };
    let two = if args.len() >= 2 {
        format!("{first} {}", args[1])
    } else {
        first.clone()
    };
    for command in COMMANDS {
        let words = command.path.split(' ').count();
        if command.path == two || (words == 1 && command.path == first.as_str()) {
            return Ok((command, words));
        }
    }
    Err(format!(
        "未知命令 \"{first}\"，用 --help 或 describe --json 看可用命令"
    ))
}

/// 单个参数的取值。
#[derive(Debug, Clone, PartialEq)]
pub enum ParamValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Strings(Vec<String>),
}

impl ParamValue {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Str(text) => Value::String(text.clone()),
            Self::Int(number) => Value::from(*number),
            Self::Bool(flag) => Value::Bool(*flag),
            Self::Strings(items) => Value::Array(
                items
                    .iter()
                    .map(|item| Value::String(item.clone()))
                    .collect(),
            ),
        }
    }
}

/// 解析后的命令行。
#[derive(Debug, Clone)]
pub struct Parsed {
    pub command: &'static Command,
    /// 仅显式给出的参数（按表内顺序）。
    pub values: Vec<(&'static Param, ParamValue)>,
    pub events: String,
    pub timeout: String,
    pub json: String,
}

/// 逗号切分并去空白（Go `strings` 语义）。
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_int(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok()
}

/// Go `strconv.ParseBool` 的接受集合。
fn parse_bool(raw: &str) -> Option<bool> {
    match raw {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// 纯解析：不经 clap，逐条复刻 Go flag 的语义。
///
/// 支持 `--name value`、`--name=value`、`-name value`；bool 参数只吃 `=`
/// （Go 同：裸 `--switch` 视为 true，后面的词算位置参数）。
pub fn parse_args(args: &[String]) -> Result<Parsed, String> {
    let (command, consumed) = lookup(args)?;
    let rest = &args[consumed..];
    let mut values: Vec<(&'static Param, ParamValue)> = Vec::new();
    let mut events = "none".to_owned();
    let mut timeout = "0".to_owned();
    let mut json_arg = String::new();
    let mut index = 0;
    let mut positional: Vec<String> = Vec::new();
    while index < rest.len() {
        let token = rest[index].as_str();
        if token == "--" {
            positional.extend(rest[index + 1..].iter().cloned());
            break;
        }
        let Some(body) = token.strip_prefix("--").or_else(|| token.strip_prefix('-')) else {
            positional.extend(rest[index..].iter().cloned());
            break;
        };
        if body.is_empty() {
            positional.extend(rest[index..].iter().cloned());
            break;
        }
        let (name, inline) = match body.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (body, None),
        };
        match name {
            "events" | "timeout" | "json" => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        index += 1;
                        rest.get(index)
                            .cloned()
                            .ok_or_else(|| format!("flag needs an argument: -{name}"))?
                    }
                };
                match name {
                    "events" => events = value,
                    "timeout" => timeout = value,
                    _ => json_arg = value,
                }
            }
            _ => {
                let Some(param) = command.params.iter().find(|param| param.name == name) else {
                    return Err(format!("flag provided but not defined: -{name}"));
                };
                let value = match param.kind {
                    ParamKind::Bool => {
                        let raw = match inline {
                            Some(raw) => raw,
                            // Go：裸开关=true，不吞下一个词。
                            None => {
                                values.retain(|(existing, _)| existing.name != param.name);
                                values.push((param, ParamValue::Bool(true)));
                                index += 1;
                                continue;
                            }
                        };
                        let Some(flag) = parse_bool(&raw) else {
                            return Err(format!(
                                "invalid boolean value \"{raw}\" for -{name}: parse error"
                            ));
                        };
                        ParamValue::Bool(flag)
                    }
                    ParamKind::Int => {
                        let raw = take_value(rest, &mut index, name, inline)?;
                        let Some(number) = parse_int(&raw) else {
                            return Err(format!(
                                "invalid value \"{raw}\" for flag -{name}: parse error"
                            ));
                        };
                        ParamValue::Int(number)
                    }
                    ParamKind::Strings => {
                        let raw = take_value(rest, &mut index, name, inline)?;
                        ParamValue::Strings(split_list(&raw))
                    }
                    ParamKind::Str => ParamValue::Str(take_value(rest, &mut index, name, inline)?),
                };
                values.retain(|(existing, _)| existing.name != param.name);
                values.push((param, value));
            }
        }
        index += 1;
    }
    if !positional.is_empty() {
        return Err(format!("多余的位置参数: {}", positional.join(" ")));
    }
    values.sort_by_key(|(param, _)| {
        command
            .params
            .iter()
            .position(|candidate| candidate.name == param.name)
            .unwrap_or(usize::MAX)
    });
    Ok(Parsed {
        command,
        values,
        events,
        timeout,
        json: json_arg,
    })
}

fn take_value(
    rest: &[String],
    index: &mut usize,
    name: &str,
    inline: Option<String>,
) -> Result<String, String> {
    match inline {
        Some(value) => Ok(value),
        None => {
            *index += 1;
            rest.get(*index)
                .cloned()
                .ok_or_else(|| format!("flag needs an argument: -{name}"))
        }
    }
}

/// 拼装 payload：先取 `--json` 对象，再用显式给出的参数覆盖同名字段。
pub fn build_payload(parsed: &Parsed) -> Result<String, String> {
    let mut object: Map<String, Value> = Map::new();
    if !parsed.json.trim().is_empty() {
        let parsed_json: Value = serde_json::from_str(&parsed.json)
            .map_err(|error| format!("--json 不是合法 JSON 对象: {error}"))?;
        match parsed_json {
            Value::Object(map) => object = map,
            _ => return Err("--json 不是合法 JSON 对象: 需要对象".to_owned()),
        }
    }
    for (param, value) in &parsed.values {
        object.insert(param.field.to_owned(), value.to_json());
    }
    if object.is_empty() {
        return Ok(String::new());
    }
    serde_json::to_string(&Value::Object(object))
        .map_err(|error| format!("参数序列化失败: {error}"))
}

/// 从 payload 里取一个裸字符串字段（Go `singleOf`）。
pub fn single_of(payload: &str, field: &str) -> String {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| {
            value
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// 从 payload 里取一个字符串字段（Go `cliFieldString`）。
pub fn field_string(payload: &str, field: &str) -> String {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| value.get(field).and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// 从 payload 里取一个整数字段（Go `cliFieldInt`）。
pub fn field_int(payload: &str, field: &str) -> i64 {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| value.get(field).cloned())
        .and_then(|value| match value {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|f| f as i64)),
            _ => None,
        })
        .unwrap_or(0)
}

/// 从 payload 里取字符串数组字段。
pub fn field_string_list(payload: &str, field: &str) -> Vec<String> {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|value| value.get(field).cloned())
        .and_then(|value| match value {
            Value::Array(items) => Some(
                items
                    .into_iter()
                    .filter_map(|item| match item {
                        Value::String(text) => Some(text),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

/// describe --json 的 data 段。
pub fn describe_data() -> Value {
    let capabilities = crate::output::capabilities();
    let commands: Vec<Value> = COMMANDS
        .iter()
        .map(|command| {
            let params: Vec<Value> = command
                .params
                .iter()
                .map(|param| {
                    json!({
                        "name": format!("--{}", param.name),
                        "field": param.field,
                        "kind": param.kind.as_str(),
                        "default": param.default.to_json(),
                        "help": param.help,
                    })
                })
                .collect();
            let mut entry = Map::new();
            entry.insert("command".to_owned(), json!(command.path));
            entry.insert("params".to_owned(), Value::Array(params));
            entry.insert("summary".to_owned(), json!(command.summary));
            if let Some(note) = command.known_defect {
                entry.insert("knownDefect".to_owned(), json!(note));
            }
            Value::Object(entry)
        })
        .collect();
    json!({
        "version": crate::output::app_version(),
        "protocolVersion": crate::output::protocol_version(),
        "capabilities": capabilities,
        "build": "cli",
        "os": crate::output::go_os(),
        "arch": crate::output::go_arch(),
        "envelope": "{ok,data} / {ok:false,error,code,message}",
        "exitCodes": {"0": "ok", "1": "business failure", "2": "usage error"},
        "globalFlags": [
            {"name": "--events", "kind": "string", "help": "none|ndjson，长任务事件流"},
            {"name": "--timeout", "kind": "duration", "help": "驻留上限，如 90s；0=不限"},
            {"name": "--json", "kind": "string", "help": "直接给参数 JSON 对象"},
        ],
        "events": crate::output::known_events(),
        // Go 侧已知缺陷需机器可读地标注出来，避免启动器把不可达命令当能力用。
        "knownDefects": known_defects(),
        "commands": commands,
    })
}

/// Go 已知缺陷清单（保留兼容入口，不静默改行为）。
pub fn known_defects() -> Value {
    json!([
        {
            "command": "modsync settings save",
            "kind": "unreachable",
            "detail": "Go 两段前缀匹配使 \"modsync settings save\" 不可达：\"modsync settings\" 先命中，\"save\" 被判为多余位置参数并返回 USAGE/2"
        },
        {
            "command": "modsync settings save",
            "kind": "flag-collision",
            "detail": "该命令的 --json 与全局 --json 同名，Go 中后者被前者覆盖"
        },
        {
            "command": "ui serve",
            "kind": "help-mismatch",
            "detail": "Go printUsage 不展开 ui serve（命令表在 httpui_serve.go 的 init 里追加），--help 与 describe 均有该行而 help 无"
        },
        {
            "command": "describe",
            "kind": "flag-tolerance",
            "detail": "describe/--version 忽略其后所有多余参数，不校验"
        }
    ])
}

/// 退出码说明文本。
pub fn usage_text(version: &str) -> String {
    let mut text = String::new();
    text.push_str(&format!(
        "VoxLink CLI {version} — 给启动器集成的无界面联机客户端\n\n"
    ));
    text.push_str("用法: voxlink-cli <域> <动作> [参数]        一条命令 = 一行 JSON\n");
    text.push_str("      voxlink-cli describe --json      机器可读命令表/协议号/能力清单\n");
    text.push_str("      voxlink-cli --version            版本与协议号\n\n");
    text.push_str("长任务（建房/加房）:\n");
    text.push_str(
        "      --events ndjson  结果行之后持续推事件，直到 SIGINT/SIGTERM 或 --timeout\n",
    );
    text.push_str("      --timeout 90s    驻留上限\n\n");
    text.push_str("全局: --json '{...}' 直接给参数；逐项参数覆盖其中同名字段\n\n");
    text.push_str("命令:\n");
    for command in COMMANDS {
        let mut line = format!("  {:<20} {}", command.path, command.summary);
        if !command.params.is_empty() {
            let names: Vec<String> = command
                .params
                .iter()
                .map(|param| format!("--{}", param.name))
                .collect();
            line.push_str("  [");
            line.push_str(&names.join(" "));
            line.push(']');
        }
        text.push_str(&line);
        text.push('\n');
    }
    text.push_str("\n退出码: 0=成功  1=业务失败  2=用法错误\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn command_table_matches_go_surface() {
        let expected = [
            "room create",
            "room join",
            "room leave",
            "room status",
            "room info",
            "room update",
            "room mods",
            "lobby list",
            "lobby categories",
            "settings get",
            "settings save",
            "relay status",
            "relay list",
            "net stun",
            "net ports",
            "ticket list",
            "ticket poll",
            "ticket submit",
            "ticket detail",
            "ticket reply",
            "ticket retract",
            "ticket viewed",
            "ticket delete",
            "modsync gate",
            "modsync download",
            "modsync state",
            "modsync wait",
            "modsync cancel",
            "modsync bypass",
            "modsync clear",
            "modsync skipped",
            "modsync note",
            "modsync host-status",
            "modsync rebuild",
            "modsync settings",
            "modsync settings save",
            "ui serve",
        ];
        let actual: Vec<&str> = COMMANDS.iter().map(|command| command.path).collect();
        assert_eq!(actual, expected, "命令表必须与 Go 36 条 + ui serve 对齐");
    }

    #[test]
    fn every_param_maps_to_unique_field_and_valid_kind() {
        for command in COMMANDS {
            let mut names = std::collections::HashSet::new();
            for param in command.params {
                assert!(
                    names.insert(param.name),
                    "{} 的 --{} 重复",
                    command.path,
                    param.name
                );
                assert!(!param.field.is_empty(), "{} 的字段为空", command.path);
                assert!(!param.help.is_empty(), "{} 的帮助为空", command.path);
                match param.kind {
                    ParamKind::Int => {
                        assert!(matches!(param.default, Default::Int(_) | Default::None))
                    }
                    ParamKind::Bool => {
                        assert!(matches!(param.default, Default::Bool(_) | Default::None))
                    }
                    _ => {}
                }
            }
            if let Some(field) = command.single {
                assert!(
                    command.params.iter().any(|param| param.field == field),
                    "{} 的 single 字段 {} 没有对应参数",
                    command.path,
                    field
                );
            }
        }
    }

    #[test]
    fn flag_names_and_field_mapping_match_go() {
        let cases: &[(&str, &str, &str)] = &[
            ("room create", "port", "hostPort"),
            ("room create", "public", "visible"),
            ("room create", "game-version", "gameVersion"),
            ("room create", "client-tag", "clientTag"),
            ("room update", "public", "visible"),
            ("settings save", "relay-enabled", "relayEnabled"),
            ("ticket submit", "text", "description"),
            ("room join", "downloadTimeoutSec", "downloadTimeoutSec"),
            ("modsync wait", "timeout-sec", "timeoutSec"),
            ("ui serve", "portfile", "portfile"),
        ];
        for (command, name, field) in cases {
            let command = find(command).expect("命令存在");
            let param = command
                .params
                .iter()
                .find(|param| param.name == *name)
                .unwrap_or_else(|| panic!("{command:?} 缺 --{name}"));
            assert_eq!(param.field, *field, "--{name} 的字段名");
        }
    }

    #[test]
    fn lookup_uses_longest_prefix() {
        let (command, consumed) = lookup(&args(&["room", "create", "--name", "x"])).unwrap();
        assert_eq!(command.path, "room create");
        assert_eq!(consumed, 2);

        let (command, consumed) = lookup(&args(&["modsync", "settings"])).unwrap();
        assert_eq!(command.path, "modsync settings");
        assert_eq!(consumed, 2);

        // Go 用"前两词"比较，三段路径永远不可达：这里锁定该缺陷。
        let (command, consumed) = lookup(&args(&["modsync", "settings", "save"])).unwrap();
        assert_eq!(command.path, "modsync settings");
        assert_eq!(consumed, 2);
        let parsed = parse_args(&args(&["modsync", "settings", "save"])).unwrap_err();
        assert_eq!(parsed, "多余的位置参数: save");
    }

    #[test]
    fn unknown_command_reports_first_word() {
        let error = lookup(&args(&["bogus", "sub"])).unwrap_err();
        assert_eq!(
            error,
            "未知命令 \"bogus\"，用 --help 或 describe --json 看可用命令"
        );
        let error = lookup(&args(&["room"])).unwrap_err();
        assert!(error.starts_with("未知命令 \"room\""));
    }

    #[test]
    fn payload_only_contains_explicit_flags() {
        let parsed = parse_args(&args(&["room", "update", "--name", "只改名"])).unwrap();
        let payload = build_payload(&parsed).unwrap();
        assert_eq!(payload, r#"{"name":"只改名"}"#);
        assert!(!payload.contains("visible"));
        assert!(!payload.contains("password"));
    }

    #[test]
    fn json_argument_is_overridden_by_explicit_flags() {
        let parsed = parse_args(&args(&[
            "room",
            "join",
            "--json",
            r#"{"code":"ABC234","password":"p"}"#,
            "--code",
            "XYZ789",
        ]))
        .unwrap();
        let payload = build_payload(&parsed).unwrap();
        assert_eq!(payload, r#"{"code":"XYZ789","password":"p"}"#);
    }

    #[test]
    fn invalid_json_and_bad_int_are_usage_errors() {
        let parsed = parse_args(&args(&["room", "leave", "--json", "{bad"])).unwrap();
        let error = build_payload(&parsed).unwrap_err();
        assert!(error.starts_with("--json 不是合法 JSON 对象"));

        let error =
            parse_args(&args(&["room", "create", "--name", "x", "--port", "abc"])).unwrap_err();
        assert_eq!(error, "invalid value \"abc\" for flag -port: parse error");
    }

    #[test]
    fn undefined_flag_and_missing_value_match_go_text() {
        let error = parse_args(&args(&["room", "leave", "--bogus"])).unwrap_err();
        assert_eq!(error, "flag provided but not defined: -bogus");

        let error = parse_args(&args(&["room", "create", "--name"])).unwrap_err();
        assert_eq!(error, "flag needs an argument: -name");

        let error = parse_args(&args(&["room", "info", "extra"])).unwrap_err();
        assert_eq!(error, "多余的位置参数: extra");
    }

    #[test]
    fn bool_only_accepts_equals_form() {
        let error =
            parse_args(&args(&["settings", "save", "--relay-enabled", "false"])).unwrap_err();
        assert_eq!(error, "多余的位置参数: false");

        let parsed = parse_args(&args(&["settings", "save", "--relay-enabled=false"])).unwrap();
        assert_eq!(build_payload(&parsed).unwrap(), r#"{"relayEnabled":false}"#);
    }

    #[test]
    fn strings_param_splits_on_commas() {
        let parsed = parse_args(&args(&[
            "ticket",
            "submit",
            "--text",
            "hi",
            "--files",
            "a.log, b.log,, ",
        ]))
        .unwrap();
        assert_eq!(
            build_payload(&parsed).unwrap(),
            r#"{"description":"hi","files":["a.log","b.log"]}"#
        );
    }

    #[test]
    fn single_word_commands_reject_second_word() {
        let parsed = parse_args(&args(&["room", "leave"])).unwrap();
        assert!(parsed.values.is_empty());
        assert_eq!(parsed.events, "none");
        assert_eq!(parsed.timeout, "0");
    }

    #[test]
    fn describe_lists_every_command_with_params() {
        let data = describe_data();
        let commands = data["commands"].as_array().unwrap();
        assert_eq!(commands.len(), COMMANDS.len());
        assert_eq!(data["build"], "cli");
        assert_eq!(data["exitCodes"]["2"], "usage error");
        let room_create = commands
            .iter()
            .find(|entry| entry["command"] == "room create")
            .unwrap();
        let params = room_create["params"].as_array().unwrap();
        let port = params
            .iter()
            .find(|param| param["name"] == "--port")
            .unwrap();
        assert_eq!(port["field"], "hostPort");
        assert_eq!(port["kind"], "int");
        assert_eq!(port["default"], 25565);
        let public = params
            .iter()
            .find(|param| param["name"] == "--public")
            .unwrap();
        assert_eq!(public["default"], true);
    }

    #[test]
    fn describe_marks_known_defects() {
        let data = describe_data();
        let defects = data["knownDefects"].as_array().unwrap();
        assert!(defects
            .iter()
            .any(|entry| entry["command"] == "modsync settings save"
                && entry["kind"] == "unreachable"));
        let settings_save = data["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["command"] == "modsync settings save")
            .unwrap();
        assert!(settings_save["knownDefect"].is_string());
    }
}
